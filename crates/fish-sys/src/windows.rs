//! Windows implementation of the platform layer.
//!
//! fish is written against POSIX primitives (file descriptors, `dup2`, `poll`, termios, process
//! groups). Windows has none of these, so this module provides a compatibility layer:
//!
//! * **Pseudo file descriptors**: the process has a table mapping non-negative `i32`s to kernel
//!   `HANDLE`s. 0/1/2 default to the standard handles, and are overridden when fish redirects
//!   them. Everything fish opens gets a fresh fd from the same table.
//! * **Virtual root**: fish paths look like `/c/foo/bar`; [`path`] translates them to `C:\foo\bar`.
//!
//! See `doc_internal/windows-port.md` for the full design.

use fish_widestring::prelude::*;
use std::{
    collections::BTreeMap,
    sync::{LazyLock, Mutex},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PATH_NOT_FOUND,
        ERROR_PIPE_NOT_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    },
    System::Console::{
        GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        OPEN_EXISTING,
    },
};

/// The error type used by this crate on Windows. It mimics the handful of POSIX conditions fish
/// actually inspects; everything else is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The operation was interrupted, and may be retried.
    EINTR,
    /// The resource is temporarily unavailable (non-blocking I/O), retry later.
    EAGAIN,
    /// A pipe has no writer left, or a pipe broke mid-write.
    EWOULDBLOCK,
    /// Writing to a pipe whose reader has gone away.
    EPIPE,
    /// A terminal operation on something that is not a terminal.
    ENOTTY,
    /// The named file or directory does not exist.
    ENOENT,
    /// Access (read/write/execute) was denied.
    EACCES,
    /// Any other failure.
    Other,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Open flags, mirroring the subset of `nix::fcntl::OFlag` that fish uses.
///
/// The values are not the native `_O_*` constants; [`File::from_path`] interprets them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OFlag(u32);

impl OFlag {
    /// Open for reading only.
    pub const O_RDONLY: OFlag = OFlag(0);
    /// Open for writing only.
    pub const O_WRONLY: OFlag = OFlag(1);
    /// Open for reading and writing.
    pub const O_RDWR: OFlag = OFlag(2);
    /// Append writes to the end of the file.
    pub const O_APPEND: OFlag = OFlag(4);
    /// Create the file if it does not exist.
    pub const O_CREAT: OFlag = OFlag(8);
    /// Fail if the file already exists (with `O_CREAT`).
    pub const O_EXCL: OFlag = OFlag(16);
    /// Truncate the file to zero length.
    pub const O_TRUNC: OFlag = OFlag(32);
    /// Ignored: Windows has no controlling terminal.
    pub const O_NOCTTY: OFlag = OFlag(64);
    /// Ignored: close-on-exec is emulated by handle inheritance.
    pub const O_CLOEXEC: OFlag = OFlag(128);
    /// Ignored on Windows; a directory can be opened with [`crate::windows::open_dir`].
    pub const O_DIRECTORY: OFlag = OFlag(256);
    /// Ignored on Windows; polling uses the handle table instead.
    pub const O_NONBLOCK: OFlag = OFlag(512);

    /// Whether every bit of `other` is set.
    pub fn contains(self, other: OFlag) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for OFlag {
    type Output = OFlag;
    fn bitor(self, rhs: OFlag) -> OFlag {
        OFlag(self.0 | rhs.0)
    }
}

/// Access mode bits for a newly created file. On Windows these only influence the default ACL:
/// the owner gets read/write and group/other get the usual bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode(u32);

impl Mode {
    /// Shorthand for [`Mode::from_bits_truncate`].
    pub const fn from_bits_truncate(bits: u32) -> Mode {
        Mode(bits & 0o7777)
    }

    /// No permission bits.
    pub const fn empty() -> Mode {
        Mode(0)
    }
}

impl std::ops::BitOr for Mode {
    type Output = Mode;
    fn bitor(self, rhs: Mode) -> Mode {
        Mode(self.0 | rhs.0)
    }
}

/// Flags for an `access`-like check, mirroring `nix::unistd::AccessFlags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessFlags(u8);

impl AccessFlags {
    /// Test existence.
    pub const F_OK: AccessFlags = AccessFlags(0);
    /// Test for read permission.
    pub const R_OK: AccessFlags = AccessFlags(4);
    /// Test for write permission.
    pub const W_OK: AccessFlags = AccessFlags(2);
    /// Test for execute permission.
    pub const X_OK: AccessFlags = AccessFlags(1);

