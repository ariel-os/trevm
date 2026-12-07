use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use ariel_os_log::{Debug2Format, info};

use coap_handler::{Attribute, Handler, Record, Reporting};
use coap_message::{Code as _, MessageOption as _, OptionNumber as _};
use coap_message_utils::{Error as CoapError, OptionsExt as _};
use trevm::{CanInstantiate, PersistentCapsule};

use coap_handler_implementations::{
    HandlerBuilder as _, ReportingHandlerBuilder as _, new_dispatcher,
};
use coap_message_implementations::inmemory_write::GenericMessage;

use coap_numbers::option::{BLOCK1, URI_PATH};

use wasmtime::{
    Engine, Store,
    component::{Component, Linker},
};

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::signal::Signal;

pub enum Slot {
    Main,
    RollBack,
}

/// A persistent that can also be update by sending PUT request with no path.
pub struct SuitUpdatablePersistentCapsule<'w, T: 'static + Default, G, M: RawMutex + 'static> {
    instance: Option<(Store<T>, G)>,
    main_payload: Vec<u8>,
    rollback_payload: Vec<u8>,
    staging_manifest: Vec<u8>,
    last_accepted_sequence_number: u64,
    paths: Vec<StringRecord>,
    engine: &'w Engine,
    running_slot: Slot,
    suit_signal: &'static Signal<M, (u64, Box<[u8]>)>,
    update_signal: &'static Signal<M, Result<(u64, Vec<u8>), ()>>,
}

impl<'w, T: 'static + Default, G, M: RawMutex + 'static>
    SuitUpdatablePersistentCapsule<'w, T, G, M>
{
    pub fn new(
        engine: &'w Engine,
        suit_signal: &'static Signal<M, (u64, Box<[u8]>)>,
        update_signal: &'static Signal<M, Result<(u64, Vec<u8>), ()>>,
    ) -> Self {
        Self {
            engine,
            instance: None,
            rollback_payload: Vec::new(),
            main_payload: Vec::new(),
            staging_manifest: Vec::new(),
            last_accepted_sequence_number: 0,
            paths: Vec::new(),
            running_slot: Slot::RollBack,
            suit_signal,
            update_signal,
        }
    }
}

impl<T: 'static + Default, G: CanInstantiate<T> + PersistentCapsule<T>, M: RawMutex + 'static>
    SuitUpdatablePersistentCapsule<'_, T, G, M>
{
    fn update_with_suit(&mut self, capsule: Vec<u8>) -> Result<(), CoapError> {
        let (new_slot, new_payload, rollback_payload) = match self.running_slot {
            Slot::Main => (
                Slot::RollBack,
                &mut self.main_payload,
                &mut self.rollback_payload,
            ),
            Slot::RollBack => (
                Slot::Main,
                &mut self.rollback_payload,
                &mut self.main_payload,
            ),
        };

        *new_payload = capsule;

        info!("Fetched a payload of size: {:?}", &new_payload.len());

        // Try to instantiate the new capsule and initialized the handler
        // We assume that errors in `coap_run` are "normal". Whereas errors in `initialize_handler` are
        // rollback_worthy.
        let mut new_store = Store::new(self.engine, T::default());

        let wasm = new_payload;

        // SAFETY:
        // * The requirement on code content is assumed to hold because we trust the authenticated user
        //   supplying the manifest.
        // * The requirement on code lifetime is ensured by the type's unsafe invariant that the
        //   program is not mutated while running.
        #[allow(unsafe_code)]
        let component = unsafe { Component::deserialize_raw(self.engine, wasm.as_slice().into()) }
            .map_err(|e| {
                info!("Could not instantiate capsule: {:?}", Debug2Format(&e));
                CoapError::bad_request()
            })?;

        let mut linker = Linker::<T>::new(self.engine);
        let mut new_instance =
            G::instantiate(&mut linker, &mut new_store, component).map_err(|e| {
                info!("Could not instantiate capsule: {:?}", Debug2Format(&e));
                CoapError::not_acceptable()
            })?;

        new_instance
            .initialize_handler(&mut new_store)
            .map_err(|e| {
                info!("Could not initialized the handler: {:?}", Debug2Format(&e));
                CoapError::bad_request()
            })?;

        self.paths = new_instance
            .report_resources(&mut new_store)
            .map_err(core::convert::Into::into)?
            .into_iter()
            .map(StringRecord)
            .collect();

        self.instance = Some((new_store, new_instance));
        // Clear the rollback_payload
        rollback_payload.clear();

        self.running_slot = new_slot;

        Ok(())
    }

    fn process_put_request<Message: coap_message::ReadableMessage>(
        &mut self,
        request: &Message,
        block1: Option<u32>,
    ) -> Result<(Option<u32>, u8), CoapError> {
        info!("Received PUT request for program ");
        // This is a bit of a simplification, but ignoring the block size and just
        // appending is really kind'a fine IMO.
        let block1_value = block1.unwrap_or(0);

        // FIXME there's probably a Size1 option; if so, reallocate to fail early.

        let szx = block1_value & 0x7;
        let blocksize = 1usize << (4 + szx);
        let offset = (block1_value >> 4) as usize * blocksize;

        if offset == 0 {
            self.staging_manifest.clear();
        }
        if self.staging_manifest.len() != offset {
            return Ok((None, coap_numbers::code::REQUEST_ENTITY_INCOMPLETE));
        }

        let payload = request.payload();
        self.staging_manifest
            .try_reserve_exact(payload.len())
            .map_err(|e| {
                info!(
                    "Failed to reserve memory for program: {:?}",
                    Debug2Format(&e)
                );
                CoapError::internal_server_error()
            })?;
        self.staging_manifest.extend_from_slice(payload);

        if (block1_value & 0x8) == 0x8 {
            Ok((block1, coap_numbers::code::CONTINUE))
        } else {
            let image = core::mem::take(&mut self.staging_manifest);
            info!("Sending MAnifest for verification");
            self.suit_signal
                .signal((self.last_accepted_sequence_number, image.into_boxed_slice()));
            Ok((block1, coap_numbers::code::CHANGED))
        }
    }
}

