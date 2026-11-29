pub mod config_paths;
mod environment;
mod r#impl;
mod var;

pub use environment::*;
pub use r#impl::is_read_only;
pub use var::*;

#[cfg(unix)]
use fish_widestring::ToCString;
#[cfg(all(test, unix))]
use fish_widestring::{WString, charptr2wcstring};
use std::sync::{Mutex, atomic::AtomicUsize};

/// Limit `read` to 1 GiB (bytes, not wide chars) by default. This can be overridden with the
/// `fish_read_limit` variable.
pub const DEFAULT_READ_BYTE_LIMIT: usize = 1024 * 1024 * 1024;

/// The actual `read` limit in effect, defaulting to [`DEFAULT_READ_BYTE_LIMIT`] but overridable
/// with `$fish_read_limit`.
pub static READ_BYTE_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_READ_BYTE_LIMIT);

static SETENV_LOCK: Mutex<()> = Mutex::new(());

/// Sets an environment variable after obtaining a lock, to try and improve the safety of
/// environment variables.
///
/// As values could contain non-unicode characters, they must first be converted from &wstr to a
/// `CString` with [`fish_widestring::wcs2zstring()`].
#[cfg(unix)]
pub fn setenv_lock<S1: ToCString, S2: ToCString>(name: S1, value: S2, overwrite: bool) {
    let name = name.to_cstring();
    let value = value.to_cstring();
    let _lock = SETENV_LOCK.lock();
    unsafe {
        libc::setenv(name.as_ptr(), value.as_ptr(), libc::c_int::from(overwrite));
    }
}

/// Sets an environment variable after obtaining a lock, to try and improve the safety of
/// environment variables.
///
/// Windows prefers wide strings, so the fish path is translated to native and sent as UTF-16.
#[cfg(windows)]
pub fn setenv_lock(name: &crate::prelude::wstr, value: &crate::prelude::wstr, overwrite: bool) {
    use std::os::windows::ffi::OsStringExt as _;
    let name = std::ffi::OsString::from_wide(&wcstring_to_wide(name));
    let value = std::ffi::OsString::from_wide(&wcstring_to_wide(value));
    let _lock = SETENV_LOCK.lock();
    if overwrite || std::env::var_os(&name).is_none() {
        // SAFETY: the SETENV_LOCK guarantees we are the only thread mutating the environment;
        // callers on Windows run in the main startup path (see doc_internal/windows-port.md).
        unsafe { std::env::set_var(&name, &value) };
    }
}

/// Windows helper: map a fish string to UTF-16 for use with the Win32 environment.
#[cfg(windows)]
fn wcstring_to_wide(s: &crate::prelude::wstr) -> Vec<u16> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        let mut buf = [0u16; 2];
        out.extend_from_slice(c.encode_utf16(&mut buf));
    }
    out
}

/// Unsets an environment variable after obtaining a lock, to try and improve the safety of
/// environment variables.
#[cfg(unix)]
pub fn unsetenv_lock<S: ToCString>(name: S) {
    let name = name.to_cstring();
    let _lock = SETENV_LOCK.lock();
    unsafe {
        libc::unsetenv(name.as_ptr());
    }
}

/// Unsets an environment variable after obtaining a lock, to try and improve the safety of
/// environment variables.
#[cfg(windows)]
pub fn unsetenv_lock(name: &crate::prelude::wstr) {
    use std::os::windows::ffi::OsStringExt as _;
    let name = std::ffi::OsString::from_wide(&wcstring_to_wide(name));
    let _lock = SETENV_LOCK.lock();
    // SAFETY: see setenv_lock above.
    unsafe { std::env::remove_var(&name) };
}

#[cfg(all(test, unix))]
pub fn getenv_lock<S1: ToCString>(name: S1) -> Option<WString> {
    let name = name.to_cstring();
    let _lock = SETENV_LOCK.lock();
    let value = unsafe { libc::getenv(name.as_ptr()) };
    (!value.is_null()).then(|| unsafe { charptr2wcstring(value) })
}
