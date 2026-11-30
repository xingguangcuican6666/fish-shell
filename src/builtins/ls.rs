//! Implementation of the ls and dir builtins (Windows only).
//!
//! Windows ships no `ls` executable (cmd.exe's `dir` is a shell builtin, and it is not on PATH),
//! yet fish's own `share/functions/ls.fish` wraps a real `ls` and users expect the Unix spelling.
//! This builtin implements the common subset: name listing, `-a`, `-l`, `-h`, `-r`, `-t`, `-d`,
//! `-F`, and multiple operands. It is registered only on Windows (`dir` shares the implementation),
//! so on Unix an external `ls` is still what runs.

use super::prelude::*;
use crate::err_fmt;
use crate::win32::{format_system_error, strftime_local};
use fish_common::{EscapeFlags, EscapeStringStyle, escape_string};
use fish_widestring::{WString, wcs2osstring};

#[derive(Default)]
struct Options {
    /// `-a`/`-A`: include dot files. Windows has no "." and ".." entries, so both do the same.
    all: bool,
    /// `-l`: long format.
    long: bool,
    /// `-h`: human-readable sizes in the long format.
    human: bool,
    /// `-r`: reverse the sort order.
    reverse: bool,
    /// `-t`: sort by modification time (newest first).
    sort_time: bool,
    /// `-S`: sort by size (largest first).
    sort_size: bool,
    /// `-d`: list directories themselves, not their contents.
    directory: bool,
    /// `-F`: append `/`, `@` or `*` to the names.
    classify: bool,
}

struct Entry {
    /// The name as shown.
    name: WString,
    meta: std::fs::Metadata,
    is_link: bool,
    is_dir: bool,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

fn os_path(path: &wstr) -> std::ffi::OsString {
    wcs2osstring(&fish_sys::path::to_native(path))
}

/// Quote `arg` for a message the way GNU ls does.
fn quote(arg: &wstr) -> WString {
    let mut out = WString::from("'");
    out.push_utfstr(&escape_string(
        arg,
        EscapeStringStyle::Script(EscapeFlags {
            no_tilde: true,
            ..Default::default()
        }),
    ));
    out.push('\'');
    out
}

fn join_path(dir: &wstr, name: &wstr) -> WString {
    let mut out = dir.to_owned();
    if !out.is_empty() && !out.ends_with('/') {
        out.push('/');
    }
    out.push_utfstr(name);
    out
}

fn make_entry(path: &wstr, name: WString) -> std::io::Result<Entry> {
    // Follow links for the type and size (that is what ls shows), but remember whether the entry
    // itself is a link for the `-F` marker.
    let link_meta = std::fs::symlink_metadata(os_path(path))?;
    let is_link = link_meta.file_type().is_symlink();
    let meta = if is_link {
        std::fs::metadata(os_path(path)).unwrap_or(link_meta)
    } else {
        link_meta
    };
    Ok(Entry {
        name,
        is_dir: meta.is_dir(),
        is_link,
        size: meta.len(),
        modified: meta.modified().ok(),
        meta,
    })
}

/// Whether the long-format permission bits should show `w` (Windows' read-only attribute).
fn is_readonly(entry: &Entry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        entry.meta.file_attributes() & 0x1 /* FILE_ATTRIBUTE_READONLY */ != 0
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

fn is_executable(name: &wstr) -> bool {
    let lower = name.to_lowercase();
    [".exe", ".com", ".bat", ".cmd", ".ps1"]
        .iter()
        .any(|ext| lower.ends_with(*ext))
}

/// The name with the `-F` marker appended, if any.
fn classify(mut name: WString, entry: &Entry) -> WString {
    if entry.is_link {
        name.push('@');
    } else if entry.is_dir {
        name.push('/');
    } else if is_executable(&entry.name) {
        name.push('*');
    }
    name
}

fn format_size(opts: &Options, size: u64) -> String {
    if !opts.human {
        return size.to_string();
    }
    // `UNITS[0]` is the byte unit; each division moves one unit up.
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    if size < 1024 {
        return size.to_string();
    }
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    // ls-style: one decimal below 10, none above.
    if value < 10.0 {
        format!("{value:.1}{}", UNITS[unit])
    } else {
        format!("{value:.0}{}", UNITS[unit])
    }
}

fn long_line(opts: &Options, entry: &Entry) -> WString {
    let kind = if entry.is_dir { 'd' } else { '-' };
    // Windows has exactly two permission bits; render them the POSIX way for the owner and grant
    // everyone-read, so the column reads `-rw-r--r--` / `drwxr-xr-x` instead of a jumble.
    let (r, w, x) = if is_readonly(entry) {
        ('r', '-', if entry.is_dir { 'x' } else { '-' })
    } else {
        ('r', 'w', if entry.is_dir { 'x' } else { '-' })
    };
    let mode: String = format!("{kind}{r}{w}{x}r--r--");
    let date = entry
        .modified
        .and_then(|t| strftime_local("%Y-%m-%d %H:%M", t))
        .unwrap_or_else(|| "-".to_owned());
    let mut name = entry.name.clone();
    if opts.classify {
        name = classify(name, entry);
    }
    let mut out = WString::from(mode);
    out.push(' ');
    out.push_utfstr(&fish_widestring::str2wcstring(&format_size(
        opts, entry.size,
    )));
    out.push(' ');
    out.push_utfstr(&fish_widestring::str2wcstring(&date));
    out.push(' ');
    out.push_utfstr(&name);
    out
}

fn sort_entries(entries: &mut [Entry], opts: &Options) {
    // Windows' own listing order is case-insensitive; match it so `ls` reads naturally.
    let key = |e: &Entry| e.name.to_lowercase();
    if opts.sort_time {
        entries.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| key(a).cmp(&key(b)))
        });
    } else if opts.sort_size {
        entries.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| key(a).cmp(&key(b))));
    } else {
        entries.sort_by(|a, b| key(a).cmp(&key(b)));
    }
    if opts.reverse {
        entries.reverse();
    }
}

