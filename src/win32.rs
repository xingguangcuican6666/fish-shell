//! Small Win32 helpers that fish core needs but that do not fit the POSIX-ish `fish_sys` API.
//!
//! Everything Windows-specific that fish's own modules need (rather than `fish_sys`'s POSIX
//! emulation) lives here, so the rest of the crate never has to name a `windows_sys` type.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Globalization::CP_UTF8;
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT, ENABLE_MOUSE_INPUT,
    ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT, ENABLE_QUICK_EDIT_MODE,
    ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
    GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleMode,
    SetConsoleOutputCP,
};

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
    let len =
        unsafe { GetLocaleInfoEx(name.as_ptr(), lc_type, buf.as_mut_ptr(), buf.len() as i32) };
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
            Part::Numbers(width, value) => {
                out.push_str(&format!("{value:0width$}", width = width as usize))
            }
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

/// A snapshot of the console input and output modes.
///
/// On Windows "raw mode" is expressed through two independent `SetConsoleMode` flags:
/// `ENABLE_VIRTUAL_TERMINAL_INPUT` makes the console hand us VT escape sequences instead of
/// cooked key events, and `ENABLE_VIRTUAL_TERMINAL_PROCESSING` makes it interpret the escape
/// sequences fish writes. Both are restored verbatim when fish gives the console back.
#[derive(Clone, Copy, Debug)]
pub struct RawConsoleMode {
    input: Option<u32>,
    output: Option<u32>,
    /// The input and output code pages the console had when fish started.
    input_cp: Option<u32>,
    output_cp: Option<u32>,
}

impl RawConsoleMode {
    /// Bytes that make a fresh `windows_sys` console struct value.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            input: None,
            output: None,
            input_cp: None,
            output_cp: None,
        }
    }
}

/// The console's input code page.
fn console_input_cp() -> Option<u32> {
    let cp = unsafe { windows_sys::Win32::System::Console::GetConsoleCP() };
    (cp != 0).then_some(cp)
}

/// The console's output code page.
fn console_output_cp() -> Option<u32> {
    let cp = unsafe { windows_sys::Win32::System::Console::GetConsoleOutputCP() };
    (cp != 0).then_some(cp)
}

fn console_mode(handle: HANDLE) -> Option<u32> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut mode = 0u32;
    let ok = unsafe { GetConsoleMode(handle, &mut mode) };
    (ok != 0).then_some(mode)
}

fn set_console_mode(handle: HANDLE, mode: u32) -> bool {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return false;
    }
    unsafe { SetConsoleMode(handle, mode) != 0 }
}

fn stdout_handle() -> HANDLE {
    unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }
}

fn stdin_handle() -> HANDLE {
    unsafe { GetStdHandle(STD_INPUT_HANDLE) }
}

/// Read the current input/output console modes in one go.
pub fn snapshot_console_mode() -> RawConsoleMode {
    RawConsoleMode {
        input: console_mode(stdin_handle()),
        output: console_mode(stdout_handle()),
        input_cp: console_input_cp(),
        output_cp: console_output_cp(),
    }
}

/// Return the raw input/output mode values, for logging or tests.
pub fn console_modes(snapshot: RawConsoleMode) -> (Option<u32>, Option<u32>) {
    (snapshot.input, snapshot.output)
}

