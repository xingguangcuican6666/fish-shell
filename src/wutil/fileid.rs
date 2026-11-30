use crate::wutil::wstr;
#[cfg(unix)]
use fish_widestring::wcs2zstring;
#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::prelude::*;
use std::{
    ffi::CStr,
    fs::{File, Metadata},
};

/// Struct for representing a file's inode. We use this to detect and avoid symlink loops, among
/// other things.
#[derive(Debug, Copy, Clone, Eq, PartialEq, PartialOrd, Hash)]
pub struct DevInode {
    pub device: u64,
    pub inode: u64,
}

/// While an inode / dev pair is sufficient to distinguish co-existing files, Linux
/// seems to aggressively reuse inodes, so it cannot determine if a file has been deleted
/// (ABA problem). Therefore we include richer information to detect file changes.
#[derive(Debug, Clone, Hash, PartialEq, PartialOrd)]
pub struct FileId {
    pub dev_inode: DevInode,
    pub size: u64,
    pub change_seconds: i64,
    pub change_nanoseconds: i64,
    pub mod_seconds: i64,
    pub mod_nanoseconds: i64,
}

impl FileId {
    #[cfg(unix)]
    pub fn from_md(buf: &Metadata) -> Self {
        // These "into()" calls are because the various fields have different types
        // on different platforms.
        #[allow(clippy::useless_conversion)]
        FileId {
            dev_inode: DevInode {
                device: buf.dev(),
                inode: buf.ino(),
            },
            size: buf.size(),
            change_seconds: buf.ctime().into(),
            change_nanoseconds: buf.ctime_nsec().into(),
            mod_seconds: buf.mtime().into(),
            mod_nanoseconds: buf.mtime_nsec().into(),
        }
    }

    /// Windows has no st_ino/st_ctime; use the modification/creation times, and take the file
    /// identity from the handle when one is available (see [`file_id_for_path`]).
    #[cfg(windows)]
    pub fn from_md(buf: &Metadata) -> Self {
        Self::from_md_with_identity(
            buf,
            DevInode {
                device: 0,
                inode: 0,
            },
        )
    }

    /// Windows: build a FileId from metadata plus a (device, inode) pair obtained from a handle.
    #[cfg(windows)]
    pub fn from_md_with_identity(buf: &Metadata, dev_inode: DevInode) -> Self {
        use std::time::UNIX_EPOCH;
        let (mod_seconds, mod_nanoseconds) = buf
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as i64, d.subsec_nanos() as i64))
            .unwrap_or((0, 0));
        let (change_seconds, change_nanoseconds) = buf
            .created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as i64, d.subsec_nanos() as i64))
            .unwrap_or((mod_seconds, mod_nanoseconds));
        FileId {
            dev_inode,
            size: buf.len(),
            change_seconds,
            change_nanoseconds,
            mod_seconds,
            mod_nanoseconds,
        }
    }
}

/// Get a FileId corresponding to a `file`, or `None` if it fails.
pub fn file_id_for_file(file: &File) -> std::io::Result<FileId> {
    file.metadata().map(|md| FileId::from_md(&md))
}

/// Get a FileId corresponding to a `path`, or `None` if it fails.
pub fn file_id_for_path(path: &wstr) -> std::io::Result<FileId> {
    #[cfg(unix)]
    {
        file_id_for_path_narrow(&wcs2zstring(path))
    }
    #[cfg(windows)]
    {
        let md = std::fs::metadata(fish_widestring::wcs2osstring(&fish_sys::path::to_native(
            path,
        )))?;
        // `File::open` fails on directories; go through the pseudo-fd table, which opens
        // directories with FILE_FLAG_BACKUP_SEMANTICS.
        let dev_inode = fish_sys::open_dir(path)
            .ok()
            .and_then(|fd| fish_sys::windows::file_id_for_fd(fd))
            .map(|(device, inode)| DevInode { device, inode })
            .unwrap_or(DevInode {
                device: 0,
                inode: 0,
            });
        Ok(FileId::from_md_with_identity(&md, dev_inode))
    }
}

#[cfg(unix)]
pub fn file_id_for_path_narrow(path: &CStr) -> std::io::Result<FileId> {
    let path = OsStr::from_bytes(path.to_bytes());
    fs::metadata(path).map(|md| FileId::from_md(&md))
}

#[cfg(windows)]
pub fn file_id_for_path_narrow(path: &CStr) -> std::io::Result<FileId> {
    // On Windows the C string holds the fish-style path; route it through the translation layer.
    let path = fish_widestring::cstr2wcstring(path);
    file_id_for_path(&path)
}