fn print_entries(streams: &mut IoStreams, opts: &Options, entries: &[Entry]) {
    for entry in entries {
        if opts.long {
            streams.out.appendln(&long_line(opts, entry));
        } else if opts.classify {
            streams.out.appendln(&classify(entry.name.clone(), entry));
        } else {
            streams.out.appendln(&entry.name);
        }
    }
}

fn read_dir_entries(dir: &wstr, opts: &Options) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for dent in std::fs::read_dir(os_path(dir))? {
        let dent = dent?;
        let name = fish_widestring::osstr2wcstring(&dent.file_name());
        if !opts.all && name.starts_with('.') {
            continue;
        }
        let path = join_path(dir, &name);
        entries.push(make_entry(&path, name)?);
    }
    Ok(entries)
}

fn ls_one(
    streams: &mut IoStreams,
    cmd: &wstr,
    opts: &Options,
    operand: &wstr,
    print_header: bool,
) -> bool {
    let meta = match std::fs::metadata(os_path(operand)) {
        Ok(meta) => meta,
        Err(err) => {
            err_fmt!(
                "%s: cannot access %s: %s",
                cmd,
                quote(operand),
                fish_widestring::str2wcstring(&format_system_error(&err))
            )
            .finish(streams);
            return false;
        }
    };
    if !meta.is_dir() || opts.directory {
        match make_entry(operand, operand.to_owned()) {
            Ok(entry) => print_entries(streams, opts, std::slice::from_ref(&entry)),
            Err(err) => {
                err_fmt!(
                    "%s: cannot access %s: %s",
                    cmd,
                    quote(operand),
                    fish_widestring::str2wcstring(&format_system_error(&err))
                )
                .finish(streams);
                return false;
            }
        }
        return true;
    }

    let mut entries = match read_dir_entries(operand, opts) {
        Ok(entries) => entries,
        Err(err) => {
            err_fmt!(
                "%s: cannot open directory %s: %s",
                cmd,
                quote(operand),
                fish_widestring::str2wcstring(&format_system_error(&err))
            )
            .finish(streams);
            return false;
        }
    };
    sort_entries(&mut entries, opts);
    if print_header {
        streams
            .out
            .appendln(&WString::from(operand.to_owned() + L!(":")));
    }
    print_entries(streams, opts, &entries);
    true
}