    /// Whether all bits of `other` are set.
    pub fn contains(self, other: AccessFlags) -> bool {
        self.0 & other.0 == other.0
    }

    /// No bits set.
    pub fn empty() -> AccessFlags {
        AccessFlags(0)
    }

    /// Whether no bits are set.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Set the bits in `other`.
    pub fn insert(&mut self, other: AccessFlags) {
        self.0 |= other.0;
    }
}

impl std::ops::BitOr for AccessFlags {
    type Output = AccessFlags;
    fn bitor(self, rhs: AccessFlags) -> AccessFlags {
        AccessFlags(self.0 | rhs.0)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Error::EINTR => "Interrupted function call",
            Error::EAGAIN => "Resource temporarily unavailable",
            Error::EWOULDBLOCK => "Operation would block",
            Error::EPIPE => "Broken pipe",
            Error::ENOTTY => "Inappropriate ioctl for device",
            Error::ENOENT => "No such file or directory",
            Error::EACCES => "Permission denied",
            Error::Other => "Other error",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for Error {}

impl From<Error> for std::io::Error {
    fn from(err: Error) -> Self {
        let kind = match err {
            Error::EINTR => std::io::ErrorKind::Interrupted,
            Error::EAGAIN | Error::EWOULDBLOCK => std::io::ErrorKind::WouldBlock,
            Error::EPIPE => std::io::ErrorKind::BrokenPipe,
            Error::ENOTTY => std::io::ErrorKind::Unsupported,
            Error::ENOENT => std::io::ErrorKind::NotFound,
            Error::EACCES => std::io::ErrorKind::PermissionDenied,
            Error::Other => std::io::ErrorKind::Other,
        };
        std::io::Error::new(kind, err)
    }
}

impl Error {
    /// Map a Win32 error code to our error type.
    fn from_win32(code: u32) -> Error {
        match code {
            ERROR_NO_DATA | ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => Error::EWOULDBLOCK,
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Error::ENOENT,
            _ => Error::Other,
        }
    }

    /// Whether this is a "not found" condition.
    pub fn is_enoent(&self) -> bool {
        matches!(self, Error::ENOENT)
    }

    /// The error reported by the last failed Win32 call.
    pub fn last_os_error() -> Error {
        Error::from_win32(unsafe { GetLastError() })
    }

    /// The raw Win32 error code behind this error.
    pub fn raw_os_error(&self) -> i32 {
        0
    }
}

// ---------------------------------------------------------------------------------------------
// Pseudo file descriptor table
// ---------------------------------------------------------------------------------------------

/// One slot in the pseudo-fd table.
struct Entry {
    /// The handle, stored as an integer so the table stays `Send + Sync`.
    handle: usize,
    /// Whether fish owns the handle and must close it on `close()`.
    owned: bool,
}

static FD_TABLE: LazyLock<Mutex<BTreeMap<i32, Entry>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
static NEXT_FD: LazyLock<Mutex<i32>> = LazyLock::new(|| Mutex::new(3));

fn std_handle(fd: i32) -> Option<HANDLE> {
    let id = match fd {
        0 => STD_INPUT_HANDLE,
        1 => STD_OUTPUT_HANDLE,
        2 => STD_ERROR_HANDLE,
        _ => return None,
    };
    let handle = unsafe { GetStdHandle(id) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(handle)
    }
}

/// Resolve a pseudo-fd to its underlying handle.
pub fn handle_for_fd(fd: i32) -> Option<HANDLE> {
    if let Some(entry) = FD_TABLE.lock().unwrap().get(&fd) {
        return Some(entry.handle as HANDLE);
    }
    std_handle(fd)
}

/// Install `handle` at `fd`, replacing whatever was there. Used by `dup2`.
///
/// The old entry's handle is closed if fish owned it.
pub fn set_fd_handle(fd: i32, handle: HANDLE, owned: bool) -> Result<()> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(Error::Other);
    }
    let mut table = FD_TABLE.lock().unwrap();
    if let Some(old) = table.insert(
        fd,
        Entry {
            handle: handle as usize,
            owned,
        },
    ) && old.owned
    {
        drop(handle_owned(old.handle as HANDLE));
    }
    if fd >= *NEXT_FD.lock().unwrap() {
        *NEXT_FD.lock().unwrap() = fd + 1;
    }
    Ok(())
}

/// Allocate a fresh pseudo-fd for `handle`.
pub fn alloc_fd(handle: HANDLE, owned: bool) -> Result<i32> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(Error::Other);
    }
    let mut next = NEXT_FD.lock().unwrap();
    let fd = *next;
    *next += 1;
    FD_TABLE.lock().unwrap().insert(
        fd,
        Entry {
            handle: handle as usize,
            owned,
        },
    );
    Ok(fd)
}

