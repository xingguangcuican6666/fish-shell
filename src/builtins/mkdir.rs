//! Implementation of the mkdir builtin (Windows only).
//!
//! Windows has no `mkdir` executable (the system ships only `md`, a cmd.exe builtin) while fish's
//! own scripts create cache and config directories with `mkdir -p`. The builtin implements the
//! subset of POSIX `mkdir` that those scripts use. It is registered only on Windows, so on Unix an
//! external `mkdir` is still what runs.

use super::prelude::*;
use crate::common::get_program_name;
use crate::err_fmt;
use crate::win32::format_system_error;
use fish_common::{EscapeFlags, EscapeStringStyle, escape_string};
use fish_widestring::str2wcstring;

#[derive(Default)]
struct Options {
    print_help: bool,
    print_version: bool,
    parents: bool,
    verbose: bool,
}

const SHORT_OPTIONS: &wstr = L!("hm:pv");
const LONG_OPTIONS: &[WOption] = &[
    wopt(L!("help"), NoArgument, 'h'),
    wopt(L!("version"), NoArgument, '\x01'),
    wopt(L!("mode"), RequiredArgument, 'm'),
    wopt(L!("parents"), NoArgument, 'p'),
    wopt(L!("verbose"), NoArgument, 'v'),
];

/// Whether `-m`'s argument is a plausible octal mode such as `755`, `0755` or `s755`.
///
/// Windows directories have no POSIX permission bits, so the mode itself is not applied; the
/// option is accepted so scripts written for GNU mkdir keep working (and to reject nonsense the
/// way GNU mkdir does).
fn parse_mode(arg: &wstr) -> Option<u32> {
    let digits = arg.strip_prefix(L!("s")).unwrap_or(arg);
    if digits.is_empty() || !digits.chars().all(|c| matches!(c, '0'..='7')) {
        return None;
    }
    let value = u32::from_str_radix(&digits.chars().collect::<String>(), 8).ok()?;
    // The same range a POSIX permission mask allows.
    (value <= 0o7777).then_some(value)
}

/// Quote `arg` for a message the way GNU mkdir does.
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

/// The OS-level path for a fish path.
fn os_path(path: &wstr) -> std::ffi::OsString {
    fish_widestring::wcs2osstring(&fish_sys::path::to_native(path))
}

fn is_existing_dir(path: &wstr) -> bool {
    std::fs::metadata(std::path::Path::new(&os_path(path))).is_ok_and(|md| md.is_dir())
}

/// Create `path`, and with `-p` its missing parents.
fn create_directory(path: &wstr, opts: &Options) -> std::io::Result<()> {
    let native = os_path(path);
    if opts.parents {
        std::fs::create_dir_all(native)
    } else {
        std::fs::create_dir(native)
    }
}

/// The path components of `path` that do not exist yet, in creation order.
///
/// Only needed for `-v`, which reports each directory created; `create_dir_all` creates the same
/// set on its own.
fn missing_parents(path: &wstr) -> Vec<&wstr> {
    // A relative path names directories below the cwd, which by definition exists.
    if !path.starts_with(L!("/")) {
        return vec![path];
    }
    // The leading `/` (or the `/c` of a drive root) always exists; skip it so no component of the
    // prefix is mistaken for a directory to create.
    let drive_root = crate::path::is_drive_rooted_path(path);
    let start = if drive_root { 2 } else { 1 };
    let mut missing = Vec::new();
    for (i, c) in path.slice_from(start).char_indices() {
        if c == '/' {
            let prefix = &path[..start + i];
            if !is_existing_dir(prefix) {
                missing.push(prefix);
            }
        }
    }
    if missing.last() != Some(&path) {
        missing.push(path);
    }
    missing
}

fn verbose_line(streams: &mut IoStreams, cmd: &wstr, dir: &wstr) {
    let msg = cmd.to_owned() + L!(": created directory ") + quote(dir).as_utfstr();
    streams.out.appendln(&msg);
}

fn mkdir_one(opts: &Options, path: &wstr, cmd: &wstr, streams: &mut IoStreams) -> bool {
    let missing = if opts.verbose && opts.parents {
        missing_parents(path)
    } else {
        Vec::new()
    };

    match create_directory(path, opts) {
        Ok(()) => {
            if opts.verbose {
                if opts.parents {
                    for dir in missing {
                        verbose_line(streams, cmd, dir);
                    }
                } else {
                    verbose_line(streams, cmd, path);
                }
            }
            true
        }
        Err(err) => {
            // With `-p`, a directory that is already there is not a failure: that is what makes
            // `mkdir -p` idempotent in scripts. Like GNU mkdir, it is not reported, even with `-v`.
            if opts.parents && is_existing_dir(path) {
                return true;
            }
            // POSIX reports a failed `mkdir` as "cannot create directory '<name>': <reason>", with
            // the reason from the system table (e.g. "File exists"), not Rust's "os error 17".
            err_fmt!(
                "%s: cannot create directory %s: %s",
                cmd,
                quote(path),
                str2wcstring(&format_system_error(&err))
            )
            .finish(streams);
            false
        }
    }
}

pub fn mkdir(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let cmd = args[0];

    let mut opts = Options::default();
    let mut w = WGetopter::new(SHORT_OPTIONS, LONG_OPTIONS, args);
    while let Some(c) = w.next_opt() {
        match c {
            'h' => opts.print_help = true,
            '\x01' => opts.print_version = true,
            'p' => opts.parents = true,
            'v' => opts.verbose = true,
            'm' => {
                let arg = w.woptarg.unwrap();
                if parse_mode(arg).is_none() {
                    err_fmt!("%s: invalid mode %s", cmd, quote(arg)).finish(streams);
                    return Err(STATUS_INVALID_ARGS);
                }
            }
            ':' => {
                builtin_missing_argument(parser, streams, cmd, None, args[w.wopt_index - 1], false);
                return Err(STATUS_INVALID_ARGS);
            }
            ';' => {
                builtin_unexpected_argument(parser, streams, cmd, args[w.wopt_index - 1], false);
                return Err(STATUS_INVALID_ARGS);
            }
            '?' => {
                builtin_unknown_option(parser, streams, cmd, args[w.wopt_index - 1], false);
                return Err(STATUS_INVALID_ARGS);
            }
            _ => panic!("unexpected retval from WGetopter"),
        }
    }

    if opts.print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }
    // GNU mkdir answers `--version` with the program name and version. fish scripts probe for it
    // (`__fish_supports_version mkdir`) to pick GNU option completions, so the builtin has to
    // answer here on systems without an external mkdir.
    if opts.print_version {
        streams
            .out
            .appendln(&localized_version_string(get_program_name()));
        return Ok(SUCCESS);
    }

    if w.wopt_index == w.argv.len() {
        err_fmt!("missing operand").cmd(cmd).finish(streams);
        return Err(STATUS_INVALID_ARGS);
    }
    let operands = w.argv[w.wopt_index..].to_vec();
    drop(w);

    let mut had_error = false;
    for operand in operands {
        if !mkdir_one(&opts, operand, cmd, streams) {
            had_error = true;
        }
    }

    if had_error {
        Err(STATUS_CMD_ERROR)
    } else {
        Ok(SUCCESS)
    }
}