pub fn ls(_parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let cmd = args[0];

    let mut opts = Options::default();
    let mut operands: Vec<&wstr> = Vec::new();
    let mut only_operands = false;
    for arg in &args[1..] {
        if only_operands || arg == L!("-") || !arg.starts_with('-') {
            operands.push(arg);
            continue;
        }
        if arg == L!("--") {
            only_operands = true;
            continue;
        }
        if let Some(long) = arg.strip_prefix(L!("--")) {
            // `--color=auto` and friends are accepted and ignored. `--version` is not: completions
            // probe for it (`__fish_supports_version ls`) to tell GNU ls apart from other ones.
            let name = long.split('=').next().unwrap_or(long);
            // `&wstr` literals are not patterns (they are not `const` items), so compare directly.
            if name == "all" || name == "almost-all" {
                opts.all = true;
            } else if name == "long" {
                opts.long = true;
            } else if name == "human-readable" {
                opts.human = true;
            } else if name == "reverse" {
                opts.reverse = true;
            } else if name == "directory" {
                opts.directory = true;
            } else if name == "classify" {
                opts.classify = true;
            } else if name == "help" {
                builtin_print_help(_parser, streams, cmd);
                return Ok(SUCCESS);
            } else if name == "version" {
                streams
                    .out
                    .appendln(&localized_version_string(crate::common::get_program_name()));
                return Ok(SUCCESS);
            }
            // Anything else (`--color`, `--group-directories-first`, ...) is a rendering hint
            // this builtin does not implement; ignoring it keeps `ls.fish`'s probing working.
            continue;
        }
        for c in arg.slice_from(1).chars() {
            match c {
                'a' | 'A' => opts.all = true,
                'l' => opts.long = true,
                'h' => opts.human = true,
                'r' => opts.reverse = true,
                't' => opts.sort_time = true,
                'S' => opts.sort_size = true,
                'd' => opts.directory = true,
                'F' | 'p' => opts.classify = true,
                // `-1` (one per line) is already the output format; color options are ignored.
                _ => {}
            }
        }
    }

    let default_operand = L!(".");
    if operands.is_empty() {
        operands.push(default_operand);
    }

    let mut files: Vec<&wstr> = Vec::new();
    let mut dirs: Vec<&wstr> = Vec::new();
    let mut had_error = false;
    for operand in operands {
        match std::fs::metadata(os_path(operand)) {
            Ok(meta) if meta.is_dir() && !opts.directory => dirs.push(operand),
            Ok(_) => files.push(operand),
            Err(err) => {
                err_fmt!(
                    "%s: cannot access %s: %s",
                    cmd,
                    quote(operand),
                    fish_widestring::str2wcstring(&format_system_error(&err))
                )
                .finish(streams);
                had_error = true;
            }
        }
    }

    // Files (and `-d` directories) are listed first, sorted together like GNU ls.
    if !files.is_empty() {
        let mut entries = Vec::new();
        for path in &files {
            let name = crate::wutil::wbasename(path).to_owned();
            match make_entry(path, name) {
                Ok(entry) => entries.push(entry),
                Err(err) => {
                    err_fmt!(
                        "%s: cannot access %s: %s",
                        cmd,
                        quote(path),
                        fish_widestring::str2wcstring(&format_system_error(&err))
                    )
                    .finish(streams);
                    had_error = true;
                }
            }
        }
        sort_entries(&mut entries, &opts);
        print_entries(streams, &opts, &entries);
    }

    // Multiple operands get "name:" headers, like GNU ls.
    let print_header = files.len() + dirs.len() > 1;
    for (i, dir) in dirs.iter().enumerate() {
        if print_header && (!files.is_empty() || i > 0) {
            streams.out.append('\n');
        }
        if !ls_one(streams, cmd, &opts, dir, print_header) {
            had_error = true;
        }
    }

    if had_error {
        Err(STATUS_CMD_ERROR)
    } else {
        Ok(SUCCESS)
    }
}
