//! Small Win32 helpers that fish core needs but that do not fit the POSIX-ish `fish_sys` API.
//!
//! Everything Windows-specific that fish's own modules need (rather than `fish_sys`'s POSIX
//! emulation) lives here, so the rest of the crate never has to name a `windows_sys` type.

use std::time::Duration;

/// CPU time consumed by a process and all of its children that have exited.
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuTimes {
    pub user: Duration,
    pub system: Duration,
}

/// Query the CPU times of the process with `pid`, or of fish itself if `None`.
///
/// This is the `GetProcessTimes()` counterpart of `getrusage(RUSAGE_SELF)`. Note that Windows
/// has no `RUSAGE_CHILDREN`, so child CPU time is reported as zero by callers.
pub fn process_cpu_times(pid: Option<u32>) -> Option<CpuTimes> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // 100ns intervals -> duration.
    fn filetime_to_duration(ft: FILETIME) -> Duration {
        let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        Duration::from_nanos(ticks.saturating_mul(100))
    }

    unsafe {
        let (handle, owned) = match pid {
            // `GetCurrentProcess()` returns a pseudo handle that must not be closed.
            None => (GetCurrentProcess(), false),
            Some(pid) => (OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid), true),
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        if owned {
            CloseHandle(handle);
        }
        if ok == 0 {
            return None;
        }
        Some(CpuTimes {
            user: filetime_to_duration(user),
            system: filetime_to_duration(kernel),
        })
    }
}

/// Read a `LOCALE_S*` string from the user's default locale, e.g. the decimal separator.
///
/// `LOCALE_SDECIMAL` (14) and `LOCALE_SGROUPING` (16) are the only codes fish uses. Returns `None`
/// when Windows cannot answer (which gets treated like the C locale by the caller).
pub fn locale_string(lc_type: u32) -> Option<String> {
    use windows_sys::Win32::Globalization::GetLocaleInfoEx;

    // "!x-sys-default-locale" is what LOCALE_NAME_USER_DEFAULT expands to; windows-sys does not
    // export the constant, so it is spelled out here.
    let name: Vec<u16> = "!x-sys-default-locale\0".encode_utf16().collect();
    let mut buf = [0u16; 16];
    // The function takes its length in TCHARs and writes a terminating NUL on success.
    let len = unsafe {
        GetLocaleInfoEx(
            name.as_ptr(),
            lc_type,
            buf.as_mut_ptr(),
            buf.len() as i32,
        )
    };
    if len <= 0 {
        return None;
    }
    let len = (len as usize).min(buf.len());
    // Drop the trailing NUL if present.
    let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
    Some(String::from_utf16_lossy(&buf[..end]))
}