impl<T: 'static + Default, G: PersistentCapsule<T> + CanInstantiate<T>, M: RawMutex + 'static>
    Handler for SuitUpdatablePersistentCapsule<'_, T, G, M>
{
    /// When receiving SUIT manifest, you need the block1 option and the code,
    /// When receiving other request, the capsule returns Vec<u8> and the code directly.
    type RequestData = (Option<u32>, Option<Vec<u8>>, u8);

    type ExtractRequestError = coap_message_utils::Error;
    type BuildResponseError<Message: coap_message::MinimalWritableMessage> = Message::UnionError;

    fn extract_request_data<Message: coap_message::ReadableMessage>(
        &mut self,
        request: &Message,
    ) -> Result<Self::RequestData, Self::ExtractRequestError> {
        info!("First checking if update were present beforehand");
        match self.update_signal.try_take() {
            Some(Ok((seq_num, capsule))) => {
                self.last_accepted_sequence_number = seq_num;

                match self.update_with_suit(capsule) {
                    Ok(()) => {}
                    Err(_e) => {
                        info!("Error during installation");
                    }
                }
            }
            Some(Err(())) => {
                info!("Error during fetching Suit auth");
            }
            None => {
                info!("No updates since last request");
            }
        }

        let mut block1: Option<u32> = None;
        let mut no_path: bool = true;

        request
            .options()
            .filter(|o| {
                if o.number() == URI_PATH && no_path && o.value_str().is_some() {
                    no_path = false;
                    false
                } else if o.number() == BLOCK1
                    && let Some(bk1) = o.value_uint()
                {
                    block1 = Some(bk1);
                    false
                } else {
                    true
                }
            })
            .ignore_elective_others()?;

        if no_path {
            match request.code().into() {
                coap_numbers::code::DELETE => {
                    info!(
                        "Received DELETE request. Stopping the VM and dropping it from the active slot. Also dropping the backup slot if there was any"
                    );
                    if self.instance.is_none() {
                        Err(CoapError::not_found())
                    } else {
                        let _ = self.instance.take();
                        self.main_payload.clear();
                        self.rollback_payload.clear();
                        self.running_slot = Slot::RollBack;
                        Ok((None, None, coap_numbers::code::DELETED))
                    }
                }
                coap_numbers::code::PUT => self
                    .process_put_request(request, block1)
                    .map(|(block1, code)| (block1, None, code)),
                _ => Err(CoapError::method_not_allowed()),
            }
        } else {
            match &mut self.instance {
                Some((store, instance)) => {
                    let mut incoming_code: u8 = request.code().into();

                    let mut buffer = core::iter::repeat_n(0, 1280).collect::<Vec<u8>>();

                    let mut reencoded = GenericMessage::new(&mut incoming_code, &mut buffer);
                    reencoded.set_from_message2(request).unwrap();
                    let incoming_len = reencoded.finish();

                    #[allow(
                        clippy::cast_possible_truncation,
                        reason = "incoming_len is necessarily < 1280, hence less than u32::MAX"
                    )]
                    instance
                        .coap_run(store, incoming_code, incoming_len as u32, buffer)
                        .map(|(code, message)| (None, Some(message), code))
                        .map_err(core::convert::Into::into)
                }
                None => Err(CoapError::service_unavailable()),
            }
        }
    }

    fn estimate_length(&mut self, _request: &Self::RequestData) -> usize {
        1280
    }

    fn build_response<Message: coap_message::MutableWritableMessage>(
        &mut self,
        response: &mut Message,
        request: Self::RequestData,
    ) -> Result<(), Self::BuildResponseError<Message>> {
        match request {
            (block1, None, code) => {
                response.set_code(Message::Code::new(code)?);

                if let Some(block1) = block1 {
                    response.add_option_uint(
                        Message::OptionNumber::new(coap_numbers::option::BLOCK1)?,
                        block1,
                    )?;
                }
            }
            (None, Some(message), code) => {
                response.set_from_message2(
                    &coap_message_implementations::inmemory::Message::new(code, &message),
                )?;
            }
            _ => unreachable!("Shouldn't be possible..."),
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct StringRecord(pub String);

impl Record for StringRecord {
    type PathElement = String;
    type PathElements = core::iter::Once<String>;
    type Attributes = core::iter::Empty<Attribute>;

    fn attributes(&self) -> Self::Attributes {
        core::iter::empty()
    }

    fn rel(&self) -> Option<&str> {
        None
    }

    fn path(&self) -> Self::PathElements {
        core::iter::once(self.0.clone())
    }
}

impl<T: 'static + Default, G: PersistentCapsule<T> + CanInstantiate<T>, M: RawMutex + 'static>
    Reporting for SuitUpdatablePersistentCapsule<'_, T, G, M>
{
    type Record<'a>
        = StringRecord
    where
        Self: 'a;

    type Reporter<'a>
        = alloc::vec::IntoIter<StringRecord>
    where
        Self: 'a;

    fn report(&self) -> Self::Reporter<'_> {
        // Using a ConstantSliceRecord instead would be tempting, but that'd need a const return
        // value from self.0.content_format()

        let mut resources = vec![StringRecord(String::new())];
        resources.extend_from_slice(&self.paths);
        resources.into_iter()
    }
}

impl<T: 'static + Default, G: PersistentCapsule<T> + CanInstantiate<T>, M: RawMutex + 'static>
    SuitUpdatablePersistentCapsule<'_, T, G, M>
{
    pub fn to_handler(self) -> impl Handler + Reporting {
        new_dispatcher().below(&["vm"], self).with_wkc()
    }
}

// FIXME: use trait function when the WithSortedOptions bound situation is fixed
mod disable_sort_options_bound {
    use coap_message::MessageOption as _;
    use coap_message::{Code as _, OptionNumber as _};

    pub trait AbleToBeSetFromMessage: coap_message::MinimalWritableMessage {
        fn set_from_message2<M>(&mut self, msg: &M) -> Result<(), Self::UnionError>
        where
            M: coap_message::ReadableMessage,
        {
            self.set_code(Self::Code::new(msg.code().into())?);

            for opt in msg.options() {
                self.add_option(Self::OptionNumber::new(opt.number())?, opt.value())?;
            }
            self.set_payload(msg.payload())?;
            Ok(())
        }
    }

    impl<T: coap_message::MinimalWritableMessage> AbleToBeSetFromMessage for T {}
}

use disable_sort_options_bound::AbleToBeSetFromMessage as _;
