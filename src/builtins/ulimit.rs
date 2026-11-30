use super::prelude::*;

localizable_consts! {
    #[cfg(unix)]
    BUILTIN_ULIMIT_UNLIMITED "unlimited"
    BUILTIN_ULIMIT_INVALID "Invalid limit '%s'"
}

#[cfg(unix)]
mod imp {
    use std::{cmp::Ordering, sync::LazyLock};

    use fish_fallback::wcscasecmp;
    use libc::{RLIM_INFINITY, c_uint, rlim_t};
    use nix::errno::Errno;
    use nix::sys::resource::Resource as ResourceEnum;

    use crate::{builtins::Error, err_fmt, err_raw, err_str, wutil::perror_nix};
    use fish_fallback::fish_wcswidth;
    use fish_widestring::str2wcstring;

    use super::{BUILTIN_ULIMIT_INVALID, BUILTIN_ULIMIT_UNLIMITED};

    use crate::builtins::prelude::*;

    pub mod limits {
        /// Constants that exist everywhere (except perhaps Cygwin).
        /// Note these are uints on Linux but ints everywhere else - we use -1 as a sentinel
        /// so cast to int.
        mod common {
            use cfg_if::cfg_if;
            use libc;
            pub const CORE: libc::c_int = libc::RLIMIT_CORE as _;
            pub const DATA: libc::c_int = libc::RLIMIT_DATA as _;
            pub const FSIZE: libc::c_int = libc::RLIMIT_FSIZE as _;
            cfg_if!(
                if #[cfg(any(cygwin, target_os = "illumos"))] {
                    pub const MEMLOCK: libc::c_int = -1;
                } else {
                    pub const MEMLOCK: libc::c_int = libc::RLIMIT_MEMLOCK as _;
                }
            );
            pub const NOFILE: libc::c_int = libc::RLIMIT_NOFILE as _;
            pub const STACK: libc::c_int = libc::RLIMIT_STACK as _;
            pub const CPU: libc::c_int = libc::RLIMIT_CPU as _;
            cfg_if!(
                if #[cfg(any(cygwin, target_os = "illumos"))] {
                    pub const NPROC: libc::c_int = -1;
                } else {
                    pub const NPROC: libc::c_int = libc::RLIMIT_NPROC as _;
                }
            );
        }
        pub use self::common::*;

        // Define NAME as libc::LIBC_NAME on the listed OSes; -1 elsewhere.
        macro_rules! define_on {
            ($name:ident, $libc_name:ident; $($os:literal),+ $(,)?) => {
                #[cfg(any($(target_os = $os),+))]
                pub const $name: libc::c_int = libc::$libc_name as _;

                #[cfg(not(any($(target_os = $os),+)))]
                pub const $name: libc::c_int = -1;
            };
        }

        define_on!(SIGPENDING, RLIMIT_SIGPENDING; "linux");
        define_on!(MSGQUEUE, RLIMIT_MSGQUEUE; "linux");
        define_on!(RTPRIO, RLIMIT_RTPRIO; "linux");
        define_on!(RTTIME, RLIMIT_RTTIME; "linux");
        define_on!(RSS, RLIMIT_RSS; "linux", "freebsd", "netbsd", "openbsd", "dragonfly");
        // TODO(MSRV >= 1.86): target_os = "cygwin" triggers a warning on Rust 1.85.
        #[cfg(any(
            apple,
            cygwin,
            target_os = "linux",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        pub const AS: libc::c_int = libc::RLIMIT_AS as _;
        // TODO(MSRV >= 1.86): target_os = "cygwin" triggers a warning on Rust 1.85.
        #[cfg(not(any(
            apple,
            cygwin,
            target_os = "linux",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        )))]
        pub const AS: libc::c_int = -1;
        define_on!(SBSIZE, RLIMIT_SBSIZE; "freebsd", "netbsd", "dragonfly");
        define_on!(NICE, RLIMIT_NICE; "linux");
        define_on!(KQUEUES, RLIMIT_KQUEUES; "freebsd");
        define_on!(SWAP, RLIMIT_SWAP; "freebsd");
        define_on!(NPTS, RLIMIT_NPTS; "freebsd");
        define_on!(NTHR, RLIMIT_NTHR; "netbsd");
    }

    /// Struct describing a resource limit.
    pub struct Resource {
        pub resource: c_uint,    // resource ID
        pub desc: &'static wstr, // description of resource
        pub switch_char: char,   // switch used on commandline to specify resource
        pub multiplier: c_uint,  // the implicit multiplier used when setting getting values
    }

    /// Array of resource_t structs, describing all known resource types.
    pub static RESOURCE_ARR: LazyLock<Box<[Resource]>> = LazyLock::new(|| {
        let resources_info = [
            (
                limits::SBSIZE,
                L!("Maximum size of socket buffers"),
                'b',
                1024,
            ),
            (
                limits::CORE,
                L!("Maximum size of core files created"),
                'c',
                1024,
            ),
            (
                limits::DATA,
                L!("Maximum size of a process’s data segment"),
                'd',
                1024,
            ),
            (limits::NICE, L!("Control of maximum nice priority"), 'e', 1),
            (
                limits::FSIZE,
                L!("Maximum size of files created by the shell"),
                'f',
                1024,
            ),
            (
                limits::SIGPENDING,
                L!("Maximum number of pending signals"),
                'i',
                1,
            ),
            (
                limits::MEMLOCK,
                L!("Maximum size that may be locked into memory"),
                'l',
                1024,
            ),
            (limits::RSS, L!("Maximum resident set size"), 'm', 1024),
            (
                limits::NOFILE,
                L!("Maximum number of open file descriptors"),
                'n',
                1,
            ),
            (
                limits::MSGQUEUE,
                L!("Maximum bytes in POSIX message queues"),
                'q',
                1024,
            ),
            (
                limits::RTPRIO,
                L!("Maximum realtime scheduling priority"),
                'r',
                1,
            ),
            (limits::STACK, L!("Maximum stack size"), 's', 1024),
            (
                limits::CPU,
                L!("Maximum amount of CPU time in seconds"),
                't',
                1,
            ),
            (
                limits::NPROC,
                L!("Maximum number of processes available to current user"),
                'u',
                1,
            ),
            (
                limits::AS,
                L!("Maximum amount of virtual memory available to each process"),
                'v',
                1024,
            ),
            (limits::SWAP, L!("Maximum swap space"), 'w', 1024),
            (
                limits::RTTIME,
                L!("Maximum contiguous realtime CPU time"),
                'y',
                1,
            ),
            (limits::KQUEUES, L!("Maximum number of kqueues"), 'K', 1),
            (
                limits::NPTS,
                L!("Maximum number of pseudo-terminals"),
                'P',
                1,
            ),
            (
                limits::NTHR,
                L!("Maximum number of simultaneous threads"),
                'T',
                1,
            ),
        ];

        let unknown = -1;

        let mut resources = Vec::new();
        for resource in resources_info {
            let (resource, desc, switch_char, multiplier) = resource;
            if resource != unknown {
                resources.push(Resource {
                    resource: resource as c_uint,
                    desc,
                    switch_char,
                    multiplier,
                });
            }
        }
        resources.into_boxed_slice()
    });

    fn convert_resource(resource: c_uint) -> ResourceEnum {
        let resource: i32 = resource.try_into().unwrap();

        // SAFETY: Resource is #[repr(i32)] so this is sound
        unsafe { std::mem::transmute(resource) }
    }

    /// Calls getrlimit.
    fn getrlimit(resource: c_uint) -> Option<(rlim_t, rlim_t)> {
        nix::sys::resource::getrlimit(convert_resource(resource))
            .map_err(|e| perror_nix("getrlimit", e))
            .ok()
    }

    fn setrlimit(resource: c_uint, rlim_cur: rlim_t, rlim_max: rlim_t) -> Result<(), Errno> {
        nix::sys::resource::setrlimit(convert_resource(resource), rlim_cur, rlim_max)
    }

    /// Print the value of the specified resource limit.
    fn print(resource: c_uint, hard: bool, streams: &mut IoStreams) {
        let Some(l) = get(resource, hard) else {
            streams.out.appendln(wgettext!("error"));
            return;
        };

        if l == RLIM_INFINITY {
            streams.out.appendln(wgettext!(BUILTIN_ULIMIT_UNLIMITED));
        } else {
            streams
                .out
                .appendln(&sprintf!("%u", l / get_multiplier(resource)));
        }
    }

    /// Print values of all resource limits.
    fn print_all(hard: bool, streams: &mut IoStreams) {
        let mut w = 0;

        for resource in RESOURCE_ARR.iter() {
            w = w.max(fish_wcswidth(resource.desc).unwrap_or_default());
        }
        for resource in RESOURCE_ARR.iter() {
            let Some((rlim_cur, rlim_max)) = getrlimit(resource.resource) else {
                continue;
            };
            let l = if hard { rlim_max } else { rlim_cur };

            let unit = if resource.resource == limits::CPU as c_uint {
                "(seconds, "
            } else if get_multiplier(resource.resource) == 1 {
                "("
            } else {
                "(kB, "
            };
            streams.out.append(&sprintf!(
                "%-*s %10s-%c) ",
                w,
                resource.desc,
                unit,
                resource.switch_char,
            ));

            if l == RLIM_INFINITY {
                streams.out.appendln(wgettext!(BUILTIN_ULIMIT_UNLIMITED));
            } else {
                streams
                    .out
                    .appendln(&sprintf!("%u", l / get_multiplier(resource.resource)));
            }
        }
    }

    /// Returns the description for the specified resource limit.
    fn get_desc(what: c_uint) -> &'static wstr {
        for resource in RESOURCE_ARR.iter() {
            if resource.resource == what {
                return resource.desc;
            }
        }
        unreachable!()
    }

    /// Set the new value of the specified resource limit. This function does _not_ multiply the limit
    /// value by the multiplier constant used by the commandline ulimit.
    fn set_limit(
        resource: c_uint,
        hard: bool,
        soft: bool,
        value: rlim_t,
        streams: &mut IoStreams,
    ) -> BuiltinResult {
        let cmd = L!("ulimit");

        let Some((mut rlim_cur, mut rlim_max)) = getrlimit(resource) else {
            return Err(STATUS_CMD_ERROR);
        };
        if hard {
            rlim_max = value;
        }
        if soft {
            rlim_cur = value;

            // Do not attempt to set the soft limit higher than the hard limit.
            if (value > rlim_max || value == RLIM_INFINITY) && rlim_max != RLIM_INFINITY {
                rlim_cur = rlim_max;
            }
        }

        if let Err(errno) = setrlimit(resource, rlim_cur, rlim_max) {
            if errno == Errno::EPERM {
                err_fmt!(
                    "Permission denied when changing resource of type '%s'",
                    get_desc(resource)
                )
                .cmd(cmd)
                .finish(streams);
            } else {
                err_raw!(str2wcstring(errno.desc()))
                    .cmd(cmd)
                    .finish(streams);
            }

            Err(STATUS_CMD_ERROR)
        } else {
            Ok(SUCCESS)
        }
    }

    /// Get the implicit multiplication factor for the specified resource limit.
    fn get_multiplier(what: c_uint) -> rlim_t {
        for resource in RESOURCE_ARR.iter() {
            if resource.resource == what {
                return resource.multiplier as rlim_t;
            }
        }
        unreachable!()
    }

    fn get(resource: c_uint, hard: bool) -> Option<rlim_t> {
        let (rlim_cur, rlim_max) = getrlimit(resource)?;

        Some(if hard { rlim_max } else { rlim_cur })
    }

    #[derive(Debug, Clone, Copy)]
    struct Options {
        what: c_int,
        report_all: bool,
        hard: bool,
        soft: bool,
    }

    impl Default for Options {
        fn default() -> Self {
            Options {
                what: limits::FSIZE,
                report_all: false,
                hard: false,
                soft: false,
            }
        }
    }

    pub fn ulimit(
        _parser: &mut Parser,
        streams: &mut IoStreams,
        args: &mut [&wstr],
    ) -> BuiltinResult {
        let cmd = args[0];

        const SHORT_OPTS: &wstr = L!("HSabcdefilmnqrstuvwyKPTh");

        const LONG_OPTS: &[WOption] = &[
            wopt(L!("all"), ArgType::NoArgument, 'a'),
            wopt(L!("hard"), ArgType::NoArgument, 'H'),
            wopt(L!("soft"), ArgType::NoArgument, 'S'),
            wopt(L!("socket-buffers"), ArgType::NoArgument, 'b'),
            wopt(L!("core-size"), ArgType::NoArgument, 'c'),
            wopt(L!("data-size"), ArgType::NoArgument, 'd'),
            wopt(L!("nice"), ArgType::NoArgument, 'e'),
            wopt(L!("file-size"), ArgType::NoArgument, 'f'),
            wopt(L!("pending-signals"), ArgType::NoArgument, 'i'),
            wopt(L!("lock-size"), ArgType::NoArgument, 'l'),
            wopt(L!("resident-set-size"), ArgType::NoArgument, 'm'),
            wopt(L!("file-descriptor-count"), ArgType::NoArgument, 'n'),
            wopt(L!("queue-size"), ArgType::NoArgument, 'q'),
            wopt(L!("realtime-priority"), ArgType::NoArgument, 'r'),
            wopt(L!("stack-size"), ArgType::NoArgument, 's'),
            wopt(L!("cpu-time"), ArgType::NoArgument, 't'),
            wopt(L!("process-count"), ArgType::NoArgument, 'u'),
            wopt(L!("virtual-memory-size"), ArgType::NoArgument, 'v'),
            wopt(L!("swap-size"), ArgType::NoArgument, 'w'),
            wopt(L!("realtime-maxtime"), ArgType::NoArgument, 'y'),
            wopt(L!("kernel-queues"), ArgType::NoArgument, 'K'),
            wopt(L!("ptys"), ArgType::NoArgument, 'P'),
            wopt(L!("threads"), ArgType::NoArgument, 'T'),
            wopt(L!("help"), ArgType::NoArgument, 'h'),
        ];

        let mut opts = Options::default();

        let mut w = WGetopter::new(SHORT_OPTS, LONG_OPTS, args);

        while let Some(c) = w.next_opt() {
            match c {
                'a' => opts.report_all = true,
                'H' => opts.hard = true,
                'S' => opts.soft = true,
                'b' => opts.what = limits::SBSIZE,
                'c' => opts.what = limits::CORE,
                'd' => opts.what = limits::DATA,
                'e' => opts.what = limits::NICE,
                'f' => opts.what = limits::FSIZE,
                'i' => opts.what = limits::SIGPENDING,
                'l' => opts.what = limits::MEMLOCK,
                'm' => opts.what = limits::RSS,
                'n' => opts.what = limits::NOFILE,
                'q' => opts.what = limits::MSGQUEUE,
                'r' => opts.what = limits::RTPRIO,
                's' => opts.what = limits::STACK,
                't' => opts.what = limits::CPU,
                'u' => opts.what = limits::NPROC,
                'v' => opts.what = limits::AS,
                'w' => opts.what = limits::SWAP,
                'y' => opts.what = limits::RTTIME,
                'K' => opts.what = limits::KQUEUES,
                'P' => opts.what = limits::NPTS,
                'T' => opts.what = limits::NTHR,
                'h' => {
                    builtin_print_help(_parser, streams, cmd);
                    return Ok(SUCCESS);
                }
                ':' => {
                    builtin_missing_argument(
                        _parser,
                        streams,
                        cmd,
                        None,
                        w.argv[w.wopt_index - 1],
                        true,
                    );
                    return Err(STATUS_INVALID_ARGS);
                }
                ';' => {
                    builtin_unexpected_argument(
                        _parser,
                        streams,
                        cmd,
                        w.argv[w.wopt_index - 1],
                        true,
                    );
                    return Err(STATUS_INVALID_ARGS);
                }
                '?' => {
                    builtin_unknown_option(_parser, streams, cmd, w.argv[w.wopt_index - 1], true);
                    return Err(STATUS_INVALID_ARGS);
                }
                _ => {
                    panic!("unexpected retval from WGetopter");
                }
            }
        }

        if opts.report_all {
            print_all(opts.hard, streams);
        }

        if opts.what == -1 {
            err_str!("Resource limit not available on this operating system")
                .cmd(cmd)
                .full_trailer(_parser)
                .finish(streams);
            return Err(STATUS_INVALID_ARGS);
        }

        let what: c_uint = opts.what.try_into().unwrap();

        let argc = w.argv.len();
        let arg_count = argc - w.wopt_index;
        if arg_count == 0 {
            print(what, opts.hard, streams);
            return Ok(SUCCESS);
        } else if arg_count != 1 {
            err_str!(Error::TOO_MANY_ARGUMENTS)
                .cmd(cmd)
                .full_trailer(_parser)
                .finish(streams);
            return Err(STATUS_INVALID_ARGS);
        }

        let mut hard = opts.hard;
        let mut soft = opts.soft;
        if !hard && !soft {
            // Set both hard and soft limits if neither was specified.
            hard = true;
            soft = true;
        }
        let new_limit: rlim_t =
            if wcscasecmp(w.argv[w.wopt_index], L!("unlimited")) == Ordering::Equal {
                RLIM_INFINITY
            } else if wcscasecmp(w.argv[w.wopt_index], L!("hard")) == Ordering::Equal {
                match get(what, true) {
                    Some(limit) => limit,
                    None => return Err(STATUS_CMD_ERROR),
                }
            } else if wcscasecmp(w.argv[w.wopt_index], L!("soft")) == Ordering::Equal {
                match get(what, soft) {
                    Some(limit) => limit,
                    None => return Err(STATUS_CMD_ERROR),
                }
            } else if let Ok(limit) = fish_wcstol(w.argv[w.wopt_index]) {
                let Some(x) = get_multiplier(what).checked_mul(limit as rlim_t) else {
                    err_fmt!(BUILTIN_ULIMIT_INVALID, w.argv[w.wopt_index])
                        .cmd(cmd)
                        .full_trailer(_parser)
                        .finish(streams);
                    return Err(STATUS_INVALID_ARGS);
                };
                x
            } else {
                err_fmt!(BUILTIN_ULIMIT_INVALID, w.argv[w.wopt_index])
                    .cmd(cmd)
                    .full_trailer(_parser)
                    .finish(streams);
                return Err(STATUS_INVALID_ARGS);
            };

        set_limit(what, hard, soft, new_limit, streams)
    }
}

