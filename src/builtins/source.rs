use super::prelude::*;
use crate::{err_fmt, err_str, parser::Block, reader::reader_read};
#[cfg(unix)]
use crate::{err_raw, fds::wopen_cloexec};
use fish_common::{FilenameRef, escape};
#[cfg(any(unix, windows))]
use fish_widestring::str2wcstring;
#[cfg(windows)]
use fish_widestring::wcs2osstring;
#[cfg(unix)]
use nix::{fcntl::OFlag, sys::stat::Mode};
#[cfg(unix)]
use std::os::fd::AsRawFd as _;

/// The  source builtin, sometimes called `.`. Evaluates the contents of a file in the current
/// context.
pub fn source(parser: &mut Parser, streams: &mut IoStreams, args: &mut [&wstr]) -> BuiltinResult {
    let argc = args.len();

    let opts = HelpOnlyCmdOpts::parse(args, parser, streams)?;
    let cmd = match args.first() {
        Some(&cmd) => cmd,
        None => return Err(STATUS_INVALID_ARGS),
    };

    if opts.print_help {
        builtin_print_help(parser, streams, cmd);
        return Ok(SUCCESS);
    }

    // If we open a file, this ensures it stays open until the end of scope.
    // `file_handle` is the *native* handle used to read the sourced file.
    let _opened_file;
    let file_handle;
    // The fd that we read from; only meaningful when sourcing from stdin.
    let fd;
    let func_filename;
    let optind = opts.optind;

    if argc == optind || args[optind] == "-" {
        if streams.is_stdin_closed() {
            err_str!(crate::builtins::Error::STDIN_CLOSED)
                .cmd(cmd)
                .finish(streams);
            return Err(STATUS_CMD_ERROR);
        }
        // Either a bare `source` which means to implicitly read from stdin or an explicit `-`.
        if argc == optind && crate::nix::isatty(streams.stdin_fd()) {
            // Don't implicitly read from the terminal.
            err_str!("missing filename argument or input redirection")
                .cmd(cmd)
                .finish(streams);
            return Err(STATUS_CMD_ERROR);
        }
        func_filename = FilenameRef::new(L!("-").to_owned());
        fd = streams.stdin_fd();
        file_handle = streams.stdin_fd();
        _opened_file = None;
    } else {
        #[cfg(unix)]
        {
            match wopen_cloexec(args[optind], OFlag::O_RDONLY, Mode::empty()) {
                Ok(file) => _opened_file = Some(file),
                Err(err) => {
                    let esc = escape(args[optind]);
                    err_fmt!("Error encountered while sourcing file '%s':", &esc)
                        .append_to_msg('\n')
                        .append_to_msg(&err_raw!(str2wcstring(err.desc())).cmd(cmd).to_string())
                        .cmd(cmd)
                        .finish(streams);

                    return Err(STATUS_CMD_ERROR);
                }
            }
            fd = _opened_file.as_ref().unwrap().as_raw_fd();
            file_handle = fd;
        }
        #[cfg(windows)]
        {
            let native = fish_sys::path::to_native(args[optind]);
            let os_path = wcs2osstring(&native);
            match std::fs::File::open(&os_path) {
                Ok(file) => {
                    let handle = std::os::windows::io::AsRawHandle::as_raw_handle(&file);
                    file_handle = fish_sys::windows::alloc_fd(handle as _, false)
                        .expect("unable to allocate fd");
                    _opened_file = Some(file);
                    fd = file_handle;
                }
                Err(err) => {
                    let esc = escape(args[optind]);
                    err_fmt!("Error encountered while sourcing file '%s':", &esc)
                        .append_to_msg('\n')
                        .append_to_msg(
                            &err_raw!(str2wcstring(&err.to_string()))
                                .cmd(cmd)
                                .to_string(),
                        )
                        .cmd(cmd)
                        .finish(streams);

                    return Err(STATUS_CMD_ERROR);
                }
            }
        }

        func_filename = FilenameRef::new(args[optind].to_owned());
    }

    assert!(file_handle >= 0, "Should have a valid fd");

    let sb = parser.push_block(Block::source_block(func_filename.clone()));
    let _filename_push = parser
        .current_filename
        .scoped_replace(Some(func_filename.clone()));

    // Construct argv for the sourced file from our remaining args.
    // This is slightly subtle. If this is a bare `source` with no args then `argv + optind` already
    // points to the end of argv. Otherwise we want to skip the file name to get to the args if any.
    let remaining_args = &args[optind + if argc == optind { 0 } else { 1 }..];
    let argv_list = remaining_args.iter().map(|&arg| arg.to_owned()).collect();
    parser.vars().set_argv(argv_list, parser.is_repainting());

    let retval = reader_read(parser, fd, streams.io_chain);

    parser.pop_block(sb);

    match retval {
        Ok(_) => BuiltinResult::from_dynamic(parser.last_status()),
        Err(err) => {
            let esc = escape(&func_filename);
            err_fmt!(
                "Error while reading file '%s'",
                if esc == "-" { L!("<stdin>") } else { &esc }
            )
            .cmd(cmd)
            .finish(streams);
            Err(err)
        }
    }
}
