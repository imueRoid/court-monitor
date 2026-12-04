//! Windows current-user DPAPI vault, compatible with the original PC app.
use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;
use std::{ffi::c_void, io, ptr, slice};

const PREFIX: &str = "dpapi:v1:";
const UI_FORBIDDEN: u32 = 1;

#[repr(C)]
struct Blob {
    length: u32,
    data: *mut u8,
}

#[link(name = "Crypt32")]
extern "system" {
    fn CryptProtectData(
        input: *mut Blob,
        description: *const u16,
        entropy: *const Blob,
        reserved: *const c_void,
        prompt: *const c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
    fn CryptUnprotectData(
        input: *mut Blob,
        description: *mut *mut u16,
        entropy: *const Blob,
        reserved: *const c_void,
        prompt: *const c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
}

#[link(name = "Kernel32")]
extern "system" {
    fn LocalFree(pointer: *mut c_void) -> *mut c_void;
}

fn transform(mut input: Vec<u8>, decrypt: bool) -> Result<Vec<u8>> {
    let mut source = Blob {
        length: input.len().try_into()?,
        data: input.as_mut_ptr(),
    };
    let mut result = Blob {
        length: 0,
        data: ptr::null_mut(),
    };
    // DPAPI allocates the output with LocalAlloc and owns no input pointers after the call.
    let ok = unsafe {
        if decrypt {
            CryptUnprotectData(
                &mut source,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                UI_FORBIDDEN,
                &mut result,
            )
        } else {
            CryptProtectData(
                &mut source,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                UI_FORBIDDEN,
                &mut result,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error())
            .context("현재 Windows 사용자의 Google 인증정보를 처리하지 못했습니다.");
    }
    if result.data.is_null() {
        return Ok(Vec::new());
    }
    let output = unsafe {
        let output = slice::from_raw_parts(result.data, result.length as usize).to_vec();
        LocalFree(result.data.cast());
        output
    };
    Ok(output)
}

pub fn encode(value: &Value) -> Result<String> {
    Ok(format!(
        "{PREFIX}{}",
        STANDARD.encode(transform(serde_json::to_vec(value)?, false)?)
    ))
}

pub fn decode(value: &str) -> Result<Value> {
    let encrypted = value
        .strip_prefix(PREFIX)
        .context("Windows PC용 Google 인증정보를 확인하세요.")?;
    Ok(serde_json::from_slice(&transform(
        STANDARD.decode(encrypted)?,
        true,
    )?)?)
}