/// Windows has no POSIX resource limits, so `ulimit` here only knows the one limit that has a
/// Windows counterpart: the number of open file descriptors, which `_setmaxstdio` can raise up to
/// `_MAX_STDIO_FILES`. Every other resource is reported as unavailable.
#[cfg(windows)]
mod windows_imp {
    use std::cmp::Ordering;

    use fish_fallback::{fish_wcswidth, wcscasecmp};

    use super::BUILTIN_ULIMIT_INVALID;
    use crate::builtins::prelude::*;

    unsafe extern "C" {
        /// MSVCRT's stdio stream-count setter (ucrtbase). `-1` queries the current value.
        fn _setmaxstdio(value: std::ffi::c_int) -> std::ffi::c_int;
    }

    /// Return the current limit of `_setmaxstdio`'s stream count.
    fn maxstdio() -> i32 {
        unsafe { _setmaxstdio(-1) }
    }

    /// Raise the stream count, returning false if the system refused.
    fn setmaxstdio(value: i32) -> bool {
        unsafe { _setmaxstdio(value) >= 0 }
    }

    /// `_MAX_STDIO_FILES`: the highest value `_setmaxstdio` accepts.
    const MAX_STDIO_FILES: u64 = 8192;

    /// A resource limit: `None` means Windows has no such resource.
    struct Resource {
        desc: &'static wstr,
        switch_char: char,
        multiplier: u64,
        /// Reads (and, for `NOFILE`, writes) the limit; `None` if unsupported.
        kind: Kind,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Unsupported,
        /// The `_setmaxstdio` stream count.
        Streams,
    }

