//! Audited Win32 current-user-SID DACL helper for Named Pipes (ADR 0004).
//!
//! Default Named Pipe security descriptors grant read access to `Everyone` and
//! `Anonymous`. This helper constructs a protected DACL granting Full Control
//! (`GA`) exclusively to the current process token's user SID:
//! `D:P(A;;GA;;;<CURRENT_USER_SID>)`.

use std::ffi::c_void;
use std::io;
use std::ptr;
use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Owned Win32 `SECURITY_ATTRIBUTES` referencing an immutable protected DACL
/// restricted strictly to the current user's SID.
pub struct UserOnlySecurityAttributes {
    sd: PSECURITY_DESCRIPTOR,
    attrs: SECURITY_ATTRIBUTES,
}

// SAFETY: `sd` is allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`,
// never mutated after construction, and freed exactly once in `Drop` via `LocalFree`.
unsafe impl Send for UserOnlySecurityAttributes {}
unsafe impl Sync for UserOnlySecurityAttributes {}

impl Drop for UserOnlySecurityAttributes {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            // SAFETY: `self.sd` was allocated by Win32 `LocalAlloc` via
            // `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            unsafe {
                LocalFree(self.sd);
            }
            self.sd = ptr::null_mut();
        }
    }
}

impl UserOnlySecurityAttributes {
    /// Build `D:P(A;;GA;;;<CURRENT_USER_SID>)` security attributes for `CreateNamedPipeW`.
    pub fn current_user_only() -> io::Result<Self> {
        let sddl = user_only_sddl(&current_user_sid_string()?);
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated UTF-16; `sd` receives a `LocalAlloc` buffer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if ok == FALSE || sd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: FALSE,
        };
        Ok(Self { sd, attrs })
    }

    /// Raw pointer suitable for `ServerOptions::create_with_security_attributes_raw`.
    /// Must not outlive `&self`.
    pub fn as_raw_ptr(&self) -> *mut c_void {
        (&self.attrs as *const SECURITY_ATTRIBUTES).cast_mut().cast()
    }
}

/// Format the protected DACL SDDL string for a given user SID.
pub fn user_only_sddl(user_sid: &str) -> String {
    format!("D:P(A;;GA;;;{user_sid})")
}

/// Query the current process token's user SID as an SDDL string (e.g. `S-1-5-21-...`).
pub fn current_user_sid_string() -> io::Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle that does not need closing.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    let result = read_token_user_sid(token);
    // SAFETY: `token` was opened by `OpenProcessToken`.
    unsafe {
        CloseHandle(token);
    }
    result
}

fn read_token_user_sid(token: HANDLE) -> io::Result<String> {
    let mut needed = 0u32;
    // SAFETY: First call queries required buffer size with null buffer.
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    // SAFETY: `buf` is 8-byte aligned and holds at least `needed` bytes.
    if unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `GetTokenInformation(TokenUser)` initializes a `TOKEN_USER` header in `buf`.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut str_ptr: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` points into `buf`; `str_ptr` receives a `LocalAlloc` UTF-16 string.
    if unsafe { ConvertSidToStringSidW(sid, &mut str_ptr) } == FALSE || str_ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut len = 0usize;
    // SAFETY: `str_ptr` is a valid NUL-terminated UTF-16 string from `ConvertSidToStringSidW`.
    unsafe {
        while *str_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(str_ptr, len);
        let sid_str = String::from_utf16_lossy(slice);
        LocalFree(str_ptr.cast());
        Ok(sid_str)
    }
}
