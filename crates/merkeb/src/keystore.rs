//! Keeping the login token from being read off the disk.
//!
//! On Windows the token is encrypted with the key Windows keeps for the
//! signed-in user (DPAPI), so a copy of the file is of no use to another
//! user or on another computer. Elsewhere the file is readable by its
//! owner alone, the way SSH keeps private keys.

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const Blob,
            description: *const u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut Blob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    /// Never show a window: this runs in terminals and in scripts.
    const UI_FORBIDDEN: u32 = 0x1;

    fn taken(out: Blob) -> Vec<u8> {
        // SAFETY: Windows filled `out` with `len` bytes at `data`, which
        // are ours to free with LocalFree once copied.
        unsafe {
            let bytes = std::slice::from_raw_parts(out.data, out.len as usize).to_vec();
            LocalFree(out.data.cast());
            bytes
        }
    }

    pub fn protect(plain: &[u8]) -> Option<Vec<u8>> {
        let input = Blob {
            len: u32::try_from(plain.len()).ok()?,
            data: plain.as_ptr().cast_mut(),
        };
        let mut out = Blob {
            len: 0,
            data: std::ptr::null_mut(),
        };
        // SAFETY: `input` points at `plain` for the length of the call
        // and is only read; `out` is written by Windows on success.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                UI_FORBIDDEN,
                &mut out,
            )
        };
        (ok != 0 && !out.data.is_null()).then(|| taken(out))
    }

    pub fn unprotect(sealed: &[u8]) -> Option<Vec<u8>> {
        let input = Blob {
            len: u32::try_from(sealed.len()).ok()?,
            data: sealed.as_ptr().cast_mut(),
        };
        let mut out = Blob {
            len: 0,
            data: std::ptr::null_mut(),
        };
        // SAFETY: as in `protect`.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                UI_FORBIDDEN,
                &mut out,
            )
        };
        (ok != 0 && !out.data.is_null()).then(|| taken(out))
    }
}

#[cfg(windows)]
fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(windows)]
fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

/// The token as it is written to the disk, when this system can encrypt
/// it for the signed-in user.
#[cfg(windows)]
pub fn seal(token: &str) -> Option<String> {
    dpapi::protect(token.as_bytes()).map(|sealed| to_hex(&sealed))
}

/// The token a sealed one holds. `None` when it was sealed by another
/// user or on another computer.
#[cfg(windows)]
pub fn open(sealed: &str) -> Option<String> {
    let bytes = dpapi::unprotect(&from_hex(sealed)?)?;
    String::from_utf8(bytes).ok()
}

#[cfg(not(windows))]
pub fn seal(_token: &str) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn open(_sealed: &str) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_sealed_token_opens_again_and_does_not_show() {
        let token = "eyJhbGciOiJIUzI1NiJ9.payload.signature";
        let sealed = seal(token).unwrap();
        assert!(!sealed.contains(token));
        assert!(sealed.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(open(&sealed).as_deref(), Some(token));
        // Tampered with, or not ours: nothing comes out.
        assert_eq!(open("00ff"), None);
        assert_eq!(open("not hex"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn elsewhere_the_file_itself_is_what_protects() {
        assert_eq!(seal("token"), None);
        assert_eq!(open("00ff"), None);
    }
}