/// Make the console usable by fish's line editor: VT input sequences, VT output processing, no
/// quick-edit, no `PROCESSED_INPUT` (so ^C arrives as a byte, not as a console event).
///
/// `ENABLE_LINE_INPUT`/`ENABLE_ECHO_INPUT` must go too: with them set the console does its own
/// line editing and echoes everything itself. Keys like Tab and Backspace then never reach fish
/// (the console turns Tab into a space-terminated line and eats Backspace), and the raw echo
/// fights the reader's redraw. `ENABLE_MOUSE_INPUT`/`ENABLE_WINDOW_INPUT` go as well so mouse
/// moves and clicks are not reported as input at all; fish does not enable mouse tracking itself,
/// so any mouse report showing up is a key event the decoder would print into the buffer.
///
/// `spanning_rows` keeps a line at the very bottom of the buffer visible: reserve one blank row
/// after the cursor the first time the console gives us spanning output, like a "scrolloff".
pub fn set_raw_console_mode(spanning_rows: bool) {
    set_console_utf8();
    let input = stdin_handle();
    if let Some(mode) = console_mode(input) {
        let cooked_off = mode
            & !(ENABLE_PROCESSED_INPUT
                | ENABLE_QUICK_EDIT_MODE
                | ENABLE_LINE_INPUT
                | ENABLE_ECHO_INPUT
                | ENABLE_MOUSE_INPUT);
        // Prefer VT input: the console then encodes keys into the escape sequences fish's decoder
        // already understands. Older consoles reject the flag, so retry without it; fish then
        // encodes `INPUT_RECORD`s itself (see `fish_sys::console_input`).
        let vt_mode = cooked_off | ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_EXTENDED_FLAGS;
        if !set_console_mode(input, vt_mode) {
            let fallback = cooked_off | ENABLE_EXTENDED_FLAGS;
            if !set_console_mode(input, fallback) {
                flog_console("SetConsoleMode(input)");
            }
        }
    }
    // The output handle is not necessarily the console fish draws on (it may be a ConPTY pipe),
    // but turning on VT processing is harmless for pipes.
    let output = stdout_handle();
    if let Some(mode) = console_mode(output) {
        let mode = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        if !set_console_mode(output, mode) {
            flog_console("SetConsoleMode(output)");
        }
    }
    if spanning_rows {
        reserve_scrolloff_row();
    }
}

/// Give the console back its normal ("cooked") input handling, keeping VT output processing.
///
/// This is what `term_donate` means on Windows: while a command runs, typed input should be line
/// buffered and echoed by the console, and Ctrl-C should reach the process group as a console
/// control event rather than as a byte fish is waiting to read.
pub fn set_cooked_console_input() {
    let input = stdin_handle();
    if let Some(mode) = console_mode(input) {
        let mode = (mode
            | ENABLE_PROCESSED_INPUT
            | ENABLE_EXTENDED_FLAGS
            | ENABLE_LINE_INPUT
            | ENABLE_ECHO_INPUT)
            & !ENABLE_VIRTUAL_TERMINAL_INPUT;
        if !set_console_mode(input, mode) {
            flog_console("SetConsoleMode(input, cooked)");
        }
    }
}

/// Give the console back the modes fish found on startup.
///
/// Returns false if either `SetConsoleMode` failed (for example because the console went away).
pub fn restore_console_mode(snapshot: RawConsoleMode) -> bool {
    let mut ok = true;
    if let Some(mode) = snapshot.input {
        ok &= set_console_mode(stdin_handle(), mode);
    }
    if let Some(mode) = snapshot.output {
        ok &= set_console_mode(stdout_handle(), mode);
    }
    // Put the code pages back too, so a command started later sees the console it expects.
    if let Some(cp) = snapshot.output_cp {
        ok &= unsafe { SetConsoleOutputCP(cp) != 0 };
    }
    if let Some(cp) = snapshot.input_cp {
        ok &= unsafe { SetConsoleCP(cp) != 0 };
    }
    ok
}

/// Make sure there is one blank row after the cursor, so a line written at the bottom of the
/// screen does not push the prompt out of view before the console scrolls.
///
/// ConPTY-backed consoles (Windows Terminal) synthesize the scroll, so this only ever adds a blank
/// row at worst. Failures are ignored.
fn reserve_scrolloff_row() {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo,
    };
    let output = stdout_handle();
    let mut info = std::mem::MaybeUninit::<CONSOLE_SCREEN_BUFFER_INFO>::uninit();
    if unsafe { GetConsoleScreenBufferInfo(output, info.as_mut_ptr()) } == 0 {
        return;
    }
    let info = unsafe { info.assume_init() };
    // `dwCursorPosition` is the current cursor position; the last visible row is the bottom of
    // the window. If the cursor is already on it, scroll one row.
    let last_row = info.srWindow.Bottom;
    if info.dwCursorPosition.Y + 1 < last_row {
        return;
    }
    let _ = fish_sys::write_loop(1, b"\n");
}