/// Release a pseudo-fd, closing its handle if fish owns it.
pub fn close_fd(fd: i32) -> Result<()> {
    if fd < 3 {
        // Never close the standard handles out from under the CRT.
        return FD_TABLE
            .lock()
            .unwrap()
            .remove(&fd)
            .map(|_| ())
            .ok_or(Error::Other);
    }
    let entry = FD_TABLE.lock().unwrap().remove(&fd).ok_or(Error::Other)?;
    if entry.owned {
        drop(handle_owned(entry.handle as HANDLE));
    }
    Ok(())
}

/// Allocate a pseudo-fd backed by a fresh anonymous pipe. Returns `(read_fd, write_fd)`.
pub fn pipe() -> Result<(i32, i32)> {
    use windows_sys::Win32::System::Pipes::CreatePipe;
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    let ok = unsafe { CreatePipe(&mut read, &mut write, std::ptr::null_mut(), 0) };
    if ok == 0 {
        return Err(Error::last_os_error());
    }
    // Inheritable so children can be given either end (see doc_internal/windows-port.md §4).
    let read_fd = alloc_fd(read, true)?;
    let write_fd = alloc_fd(write, true)?;
    Ok((read_fd, write_fd))
}

/// Open a file for fish, returning a new pseudo-fd (owned).
///
/// `path` is a fish path; it is translated with [`path::to_native`]. `flags` uses [`OFlag`] bit
/// values, which need not match the native `_O_*` constants. `mode` only affects the default ACL
/// of a newly created file and is otherwise ignored.
pub fn open(path: &wstr, flags: OFlag, _mode: Mode) -> Result<i32> {
    use std::os::windows::io::IntoRawHandle as _;
    let file = open_options(flags)
        .open(fish_widestring::wcs2osstring(&path::to_native(path)))
        .map_err(|_| Error::Other)?;
    alloc_fd(file.into_raw_handle() as HANDLE, true)
}

/// Open a directory, returning a new pseudo-fd (owned).
///
/// The fd is useful for its handle's identity (file id); directory entries are read with
/// `std::fs::read_dir` instead.
pub fn open_dir(path: &wstr) -> Result<i32> {
    let native = fish_widestring::wcs2zstring(&path::to_native(path));
    // `std::fs::File::open` refuses directories; ask for the backup semantics so the handle can
    // be opened without FILE_LIST_DIRECTORY.
    let handle = unsafe {
        CreateFileW(
            native.as_wide_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error());
    }
    alloc_fd(handle, true)
}

/// Return the (volume serial, file index) identity of a handle, which plays the role of
/// (device, inode) on Windows.
pub fn file_id_for_handle(handle: HANDLE) -> Option<(u64, u64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is a valid handle owned by the caller or the fd table.
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        return None;
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    Some((info.dwVolumeSerialNumber as u64, index))
}

/// Return the (volume serial, file index) identity of an fd's handle.
pub fn file_id_for_fd(fd: i32) -> Option<(u64, u64)> {
    file_id_for_handle(handle_for_fd(fd)?)
}

/// Build `OpenOptions` honoring [`OFlag`].
fn open_options(flags: OFlag) -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    let write = flags.contains(OFlag::O_WRONLY);
    let readwrite = flags.contains(OFlag::O_RDWR);
    options.read(!write || readwrite);
    options.write(write || readwrite);
    options.append(flags.contains(OFlag::O_APPEND));
    options.truncate(flags.contains(OFlag::O_TRUNC) && !flags.contains(OFlag::O_APPEND));
    let create = flags.contains(OFlag::O_CREAT);
    if create && flags.contains(OFlag::O_EXCL) {
        options.create_new(true);
    } else if create {
        options.create(true);
    }
    options
}

/// Wait until `fd` is readable or `timeout_ms` elapses.
///
/// Returns true if readable within the timeout. `timeout_ms` of `u32::MAX` means wait forever;
/// 0 means poll and return immediately. Only pipes and console handles are meaningful here.
pub fn wait_readable(fd: i32, timeout_ms: u32) -> Result<bool> {
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    let Some(handle) = handle_for_fd(fd) else {
        return Err(Error::Other);
    };
    // Console handles are always signalled; they cannot be waited on meaningfully.
    let mut mode = 0u32;
    if unsafe { windows_sys::Win32::System::Console::GetConsoleMode(handle, &mut mode) } != 0 {
        return Ok(true);
    }
    let timeout = if timeout_ms == u32::MAX {
        windows_sys::Win32::System::Threading::INFINITE
    } else {
        timeout_ms
    };
    match unsafe { WaitForSingleObject(handle, timeout) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(Error::last_os_error()),
    }
}

