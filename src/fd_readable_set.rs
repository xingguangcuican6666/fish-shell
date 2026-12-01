#[cfg(unix)]
use libc::c_int;
#[cfg(windows)]
#[allow(non_camel_case_types)]
type c_int = i32;
#[cfg(windows)]
use fish_sys::fd::RawFd;
#[cfg(unix)]
use std::os::unix::prelude::*;
use std::time::Duration;

#[derive(Clone, Copy)]
pub enum Timeout {
    Duration(Duration),
    Forever,
}

impl Timeout {
    pub const ZERO: Timeout = Timeout::Duration(Duration::ZERO);

    /// Convert from usecs to poll-friendly msecs.
    #[allow(unused)]
    fn as_poll_msecs(&self) -> c_int {
        match self {
            // Negative values mean wait forever in poll-speak.
            Timeout::Forever => -1 as c_int,
            Timeout::Duration(duration) => {
                assert!(
                    duration.as_millis() < c_int::MAX as _,
                    "Timeout too long but not forever!"
                );
                duration.as_millis() as c_int
            }
        }
    }
}

/// Returns `true` if the fd is or becomes readable within the given timeout.
/// This returns `false` if the waiting is interrupted by a signal.
pub fn is_fd_readable(fd: i32, timeout: Timeout) -> bool {
    FdReadableSet::is_fd_readable(fd, timeout)
}

/// Returns whether an fd is readable.
pub fn poll_fd_readable(fd: i32) -> bool {
    FdReadableSet::poll_fd_readable(fd)
}

/// A modest wrapper around select() or poll().
/// This allows accumulating a set of fds and then seeing if they are readable.
/// This only handles readability.
/// Apple's `man poll`: "The poll() system call currently does not support devices."
#[cfg(apple)]
pub struct FdReadableSet {
    // The underlying fdset and nfds value to pass to select().
    fdset_: libc::fd_set,
    nfds_: c_int,
}

#[cfg(apple)]
impl FdReadableSet {
    /// Construct an empty set.
    pub fn new() -> FdReadableSet {
        let mut fdset_ = std::mem::MaybeUninit::uninit();
        let fdset_ = unsafe {
            libc::FD_ZERO(fdset_.as_mut_ptr());
            fdset_.assume_init()
        };
        FdReadableSet { fdset_, nfds_: 0 }
    }

    /// Reset back to an empty set.
    pub fn clear(&mut self) {
        self.nfds_ = 0;
        unsafe {
            libc::FD_ZERO(&mut self.fdset_);
        }
    }

    /// Add an fd to the set. The fd is ignored if negative (for convenience).
    pub fn add(&mut self, fd: RawFd) {
        if fd >= (libc::FD_SETSIZE as RawFd) {
            //flogf!(error, "fd %d too large for select()", fd);
            return;
        }
        if fd >= 0 {
            unsafe { libc::FD_SET(fd, &mut self.fdset_) };
            self.nfds_ = std::cmp::max(self.nfds_, fd + 1);
        }
    }

    /// Returns `true` if the given `fd` is marked as set, in our set. Returns `false` if `fd` is
    /// negative.
    pub fn test(&self, fd: RawFd) -> bool {
        fd >= 0 && unsafe { libc::FD_ISSET(fd, &self.fdset_) }
    }

    /// Call `select()`. Note this destructively modifies the set. Returns the result of
    /// `select()`.
    pub fn check_readable(&mut self, timeout: Timeout) -> c_int {
        let null = std::ptr::null_mut();
        let mut tvs;
        let timeout = match timeout {
            Timeout::Forever => std::ptr::null_mut(),
            Timeout::Duration(duration) => {
                tvs = libc::timeval {
                    tv_sec: duration.as_secs() as libc::time_t,
                    tv_usec: duration.subsec_micros() as libc::suseconds_t,
                };
                &mut tvs
            }
        };
        unsafe { libc::select(self.nfds_, &mut self.fdset_, null, null, timeout) }
    }

