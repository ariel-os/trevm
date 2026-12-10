#![no_std]
pub mod wasm;

#[cfg(feature = "resource-limiting")]
extern crate alloc;

// Required by wasmtime
// After Wasmtime 48, the TLS size changed
static mut TLS_PTR: [*mut u8; 2] = [core::ptr::null_mut(); 2];

#[allow(unsafe_code)]
#[allow(static_mut_refs)]
#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    // SAFETY: Wasmtime promises to only use this for good.
    unsafe { *TLS_PTR.get(slot).unwrap() }
}

#[allow(unsafe_code)]
#[allow(static_mut_refs)]
#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    // SAFETY: Wasmtime promises to only use this for good.
    unsafe { *TLS_PTR.get_mut(slot).unwrap() = ptr }
}