/// Put the console's input and output code pages into UTF-8.
///
/// fish speaks UTF-8 on its fds, but the console converts bytes to characters (and characters to
/// bytes for input) with its code page, which is the OEM one by default (437 or 936). A UTF-8
/// en dash then renders as `鈥?`, and multi-byte output is garbled. Each call fails harmlessly
/// when the handle is a pipe (a ConPTY child or a redirected fd), which does no transcoding.
fn set_console_utf8() {
    unsafe {
        SetConsoleOutputCP(CP_UTF8);
        SetConsoleCP(CP_UTF8);
    }
}

fn flog_console(what: &str) {
    crate::flogf!(error, "%s failed; the console may misbehave", what);
}

/// A readable form of a failed system call, for error messages.
///
/// `std::io::Error`'s own `Display` appends the numeric error code ("Access is denied. (os
/// error 5)"); scripts and tests expect the plain system message, so ask `FormatMessageW` for it.
/// Falls back to `err`'s text when there is no OS error code or no message for it.
pub fn format_system_error(err: &std::io::Error) -> String {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
    };

    let Some(code) = err.raw_os_error() else {
        return err.to_string();
    };
    let mut buf = [0u16; 512];
    // A language id of 0 asks for the message in the user's default language.
    let len = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            std::ptr::null(),
            code as u32,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null(),
        )
    };
    if len == 0 {
        return err.to_string();
    }
    // System messages end with "\r\n" (and usually a period); strip both for a POSIX-like look.
    let text = String::from_utf16_lossy(&buf[..len as usize]);
    text.trim().trim_end_matches('.').to_owned()
}

/// What `uname` reports on Windows.
///
/// POSIX has no equivalent of these calls: the version comes from the registry (the same values
/// `winver` shows) and the machine from the environment, so no extra Win32 imports are needed.
pub mod os_info {
    /// The NT version and the marketing product name, as `uname -r` and `uname -v` want them.
    #[derive(Debug, Clone, Default)]
    pub struct SystemInfo {
        pub major: u32,
        pub minor: u32,
        pub build: u32,
        /// The registry's `ProductName`, when it could be read.
        pub product_name: Option<String>,
    }

    impl SystemInfo {
        /// The kernel release, e.g. `10.0.26100`.
        pub fn kernel_release(&self) -> String {
            format!("{}.{}.{}", self.major, self.minor, self.build)
        }

        /// The kernel version, e.g. `Windows 11 (Build 26100)`.
        pub fn kernel_version(&self) -> String {
            format!("{} (Build {})", self.product(), self.build)
        }

        /// The operating system name, e.g. `Windows 11` or `Windows Server 2022 Datacenter`.
        pub fn product(&self) -> String {
            // The registry's ProductName is accurate for server editions, but Windows 11 kept the
            // "Windows 10" name there, so client editions go by the build number instead.
            // (Build 22000 is the first Windows 11 build.)
            let (major, minor) = (self.major, self.minor);
            if let (10, 0) = (major, minor) {
                if self.build >= 22000 {
                    return "Windows 11".to_owned();
                }
                if !self
                    .product_name
                    .as_deref()
                    .is_some_and(|name| name.contains("Server"))
                {
                    return "Windows 10".to_owned();
                }
            }
            if let Some(name) = &self.product_name {
                return name.clone();
            }
            match (major, minor) {
                (6, 3) => "Windows 8.1".to_owned(),
                (6, 2) => "Windows 8".to_owned(),
                (6, 1) => "Windows 7".to_owned(),
                (6, 0) => "Windows Vista".to_owned(),
                (5, 1) => "Windows XP".to_owned(),
                (5, 0) => "Windows 2000".to_owned(),
                _ => "Windows".to_owned(),
            }
        }
    }

    /// The registry key holding the version fields (`CurrentMajorVersionNumber` etc.).
    const VERSION_KEY: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";

    /// Read a string value from the version key.
    fn registry_string(value_name: &str) -> Option<String> {
        use windows_sys::Win32::Foundation::{
            ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, ERROR_SUCCESS,
        };
        use windows_sys::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
        };

