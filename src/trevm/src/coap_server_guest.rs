use core::fmt::Debug;

use wasmtime::{
    Store,
    component::{Component, Linker},
};

use coap_handler::{Attribute, Handler, Record, Reporting};
use coap_message_implementations::inmemory_write::GenericMessage;

pub use coap_message_utils::Error as CoAPError;

extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;

pub use super::coap_traits::{CanInstantiate, EphemeralCapsule, PersistentCapsule};

enum WasmHandlerState<T: 'static, G> {
    Running { store: Store<T>, instance: G },
    NotRunning { store_data: T },
    // This is mainly used so we don't have to resort to take_mut tricks, and can process data from
    // one state into the next one.
    //
    // Ideally this never hits RAM because it's living short enough that the compiler won't even
    // use it because it sees that it's overwritten in code that can't panic.
    //
    // If this is seen in any place outside of where it's expected (i.e., when it's not just
    // replaced immediately), the library may panic.
    Taken,
}

impl<T: 'static, G> WasmHandlerState<T, G> {
    pub fn stop(&mut self) {
        *self = match core::mem::replace(self, WasmHandlerState::Taken) {
            WasmHandlerState::Running { store, .. } => WasmHandlerState::NotRunning {
                store_data: store.into_data(),
            },
            // or taken, but then we just leave it that way
            stopped => stopped,
        }
    }
}

pub struct WasmHandler<T: 'static, G> {
    state: WasmHandlerState<T, G>,
    paths: Vec<StringRecord>,
    /// Backing data of the instance.
    ///
    /// # Safety invariants
    ///
    /// This needs to stay unchanged as long as an instance is `Some`; this is a guarantee used to
    /// satisfy the `Component::deserialize_raw` requirements.
    program: Vec<u8>,
}

