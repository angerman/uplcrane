//! Browser-loadable `uplcrane` compiler: compiles raw UPLC flat
//! bytes to a `.wasm` guest module entirely inside WebAssembly.
//!
//! JS host protocol:
//!   ptr = alloc(flat_len); copy flat bytes to ptr;
//!   out_len = compile_flat(ptr, flat_len);   // 0 on error
//!   bytes = memory[out_ptr() .. out_ptr()+out_len]  (copy before
//!           the next compile_flat call)
//!   on error: memory[last_err_ptr() .. +last_err_len()] is UTF-8.

use std::sync::Mutex;

static OUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static ERR: Mutex<Vec<u8>> = Mutex::new(Vec::new());

#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: u32) -> *mut u8 {
    let mut v = vec![0u8; len as usize];
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

#[unsafe(no_mangle)]
pub extern "C" fn dealloc(ptr: *mut u8, len: u32) {
    if ptr.is_null() || len == 0 {
        return;
    }
    drop(unsafe { Vec::from_raw_parts(ptr, len as usize, len as usize) });
}

#[unsafe(no_mangle)]
pub extern "C" fn compile_flat(ptr: *const u8, len: u32) -> u32 {
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    let result = uplcrane::decode_program(bytes)
        .map_err(|e| e.to_string())
        .and_then(|prog| uplcrane::compile_program_to_wasm(&prog).map_err(|e| e.to_string()));
    match result {
        Ok(wasm) => {
            let n = wasm.len() as u32;
            *ERR.lock().unwrap() = Vec::new();
            *OUT.lock().unwrap() = wasm;
            n
        }
        Err(msg) => {
            *OUT.lock().unwrap() = Vec::new();
            *ERR.lock().unwrap() = msg.into_bytes();
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn out_ptr() -> *const u8 {
    // Single-threaded host copies the bytes out before recompiling.
    OUT.lock().unwrap().as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn last_err_ptr() -> *const u8 {
    ERR.lock().unwrap().as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn last_err_len() -> u32 {
    ERR.lock().unwrap().len() as u32
}