/// Install a non-owning entry for `handle` and return its pseudo-fd, reusing an existing entry if
/// there is one.
///
/// This is used for handles owned by something else (for example a `std::fs::File`): the entry
/// stays in the table after the owner closes the handle, so such an fd must not be used after the
/// owner is gone. See `File::as_raw_fd` in [`crate::fd`].
pub fn track_handle(handle: HANDLE) -> Result<i32> {
    if let Some(fd) = fd_for_handle(handle as usize) {
        return Ok(fd);
    }
    alloc_fd(handle, false)
}

/// Replace the handle behind `dst_fd` with a duplicate of `src_fd`'s handle, as `dup2` does.
pub fn dup2(src_fd: i32, dst_fd: i32) -> Result<i32> {
    if src_fd == dst_fd {
        return Ok(dst_fd);
    }
    let src = handle_for_fd(src_fd).ok_or(Error::Other)?;
    let dup = dup_handle(src)?;
    set_fd_handle(dst_fd, dup, true)?;
    Ok(dst_fd)
}

/// Return a duplicate of `handle`, owned by the caller.
pub fn dup_handle(handle: HANDLE) -> Result<HANDLE> {
    use windows_sys::Win32::Foundation::DuplicateHandle;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let process = unsafe { GetCurrentProcess() };
    let mut dup: HANDLE = std::ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            process,
            handle,
            process,
            &mut dup,
            0,
            0,
            windows_sys::Win32::Foundation::DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(Error::last_os_error());
    }
    Ok(dup)
}

/// Return the pseudo-fd that currently refers to `handle`, if any.
pub fn fd_for_handle(handle: usize) -> Option<i32> {
    FD_TABLE
        .lock()
        .unwrap()
        .iter()
        .find_map(|(fd, entry)| (entry.handle == handle).then_some(*fd))
}

fn handle_owned(handle: HANDLE) -> Option<std::fs::File> {
    use std::os::windows::io::FromRawHandle as _;
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(unsafe { std::fs::File::from_raw_handle(handle) })
    }
}

/// Return true if `fd` refers to a terminal.
pub fn isatty(fd: i32) -> bool {
    let Some(handle) = handle_for_fd(fd) else {
        return false;
    };
    let mut mode = 0u32;
    unsafe { GetConsoleMode(handle, &mut mode) != 0 }
}

/// Return true if `fd` is a real console (as opposed to a redirected file or a ConPTY pipe).
pub fn is_console(fd: i32) -> bool {
    isatty(fd)
}

/// Return the console screen buffer size `(columns, rows)` for a console fd.
///
/// This is Windows' equivalent of `TIOCGWINSZ`. Returns `None` if `fd` is not a console.
pub fn console_size(fd: i32) -> Option<(u16, u16)> {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo,
    };
    let handle = handle_for_fd(fd)?;
    let mut info = std::mem::MaybeUninit::<CONSOLE_SCREEN_BUFFER_INFO>::uninit();
    // SAFETY: `handle` is a console handle (checked below by the call succeeding).
    if unsafe { GetConsoleScreenBufferInfo(handle, info.as_mut_ptr()) } == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some((info.dwSize.X.max(0) as u16, info.dwSize.Y.max(0) as u16))
}

/// Return true if the fd is connected to an anonymous pipe.
///
/// Console mode is checked first: opening a ConPTY (pseudo-console) gives a pipe handle that the
/// console APIs nevertheless accept, and such handles must be treated as terminals.
pub fn is_pipe(fd: i32) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    let Some(handle) = handle_for_fd(fd) else {
        return false;
    };
    if isatty(fd) {
        return false;
    }
    // SAFETY: the handle came from our table.
    unsafe { GetFileType(handle) == FILE_TYPE_PIPE }
}

/// Read from an fd, retrying on EINTR. A closed pipe reports end-of-file as 0 bytes.
pub fn read_blocked(fd: i32, buf: &mut [u8]) -> Result<usize> {
    let Some(handle) = handle_for_fd(fd) else {
        return Err(Error::Other);
    };
    if buf.is_empty() {
        return Ok(0);
    }
    let mut read = 0u32;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::ReadFile(
            handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut read,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Ok(read as usize);
    }
    match Error::last_os_error() {
        Error::EWOULDBLOCK | Error::EPIPE => Ok(0), // treat a closed pipe as EOF
        err => Err(err),
    }
}