    /// Check if a single fd is readable, with a given timeout.
    /// Returns `true` if readable, `false` otherwise.
    pub fn is_fd_readable(fd: RawFd, timeout: Timeout) -> bool {
        if fd < 0 {
            return false;
        }
        let mut s = Self::new();
        s.add(fd);
        let res = s.check_readable(timeout);
        res > 0 && s.test(fd)
    }

    /// Check if a single fd is readable, without blocking.
    /// Returns `true` if readable, `false` if not.
    pub fn poll_fd_readable(fd: RawFd) -> bool {
        Self::is_fd_readable(fd, Timeout::ZERO)
    }
}

#[cfg(all(not(apple), unix))]
pub struct FdReadableSet {
    pollfds_: Vec<libc::pollfd>,
}

#[cfg(all(not(apple), unix))]
impl FdReadableSet {
    /// Construct an empty set.
    pub fn new() -> FdReadableSet {
        FdReadableSet {
            pollfds_: Vec::new(),
        }
    }

    /// Reset back to an empty set.
    pub fn clear(&mut self) {
        self.pollfds_.clear();
    }

    #[inline]
    fn pollfd_get_fd(pollfd: &libc::pollfd) -> RawFd {
        pollfd.fd
    }

    /// Add an fd to the set. The fd is ignored if negative (for convenience). The fd is also
    /// ignored if it's already in the set.
    pub fn add(&mut self, fd: RawFd) {
        if fd < 0 {
            return;
        }
        let pos = match self.pollfds_.binary_search_by_key(&fd, Self::pollfd_get_fd) {
            Ok(_) => return,
            Err(pos) => pos,
        };

        self.pollfds_.insert(
            pos,
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
        );
    }

    /// Returns `true` if the given `fd` has input available to read or has been HUP'd.
    /// Returns `false` if `fd` is negative or was not found in the set.
    pub fn test(&self, fd: RawFd) -> bool {
        // If a pipe is widowed with no data, Linux sets POLLHUP but not POLLIN, so test for both.
        if let Ok(pos) = self.pollfds_.binary_search_by_key(&fd, Self::pollfd_get_fd) {
            let pollfd = &self.pollfds_[pos];
            debug_assert_eq!(pollfd.fd, fd);
            return pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0;
        }
        false
    }

    fn do_poll(fds: &mut [libc::pollfd], timeout: Timeout) -> c_int {
        let count = fds.len();
        assert!(count <= libc::nfds_t::MAX as usize, "count too big");
        unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                count as libc::nfds_t,
                timeout.as_poll_msecs(),
            )
        }
    }

    /// Call poll(). Note this destructively modifies the set. Return the result of poll().
    pub fn check_readable(&mut self, timeout: Timeout) -> c_int {
        if self.pollfds_.is_empty() {
            return 0;
        }
        Self::do_poll(&mut self.pollfds_, timeout)
    }

    /// Check if a single fd is readable, with a given timeout.
    /// Return true if `fd` is our set and is readable, `false` otherwise.
    pub fn is_fd_readable(fd: RawFd, timeout: Timeout) -> bool {
        if fd < 0 {
            return false;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ret = Self::do_poll(std::slice::from_mut(&mut pfd), timeout);
        ret > 0 && (pfd.revents & libc::POLLIN) != 0
    }

    /// Check if a single fd is readable, without blocking.
    /// Return true if readable, false if not.
    pub fn poll_fd_readable(fd: RawFd) -> bool {
        Self::is_fd_readable(fd, Timeout::ZERO)
    }
}

/// Windows has no `poll()`. Each fd is a pseudo-fd backed by a single waitable handle (a pipe or a
/// console), so "readable" means "the handle is signalled". Timeouts are split across the set:
/// wait with the full timeout on the first fd, then poll the rest with a zero timeout. Returns the
/// number of readable fds, or -1 on error, mirroring `poll()`'s return value.
#[cfg(windows)]
pub struct FdReadableSet {
    fds: Vec<RawFd>,
    readable: Vec<bool>,
}

#[cfg(windows)]
impl FdReadableSet {
    /// Construct an empty set.
    pub fn new() -> FdReadableSet {
        FdReadableSet {
            fds: Vec::new(),
            readable: Vec::new(),
        }
    }

