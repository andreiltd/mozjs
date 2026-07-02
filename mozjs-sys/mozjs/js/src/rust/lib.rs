extern crate encoding_c;
extern crate encoding_c_mem;
extern crate icu_capi;
extern crate wast;

use core::ffi::c_void;
use core::{ptr, slice};

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

#[no_mangle]
pub extern "C" fn install_rust_hooks() {}

#[no_mangle]
pub unsafe extern "C" fn wasm_text_to_binary(
    text: *const u16,
    text_len: usize,
    out_bytes: *mut *mut u8,
    out_bytes_len: *mut usize,
    out_error: *mut *mut u8,
    out_error_len: *mut usize,
) -> bool {
    let text_slice = slice::from_raw_parts(text, text_len);
    let text = String::from_utf16_lossy(text_slice);

    match text_to_binary(&text) {
        Ok(bytes) => write_bytes(bytes, out_bytes, out_bytes_len, out_error, out_error_len),
        Err(error) => write_error(
            format!("{}\0", error).into_bytes(),
            out_bytes,
            out_bytes_len,
            out_error,
            out_error_len,
        ),
    }
}

fn text_to_binary(text: &str) -> Result<Vec<u8>, wast::Error> {
    let mut lexer = wast::lexer::Lexer::new(text);
    // The 'names.wast' spec test has confusable unicode, so disable detection.
    // This protection is not very useful for a shell testing function anyway.
    lexer.allow_confusing_unicode(true);
    let buf = wast::parser::ParseBuffer::new_with_lexer(lexer)?;
    let mut ast = wast::parser::parse::<wast::Wat>(&buf)?;
    ast.encode()
}

unsafe fn write_bytes(
    bytes: Vec<u8>,
    out_bytes: *mut *mut u8,
    out_bytes_len: *mut usize,
    out_error: *mut *mut u8,
    out_error_len: *mut usize,
) -> bool {
    *out_error = ptr::null_mut();
    *out_error_len = 0;
    write_buffer(bytes, out_bytes, out_bytes_len)
}

unsafe fn write_error(
    error: Vec<u8>,
    out_bytes: *mut *mut u8,
    out_bytes_len: *mut usize,
    out_error: *mut *mut u8,
    out_error_len: *mut usize,
) -> bool {
    *out_bytes = ptr::null_mut();
    *out_bytes_len = 0;
    let _ = write_buffer(error, out_error, out_error_len);
    false
}

unsafe fn write_buffer(bytes: Vec<u8>, out: *mut *mut u8, out_len: *mut usize) -> bool {
    let buffer = malloc(bytes.len()) as *mut u8;
    if buffer.is_null() {
        *out = ptr::null_mut();
        *out_len = 0;
        return false;
    }
    ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
    *out = buffer;
    *out_len = bytes.len();
    true
}