pub struct WasmHandlerWrapped<'w, T: 'static, G>(pub &'w core::cell::RefCell<WasmHandler<T, G>>);

impl<T: 'static, G> Clone for WasmHandlerWrapped<'_, T, G> {
    fn clone(&self) -> Self {
        Self(self.0)
    }
}

impl<T: 'static, G: CanInstantiate<T>> WasmHandler<T, G> {
    pub fn new(store_data: T) -> Self {
        WasmHandler {
            state: WasmHandlerState::NotRunning { store_data },
            program: Vec::new(),
            paths: Vec::new(),
        }
    }

    /// Start running a CoAP server from 'static code (which is typically shipped with the firmware
    /// and resides in flash).
    ///
    /// # Safety
    ///
    /// The requirements of [`wasmtime::Component::deserialize`] apply. (Paraphrasing: This needs
    /// to be wasmtime prepared code; arbitrary data may execute arbitrary code).
    ///
    /// # Errors
    ///
    /// See [`Self::start_ff_raw`].
    #[allow(unsafe_code)]
    pub unsafe fn start_ff_from_static<R>(
        &mut self,
        wasm: &'static [u8],
        engine: &wasmtime::Engine,
    ) -> wasmtime::Result<R>
    where
        R: Debug,
        G: EphemeralCapsule<T, R>,
    {
        // SAFETY:
        // * The requirement on code content is forwarded.
        // * The requirement on code lifetime is satisfied by the 'static.
        unsafe { self.start_ff_raw(wasm.into(), engine) }
    }

    /// Start running a CoAP server from 'static code (which is typically shipped with the firmware
    /// and resides in flash).
    ///
    /// # Safety
    ///
    /// The requirements of [`wasmtime::Component::deserialize`] apply. (Paraphrasing: This needs
    /// to be wasmtime prepared code; arbitrary data may execute arbitrary code).
    ///
    /// # Errors
    /// See [`Self::start_raw`].
    #[allow(unsafe_code)]
    pub unsafe fn start_from_static(
        &mut self,
        wasm: &'static [u8],
        engine: &wasmtime::Engine,
    ) -> wasmtime::Result<()>
    where
        G: PersistentCapsule<T>,
    {
        // SAFETY:
        // * The requirement on code content is forwarded.
        // * The requirement on code lifetime is satisfied by the 'static.
        unsafe { self.start_raw(wasm.into(), engine) }
    }

    /// Start running a CoAP server from data that has been prepared in `.program`.
    ///
    /// # Safety
    ///
    /// The requirements of [`wasmtime::Component::deserialize`] apply. (Paraphrasing: This needs
    /// to be wasmtime prepared code; arbitrary data may execute arbitrary code).
    ///
    /// # Errors
    /// See [`Self::start_raw`].
    #[allow(unsafe_code)]
    pub unsafe fn start_from_dynamic(&mut self, engine: &wasmtime::Engine) -> wasmtime::Result<()>
    where
        G: PersistentCapsule<T>,
    {
        // SAFETY:
        // * The requirement on code content is forwarded.
        // * The requirement on code lifetime is satisfied by the type's unsafe invariant that
        //   program is not mutated while running.
        unsafe { self.start_raw(self.program.as_slice().into(), engine) }
    }

    /// Start running an ephemeral from data that has been prepared in `.program`.
    ///
    /// # Safety
    ///
    /// The requirements of [`wasmtime::Component::deserialize`] apply. (Paraphrasing: This needs
    /// to be wasmtime prepared code; arbitrary data may execute arbitrary code).
    ///
    /// # Errors
    /// See [`Self::start_ff_raw`].
    #[allow(unsafe_code)]
    pub unsafe fn start_ff_from_dynamic<R>(
        &mut self,
        engine: &wasmtime::Engine,
    ) -> wasmtime::Result<R>
    where
        R: Debug,
        G: EphemeralCapsule<T, R>,
    {
        // SAFETY:
        // * The requirement on code content is forwarded.
        // * The requirement on code lifetime is satisfied by the type's unsafe invariant that
        //   program is not mutated while running.
        unsafe { self.start_ff_raw(self.program.as_slice().into(), engine) }
    }

    /// Runs an ephemeral capsule from the provided code once and returns its result.
    ///
    /// The handler has to be stopped, and is stopped again when this returns.
    ///
    /// # Safety
    ///
    /// The requirements of [`wasmtime::Component::deserialize_raw`] apply. (Paraphrasing: This
    /// needs to be wasmtime prepared code; arbitrary data may execute arbitrary code, and the
    /// program code must outlive any use of the returned instance).
    ///
    /// # Errors
    ///
    /// * When [`Component::deserialize_raw`] fails. Such as when fed malformed precompiled webassembly.
    /// * When component instantiation fails.
    ///
    /// # Panics
    ///
    /// * When called from a running state.
    #[allow(unsafe_code)]
    pub unsafe fn start_ff_raw<R>(
        &mut self,
        wasm: core::ptr::NonNull<[u8]>,
        engine: &wasmtime::Engine,
    ) -> wasmtime::Result<R>
    where
        R: Debug,
        G: EphemeralCapsule<T, R>,
    {
        // Deserialized before the store data is taken, so a failure leaves the handler unchanged.
        let component = unsafe { Component::deserialize_raw(engine, wasm)? };
        let mut store = Store::new(
            engine,
            self.take_store_data()
                .expect("handler must be stopped before starting an ephemeral capsule"),
        );
        let mut linker = Linker::<T>::new(engine);

        let result = G::instantiate(&mut linker, &mut store, component)
            .and_then(|mut instance| instance.run(&mut store));
        self.state = WasmHandlerState::NotRunning {
            store_data: store.into_data(),
        };
        result
    }

    /// Starts running a CoAP server from a provided instance.
    ///
    /// The handler has to be stopped. If starting fails, it stays stopped and keeps its store
    /// data.
    ///
    /// # Safety
    ///
    /// The requirements of [`wasmtime::Component::deserialize_raw`] apply. (Paraphrasing: This
    /// needs to be wasmtime prepared code; arbitrary data may execute arbitrary code, and the
    /// program code must outlive any use of the returned instance).
    ///
    /// # Errors
    ///
    /// * When [`Component::deserialize_raw`] fails. Such as when fed malformed precompiled webassembly.
    /// * When component instantiation fails.
    /// * When the capsules fails to run `initialize_handler` or `report_resources`.
    ///
    /// # Panics
    ///
    /// * When called from a running state.
    #[allow(unsafe_code)]
    pub unsafe fn start_raw(
        &mut self,
        wasm: core::ptr::NonNull<[u8]>,
        engine: &wasmtime::Engine,
    ) -> wasmtime::Result<()>
    where
        G: PersistentCapsule<T>,
    {
        // Deserialized before the store data is taken, so a failure leaves the handler unchanged.
        let component = unsafe { Component::deserialize_raw(engine, wasm)? };
        let mut store = Store::new(
            engine,
            self.take_store_data()
                .expect("handler must be stopped before starting a persistent capsule"),
        );

        match Self::instantiate_persistent(&mut store, component) {
            Ok((instance, paths)) => {
                self.paths = paths;
                self.state = WasmHandlerState::Running { store, instance };
                Ok(())
            }
            Err(err) => {
                // The store data is kept for the next start.
                self.state = WasmHandlerState::NotRunning {
                    store_data: store.into_data(),
                };
                Err(err)
            }
        }
    }

    /// Instantiates a persistent capsule, initializes its handler and collects its resources.
    fn instantiate_persistent(
        store: &mut Store<T>,
        component: Component,
    ) -> wasmtime::Result<(G, Vec<StringRecord>)>
    where
        G: PersistentCapsule<T>,
    {
        let mut linker = Linker::<T>::new(store.engine());
        let mut instance = G::instantiate(&mut linker, store, component)?;

        instance.initialize_handler(store)?;
        let paths = instance
            .report_resources(store)
            .map_err(|_| wasmtime::Error::msg("The capsule failed to report its resources."))?
            .into_iter()
            .map(StringRecord)
            .collect();
        Ok((instance, paths))
    }

    /// Takes the store data out of a stopped handler, leaving it `Taken` until a new state is set.
    ///
    /// Returns `None` if the handler is not stopped.
    fn take_store_data(&mut self) -> Option<T> {
        match core::mem::replace(&mut self.state, WasmHandlerState::Taken) {
            WasmHandlerState::NotRunning { store_data } => Some(store_data),
            other => {
                self.state = other;
                None
            }
        }
    }

    pub fn stop(&mut self) {
        self.state.stop();
        self.paths.clear();
    }

    fn require_stopped(&self) -> Result<(), StopFirst> {
        if self.is_running() {
            Err(StopFirst)
        } else {
            Ok(())
        }
    }

    /// Provides mutable access to the dynamic program.
    ///
    /// Beware that the input to this function is what the later `unsafe` guarantee of
    /// [`Self::start_from_dynamic`] is about.
    ///
    /// # Errors
    ///
    /// See [`Self::require_stopped`].
    pub fn mutate_program(&mut self) -> Result<&mut Vec<u8>, StopFirst> {
        self.require_stopped()?;

        Ok(&mut self.program)
    }

    /// Returns whether a persistent capsule is running.
    pub fn is_running(&self) -> bool {
        matches!(self.state, WasmHandlerState::Running { .. })
    }

    /// Runs `f` with the running capsule and its store, or returns `None` if none is running.
    ///
    /// This lets the host call exports of the capsule other than the CoAP server's, e.g. from a
    /// timer, and reach its store while doing so. If `f` returns an error, the capsule is taken to
    /// have trapped and is stopped: wasmtime refuses to enter a trapped component instance again.
    ///
    /// Errors of `f` should only come from calls into the capsule. Telling traps apart doesn't
    /// help, as an error returned by a host function leaves the instance unusable as well.
    pub fn with_running<R>(
        &mut self,
        f: impl FnOnce(&mut G, &mut Store<T>) -> wasmtime::Result<R>,
    ) -> Option<wasmtime::Result<R>> {
        let WasmHandlerState::Running { store, instance } = &mut self.state else {
            return None;
        };
        let result = f(instance, store);
        if result.is_err() {
            self.stop();
        }
        Some(result)
    }

    /// Provides access to the store data, whether a capsule is running or not.
    pub fn data(&self) -> &T {
        match &self.state {
            WasmHandlerState::Running { store, .. } => store.data(),
            WasmHandlerState::NotRunning { store_data } => store_data,
            WasmHandlerState::Taken => unreachable!("Store data accessed while starting."),
        }
    }

    /// Provides mutable access to the store data, whether a capsule is running or not.
    ///
    /// This is how the host exchanges data with what the capsule's imports do, e.g. to pick up
    /// requests a capsule queued through one of its imports.
    pub fn data_mut(&mut self) -> &mut T {
        match &mut self.state {
            WasmHandlerState::Running { store, .. } => store.data_mut(),
            WasmHandlerState::NotRunning { store_data } => store_data,
            WasmHandlerState::Taken => unreachable!("Store data accessed while starting."),
        }
    }
}

