//! Platform layer for fish.
//!
//! This crate is the single place where fish talks to the operating system. On Unix it is a thin
//! wrapper over `nix`/`libc` and behaves exactly like the direct calls it replaces. On Windows it
//! implements a POSIX subset (pseudo file descriptors over `HANDLE`s, a virtual root `/` mapping
//! drive letters, and so on) so that the rest of fish can keep its POSIX-oriented code.
//!
//! See `doc_internal/windows-port.md` for the design.

#[cfg(unix)]
pub use fish_widestring::{ToCString, wcs2zstring};
#[cfg(windows)]
pub use fish_widestring::{WZString, wcs2zstring};

#[cfg(windows)]
pub mod fd;
/// The `windows-sys` bindings fish uses, re-exported so callers do not need their own dependency.
#[cfg(windows)]
pub use windows_sys;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

pub use imp::*;

/// The error type used by this crate.
#[cfg(unix)]
pub type Error = nix::Error;
#[cfg(unix)]
pub type Result<T> = nix::Result<T>;

/// The type of a file descriptor. On Unix this is a kernel fd; on Windows it is an index into the
/// pseudo-fd table maintained by the `windows` module.
pub type RawFd = i32;

/// Translation between fish's POSIX-style paths and native paths.
pub use imp::path;