    static RESOURCES: &[Resource] = &[
        Resource {
            desc: L!("Maximum size of socket buffers"),
            switch_char: 'b',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum size of core files created"),
            switch_char: 'c',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum size of a process’s data segment"),
            switch_char: 'd',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Control of maximum nice priority"),
            switch_char: 'e',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum size of files created by the shell"),
            switch_char: 'f',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum number of pending signals"),
            switch_char: 'i',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum size that may be locked into memory"),
            switch_char: 'l',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum resident set size"),
            switch_char: 'm',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum number of open file descriptors"),
            switch_char: 'n',
            multiplier: 1,
            kind: Kind::Streams,
        },
        Resource {
            desc: L!("Maximum bytes in POSIX message queues"),
            switch_char: 'q',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum realtime scheduling priority"),
            switch_char: 'r',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum stack size"),
            switch_char: 's',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum amount of CPU time in seconds"),
            switch_char: 't',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum number of processes available to current user"),
            switch_char: 'u',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum amount of virtual memory available to each process"),
            switch_char: 'v',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum swap space"),
            switch_char: 'w',
            multiplier: 1024,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum contiguous realtime CPU time"),
            switch_char: 'y',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum number of kqueues"),
            switch_char: 'K',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum number of pseudo-terminals"),
            switch_char: 'P',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
        Resource {
            desc: L!("Maximum number of simultaneous threads"),
            switch_char: 'T',
            multiplier: 1,
            kind: Kind::Unsupported,
        },
    ];

    /// The resource selected by a command line switch.
    fn find(switch_char: char) -> &'static Resource {
        RESOURCES
            .iter()
            .find(|r| r.switch_char == switch_char)
            .expect("every ulimit option has a resource")
    }