/// Error indicating that an operation can't be performed while a program has not been stopped.
#[derive(Debug)]
pub struct StopFirst;

// FIXME: use trait function when the WithSortedOptions bound situation is fixed.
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

impl<T: 'static, G: PersistentCapsule<T>> Handler for WasmHandlerWrapped<'_, T, G> {
    // request data is the message replied by the inner handler along it's code
    type RequestData = (u8, Vec<u8>);

    type ExtractRequestError = CoAPError;

    type BuildResponseError<M: coap_message::MinimalWritableMessage> = M::UnionError;

    fn extract_request_data<M: coap_message::ReadableMessage>(
        &mut self,
        request: &M,
    ) -> Result<Self::RequestData, Self::ExtractRequestError> {
        // The host may also use the WasmHandler outside CoAP (e.g. through `with_running`), but as
        // long as it doesn't hold the borrow across await points, this can't conflict.
        let s = &mut *self.0.borrow_mut();

        match &mut s.state {
            WasmHandlerState::Running { store, instance } => {
                let mut incoming_code: u8 = request.code().into();
                // info!("HOST incoming request with payload {:?}", request.payload());
                // for o in request.options() {
                //     info!("HOST Option {} {:?}", o.number(), o.value());
                // };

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
                    .map_err(core::convert::Into::into)
            }
            _other => Err(CoAPError::service_unavailable()),
        }
    }

    fn estimate_length(&mut self, _request: &Self::RequestData) -> usize {
        // Good enough I guess ...
        1280
    }

    fn build_response<M: coap_message::MutableWritableMessage>(
        &mut self,
        response: &mut M,
        request: Self::RequestData,
    ) -> Result<(), Self::BuildResponseError<M>> {
        response.set_from_message2(&coap_message_implementations::inmemory::Message::new(
            request.0, &request.1,
        ))
    }
}

// FIXME this is quite alloc'y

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

impl<T: 'static, G: PersistentCapsule<T>> Reporting for WasmHandlerWrapped<'_, T, G> {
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

        self.0.borrow().paths.clone().into_iter()
    }
}