        let subkey: Vec<u16> = VERSION_KEY.encode_utf16().chain([0]).collect();
        let value: Vec<u16> = value_name.encode_utf16().chain([0]).collect();
        let mut buf = vec![0u16; 256];
        loop {
            let mut kind = 0u32;
            let mut size = (buf.len() * 2) as u32;
            let status = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    subkey.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ,
                    &mut kind,
                    buf.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            if status == ERROR_SUCCESS {
                // REG_SZ sizes include the terminating NUL.
                let chars = ((size as usize) / 2).min(buf.len());
                let end = buf[..chars].iter().position(|&c| c == 0).unwrap_or(chars);
                return Some(String::from_utf16_lossy(&buf[..end]));
            }
            if (status == ERROR_MORE_DATA || status == ERROR_INSUFFICIENT_BUFFER)
                && size as usize > buf.len() * 2
            {
                buf.resize(size as usize / 2 + 1, 0);
                continue;
            }
            return None;
        }
    }

    /// Read a DWORD value from the version key.
    fn registry_dword(value_name: &str) -> Option<u32> {
        use windows_sys::Win32::Foundation::ERROR_SUCCESS;
        use windows_sys::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW,
        };

        let subkey: Vec<u16> = VERSION_KEY.encode_utf16().chain([0]).collect();
        let value: Vec<u16> = value_name.encode_utf16().chain([0]).collect();
        let mut data = 0u32;
        let mut kind = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                &mut kind,
                (&mut data as *mut u32).cast(),
                &mut size,
            )
        };
        (status == ERROR_SUCCESS).then_some(data)
    }

    /// The `CurrentVersion` string ("6.3", "10.0"), the only version source before Windows 10.
    fn parse_current_version() -> Option<(u32, u32)> {
        let version = registry_string("CurrentVersion")?;
        let mut parts = version.split('.');
        let major = parts.next()?.trim().parse().ok()?;
        let minor = parts.next().unwrap_or("0").trim().parse().ok()?;
        Some((major, minor))
    }

    /// Query the NT version, e.g. `10.0.26100`.
    pub fn system_info() -> SystemInfo {
        let (major, minor) = match (
            registry_dword("CurrentMajorVersionNumber"),
            registry_dword("CurrentMinorVersionNumber"),
        ) {
            (Some(major), Some(minor)) => (major, minor),
            _ => parse_current_version().unwrap_or_default(),
        };
        // `CurrentBuildNumber` is a string; `CurrentBuild` exists on some old systems.
        let build = registry_string("CurrentBuildNumber")
            .or_else(|| registry_string("CurrentBuild"))
            .and_then(|build| build.trim().parse().ok())
            .unwrap_or(0);
        let product_name = registry_string("ProductName");
        SystemInfo {
            major,
            minor,
            build,
            product_name,
        }
    }

    /// The machine type, e.g. `x86_64`.
    ///
    /// Windows exports the processor architecture as an environment variable. Prefer
    /// `PROCESSOR_ARCHITEW6432`, which a 32-bit fish running under WOW64 also sees and which holds
    /// the native machine, over `PROCESSOR_ARCHITECTURE`, which describes the process.
    pub fn machine() -> String {
        let native = std::env::var("PROCESSOR_ARCHITEW6432");
        let arch = native
            .or_else(|_| std::env::var("PROCESSOR_ARCHITECTURE"))
            .unwrap_or_default();
        match arch.to_ascii_uppercase().as_str() {
            "AMD64" => "x86_64".to_owned(),
            "ARM64" => "aarch64".to_owned(),
            "X86" => "i686".to_owned(),
            "IA64" => "ia64".to_owned(),
            "ARM" => "arm".to_owned(),
            _ => std::env::consts::ARCH.to_owned(),
        }
    }

    /// The kernel name Windows reports, the same string MSYS2 and Cygwin use.
    pub const SYSTEM_NAME: &str = "Windows_NT";

    /// The node name. Windows always puts the computer name in `COMPUTERNAME`.
    pub fn nodename() -> Option<String> {
        std::env::var("COMPUTERNAME").ok().filter(|n| !n.is_empty())
    }
}