    /// The limit for a resource, or `None` if unsupported.
    fn get(resource: &Resource) -> Option<u64> {
        match resource.kind {
            Kind::Unsupported => None,
            Kind::Streams => Some(maxstdio().max(0) as u64),
        }
    }

    fn print(resource: &Resource, streams: &mut IoStreams) {
        match get(resource) {
            None => {
                streams.out.appendln(wgettext!("error"));
            }
            Some(l) => {
                streams
                    .out
                    .appendln(&sprintf!("%u", l / resource.multiplier));
            }
        }
    }

    fn print_all(streams: &mut IoStreams) {
        let mut width = 0;
        for resource in RESOURCES {
            let Some(l) = get(resource) else {
                continue;
            };
            width = width.max(fish_wcswidth(resource.desc).unwrap_or_default());
            let unit = if resource.multiplier == 1 {
                "("
            } else {
                "(kB, "
            };
            streams.out.append(&sprintf!(
                "%-*s %10s-%c) ",
                width,
                resource.desc,
                unit,
                resource.switch_char,
            ));
            streams
                .out
                .appendln(&sprintf!("%u", l / resource.multiplier));
        }
    }

    pub fn ulimit(
        parser: &mut Parser,
        streams: &mut IoStreams,
        args: &mut [&wstr],
    ) -> BuiltinResult {
        let cmd = args[0];

        const SHORT_OPTS: &wstr = L!("HSabcdefilmnqrstuvwyKPTh");

        const LONG_OPTS: &[WOption] = &[
            wopt(L!("all"), ArgType::NoArgument, 'a'),
            wopt(L!("hard"), ArgType::NoArgument, 'H'),
            wopt(L!("soft"), ArgType::NoArgument, 'S'),
            wopt(L!("socket-buffers"), ArgType::NoArgument, 'b'),
            wopt(L!("core-size"), ArgType::NoArgument, 'c'),
            wopt(L!("data-size"), ArgType::NoArgument, 'd'),
            wopt(L!("nice"), ArgType::NoArgument, 'e'),
            wopt(L!("file-size"), ArgType::NoArgument, 'f'),
            wopt(L!("pending-signals"), ArgType::NoArgument, 'i'),
            wopt(L!("lock-size"), ArgType::NoArgument, 'l'),
            wopt(L!("resident-set-size"), ArgType::NoArgument, 'm'),
            wopt(L!("file-descriptor-count"), ArgType::NoArgument, 'n'),
            wopt(L!("queue-size"), ArgType::NoArgument, 'q'),
            wopt(L!("realtime-priority"), ArgType::NoArgument, 'r'),
            wopt(L!("stack-size"), ArgType::NoArgument, 's'),
            wopt(L!("cpu-time"), ArgType::NoArgument, 't'),
            wopt(L!("process-count"), ArgType::NoArgument, 'u'),
            wopt(L!("virtual-memory-size"), ArgType::NoArgument, 'v'),
            wopt(L!("swap-size"), ArgType::NoArgument, 'w'),
            wopt(L!("realtime-maxtime"), ArgType::NoArgument, 'y'),
            wopt(L!("kernel-queues"), ArgType::NoArgument, 'K'),
            wopt(L!("ptys"), ArgType::NoArgument, 'P'),
            wopt(L!("threads"), ArgType::NoArgument, 'T'),
            wopt(L!("help"), ArgType::NoArgument, 'h'),
        ];

        let mut report_all = false;
        let mut what = 'f';

        let mut w = WGetopter::new(SHORT_OPTS, LONG_OPTS, args);
        while let Some(c) = w.next_opt() {
            match c {
                'a' => report_all = true,
                'H' | 'S' => {} // Windows limits have no hard/soft split.
                'h' => {
                    builtin_print_help(parser, streams, cmd);
                    return Ok(SUCCESS);
                }
                ':' => {
                    builtin_missing_argument(
                        parser,
                        streams,
                        cmd,
                        None,
                        w.argv[w.wopt_index - 1],
                        true,
                    );
                    return Err(STATUS_INVALID_ARGS);
                }
                ';' => {
                    builtin_unexpected_argument(
                        parser,
                        streams,
                        cmd,
                        w.argv[w.wopt_index - 1],
                        true,
                    );
                    return Err(STATUS_INVALID_ARGS);
                }
                '?' => {
                    builtin_unknown_option(parser, streams, cmd, w.argv[w.wopt_index - 1], true);
                    return Err(STATUS_INVALID_ARGS);
                }
                c => what = c,
            }
        }

        if report_all {
            print_all(streams);
        }

        let resource = find(what);
        if resource.kind == Kind::Unsupported {
            err_str!("Resource limit not available on this operating system")
                .cmd(cmd)
                .full_trailer(parser)
                .finish(streams);
            return Err(STATUS_INVALID_ARGS);
        }

        let arg_count = w.argv.len() - w.wopt_index;
        if arg_count == 0 {
            print(resource, streams);
            return Ok(SUCCESS);
        } else if arg_count != 1 {
            err_str!(crate::builtins::Error::TOO_MANY_ARGUMENTS)
                .cmd(cmd)
                .full_trailer(parser)
                .finish(streams);
            return Err(STATUS_INVALID_ARGS);
        }

        let value = w.argv[w.wopt_index];
        let new_limit: u64 = if wcscasecmp(value, L!("unlimited")) == Ordering::Equal {
            MAX_STDIO_FILES
        } else if wcscasecmp(value, L!("hard")) == Ordering::Equal
            || wcscasecmp(value, L!("soft")) == Ordering::Equal
        {
            get(resource).expect("supported resource")
        } else if let Ok(limit) = fish_wcstol(value) {
            let Some(limit) = resource.multiplier.checked_mul(limit as u64) else {
                err_fmt!(BUILTIN_ULIMIT_INVALID, value)
                    .cmd(cmd)
                    .full_trailer(parser)
                    .finish(streams);
                return Err(STATUS_INVALID_ARGS);
            };
            limit
        } else {
            err_fmt!(BUILTIN_ULIMIT_INVALID, value)
                .cmd(cmd)
                .full_trailer(parser)
                .finish(streams);
            return Err(STATUS_INVALID_ARGS);
        };

        // `_setmaxstdio` takes an `int` no larger than `_MAX_STDIO_FILES`; ask and report if it
        // refuses.
        let capped = new_limit.min(MAX_STDIO_FILES) as i32;
        if !setmaxstdio(capped) {
            err_fmt!(
                "Permission denied when changing resource of type '%s'",
                resource.desc
            )
            .cmd(cmd)
            .finish(streams);
            return Err(STATUS_CMD_ERROR);
        }
        Ok(SUCCESS)
    }
}

#[cfg(unix)]
pub use imp::ulimit;
#[cfg(windows)]
pub use windows_imp::ulimit;
