//! Unix implementation of the platform layer: thin wrappers over `nix`/`libc`.

use std::os::fd::{AsFd, BorrowedFd};

pub mod path {
    //! On Unix, fish's paths already are native paths, so translation is the identity.
    //! The only exception is `/dev/null`, which every Unix makes available.

    use fish_widestring::prelude::*;

    /// Translate a fish path to a path usable with native file APIs.
    pub fn to_native(path: &wstr) -> WString {
        path.to_owned()
    }

    /// Translate a native path to a fish path. On Unix these are the same.
    pub fn from_native(path: &wstr) -> WString {
        path.to_owned()
    }

    /// The native path of the null device.
    pub fn dev_null() -> WString {
        L!("/dev/null").to_owned()
    }

    /// Whether path comparisons should be case-insensitive.
    pub fn case_insensitive() -> bool {
        false
    }
}

/// Return true if `fd` refers to a terminal.
pub fn isatty(fd: i32) -> bool {
    // This returns false if the fd is valid but not a tty, or is invalid.
    // No place we currently call it really cares about the difference.
    (unsafe { libc::isatty(fd) }) == 1
}

/// Read from an fd, retrying any number of times on EINTR.
pub fn read_blocked(fd: BorrowedFd, buf: &mut [u8]) -> nix::Result<usize> {
    loop {
        match nix::unistd::read(fd, buf) {
            Err(nix::Error::EINTR) => continue,
            res => return res,
        }
    }
}

/// Write the entire buffer to an fd, retrying on EINTR and EAGAIN.
pub fn write_loop<Fd: AsFd>(fd: &Fd, buf: &[u8]) -> nix::Result<()> {
    let fd = fd.as_fd();
    let mut total = 0;
    while total < buf.len() {
        match nix::unistd::write(fd, &buf[total..]) {
            Ok(written) => total += written,
            Err(err) => {
                if matches!(err, nix::Error::EAGAIN | nix::Error::EINTR) {
                    continue;
                }
                return Err(err);
            }
        }
    }
    Ok(())
}

/// Write the entire buffer to a raw fd.
pub fn write_loop_raw(fd: i32, buf: &[u8]) -> nix::Result<()> {
    write_loop(&unsafe { BorrowedFd::borrow_raw(fd) }, buf)
}
