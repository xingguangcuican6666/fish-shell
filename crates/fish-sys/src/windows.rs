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

// Win32 `HANDLE`s are raw pointers (`*mut c_void`), and just about every function here forwards
// one to an `unsafe` Win32 call. Wrapping all of them in `unsafe fn` would not add any safety:
// the handles come from fish's own fd table or from `GetStdHandle`, never from foreign code.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use fish_widestring::prelude::*;
use std::{
    collections::BTreeMap,
    sync::{LazyLock, Mutex},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE, ERROR_FILE_EXISTS,
        ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PATH_NOT_FOUND, ERROR_PIPE_NOT_CONNECTED,
        GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle, OPEN_ALWAYS, OPEN_EXISTING,
    },
    System::Console::{
        GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    },
    System::IO::OVERLAPPED,
};

/// The error type used by this crate on Windows. It mimics the handful of POSIX conditions fish
/// actually inspects; everything else is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The requested program could not be found.
    ENOEXEC,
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
    /// Creating a file that already exists (`O_CREAT | O_EXCL`, `noclobber`).
    EEXIST,
    /// The path names a directory where a file was expected.
    EISDIR,
    /// A pseudo-fd that is not (or no longer) in the fd table.
    EBADF,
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
            Error::ENOEXEC => "Exec format error",
            Error::ENOENT => "No such file or directory",
            Error::EACCES => "Permission denied",
            Error::EEXIST => "File exists",
            Error::EISDIR => "Is a directory",
            Error::EBADF => "Bad file descriptor",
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
            Error::ENOEXEC => std::io::ErrorKind::NotFound,
            Error::ENOENT => std::io::ErrorKind::NotFound,
            Error::EACCES => std::io::ErrorKind::PermissionDenied,
            Error::EEXIST => std::io::ErrorKind::AlreadyExists,
            Error::EISDIR => std::io::ErrorKind::IsADirectory,
            Error::EBADF => std::io::ErrorKind::NotConnected,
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
            ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS => Error::EEXIST,
            ERROR_ACCESS_DENIED => Error::EACCES,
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
    self::std_handle_id(id)
}

/// Return the process's handle for a `STD_*_HANDLE` id, if it has one.
fn std_handle_id(id: u32) -> Option<HANDLE> {
    let handle = unsafe { GetStdHandle(id) };
    // `NULL` means the process has no such standard handle; `INVALID_HANDLE_VALUE` means one was
    // given but is invalid. Both read as "not a descriptor".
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
    // fish code redirects to the POSIX spelling in a few places (e.g. `<?` falls back to
    // /dev/null). The virtual root has no /dev, so map it onto the native null device.
    let native = if is_native_null_path(path) {
        path::dev_null()
    } else {
        path::to_native(path)
    };
    let is_null = is_native_null_path(path);
    // Opening a directory succeeds at the Win32 level, but writing to it fails later with a
    // confusing error. POSIX open() reports EISDIR, so do the same here.
    if !is_null
        && std::fs::metadata(fish_widestring::wcs2osstring(&native)).is_ok_and(|md| md.is_dir())
    {
        return Err(Error::EISDIR);
    }
    let result = if is_null {
        // The Windows null device is a character device, not a regular file, and Rust's
        // CreateFile-based `OpenOptions` refuses to open it (CREATE_ALWAYS / OPEN_ALWAYS do not
        // apply to devices). Open it directly and pick a disposition the device accepts.
        let disposition = if flags.contains(OFlag::O_CREAT) && !flags.contains(OFlag::O_TRUNC) {
            windows_sys::Win32::Storage::FileSystem::OPEN_ALWAYS
        } else {
            windows_sys::Win32::Storage::FileSystem::OPEN_EXISTING
        };
        null_device_handle(disposition)
    } else {
        open_options(flags)
            .open(fish_widestring::wcs2osstring(&native))
            .map(|f| f.into_raw_handle() as HANDLE)
            .map_err(|err| match err.raw_os_error() {
                // `std` reports the Win32 error code directly on Windows.
                Some(code) => Error::from_win32(code as u32),
                None => Error::Other,
            })
    };
    let handle = result?;
    alloc_fd(handle, true)
}

/// Open the native null device with the given `CreateFileW` disposition.
fn null_device_handle(disposition: u32) -> std::result::Result<HANDLE, Error> {
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let native = fish_widestring::wcs2zstring(&path::dev_null());
    let handle = unsafe {
        CreateFileW(
            native.as_wide_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            disposition,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error());
    }
    Ok(handle)
}

/// Return true if `path` names the null device, in either the POSIX spelling or the native one.
///
/// Win32 resolves `NUL` even inside a directory prefix (`C:\tmp\NUL` is the device); Wine does
/// not, so compare the last component case-insensitively. A real file of that name cannot be
/// created through the Win32 API anyway, as it always names the device.
fn is_native_null_path(path: &wstr) -> bool {
    if path == L!("/dev/null") {
        return true;
    }
    let name = path
        .split('/')
        .last()
        .unwrap_or(path)
        .split('\\')
        .last()
        .unwrap_or(path);
    name.to_lowercase().as_utfstr() == path::dev_null().to_lowercase()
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

/// Open (creating if needed) a file to use as a lock anchor.
///
/// Windows locks are byte-range locks on an open handle. Unlike POSIX, they cannot be taken on a
/// directory handle, so fish's "flock the directory" scheme needs a dedicated lock file next to the
/// data file instead; the fd returned here is the one to pass to [`lock_fd`].
pub fn open_lock_file(path: &wstr) -> Result<i32> {
    let native = fish_widestring::wcs2zstring(&path::to_native(path));
    let handle = unsafe {
        CreateFileW(
            native.as_wide_ptr(),
            // LockFileEx() needs a handle with read or write data access, not just attributes.
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error());
    }
    alloc_fd(handle, true)
}

/// Take a whole-file `LockFileEx` lock on `fd`, blocking until it is available.
///
/// `exclusive` maps to `LOCKFILE_EXCLUSIVE_LOCK`. The lock is released when the handle is closed
/// (i.e. when the pseudo-fd is dropped), so no explicit unlock is needed for the lifetime of fish;
/// [`unlock_fd`] exists for callers that want to release earlier.
pub fn lock_fd(fd: i32, exclusive: bool) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};

    let handle = handle_for_fd(fd).ok_or(Error::EBADF)?;
    let flags = if exclusive {
        LOCKFILE_EXCLUSIVE_LOCK
    } else {
        0
    };
    let mut overlapped = OVERLAPPED::default();
    // Lock just the first byte. Windows allows locking a range beyond EOF, so an empty lock file
    // works; locking the whole file would be size-dependent and would also conflict with the
    // lock-file's own (empty) contents in confusing ways.
    let ok = unsafe { LockFileEx(handle, flags, 0, 1, 0, &mut overlapped) };
    if ok == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

