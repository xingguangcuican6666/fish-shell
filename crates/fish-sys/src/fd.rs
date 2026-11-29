//! Unix-like file-descriptor types implemented on top of the Windows pseudo-fd table.
//!
//! fish's code is written against `std::os::fd::{OwnedFd, BorrowedFd, ...}` and `nix`. On Windows
//! there is no such thing, so this module provides types with the same API surface (as used by
//! fish) over the integer pseudo-fds maintained by [`crate::windows`].

use crate::windows::{alloc_fd, close_fd, handle_for_fd};
use std::{
    fmt, io,
    marker::PhantomData,
    os::windows::io::{AsRawHandle, RawHandle},
    ptr,
};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};

/// The type of a file descriptor.
pub type RawFd = i32;

/// A borrowed file descriptor.
#[derive(Clone, Copy)]
pub struct BorrowedFd<'a> {
    fd: RawFd,
    _lifetime: PhantomData<&'a ()>,
}

impl fmt::Debug for BorrowedFd<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BorrowedFd").field(&self.fd).finish()
    }
}

impl BorrowedFd<'_> {
    /// Borrow a descriptor.
    ///
    /// # Safety
    /// The caller must ensure the fd stays valid for the returned lifetime.
    pub unsafe fn borrow_raw(fd: RawFd) -> Self {
        Self {
            fd,
            _lifetime: PhantomData,
        }
    }

    /// The raw fd.
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd
    }

    /// The Win32 handle behind the fd, if it is still valid.
    pub fn as_raw_handle(&self) -> Option<RawHandle> {
        handle_for_fd(self.fd).map(|h| h as RawHandle)
    }
}

impl AsRawFd for BorrowedFd<'_> {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl AsFd for BorrowedFd<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        *self
    }
}

/// An owned file descriptor. Closing it removes it from the pseudo-fd table.
#[derive(Debug)]
pub struct OwnedFd {
    fd: RawFd,
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        _ = close_fd(self.fd);
    }
}

impl OwnedFd {
    /// Duplicate the descriptor.
    pub fn try_clone(&self) -> io::Result<OwnedFd> {
        let handle = handle_for_fd(self.fd)
            .ok_or_else(|| io::Error::other(format!("invalid fd {}", self.fd)))?;
        let dup =
            crate::windows::dup_handle(handle).map_err(|e| io::Error::other(format!("{e:?}")))?;
        let fd = alloc_fd(dup, true).map_err(|e| io::Error::other(format!("{e:?}")))?;
        Ok(OwnedFd { fd })
    }

    /// The fd as a borrowed descriptor.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }
}

impl AsRawFd for OwnedFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl AsFd for OwnedFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }
}

impl FromRawFd for OwnedFd {
    unsafe fn from_raw_fd(fd: RawFd) -> OwnedFd {
        OwnedFd { fd }
    }
}

impl IntoRawFd for OwnedFd {
    fn into_raw_fd(self) -> RawFd {
        let fd = self.fd;
        std::mem::forget(self);
        fd
    }
}

impl AsRawHandle for OwnedFd {
    fn as_raw_handle(&self) -> RawHandle {
        handle_for_fd(self.fd).unwrap_or(INVALID_HANDLE_VALUE as HANDLE) as RawHandle
    }
}

impl From<std::fs::File> for OwnedFd {
    fn from(file: std::fs::File) -> Self {
        // Take the handle out of the File and register it in our table (owned).
        let handle = std::os::windows::io::IntoRawHandle::into_raw_handle(file);
        let fd = alloc_fd(handle, true).unwrap_or_else(|_| {
            // Table insertion cannot realistically fail; leak the handle if it does.
            panic!("unable to allocate fd for handle")
        });
        OwnedFd { fd }
    }
}

impl TryFrom<OwnedFd> for std::fs::File {
    type Error = io::Error;
    fn try_from(owned: OwnedFd) -> io::Result<Self> {
        use std::os::windows::io::FromRawHandle as _;
        let handle = handle_for_fd(owned.fd).ok_or_else(|| io::Error::other("bad fd"))?;
        // We now own the handle twice; the OwnedFd must not close it.
        let raw = owned.into_raw_fd();
        _ = raw;
        Ok(unsafe { std::fs::File::from_raw_handle(handle as RawHandle) })
    }
}

/// Conversion from a raw fd.
pub trait FromRawFd {
    /// # Safety
    /// `fd` must be valid and ownership transferred to the returned value.
    unsafe fn from_raw_fd(fd: RawFd) -> Self;
}

/// Conversion into a raw fd.
pub trait IntoRawFd {
    /// Consume `self`, returning the raw fd.
    fn into_raw_fd(self) -> RawFd;
}

/// Conversion to a borrowed fd.
pub trait AsFd {
    /// Borrow the fd.
    fn as_fd(&self) -> BorrowedFd<'_>;
}

/// Conversion to a raw fd.
pub trait AsRawFd {
    /// The raw fd.
    fn as_raw_fd(&self) -> RawFd;
}

impl<T: AsRawFd + ?Sized> AsRawFd for &T {
    fn as_raw_fd(&self) -> RawFd {
        (*self).as_raw_fd()
    }
}

impl AsRawFd for std::fs::File {
    fn as_raw_fd(&self) -> RawFd {
        // The File owns the handle, so the table entry must not own it. We cache the association
        // so repeated calls return the same fd.
        crate::windows::track_handle(self.as_raw_handle() as HANDLE).unwrap_or(-1)
    }
}

impl AsFd for std::fs::File {
    fn as_fd(&self) -> BorrowedFd<'_> {
        unsafe { BorrowedFd::borrow_raw(self.as_raw_fd()) }
    }
}

impl AsRawFd for RawFd {
    fn as_raw_fd(&self) -> RawFd {
        *self
    }
}

impl AsFd for RawFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        unsafe { BorrowedFd::borrow_raw(*self) }
    }
}

impl IntoRawFd for std::fs::File {
    fn into_raw_fd(self) -> RawFd {
        OwnedFd::from(self).into_raw_fd()
    }
}

impl FromRawFd for std::fs::File {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        Self::try_from(unsafe { OwnedFd::from_raw_fd(fd) }).expect("invalid fd")
    }
}

/// A helper for null handles; kept for parity with `ptr::null_mut` use sites.
pub const NULL_HANDLE: RawHandle = ptr::null_mut();
