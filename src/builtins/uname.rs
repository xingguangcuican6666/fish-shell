//! Implementation of the uname builtin (Windows only).
//!
//! Windows has no `uname` executable, but fish's share/ scripts ask for the kernel name and
//! release fairly often (completions, `__fish_uname`). The fields come from
//! [`crate::win32::os_info`]; the output follows POSIX `uname`: the selected fields joined by a
//! space. Kernel-version style names are the ones MSYS2/Cygwin report (`Windows_NT`), so scripts
//! that match on them keep working.

use super::prelude::*;
use crate::common::get_program_name;
use crate::err_fmt;
use crate::win32::os_info;
use fish_common::escape;
use fish_widestring::str2wcstring;

#[derive(Default)]
struct Options {
    print_help: bool,
    print_version: bool,
    all: bool,
    system: bool,
    nodename: bool,
    release: bool,
    version: bool,
    machine: bool,
    processor: bool,
    platform: bool,
    os: bool,
}

const SHORT_OPTIONS: &wstr = L!("+hasnrvmpio");
const LONG_OPTIONS: &[WOption] = &[
    wopt(L!("help"), NoArgument, 'h'),
    wopt(L!("version"), NoArgument, '\x01'),
    wopt(L!("all"), NoArgument, 'a'),
    wopt(L!("kernel-name"), NoArgument, 's'),
    wopt(L!("nodename"), NoArgument, 'n'),
    wopt(L!("kernel-release"), NoArgument, 'r'),
    wopt(L!("kernel-version"), NoArgument, 'v'),
    wopt(L!("machine"), NoArgument, 'm'),
    wopt(L!("processor"), NoArgument, 'p'),
    wopt(L!("hardware-platform"), NoArgument, 'i'),
    wopt(L!("operating-system"), NoArgument, 'o'),
];

/// Which fields to print, in POSIX `uname` order.
fn format_uname(opts: &Options) -> WString {
    let info = os_info::system_info();
    let machine = os_info::machine();
    let mut fields: Vec<WString> = Vec::new();
    // `-a` prints everything; otherwise only the requested fields. With no option at all, POSIX
    // uname prints just the system name, as if `-s` had been given.
    let default_fields = !any_specific(opts);
    let want =
        |specific: bool, is_system: bool| opts.all || specific || (default_fields && is_system);
    let mut push = |enabled: bool, value: String| {
        if enabled {
            fields.push(str2wcstring(value));
        }
    };
    push(want(opts.system, true), os_info::SYSTEM_NAME.to_owned());
    push(
        want(opts.nodename, false),
        os_info::nodename().unwrap_or_else(|| "fish".to_owned()),
    );
    push(want(opts.release, false), info.kernel_release());
    push(want(opts.version, false), info.kernel_version());
    push(want(opts.machine, false), machine.clone());
    push(want(opts.processor, false), machine.clone());
    push(want(opts.platform, false), machine);
    push(want(opts.os, false), info.product());
    let mut out = WString::new();
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_utfstr(field);
    }
    out
}

/// POSIX uname prints only `-s` unless another field is requested.
fn any_specific(opts: &Options) -> bool {
    opts.system
        || opts.nodename
        || opts.release
        || opts.version
        || opts.machine
        || opts.processor
        || opts.platform
        || opts.os
}

pub fn uname(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let cmd = args[0];

    let mut opts = Options::default();
    let mut w = WGetopter::new(SHORT_OPTIONS, LONG_OPTIONS, args);
    while let Some(c) = w.next_opt() {
        match c {
            'h' => opts.print_help = true,
            '\x01' => opts.print_version = true,
            'a' => opts.all = true,
            's' => opts.system = true,
            'n' => opts.nodename = true,
            'r' => opts.release = true,
            'v' => opts.version = true,
            'm' => opts.machine = true,
            'p' => opts.processor = true,
            'i' => opts.platform = true,
            'o' => opts.os = true,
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
    if opts.print_version {
        streams
            .out
            .appendln(&localized_version_string(get_program_name()));
        return Ok(SUCCESS);
    }

    if w.wopt_index != w.argv.len() {
        let extra = w.argv[w.wopt_index];
        err_fmt!("extra operand %s", escape(extra)).finish(streams);
        return Err(STATUS_INVALID_ARGS);
    }

    streams.out.appendln(&format_uname(&opts));
    Ok(SUCCESS)
}