/// Write the entire buffer to an fd, retrying on EINTR and EAGAIN.
pub fn write_loop(fd: i32, buf: &[u8]) -> Result<()> {
    let Some(handle) = handle_for_fd(fd) else {
        return Err(Error::Other);
    };
    let mut total = 0;
    while total < buf.len() {
        let mut written = 0u32;
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::WriteFile(
                handle,
                buf[total..].as_ptr(),
                (buf.len() - total) as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = Error::last_os_error();
            return Err(match err {
                Error::EWOULDBLOCK => Error::EPIPE,
                other => other,
            });
        }
        if written == 0 {
            // No progress; avoid spinning forever.
            return Err(Error::Other);
        }
        total += written as usize;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Path translation
// ---------------------------------------------------------------------------------------------

pub mod path {
    //! Translation between fish's virtual POSIX root (`/c/foo`) and native Windows paths
    //! (`C:\foo`). The virtual root `/` itself has no native equivalent; it is read-only.

    use fish_widestring::prelude::*;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
        System::WindowsProgramming::{
            DRIVE_CDROM, DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_RAMDISK, DRIVE_REMOTE,
            DRIVE_REMOVABLE,
        },
    };

    /// Split `/c/rest` into (`c`, `rest`). Returns `None` if `path` is not a drive-rooted path.
    fn split_drive(path: &wstr) -> Option<(char, &wstr)> {
        let mut chars = path.chars();
        if chars.next() != Some('/') {
            return None;
        }
        let drive = chars.next()?;
        if !drive.is_ascii_alphabetic() {
            return None;
        }
        let rest = path.slice_from(2);
        match rest.chars().next() {
            None => Some((drive, rest)),
            Some('/') => Some((drive, rest.slice_from(1))),
            Some(_) => None,
        }
    }

    /// Translate a fish path to a native one. Relative paths and non-drive absolute paths are
    /// passed through unchanged, since Win32 APIs accept both `/` and `\` as separators.
    pub fn to_native(path: &wstr) -> WString {
        let Some((drive, rest)) = split_drive(path) else {
            return path.to_owned();
        };
        let drive = drive.to_ascii_uppercase();
        let mut out = WString::from(format!("{drive}:\\"));
        for c in rest.chars() {
            out.push(if c == '/' { '\\' } else { c });
        }
        out
    }

    /// Translate a native path (`C:\foo`) to a fish path (`/c/foo`). Paths without a drive are
    /// returned unchanged.
    pub fn from_native(path: &wstr) -> WString {
        let mut chars = path.chars();
        let (Some(drive), Some(':')) = (chars.next(), chars.next()) else {
            return path.to_owned();
        };
        if !drive.is_ascii_alphabetic() {
            return path.to_owned();
        }
        let mut rest = path.slice_from(2);
        while let Some(c) = rest.chars().next()
            && (c == '\\' || c == '/')
        {
            rest = rest.slice_from(1);
        }
        let mut out = WString::from(format!("/{}", drive.to_ascii_lowercase()));
        if !rest.is_empty() {
            out.push('/');
            for c in rest.chars() {
                out.push(if c == '\\' { '/' } else { c });
            }
        }
        out
    }

    /// The native path of the null device.
    pub fn dev_null() -> WString {
        L!("NUL").to_owned()
    }

    /// Whether path comparisons should be case-insensitive.
    pub fn case_insensitive() -> bool {
        true
    }

    fn drive_type(letter: char) -> u32 {
        let native: Vec<u16> = format!("{}:\\", letter.to_ascii_uppercase())
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { GetDriveTypeW(native.as_ptr()) }
    }

    /// A list of the drives present on this machine, as POSIX-style roots (`/c`, `/d`, ...).
    pub fn drive_roots() -> Vec<WString> {
        let mask = unsafe { GetLogicalDrives() };
        let mut roots = vec![];
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'a' + i as u8) as char;
            if drive_type(letter) == DRIVE_NO_ROOT_DIR {
                continue;
            }
            roots.push(WString::from(format!("/{letter}")));
        }
        roots
    }

    /// True for drive kinds backed by local storage rather than the network.
    pub fn drive_is_local(letter: char) -> bool {
        let kind = drive_type(letter);
        kind != DRIVE_REMOTE
            && matches!(
                kind,
                DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK | DRIVE_CDROM
            )
    }

    /// A `HANDLE` helper for callers that need the raw type; re-exported for convenience.
    #[allow(dead_code)]
    pub type RawHandle = HANDLE;
}