/// Release a lock taken with [`lock_fd`].
pub fn unlock_fd(fd: i32) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    let handle = handle_for_fd(fd).ok_or(Error::EBADF)?;
    let mut overlapped = OVERLAPPED::default();
    let ok = unsafe { UnlockFileEx(handle, 0, 1, 0, &mut overlapped) };
    if ok == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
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
    // Console handles cannot be waited on, and `WaitForSingleObject` would report them as
    // signalled even with no input. Poll the console's input queue instead.
    let mut mode = 0u32;
    if unsafe { windows_sys::Win32::System::Console::GetConsoleMode(handle, &mut mode) } != 0 {
        if console_input::has_pending(fd) {
            return Ok(true);
        }
        if timeout_ms == 0 {
            return Ok(false);
        }
        let start = std::time::Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(5));
            if console_input::has_pending(fd) {
                return Ok(true);
            }
            if timeout_ms != u32::MAX && start.elapsed().as_millis() >= u128::from(timeout_ms) {
                return Ok(false);
            }
        }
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

/// Wait on a raw handle for up to `timeout_ms`. Returns `Some(0)` if signalled, `Some(258)` on
/// timeout, and `None` on error.
pub fn wait_handle(handle: HANDLE, timeout_ms: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let timeout = if timeout_ms == u32::MAX {
        INFINITE
    } else {
        timeout_ms
    };
    match unsafe { WaitForSingleObject(handle, timeout) } {
        WAIT_OBJECT_0 => Some(0),
        WAIT_TIMEOUT => Some(WAIT_TIMEOUT),
        _ => None,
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
///
/// The standard handles are not in the table unless something redirected them, so they are matched
/// against `GetStdHandle` as well; otherwise a caller holding the unmodified stdout handle would be
/// told it is not a terminal, and a child spawned from fish would not be treated as a console
/// process (running it with `CREATE_NO_WINDOW` detaches it from the console and costs it its output).
pub fn fd_for_handle(handle: usize) -> Option<i32> {
    if let Some(fd) = FD_TABLE
        .lock()
        .unwrap()
        .iter()
        .find_map(|(fd, entry)| (entry.handle == handle).then_some(*fd))
    {
        return Some(fd);
    }
    [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .into_iter()
        .position(|id| unsafe { GetStdHandle(id) } as usize == handle)
        .map(|i| i as i32)
}

fn handle_owned(handle: HANDLE) -> Option<std::fs::File> {
    use std::os::windows::io::FromRawHandle as _;
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(unsafe { std::fs::File::from_raw_handle(handle) })
    }
}

/// Return true if `handle` is a console (not a file or pipe) handle.
fn is_console_handle(handle: HANDLE) -> bool {
    let mut mode = 0u32;
    unsafe { GetConsoleMode(handle, &mut mode) != 0 }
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

/// Return the visible console window size `(columns, rows)` for a console fd.
///
/// This is Windows' equivalent of `TIOCGWINSZ`: the *window* rectangle, not the scrollback buffer
/// (which is typically far taller). Returns `None` if `fd` is not a console.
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
    let window = info.srWindow;
    let width = window.Right.saturating_sub(window.Left) + 1;
    let height = window.Bottom.saturating_sub(window.Top) + 1;
    if width <= 0 || height <= 0 {
        return Some((info.dwSize.X.max(0) as u16, info.dwSize.Y.max(0) as u16));
    }
    Some((width as u16, height as u16))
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

/// How long [`read_blocked`] waits for the writer end before giving up.
///
/// A blocking `ReadFile` on a pipe whose write end is held by the process itself would wait for
/// data that may never come (POSIX non-blocking fds have no Win32 equivalent for anonymous
/// pipes). Callers that drain a pipe expect a short poll instead; see `check_readable`.
const PIPE_POLL_TIMEOUT_MS: u32 = 10;

/// Outcome of asking a pipe how many bytes are buffered.
enum PipePeek {
    /// `n` bytes are buffered (possibly zero).
    Buffered(u32),
    /// The writer has gone away; a read would report end-of-file.
    Eof,
    /// The handle cannot be peeked (for example a child's stdin pipe opened write-only). Callers
    /// read directly instead.
    Unsupported,
}

/// Ask a pipe how many bytes are buffered, the way `PeekNamedPipe` does.
///
/// `PeekNamedPipe` needs read access, while a pipe handle the process inherited may be opened
/// write-only: Windows checks the access mode even when the caller asks for zero bytes. Wine
/// reports `ERROR_NOT_SUPPORTED` for such a handle. Either way the caller has to fall back to a
/// direct read, which returns as soon as data is available and 0 at end-of-file.
fn peek_pipe(handle: HANDLE) -> PipePeek {
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let mut avail = 0u32;
    let ok = unsafe {
        PeekNamedPipe(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut avail,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        return PipePeek::Buffered(avail);
    }
    match Error::last_os_error() {
        // The writer end is gone (also reported once a closed pipe was drained completely).
        Error::EWOULDBLOCK | Error::EPIPE => PipePeek::Eof,
        _ => PipePeek::Unsupported,
    }
}

/// Read from `handle` without peeking first. A closed pipe reports end-of-file as 0 bytes.
fn read_direct(handle: HANDLE, buf: &mut [u8]) -> Result<usize> {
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

/// Drains a pipe: reads whatever is buffered now, or nothing at all.
///
/// Callers that already know data is available (for example after a readability notification)
/// must not block waiting for more, which a blocking `ReadFile` would do on Windows.
pub fn read_nonblocking(fd: i32, mut buf: &mut [u8]) -> Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let Some(handle) = handle_for_fd(fd) else {
        return Err(Error::Other);
    };
    if is_pipe(fd) {
        let avail = match peek_pipe(handle) {
            PipePeek::Buffered(avail) => avail,
            // The write end is gone.
            PipePeek::Eof => return Ok(0),
            PipePeek::Unsupported => return read_direct(handle, buf),
        };
        if avail == 0 {
            return Err(Error::EWOULDBLOCK);
        }
        // Never ask for more than is available: a pipe read with a larger buffer blocks until the
        // buffer is full, which would hang the caller.
        let take = (avail as usize).min(buf.len());
        buf = &mut buf[..take];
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

/// Read from an fd, retrying on EINTR. A closed pipe reports end-of-file as 0 bytes.
///
/// Pipe reads never block indefinitely: they poll for at most [`PIPE_POLL_TIMEOUT_MS`] and
/// return `EWOULDBLOCK` if no data arrived, matching the non-blocking reads POSIX callers expect.
pub fn read_blocked(fd: i32, buf: &mut [u8]) -> Result<usize> {
    let Some(handle) = handle_for_fd(fd) else {
        return Err(Error::Other);
    };
    if buf.is_empty() || !is_pipe(fd) {
        return read_nonblocking(fd, buf);
    }
    // Never ask for more than is available: a pipe read with a larger buffer blocks on Windows
    // until the buffer is full, which would hang `read_all_available`.
    loop {
        let avail = match peek_pipe(handle) {
            PipePeek::Buffered(avail) => avail,
            // The writer has gone away; that is EOF once nothing is buffered.
            PipePeek::Eof => return Ok(0),
            // The handle cannot be peeked; a plain read waits for data and reports EOF itself.
            PipePeek::Unsupported => return read_direct(handle, buf),
        };
        if avail > 0 {
            let take = (avail as usize).min(buf.len());
            if take == 0 {
                // A zero-length ReadFile may block on Wine, so report rather than loop.
                return Err(Error::EWOULDBLOCK);
            }
            return read_direct(handle, &mut buf[..take]);
        }
        match wait_readable(fd, PIPE_POLL_TIMEOUT_MS) {
            Ok(_) => continue,
            Err(Error::EINTR) => continue,
            Err(Error::EWOULDBLOCK) => {
                // The writer is gone but the peek did not fail: nothing more will ever arrive.
                return Ok(0);
            }
            Err(err) => return Err(err),
        }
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

    /// Translate a native path written the way a user types it (`C:/foo`, `C:\foo`, `C:foo`, or
    /// a mixed `C:\foo/bar`) to a fish path (`/c/foo`). Paths without a drive are returned
    /// unchanged, so a relative path such as `dir/file` keeps its `/`.
    pub fn from_windows_input(path: &wstr) -> WString {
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

    /// The environment variable separator for the native form of a path list.
    pub fn path_list_separator() -> char {
        ';'
    }

    /// Translate a fish path list (`/c/a:/d/b`) to a native one (`C:\a;D:\b`), for environment
    /// variables such as `PATH`.
    ///
    /// fish joins path variables with `:` internally (its list separator never appears in a drive
    /// root), so that is what the input is split on; single paths are translated with [`to_native`].
    pub fn path_list_to_native(list: &wstr) -> WString {
        let mut out = WString::new();
        for (i, item) in list.split(':').enumerate() {
            if i > 0 {
                out.push(path_list_separator());
            }
            if item.is_empty() {
                continue;
            }
            out.push_utfstr(&to_native(item));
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

// ---------------------------------------------------------------------------------------------
// Process creation
// ---------------------------------------------------------------------------------------------

/// A launched child process: a process handle plus the job object (if any) owning it.
///
/// Windows has no `fork`/`exec`, so fish's process layer treats this as the child's identity.
/// Dropping it does not terminate the child; use [`Child::terminate`] or `JobObject` for that.
pub struct Child {
    process: HANDLE,
    job: Option<JobObject>,
}

unsafe impl Send for Child {}

impl Child {
    /// The OS process id.
    pub fn id(&self) -> u32 {
        use windows_sys::Win32::System::Threading::GetProcessId;
        unsafe { GetProcessId(self.process) }
    }

    /// The OS process handle.
    pub fn handle(&self) -> HANDLE {
        self.process
    }

    /// A reference to the job object owning this child, if job objects were requested.
    pub fn job(&self) -> Option<&JobObject> {
        self.job.as_ref()
    }

    pub fn into_job(mut self) -> Option<JobObject> {
        self.job.take()
    }

    /// Return `Some(exit_code)` if the child has exited, `None` if it is still running.
    ///
    /// The process handle is never reaped in the POSIX sense; Windows keeps the exit code in the
    /// handle until it is closed.
    pub fn try_exit_code(&self) -> Option<u32> {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        match unsafe { WaitForSingleObject(self.process, 0) } {
            WAIT_TIMEOUT => return None,
            WAIT_OBJECT_0 => {}
            _ => return None,
        }
        // The wait says the process object is signalled, so the exit code is final. Do not filter
        // out `STILL_ACTIVE` (259) here: a child that really exits with 259 would otherwise look
        // like a zombie that never finishes, and fish would keep it in the job list forever.
        let mut code: u32 = 0;
        if unsafe { GetExitCodeProcess(self.process, &mut code) } == 0 {
            return None;
        }
        Some(code)
    }

    /// Block until the child exits and return its exit code.
    pub fn wait(&self) -> u32 {
        unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(
                self.process,
                windows_sys::Win32::System::Threading::INFINITE,
            )
        };
        let mut code: u32 = 0;
        unsafe {
            windows_sys::Win32::System::Threading::GetExitCodeProcess(self.process, &mut code)
        };
        code
    }

    /// Terminate the child (and, if a job object is attached, its whole tree).
    pub fn terminate(&self, exit_code: u32) -> Result<()> {
        if let Some(job) = &self.job {
            // Killing the job is the reliable way to get sub-processes too.
            job.terminate(exit_code)?;
        }
        let ok = unsafe {
            windows_sys::Win32::System::Threading::TerminateProcess(self.process, exit_code)
        };
        if ok == 0 && self.job.is_none() {
            return Err(Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // Never block here: the child may outlive us.
        drop(handle_owned(self.process));
    }
}

/// A Windows Job Object, used to group the processes of a pipeline so they can be terminated,
/// waited on, or suspended together. This replaces POSIX process groups.
pub struct JobObject {
    handle: HANDLE,
}

impl std::fmt::Debug for JobObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobObject").finish_non_exhaustive()
    }
}

// SAFETY: the handle is only used through Win32 calls, which are thread-safe.
unsafe impl Send for JobObject {}
unsafe impl Sync for JobObject {}

impl JobObject {
    /// Create a new job object.
    pub fn new() -> Result<Self> {
        let handle = unsafe {
            windows_sys::Win32::System::JobObjects::CreateJobObjectW(
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if handle.is_null() {
            return Err(Error::last_os_error());
        }
        Ok(Self { handle })
    }

    /// Return the underlying handle.
    pub fn handle(&self) -> HANDLE {
        self.handle
    }

    /// Add a process to the job.
    pub fn assign(&self, process: HANDLE) -> Result<()> {
        let ok = unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(self.handle, process)
        };
        if ok == 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    /// Wait for every process in the job to exit. Returns false on timeout.
    /// Duplicate the job handle, for handing ownership to a spawned child record.
    pub fn dup(&self) -> Option<Self> {
        Some(Self {
            handle: dup_handle(self.handle).ok()?,
        })
    }

    pub fn wait_all(&self, timeout_ms: u32) -> bool {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
        let timeout = if timeout_ms == u32::MAX {
            INFINITE
        } else {
            timeout_ms
        };
        match unsafe { WaitForSingleObject(self.handle, timeout) } {
            WAIT_OBJECT_0 => true,
            WAIT_TIMEOUT => false,
            _ => false,
        }
    }

    /// Terminate every process in the job.
    pub fn terminate(&self, exit_code: u32) -> Result<()> {
        let ok = unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.handle, exit_code)
        };
        if ok == 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        drop(handle_owned(self.handle));
    }
}

/// Open an OS process by id, with the rights needed to wait on and terminate it.
pub fn open_process(pid: u32) -> Result<Child> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return Err(Error::last_os_error());
    }
    Ok(Child {
        process: handle,
        job: None,
    })
}

/// Find the executable image a native path refers to.
///
/// fish resolves commands through `%PATHEXT%`, so it may hand us `C:\...\cmd.exe` (fine) or a
/// bare name. `CreateProcessW`'s `lpApplicationName` never applies `%PATHEXT%`, so complete the
/// name here. Returns the original path if it already exists or nothing matches.
pub fn resolve_executable(native: &wstr) -> Option<WString> {
    let exists = |p: &WString| {
        std::fs::metadata(fish_widestring::wcs2osstring(p)).is_ok_and(|md| md.is_file())
    };
    // `std::env::current_exe` yields a `\\?\`-prefixed (verbatim) UNC path; those cannot be
    // passed to `CreateProcessW` as an image path, so normalize before comparing.
    let native = ::std::path::Path::new(&fish_widestring::wcs2osstring(native))
        .canonicalize()
        .ok()
        .map_or_else(
            || native.to_owned(),
            |p| fish_widestring::osstr2wcstring(p.as_os_str()),
        );
    let native: &wstr = native.as_ref();
    if exists(&native.to_owned()) {
        return Some(native.to_owned());
    }
    let file_name = native
        .chars()
        .rev()
        .take_while(|c| *c != '\\' && *c != '/')
        .collect::<Vec<_>>();
    let has_extension = file_name.contains(&'.');
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    if !has_extension {
        for ext in pathext.split(';') {
            if ext.is_empty() {
                continue;
            }
            let mut candidate = native.to_owned();
            candidate.push_utfstr(&fish_widestring::str2wcstring(ext));
            if exists(&candidate) {
                return Some(candidate);
            }
        }
    }
    Some(native.to_owned())
}

/// Environment block for [`spawn`]: UTF-16 `NAME=VALUE` strings, NUL-terminated, sorted so that
/// the drive-letter variables come first (required by `CreateProcessW`).
///
/// Values are encoded as UTF-16 by `encode_utf16`, so characters outside the BMP produce the
/// surrogate pairs `CreateProcessW` expects.
fn build_environment_block(env: &[(WString, WString)]) -> Vec<u16> {
    let mut pairs: Vec<&(WString, WString)> = env.iter().collect();
    // The block must be sorted case-insensitively by name; names beginning with `=` sort first.
    pairs.sort_by(|a, b| {
        let leading = |p: &(WString, WString)| p.0.chars().next().is_none_or(|c| c != '=');
        leading(a)
            .cmp(&leading(b))
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });
    let mut block = Vec::new();
    for (name, value) in pairs {
        block.extend(name.encode_utf16());
        block.push(u16::from(b'='));
        if is_path_list_variable(name) {
            block.extend(path::path_list_to_native(value).encode_utf16());
        } else {
            block.extend(value.encode_utf16());
        }
        block.push(0);
    }
    block.push(0);
    block
}

/// Variables whose values are lists of paths separated by `;`, and which native programs expect
/// in native form.
fn is_path_list_variable(name: &wstr) -> bool {
    name == "PATH" || name == "CDPATH" || name == "MANPATH" || name.ends_with("_PATH")
}

/// Options for [`spawn`].
pub struct SpawnOptions {
    /// Native (Win32) path of the executable.
    pub program: WString,
    /// Arguments, excluding the program name. `bat`/`cmd` scripts are launched via `cmd.exe /c`.
    pub args: Vec<WString>,
    /// Native working directory, or `None` to inherit.
    pub cwd: Option<WString>,
    /// Environment as `(name, value)` pairs, or `None` to inherit.
    pub env: Option<Vec<(WString, WString)>>,
    /// Desired stdin handle, or `None` to inherit.
    pub stdin: Option<HANDLE>,
    /// Desired stdout handle, or `None` to inherit.
    pub stdout: Option<HANDLE>,
    /// Desired stderr handle, or `None` to inherit.
    pub stderr: Option<HANDLE>,
    /// If set, put the child (and its whole tree) in this job object.
    pub job: Option<JobObject>,
    /// Whether the child should be a console process. If false it gets `CREATE_NO_WINDOW`.
    pub console: bool,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            program: WString::new(),
            args: vec![],
            cwd: None,
            env: None,
            stdin: None,
            stdout: None,
            stderr: None,
            job: None,
            console: true,
        }
    }
}

/// Quote one argument for the `CreateProcessW` command line.
///
/// This follows the MSVCRT / CommandLineToArgvW rules: wrap in double quotes and backslash-escape
/// every backslash that precedes a quote or the closing quote.
pub fn quote_arg(arg: &wstr) -> WString {
    let needs_quotes = arg.is_empty() || arg.chars().any(|c| c == ' ' || c == '\t' || c == '"');
    if !needs_quotes {
        return arg.to_owned();
    }
    let mut out = WString::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push(c);
                backslashes = 0;
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// The extensions `cmd.exe` understands as scripts rather than executables.
fn is_batch_script(path: &wstr) -> bool {
    let lower = path.to_lowercase();
    lower.ends_with(".bat") || lower.ends_with(".cmd")
}

/// Launch an external command.
///
/// The child's standard handles are passed explicitly through `STARTUPINFOEX` attribute lists, so
/// no handle inheritance is used (fish keeps many unrelated handles open).
pub fn spawn(options: SpawnOptions) -> Result<Child> {
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_PARAMETER, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTUPINFOEXW,
        UpdateProcThreadAttribute,
    };

    // Scripts are run by the command interpreter.
    let mut program = options.program.clone();
    let mut args = options.args.clone();
    if is_batch_script(&options.program) {
        let mut prefixed = vec![L!("/c").to_owned(), program.clone()];
        prefixed.append(&mut args);
        args = prefixed;
        program = L!("cmd.exe").to_owned();
    }

    let program_z = fish_widestring::wcs2zstring(&program);
    let cwd_z = options
        .cwd
        .as_ref()
        .map(|c| fish_widestring::wcs2zstring(c));

    // Build the command line: the program name is quoted as an argument, then the remaining ones.
    let mut command_line = quote_arg(&program);
    for arg in &args {
        command_line.push(' ');
        command_line.push_utfstr(&quote_arg(arg));
    }
    let mut command_line_z: Vec<u16> = command_line.as_utfstr().encode_utf16().collect();
    command_line_z.push(0);

    let env_block = options.env.as_ref().map(|env| build_environment_block(env));
    let mut flags = CREATE_UNICODE_ENVIRONMENT;
    if !options.console {
        flags |= CREATE_NO_WINDOW;
    }

    // The handles we want the child to inherit, positioned as stdin/stdout/stderr.
    //
    // `STARTF_USESTDHANDLES` replaces *all three* standard handles, so a stream that was not
    // redirected must be filled in from our own standard handles. Leaving it NULL instead gives the
    // child no such stream at all: its output goes nowhere (and a console program such as `cmd` that
    // reads stdin blocks forever). Only a deliberately closed stream stays NULL.
    let child_stdin = options.stdin.or_else(|| std_handle_id(STD_INPUT_HANDLE));
    let child_stdout = options.stdout.or_else(|| std_handle_id(STD_OUTPUT_HANDLE));
    let child_stderr = options.stderr.or_else(|| std_handle_id(STD_ERROR_HANDLE));
    let mut std_handles: Vec<HANDLE> = Vec::new();
    // The console handles are conventionally not inheritable, and `SetHandleInformation` will not
    // change that. (They are inherited anyway when both processes share a console.) Only mark the
    // redirected handles inheritable; a failure here on a console handle is not an error.
    for handle in [child_stdin, child_stdout, child_stderr]
        .into_iter()
        .flatten()
    {
        if !is_console_handle(handle) {
            unsafe {
                if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                    return Err(if Error::last_os_error() == Error::Other {
                        Error::Other
                    } else {
                        Error::last_os_error()
                    });
                }
            }
        }
        std_handles.push(handle);
    }
    let _ = ERROR_INVALID_PARAMETER;

    // Build the attribute list.
    let mut attr_size: usize = 0;
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attr_size);
    }
    let mut attr_buf = vec![0u8; attr_size];
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    if !std_handles.is_empty() {
        flags |= EXTENDED_STARTUPINFO_PRESENT;
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags |= windows_sys::Win32::System::Threading::STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = child_stdin.unwrap_or(std::ptr::null_mut());
        startup.StartupInfo.hStdOutput = child_stdout.unwrap_or(std::ptr::null_mut());
        startup.StartupInfo.hStdError = child_stderr.unwrap_or(std::ptr::null_mut());
        unsafe {
            if InitializeProcThreadAttributeList(attr_buf.as_mut_ptr().cast(), 1, 0, &mut attr_size)
                == 0
            {
                return Err(Error::last_os_error());
            }
            let list: LPPROC_THREAD_ATTRIBUTE_LIST = attr_buf.as_mut_ptr().cast();
            if UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                std_handles.as_mut_ptr().cast(),
                std::mem::size_of_val(&std_handles[0]) * std_handles.len(),
                std::ptr::null_mut(),
                std::ptr::null(),
            ) == 0
            {
                DeleteProcThreadAttributeList(list);
                return Err(Error::last_os_error());
            }
            startup.lpAttributeList = list;
        }
    }

    // Start suspended so the job object can be attached before the child runs.
    flags |= CREATE_SUSPENDED;
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            program_z.as_wide_ptr(),
            command_line_z.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            if std_handles.is_empty() { 0 } else { 1 },
            flags,
            env_block
                .as_ref()
                .map_or(std::ptr::null(), |b| b.as_ptr().cast()),
            cwd_z.as_ref().map_or(std::ptr::null(), |c| c.as_wide_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    };
    if !startup.lpAttributeList.is_null() {
        unsafe { DeleteProcThreadAttributeList(startup.lpAttributeList) };
    }
    if ok == 0 {
        return Err(Error::last_os_error());
    }
    drop(handle_owned(info.hThread));

    let child = Child {
        process: info.hProcess,
        job: options.job,
    };
    if let Some(job) = child.job() {
        if let Err(err) = job.assign(child.handle()) {
            let _ = child.terminate(1);
            return Err(err);
        }
    }
    // Resume the child now that it is in the job.
    {
        use windows_sys::Win32::System::Threading::{
            OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
        };
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, info.dwThreadId) };
        if !thread.is_null() {
            unsafe { ResumeThread(thread) };
            drop(handle_owned(thread));
        }
    }
    Ok(child)
}

