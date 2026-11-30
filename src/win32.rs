//! Small Win32 helpers that fish core needs but that do not fit the POSIX-ish `fish_sys` API.
//!
//! Everything Windows-specific that fish's own modules need (rather than `fish_sys`'s POSIX
//! emulation) lives here, so the rest of the crate never has to name a `windows_sys` type.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// Seconds since the Unix epoch, or 0 if `time` is before it.
pub fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Convert seconds since the Unix epoch to a `SYSTEMTIME` in local time.
fn local_system_time(unix_secs: u64) -> Option<windows_sys::Win32::Foundation::SYSTEMTIME> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::FileTimeToSystemTime;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    // FILETIME counts 100ns intervals since 1601-01-01; Unix time starts 11644473600 s later.
    const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;
    let ticks = unix_secs
        .checked_mul(10_000_000)?
        .checked_add(UNIX_EPOCH_AS_FILETIME)?;
    let utc_filetime = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&utc_filetime, &mut utc) == 0 {
            return None;
        }
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return None;
        }
    }
    Some(local)
}

/// Format `time` using a `strftime`-style format string, in local time.
///
/// Windows has no `strftime()`, so the conversion directives fish actually documents and tests
/// (`%Y %m %d %H %M %S %e %j %a %A %b %B %p %Z %z %%`) are implemented on top of `SYSTEMTIME`.
/// Unknown directives are copied through verbatim, like glibc does for invalid ones.
pub fn strftime_local(format: &str, time: SystemTime) -> Option<String> {
    use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

    enum Part {
        Literal(String),
        Text(&'static str),
        /// Zero-padded number.
        Numbers(u8, u32),
        /// Space-padded number (`%e`).
        SpacePadded(u8, u32),
    }

    let st = local_system_time(unix_seconds(time))?;
    let mut parts: Vec<Part> = Vec::new();
    let mut pending = String::new();
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            pending.push(c);
            continue;
        }
        let Some(directive) = chars.next() else {
            pending.push('%');
            break;
        };
        if !pending.is_empty() {
            parts.push(Part::Literal(std::mem::take(&mut pending)));
        }
        parts.push(match directive {
            'Y' => Part::Numbers(4, u32::from(st.wYear)),
            'm' => Part::Numbers(2, u32::from(st.wMonth)),
            'd' => Part::Numbers(2, u32::from(st.wDay)),
            'H' => Part::Numbers(2, u32::from(st.wHour)),
            'M' => Part::Numbers(2, u32::from(st.wMinute)),
            'S' => Part::Numbers(2, u32::from(st.wSecond)),
            'e' => Part::SpacePadded(2, u32::from(st.wDay)),
            'j' => Part::Numbers(3, day_of_year(&st)),
            'a' => Part::Text(WEEKDAYS_SHORT[weekday_index(&st) as usize]),
            'A' => Part::Text(WEEKDAYS_LONG[weekday_index(&st) as usize]),
            'b' => Part::Text(MONTHS_SHORT[(st.wMonth as usize).saturating_sub(1).min(11)]),
            'B' => Part::Text(MONTHS_LONG[(st.wMonth as usize).saturating_sub(1).min(11)]),
            'p' => Part::Text(if st.wHour < 12 { "AM" } else { "PM" }),
            'Z' => {
                let mut tz = TIME_ZONE_INFORMATION::default();
                let id = unsafe { GetTimeZoneInformation(&mut tz) };
                // TIME_ZONE_ID_DAYLIGHT is 2 (not exported by windows-sys 0.61).
                let minutes = if id == 2 { tz.DaylightBias } else { tz.Bias };
                // Bias is in minutes, UTC = local + bias.
                let offset = -minutes;
                let sign = if offset < 0 { '-' } else { '+' };
                let abs = offset.unsigned_abs();
                Part::Literal(format!("{sign}{:02}{:02}", abs / 60, abs % 60))
            }
            'z' => {
                let mut tz = TIME_ZONE_INFORMATION::default();
                // `Bias` is UTC = local + Bias; ignore the return value, `%z` is the standard
                // zone offset, not the current daylight offset.
                let _ = unsafe { GetTimeZoneInformation(&mut tz) };
                let minutes = tz.Bias;
                let sign = if minutes < 0 { '+' } else { '-' };
                let abs = minutes.unsigned_abs();
                Part::Literal(format!("{sign}{:02}{:02}", abs / 60, abs % 60))
            }
            '%' => Part::Literal("%".to_owned()),
            other => Part::Literal(format!("%{other}")),
        });
    }
    if !pending.is_empty() {
        parts.push(Part::Literal(pending));
    }

    let mut out = String::new();
    for part in parts {
        match part {
            Part::Literal(s) => out.push_str(&s),
            Part::Text(s) => out.push_str(s),
            Part::Numbers(width, value) => out.push_str(&format!("{value:0width$}", width = width as usize)),
            Part::SpacePadded(width, value) => {
                out.push_str(&format!("{value:width$}", width = width as usize))
            }
        }
    }
    Some(out)
}

const WEEKDAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAYS_LONG: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_LONG: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// 0 = Sunday, matching `struct tm`'s `tm_wday`.
fn weekday_index(st: &windows_sys::Win32::Foundation::SYSTEMTIME) -> u32 {
    // SYSTEMTIME::wDayOfWeek already uses 0 = Sunday.
    u32::from(st.wDayOfWeek)
}

fn day_of_year(st: &windows_sys::Win32::Foundation::SYSTEMTIME) -> u32 {
    const CUM_DAYS: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let leap = (st.wYear % 4 == 0 && st.wYear % 100 != 0) || st.wYear % 400 == 0;
    let mut day = CUM_DAYS[(st.wMonth as usize).saturating_sub(1).min(11)] + u32::from(st.wDay);
    if leap && st.wMonth > 2 {
        day += 1;
    }
    day
}

/// Whether `path` lives on a network/remote volume, or `None` if it cannot be determined.
///
/// This consults the drive type (DRIVE_REMOTE covers UNC paths and mapped network drives) and, for
/// fixed drives, the `FILE_REMOTE_DEVICE` volume flag (covers e.g. DFS or SMB redirectors mounted as
/// a local-looking drive).
pub fn volume_is_remote(path: &fish_widestring::wstr) -> Option<bool> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};

    // DRIVE_REMOTE and FILE_REMOTE_DEVICE are not exported by windows-sys 0.61; use the documented
    // values.
    const DRIVE_REMOTE: u32 = 4;
    const FILE_REMOTE_DEVICE: u32 = 0x10;

    let native = fish_widestring::wcs2zstring(&fish_sys::path::to_native(path));
    let drive_type = unsafe { GetDriveTypeW(native.as_wide_ptr()) };
    if drive_type == DRIVE_REMOTE {
        return Some(true);
    }
    let mut fs_flags = 0u32;
    let ok = unsafe {
        GetVolumeInformationW(
            native.as_wide_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut fs_flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        // Unknown drive type or an unmapped path: let the caller treat it as unknown.
        return None;
    }
    Some(fs_flags & FILE_REMOTE_DEVICE != 0)
}