    /// Reset back to an empty set.
    pub fn clear(&mut self) {
        self.fds.clear();
        self.readable.clear();
    }

    /// Add an fd to the set. The fd is ignored if negative or already present.
    pub fn add(&mut self, fd: RawFd) {
        if fd < 0 {
            return;
        }
        let pos = match self.fds.binary_search(&fd) {
            Ok(_) => return,
            Err(pos) => pos,
        };
        self.fds.insert(pos, fd);
        self.readable.insert(pos, false);
    }

    /// Returns `true` if `fd` was readable at the last `check_readable()`, or is readable now.
    pub fn test(&self, fd: RawFd) -> bool {
        if let Ok(pos) = self.fds.binary_search(&fd) {
            if self.readable[pos] {
                return true;
            }
            return Self::probe(fd);
        }
        false
    }

    fn probe(fd: RawFd) -> bool {
        fish_sys::wait_readable(fd, 0).unwrap_or(false)
    }

    /// Wait for any fd in the set to become readable. Destructively records the results.
    /// Returns the number of readable fds, or -1 on error.
    pub fn check_readable(&mut self, timeout: Timeout) -> c_int {
        if self.fds.is_empty() {
            return 0;
        }
        let deadline = match timeout {
            Timeout::Forever => None,
            Timeout::Duration(d) => Some(d),
        };
        // Wait in slices and give the console control handler a chance to run. The console input
        // handle is only signalled by pending input records, so it cannot be the single thing we
        // block on: a background result on another fd (the iothread signaller) must wake us up too,
        // which is what keeps autosuggestions and highlighting from being starved while idle.
        let first = self.fds[0];
        let mut remaining = deadline.map(|d| d.as_millis());
        let first_ready = loop {
            if self.fds.iter().any(|&fd| Self::probe(fd)) {
                // The console handle is signalled by *pending input records*, and a Ctrl-C that
                // the console turned into a control event can be waiting right next to them. Look
                // for it before reporting readiness; otherwise the caller reads a key and the
                // cancellation is never dispatched (the console control handler runs on another
                // thread and only reports through the wake pipe).
                crate::signal::signal_dispatch_pending();
                break true;
            }
            if crate::signal::signal_dispatch_pending() {
                // Cancelled: report "nothing readable" and let the caller check its checker.
                break false;
            }
            let slice = match remaining {
                None => u32::MAX,
                Some(ms) => ms.min(50).min(u32::MAX as u128 - 1) as u32,
            };
            let start = std::time::Instant::now();
            // Wait on the first fd for the whole slice, then probe the rest: a console handle polls
            // its input queue every few milliseconds internally, so this costs almost nothing while
            // idle, and a background result on another fd is still picked up within one slice.
            let _ = fish_sys::wait_readable(first, slice);
            match &mut remaining {
                None => {}
                Some(ms) => {
                    let elapsed = start.elapsed().as_millis();
                    if *ms <= elapsed {
                        break false;
                    }
                    *ms -= elapsed;
                }
            }
        };
        if !first_ready {
            // Timeout expired with nothing ready.
            self.readable.iter_mut().for_each(|r| *r = false);
            return 0;
        }
        let mut count = 0;
        for (i, &fd) in self.fds.iter().enumerate() {
            let ready = Self::probe(fd);
            self.readable[i] = ready;
            count += i32::from(ready);
        }
        count
    }

    /// Check if a single fd is readable, with a given timeout.
    pub fn is_fd_readable(fd: RawFd, timeout: Timeout) -> bool {
        if fd < 0 {
            return false;
        }
        let wait = match timeout {
            Timeout::Forever => u32::MAX,
            Timeout::Duration(d) => d.as_millis().min(u32::MAX as u128 - 1) as u32,
        };
        fish_sys::wait_readable(fd, wait).unwrap_or(false)
    }

    /// Check if a single fd is readable, without blocking.
    pub fn poll_fd_readable(fd: RawFd) -> bool {
        Self::is_fd_readable(fd, Timeout::ZERO)
    }
}