/// Interaction with the console (Ctrl-C / Ctrl-Break handling).
///
/// Windows delivers these as "console control events" to a callback that is run on a *separate
/// thread* created by the system. That thread can be preempted at any point, so a callback must
/// only perform wait-free work; in particular it must not lock anything that normal code holds.
pub mod console {
    use super::{Error, Result};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{PHANDLER_ROUTINE, SetConsoleCtrlHandler};
    use windows_sys::Win32::System::Pipes::CreatePipe;

    /// `CTRL_C_EVENT`: Ctrl-C was pressed, or Ctrl-Break was sent by another console process.
    pub use windows_sys::Win32::System::Console::CTRL_BREAK_EVENT;
    pub use windows_sys::Win32::System::Console::CTRL_C_EVENT;
    /// `CTRL_CLOSE_EVENT`: the console window is closing.
    pub use windows_sys::Win32::System::Console::CTRL_CLOSE_EVENT;

    /// `BOOL` as used by the Win32 API (a plain `i32`, not Rust's `bool`).
    pub type BOOL = i32;

    /// The single installed handler. Must not capture anything (it is a plain `fn`).
    static HANDLERS: std::sync::Mutex<Vec<PHANDLER_ROUTINE>> = std::sync::Mutex::new(Vec::new());

    /// The write end of the wake pipe, as seen from the handler thread. `usize::MAX` when unset.
    static WAKE_HANDLE: AtomicUsize = AtomicUsize::new(usize::MAX);

