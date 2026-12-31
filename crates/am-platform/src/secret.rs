//! Encryption of what is saved for the current user of Windows.

use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// Encrypts `bytes` so that only this user, on this computer, can read them.
pub fn protect(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    dpapi(bytes, true)
}

/// Reads back what [`protect`] made.
pub fn unprotect(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    dpapi(bytes, false)
}

/// DPAPI under the current Windows user, with no machine-wide fallback.
fn dpapi(mut bytes: Vec<u8>, encrypt: bool) -> io::Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(io::Error::other)?,
        pbData: bytes.as_mut_ptr(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    let flags = CRYPTPROTECT_UI_FORBIDDEN;
    // SAFETY: input borrows bytes for this synchronous call. On success
    // DPAPI allocates out, which we copy before returning it with LocalFree.
    unsafe {
        let ok = if encrypt {
            CryptProtectData(&input, null(), null(), null(), null(), flags, &mut out)
        } else {
            CryptUnprotectData(&input, null_mut(), null(), null(), null(), flags, &mut out)
        };
        if ok == 0 || out.pbData.is_null() {
            return Err(io::Error::last_os_error());
        }
        let result = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData.cast());
        Ok(result)
    }
}