    /// The read end of the wake pipe (owned by fish, never inherited by children).
    static WAKE_READ: std::sync::Mutex<Option<usize>> = std::sync::Mutex::new(None);

    const NO_HANDLE: usize = usize::MAX;

    /// Install `bridge` as the console control handler. The wake pipe is created on first use.
    ///
    /// Returns an error only if the pipe cannot be created; a failure to install the handler
    /// itself is not fatal (fish then simply never sees Ctrl-C).
    pub fn set_handler(bridge: PHANDLER_ROUTINE) -> Result<()> {
        let mut read = WAKE_READ.lock().unwrap();
        if read.is_none() {
            // Both ends non-inheritable: children must not hold the write end open, or fish can
            // never observe the pipe as closed.
            let mut r: HANDLE = std::ptr::null_mut();
            let mut w: HANDLE = std::ptr::null_mut();
            let sa = windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>()
                    as u32,
                lpSecurityDescriptor: std::ptr::null_mut(),
                bInheritHandle: 0,
            };
            let ok = unsafe { CreatePipe(&mut r, &mut w, &sa, 0) };
            if ok == 0 || r.is_null() || w.is_null() {
                return Err(Error::last_os_error());
            }
            WAKE_HANDLE.store(w as usize, Ordering::Relaxed);
            *read = Some(r as usize);
        }
        drop(read);

        let mut handlers = HANDLERS.lock().unwrap();
        let ok = unsafe { SetConsoleCtrlHandler(bridge, 1) };
        if ok != 0 {
            handlers.push(bridge);
            Ok(())
        } else {
            Err(Error::last_os_error())
        }
    }

    /// Uninstall a previously installed handler.
    pub fn remove_handler(handler: PHANDLER_ROUTINE) {
        unsafe {
            SetConsoleCtrlHandler(handler, 0);
        }
        // fish installs a single handler at a time, so clearing the list is enough (comparing
        // function pointers is not reliable).
        HANDLERS.lock().unwrap().clear();
    }

    /// Write one byte into the wake pipe. Called from the console control handler thread.
    ///
    /// This is deliberately infallible: if the pipe is full (a burst of Ctrl-C presses) or the
    /// console is gone, dropping a wakeup is harmless because the main loop also polls the
    /// cancellation flag.
    pub fn wake() {
        let handle = WAKE_HANDLE.load(Ordering::Relaxed);
        if handle == NO_HANDLE {
            return;
        }
        let mut written = 0u32;
        unsafe {
            windows_sys::Win32::Storage::FileSystem::WriteFile(
                handle as HANDLE,
                [0u8].as_ptr(),
                1,
                &mut written,
                std::ptr::null_mut(),
            );
        }
    }

    /// The read end of the wake pipe. Always valid after a successful [`set_handler`].
    pub fn wake_reader() -> Option<HANDLE> {
        WAKE_READ.lock().unwrap().map(|h| h as HANDLE)
    }

    /// How many bytes are waiting in the wake pipe (0 when empty or when the pipe is gone).
    pub fn wake_available() -> u32 {
        let Some(reader) = wake_reader() else {
            return 0;
        };
        let mut avail = 0u32;
        let ok = unsafe {
            windows_sys::Win32::System::Pipes::PeekNamedPipe(
                reader,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { 0 } else { avail }
    }

    /// Remove up to `buf.len()` bytes from the wake pipe. Returns how many were read.
    pub fn drain_wake(buf: &mut [u8]) -> usize {
        let Some(reader) = wake_reader() else {
            return 0;
        };
        let mut read = 0u32;
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::ReadFile(
                reader,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { 0 } else { read as usize }
    }
}

/// Console keyboard input, decoded into the byte stream a VT-enabled terminal would send.
///
/// fish's line editor is written against a byte stream: it parses UTF-8, escape sequences and
/// control characters. A Windows console instead delivers `INPUT_RECORD`s, which carry virtual key
/// codes and zero or more UTF-16 code units. This module turns those records back into bytes, so
/// the existing decoder in fish works unchanged.
///
/// Two paths fill the queue:
///
/// * If `ENABLE_VIRTUAL_TERMINAL_INPUT` could be turned on (see [`crate::windows::console_mode`]),
///   the console itself writes VT sequences to the input buffer and a plain read gets the bytes.
///   [`pump`] then does nothing but report that it is not needed.
/// * Otherwise records are read with `ReadConsoleInputW` and encoded here:
///   [`read_console_records`] / [`encode_key`].
///
/// Both paths share the pending-byte queue and the "the console size changed" flag below, so
/// fish's input loop has a single place to look.
pub mod console_input {
    use std::collections::VecDeque;
    use std::sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{
        ENHANCED_KEY, FOCUS_EVENT, GetNumberOfConsoleInputEvents, INPUT_RECORD, KEY_EVENT,
        LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, MENU_EVENT, MOUSE_EVENT, RIGHT_ALT_PRESSED,
        RIGHT_CTRL_PRESSED, ReadConsoleInputW, SHIFT_PRESSED, WINDOW_BUFFER_SIZE_EVENT,
    };

    /// The most records [`read_console_records`] will pull in one call.
    const MAX_RECORDS: usize = 256;

    static PENDING: LazyLock<Mutex<VecDeque<u8>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));
    static RESIZED: AtomicBool = AtomicBool::new(false);

    /// Take the oldest byte the console produced, if any.
    pub fn pop_byte() -> Option<u8> {
        PENDING.lock().unwrap().pop_front()
    }

    /// Take the oldest byte without taking the queue's lock for long; same as [`pop_byte`].
    pub fn take_byte() -> Option<u8> {
        pop_byte()
    }

    /// Push bytes onto the front of the queue (for example to re-inject a sniffed sequence).
    pub fn push_front(bytes: &[u8]) {
        let mut pending = PENDING.lock().unwrap();
        for &b in bytes.iter().rev() {
            pending.push_front(b);
        }
    }

    /// How many bytes are waiting to be handed out.
    pub fn pending_len() -> usize {
        PENDING.lock().unwrap().len()
    }

    /// Whether a console WINDOW_BUFFER_SIZE_EVENT arrived since the last check.
    pub fn take_resize() -> bool {
        RESIZED.swap(false, Ordering::Relaxed)
    }

    /// The mapped index of the Unicode character a key record stands for, or 0 for none.
    ///
    /// A key with a character is a normal key press: the character covers the virtual key code,
    /// and combining modifiers into escape sequences would be wrong.
    fn unicode_char(rec: &KEY_EVENT_RECORD) -> u16 {
        // SAFETY: `UnicodeChar` and `AsciiChar` are the same two bytes.
        unsafe { rec.uChar.UnicodeChar }
    }

    fn control_state(rec: &KEY_EVENT_RECORD) -> KeyModifiers {
        let st = rec.dwControlKeyState;
        KeyModifiers {
            shift: st & SHIFT_PRESSED != 0,
            alt: st & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0,
            ctrl: st & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0,
            enhanced: st & ENHANCED_KEY != 0,
        }
    }

    /// The modifier keys, as the console reports them.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct KeyModifiers {
        pub shift: bool,
        pub alt: bool,
        pub ctrl: bool,
        pub enhanced: bool,
    }

    /// One console record relevant to fish.
    pub enum ConsoleRecord {
        /// Key press or release; `bytes` are what a VT terminal would send for it.
        Key { bytes: Vec<u8>, is_release: bool },
        /// The console buffer or window size changed.
        Resize { columns: u16, rows: u16 },
    }

    use windows_sys::Win32::System::Console::KEY_EVENT_RECORD;

    /// Read whatever console input records are available, without blocking.
    ///
    /// Returns `None` if `handle` is not a console (for example a script fed through a pipe).
    pub fn read_console_records(handle: HANDLE) -> Option<Vec<ConsoleRecord>> {
        let mut available = 0u32;
        // SAFETY: any handle is acceptable; a non-console simply fails.
        if unsafe { GetNumberOfConsoleInputEvents(handle, &mut available) } == 0 {
            return None;
        }
        let mut buf = [INPUT_RECORD::default(); MAX_RECORDS];
        let mut read = 0u32;
        let want = (available as usize).min(buf.len());
        // SAFETY: `buf` has room for `want` records. A zero-length read is skipped because
        // `ReadConsoleInputW` blocks when asked for records that are not there.
        if want > 0
            && unsafe { ReadConsoleInputW(handle, buf.as_mut_ptr(), want as u32, &mut read) } == 0
        {
            return None;
        }
        let mut out = Vec::new();
        for rec in &buf[..read as usize] {
            match rec.EventType as u32 {
                KEY_EVENT => {
                    // SAFETY: the union member is valid because EventType says so.
                    let key = unsafe { rec.Event.KeyEvent };
                    // A key release only matters for "hold this key" bindings, which fish does
                    // not implement; skip it, and also skip the auto-release of modifier keys.
                    if key.bKeyDown == 0 {
                        continue;
                    }
                    if let Some(bytes) = encode_key(&key) {
                        out.push(ConsoleRecord::Key {
                            bytes,
                            is_release: false,
                        });
                    }
                }
                WINDOW_BUFFER_SIZE_EVENT => {
                    // SAFETY: as above.
                    let size = unsafe { rec.Event.WindowBufferSizeEvent };
                    out.push(ConsoleRecord::Resize {
                        columns: size.dwSize.X.max(0) as u16,
                        rows: size.dwSize.Y.max(0) as u16,
                    });
                }
                // Mouse, menu and focus events have no meaning for fish's line editor.
                MOUSE_EVENT | MENU_EVENT | FOCUS_EVENT => {}
                _ => {}
            }
        }
        Some(out)
    }

    /// Encode one key press as the bytes a VT terminal would send for the same key.
    ///
    /// Returns `None` for keys fish never sees (modifier keys on their own, keys with no
    /// printable or functional meaning such as Caps Lock).
    pub fn encode_key(rec: &KEY_EVENT_RECORD) -> Option<Vec<u8>> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            VK_DELETE, VK_DOWN, VK_END, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT, VK_PRIOR,
            VK_RIGHT, VK_UP,
        };

        let vk = rec.wVirtualKeyCode;
        let mods = control_state(rec);
        let repeat = rec.wRepeatCount.max(1) as usize;
        let unicode = unicode_char(rec);

        // Modifier keys alone produce no output.
        const MODIFIER_KEYS: &[u16] = &[
            // VK_SHIFT, VK_CONTROL, VK_MENU (Alt), VK_LWIN, VK_RWIN, VK_CAPITAL …
            0x10, 0x11, 0x12, 0x5B, 0x5C, 0x14, 0x90, 0x91,
        ];
        if MODIFIER_KEYS.contains(&vk) {
            return None;
        }

        let mut bytes = match vk {
            VK_UP => Some((b'A', 0u8)),
            VK_DOWN => Some((b'B', 0u8)),
            VK_RIGHT => Some((b'C', 0u8)),
            VK_LEFT => Some((b'D', 0u8)),
            VK_END => Some((b'F', 0u8)),
            VK_HOME => Some((b'H', 0u8)),
            VK_INSERT => Some((b'2', 2u8)),
            VK_DELETE => Some((b'3', 3u8)),
            VK_PRIOR => Some((b'5', 5u8)),
            VK_NEXT => Some((b'6', 6u8)),
            _ => None,
        }
        .map(|(letter, tilde)| {
            if tilde == 0 {
                csi_key(mods, letter)
            } else {
                csi_number_key(mods, tilde)
            }
        });

        if bytes.is_none() {
            // Function keys: F1-F4 are SS3 P..S or CSI 1;<mod>P.., F5-F12 are the numbered forms.
            let fkey = match vk {
                v if v == VK_F1 => Some((b'P', None)),
                v if v == VK_F1 + 1 => Some((b'Q', None)),
                v if v == VK_F1 + 2 => Some((b'R', None)),
                v if v == VK_F1 + 3 => Some((b'S', None)),
                v if v == VK_F1 + 4 => Some((b'A', Some(15u8))),
                v if v == VK_F1 + 5 => Some((b'B', Some(17u8))),
                v if v == VK_F1 + 6 => Some((b'C', Some(18u8))),
                v if v == VK_F1 + 7 => Some((b'D', Some(19u8))),
                v if v == VK_F1 + 8 => Some((b'E', Some(20u8))),
                v if v == VK_F1 + 9 => Some((b'F', Some(21u8))),
                v if v == VK_F1 + 10 => Some((b'G', Some(23u8))),
                v if v == VK_F1 + 11 => Some((b'H', Some(24u8))),
                _ => None,
            };
            bytes = fkey.map(|(letter, number)| match number {
                None => ss3_key(mods, letter),
                Some(n) => csi_number_key(mods, n),
            });
        }

        if bytes.is_none() {
            bytes = plain_key(vk, mods, unicode);
        }

        // Auto-repeat: the console reports the repeat count instead of separate presses.
        let mut bytes = bytes?;
        if repeat > 1 {
            // A multi-byte sequence must stay intact per press.
            let unit = bytes.clone();
            bytes.reserve(unit.len() * (repeat - 1));
            for _ in 1..repeat {
                bytes.extend_from_slice(&unit);
            }
        }
        Some(bytes)
    }

    /// `ESC [ <1 + modifiers> ; ...` modifier parameter; 0 means "omit the parameter".
    fn modifier_param(mods: KeyModifiers) -> u8 {
        // xterm-style: 1 + shift*1 + alt*2 + ctrl*4.
        let mut n = 1;
        if mods.shift {
            n += 1;
        }
        if mods.alt {
            n += 2;
        }
        if mods.ctrl {
            n += 4;
        }
        if n == 1 { 0 } else { n }
    }

    /// An arrow/home/end style key: `ESC [ A`, or `ESC [ 1;<m> A` with modifiers.
    fn csi_key(mods: KeyModifiers, letter: u8) -> Vec<u8> {
        let m = modifier_param(mods);
        if m == 0 {
            vec![0x1b, b'[', letter]
        } else {
            vec![0x1b, b'[', b'1', b';', b'0' + m, letter]
        }
    }

    /// An `ESC [ <n> ~` key (Insert, Delete, PgUp, PgDn, F5-F12), optionally with modifiers.
    fn csi_number_key(mods: KeyModifiers, number: u8) -> Vec<u8> {
        let m = modifier_param(mods);
        let mut out = vec![0x1b, b'['];
        if number >= 10 {
            out.push(b'0' + number / 10);
        }
        out.push(b'0' + number % 10);
        if m != 0 {
            out.push(b';');
            out.push(b'0' + m);
        }
        out.push(b'~');
        out
    }

    /// An F1-F4 style key: `ESC O P`, or `ESC [ 1;<m> P` with modifiers.
    fn ss3_key(mods: KeyModifiers, letter: u8) -> Vec<u8> {
        let m = modifier_param(mods);
        if m == 0 {
            vec![0x1b, b'O', letter]
        } else {
            vec![0x1b, b'[', b'1', b';', b'0' + m, letter]
        }
    }

    /// Keys that carry a character: printable input, Enter, Tab, Backspace, Esc, Ctrl-letters.
    fn plain_key(vk: u16, mods: KeyModifiers, unicode: u16) -> Option<Vec<u8>> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            VK_BACK, VK_ESCAPE, VK_RETURN, VK_TAB,
        };

        // Ctrl+Space sends NUL, like a VT terminal.
        if mods.ctrl && unicode == u32::from(b' ') as u16 {
            return Some(vec![0]);
        }

        let ch: Option<char> = match vk {
            VK_RETURN => Some('\r'),
            VK_TAB => Some('\t'),
            VK_BACK => Some('\x7f'),
            VK_ESCAPE => Some('\x1b'),
            _ if unicode != 0 => char::from_u32(u32::from(unicode)),
            _ => None,
        };
        let mut ch = ch?;

        // A VT terminal's Ctrl+letter is the control character; the console gives both the Ctrl
        // state and the letter, so turn one into the other.
        if mods.ctrl && ch.is_ascii() && !ch.is_ascii_control() {
            let letter = ch.to_ascii_lowercase();
            if letter.is_ascii_alphabetic()
                || letter == '@'
                || letter == '['
                || letter == '\\'
                || letter == ']'
            {
                ch = char::from_u32(u32::from(letter) & 0x1f).unwrap_or(ch);
                // With Alt held, the control character goes after the ESC prefix, which is what xterm
                // does for M-^A.
                return Some(alt_prefix(mods, ch.encode_utf8(&mut [0u8; 4]).as_bytes()));
            }
        }

        let mut tmp = [0u8; 4];
        let encoded = ch.encode_utf8(&mut tmp).as_bytes();
        Some(alt_prefix(mods, encoded))
    }

    /// Prefix the bytes with ESC when Alt was held (the "Meta" convention).
    fn alt_prefix(mods: KeyModifiers, bytes: &[u8]) -> Vec<u8> {
        if !mods.alt {
            return bytes.to_vec();
        }
        let mut out = Vec::with_capacity(bytes.len() + 1);
        out.push(0x1b);
        out.extend_from_slice(bytes);
        out
    }
    /// Whether `fd` is a real console whose key records fish decodes itself.
    ///
    /// Returns `Some(true)` if the console delivers VT input itself (the decoder then just reads
    /// bytes), `Some(false)` if fish must encode `INPUT_RECORD`s, and `None` if `fd` is not a
    /// console at all (a script on a pipe, a redirected file).
    pub fn console_input_available(fd: i32) -> Option<bool> {
        let handle = super::handle_for_fd(fd)?;
        let mut mode = 0u32;
        // SAFETY: any handle is accepted.
        if unsafe { windows_sys::Win32::System::Console::GetConsoleMode(handle, &mut mode) } == 0 {
            return None;
        }
        Some(mode & windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_INPUT != 0)
    }

    /// Whether the console has input fish has not consumed yet.
    ///
    /// A console handle is always "signalled" to `WaitForSingleObject`, so readability must be
    /// decided from the input queue instead.
    pub fn has_pending(fd: i32) -> bool {
        if pending_len() > 0 || RESIZED.load(Ordering::Relaxed) {
            return true;
        }
        let Some(handle) = super::handle_for_fd(fd) else {
            return false;
        };
        let mut available = 0u32;
        // SAFETY: any handle is accepted; a non-console simply fails.
        let ok = unsafe {
            windows_sys::Win32::System::Console::GetNumberOfConsoleInputEvents(
                handle,
                &mut available,
            )
        };
        ok != 0 && available > 0
    }

    /// What one [`pump`] call did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Pump {
        /// Bytes were queued; the caller should hand them out.
        Bytes,
        /// The console had nothing new (or only irrelevant events).
        Nothing,
        /// The console input handle was closed; the input stream is over.
        Closed,
        /// `fd` is not a console. The caller should read bytes itself.
        NotConsole,
    }

    /// Move pending console input into the byte queue.
    ///
    /// * With VT input enabled, the console has already encoded the keys and this reads the bytes.
    /// * Otherwise records are read and encoded here (see [`read_console_records`] /
    ///   [`encode_key`]); a window-size change only sets the resize flag.
    ///
    /// Never blocks: it only reads what the console says is already there.
    pub fn pump(fd: i32) -> Pump {
        use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;

        let Some(handle) = super::handle_for_fd(fd) else {
            return Pump::NotConsole;
        };
        let vt_input = match console_input_available(fd) {
            Some(vt) => vt,
            None => return Pump::NotConsole,
        };
        let before = pending_len();
        if vt_input {
            // The console encodes the keys for us: drain the input buffer into the queue. Only
            // read when records are pending — `ReadFile` on a console blocks until there is one.
            let mut available = 0u32;
            // SAFETY: any handle is accepted; a non-console simply fails.
            if unsafe {
                windows_sys::Win32::System::Console::GetNumberOfConsoleInputEvents(
                    handle,
                    &mut available,
                )
            } == 0
                || available == 0
            {
                return Pump::Nothing;
            }
            let mut buf = [0u8; 512];
            loop {
                let mut read = 0u32;
                // SAFETY: a console handle; the buffer is valid for its length.
                let ok = unsafe {
                    windows_sys::Win32::Storage::FileSystem::ReadFile(
                        handle,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &mut read,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    if pending_len() > before {
                        return Pump::Bytes;
                    }
                    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
                    return if code == ERROR_BROKEN_PIPE {
                        Pump::Closed
                    } else {
                        Pump::Nothing
                    };
                }
                if read == 0 {
                    break;
                }
                PENDING.lock().unwrap().extend(&buf[..read as usize]);
                if (read as usize) < buf.len() {
                    break;
                }
            }
        } else {
            let Some(records) = read_console_records(handle) else {
                return Pump::NotConsole;
            };
            for record in records {
                match record {
                    ConsoleRecord::Key { bytes, .. } => {
                        PENDING.lock().unwrap().extend(bytes);
                    }
                    ConsoleRecord::Resize { .. } => {
                        // The reader rescans the console size itself; only the fact of the change
                        // matters.
                        RESIZED.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        if pending_len() > before {
            Pump::Bytes
        } else {
            Pump::Nothing
        }
    }
}
