//! Utilities for keeping track of jobs, processes and subshells, as well as signal handling
//! functions for tracking children. These functions do not themselves launch new processes,
//! the exec library will call proc to create representations of the running jobs as needed.

#[cfg(not(windows))]
use crate::common::{WSL, is_windows_subsystem_for_linux};
use crate::wutil::wbasename;
use crate::{
    ast,
    env::Statuses,
    event::{self, Event},
    flog::{flog, flogf},
    function::FunctionProperties,
    global_safety::RelaxedAtomicBool,
    io::IoChain,
    job_group::{JobGroup, MaybeJobId},
    parse_tree::NodeRef,
    parser::{Block, Parser},
    portable_atomic::AtomicU64,
    prelude::*,
    reader::{fish_is_unwinding_for_exit, reader_schedule_prompt_repaint},
    redirection::RedirectionSpecList,
    signal::{RawSignal, signal_set_handlers_once},
    topic_monitor::{self, GenerationsList, Topic},
};
// Wait handles back `wait` and `--on-process-exit` bookkeeping on both platforms: Unix completes
// them from SIGCHLD, Windows from polling the child handles.
use crate::wait_handle::{WaitHandle, WaitHandleRef, WaitHandleStore};
#[cfg(not(windows))]
use crate::wutil::perror_nix;
#[cfg(windows)]
use fish_common::STDOUT_FILENO;
use fish_common::{Timepoint, escape, timef};
use fish_widestring::ToWString;
#[cfg(not(windows))]
use libc::{
    EXIT_SUCCESS, SIG_IGN, SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGINT, SIGPIPE, SIGQUIT, SIGSEGV,
    SIGSYS, SIGTTOU, STDOUT_FILENO, WCONTINUED, WEXITSTATUS, WIFCONTINUED, WIFEXITED, WIFSIGNALED,
    WIFSTOPPED, WNOHANG, WSTOPSIG, WTERMSIG, WUNTRACED,
};
// Windows has no POSIX signals. These constants use the historical x86 Linux numbers so that
// `$status` values for "killed" processes agree with the names in `crate::signal`.
#[cfg(windows)]
const EXIT_SUCCESS: i32 = 0;

/// The exit status Windows reports for a process terminated by Ctrl-C (`STATUS_CONTROL_C_EXIT`).
#[cfg(windows)]
const NTSTATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
#[cfg(windows)]
const SIG_IGN: usize = 1;
#[cfg(windows)]
const SIGINT: i32 = 2;
#[cfg(windows)]
const SIGQUIT: i32 = 3;
#[cfg(windows)]
const SIGABRT: i32 = 6;
#[cfg(windows)]
const SIGBUS: i32 = 7;
#[cfg(windows)]
const SIGFPE: i32 = 8;
#[cfg(windows)]
const SIGSEGV: i32 = 11;
#[cfg(windows)]
const SIGPIPE: i32 = 13;
#[cfg(windows)]
const SIGSYS: i32 = 31;
#[cfg(windows)]
const SIGILL: i32 = 4;
#[cfg(windows)]
const SIGTTOU: i32 = 22;
#[cfg(windows)]
use crate::signal::RawSignal as Signal;
#[cfg(windows)]
use fish_sys::fd::RawFd;
#[cfg(not(windows))]
use nix::{
    sys::{
        signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, killpg},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{Pid as NullablePid, SysconfVar, getpgrp, sysconf},
};
#[cfg(unix)]
use std::os::fd::RawFd;
use std::{
    cell::{Cell, Ref, RefCell, RefMut},
    fs,
    io::Write as _,
    num::NonZeroU32,
    rc::Rc,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicU8, Ordering},
    },
};

/// Types of processes.
#[derive(Default)]
pub enum ProcessType {
    /// A regular external command.
    #[default]
    External,
    /// A builtin command. The builtin name is stored in `argv[0]`.
    Builtin,
    /// A shellscript function.
    /// The function name is stored in `argv[0]`.
    Function {
        /// Function properties, captured after argument expansion.
        props: Option<Arc<FunctionProperties>>,
    },
    /// A block of commands, represented as a node.
    /// This is always either block, ifs, or switchs, never boolean or decorated.
    BlockNode(NodeRef<ast::Statement>),
    /// The exec builtin.
    Exec,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
pub enum JobControl {
    All,
    Interactive,
    None,
}

impl TryFrom<&wstr> for JobControl {
    type Error = ();

    fn try_from(value: &wstr) -> Result<Self, Self::Error> {
        if value == "full" {
            Ok(JobControl::All)
        } else if value == "interactive" {
            Ok(JobControl::Interactive)
        } else if value == "none" {
            Ok(JobControl::None)
        } else {
            Err(())
        }
    }
}

/// A number of clock ticks.
pub type ClockTicks = u64;

/// Return clock ticks in seconds, or 0 on failure.
/// This uses sysconf(_SC_CLK_TCK) to convert to seconds.
pub fn clock_ticks_to_seconds(ticks: ClockTicks) -> f64 {
    #[cfg(windows)]
    {
        // Windows has no `sysconf(_SC_CLK_TCK)`; jiffies are never collected there (see
        // `proc_get_jiffies`), so there is nothing to convert.
        let _ = ticks;
        0.0
    }
    #[cfg(not(windows))]
    match sysconf(SysconfVar::CLK_TCK) {
        Ok(Some(clock_ticks_per_sec)) if clock_ticks_per_sec > 0 => {
            ticks as f64 / clock_ticks_per_sec as f64
        }
        _ => 0.0,
    }
}

pub type JobGroupRef = Arc<JobGroup>;

/// A ProcStatus is a value type that encapsulates logic around exited vs stopped vs signaled,
/// etc. It contains an i32 status, or None if the status should be ignored (e.g. for builtin set).
///
/// On Windows the exit code of a native process is a full 32-bit value (a program may exit with
/// 300, and system-level failures such as Ctrl-C end in 0xC000013A), which does not fit the
/// POSIX-style encoding in the `i32`. There the raw code is kept in a separate field.
#[derive(Default, Debug, Copy, Clone)]
pub struct ProcStatus {
    /// POSIX-style status (never set on Windows when `raw_exit` is).
    status: Option<i32>,
    /// Windows: the process's immediate exit code, if that is what this status describes.
    #[cfg(windows)]
    raw_exit: Option<u32>,
}

impl ProcStatus {
    #[cfg(not(windows))]
    fn new(status: Option<i32>) -> Self {
        ProcStatus { status }
    }

    #[cfg(windows)]
    fn new(status: Option<i32>) -> Self {
        ProcStatus {
            status,
            raw_exit: None,
        }
    }

    /// Construct from the immediate exit code of a native Windows process.
    #[cfg(windows)]
    fn new_raw_exit(code: u32) -> Self {
        ProcStatus {
            status: None,
            raw_exit: Some(code),
        }
    }

    /// Returns the raw `i32` status value, or 0 if empty.
    fn status(&self) -> i32 {
        self.status.unwrap_or(0)
    }

    /// Encode a return value `ret` and signal `sig` into a status value like waitpid() does.
    /// On Windows there is no such encoding; the exit code is stored in the low byte and no
    /// signal is ever recorded (`w_exitcode` below).
    #[cfg(not(windows))]
    const fn w_exitcode(ret: i32, sig: i32) -> i32 {
        // This is W_EXITCODE(ret, sig), which libc does not expose on every target.
        // Either signal and then status, or status and then signal.
        if WEXITSTATUS(0x007f) == 0x007f {
            (sig << 8) | ret
        } else {
            (ret << 8) | sig
        }
    }
    #[cfg(windows)]
    const fn w_exitcode(ret: i32, _sig: i32) -> i32 {
        (ret << 8) | 0
    }

    /// Returns the `empty` field.
    ///
    /// If `empty` is `true` then there is no actual status to report (e.g. background or variable
    /// assignment).
    pub fn is_empty(&self) -> bool {
        self.status.is_none() && {
            #[cfg(windows)]
            {
                self.raw_exit.is_none()
            }
            #[cfg(not(windows))]
            {
                true
            }
        }
    }

    /// Construct from a status returned from a waitpid call.
    pub fn from_waitpid(status: i32) -> ProcStatus {
        ProcStatus::new(Some(status))
    }

    /// Construct directly from an exit code.
    ///
    /// On Windows an exit code is a full 32-bit value, so a "negative" `ret` is a legitimate exit
    /// code above `i32::MAX` (`0xFFFFFFFF` from a program returning -1, or an `NTSTATUS` such as
    /// `STATUS_STACK_OVERFLOW`), not a failed waitpid() call. It is kept verbatim; the upstream
    /// assert only describes the POSIX invariant that a status fits a byte.
    pub fn from_exit_code(ret: i32) -> ProcStatus {
        #[cfg(windows)]
        {
            ProcStatus::new_raw_exit(ret as u32)
        }

        #[cfg(not(windows))]
        {
            assert!(
                ret >= 0,
                "trying to create proc_status_t from failed waitid()/waitpid() call \
                or invalid builtin exit code!"
            );

            const {
                let _zerocode = ProcStatus::w_exitcode(0, 0);
                assert!(
                    WIFEXITED(_zerocode),
                    "Synthetic exit status not reported as exited"
                );
            }

            assert!(ret < 256);
            ProcStatus::new(Some(Self::w_exitcode(ret, 0 /* sig */)))
        }
    }

    /// Construct directly from a signal.
    pub fn from_signal(signal: RawSignal) -> ProcStatus {
        ProcStatus::new(Some(Self::w_exitcode(0 /* ret */, signal.code())))
    }

    /// Construct an empty status_t (e.g. `set foo bar`).
    pub fn empty() -> ProcStatus {
        ProcStatus::new(None)
    }

    /// Return if we are stopped (as in SIGSTOP). Windows has no stopped processes.
    pub fn stopped(&self) -> bool {
        #[cfg(windows)]
        {
            false
        }
        #[cfg(not(windows))]
        {
            WIFSTOPPED(self.status()) && (!cfg!(target_os = "netbsd") || !self.continued())
        }
    }

    /// Return if we are continued (as in SIGCONT).
    pub fn continued(&self) -> bool {
        #[cfg(windows)]
        {
            false
        }
        #[cfg(not(windows))]
        {
            WIFCONTINUED(self.status())
        }
    }

    /// Return if we exited normally (not a signal).
    pub fn normal_exited(&self) -> bool {
        #[cfg(windows)]
        {
            // Windows has no signal-exit encoding: a status either carries an exit code or is
            // empty.
            self.raw_exit.is_some() || self.status.is_some()
        }
        #[cfg(not(windows))]
        {
            WIFEXITED(self.status())
        }
    }

    /// Return if we exited because of a signal. Never happens on Windows.
    pub fn signal_exited(&self) -> bool {
        #[cfg(windows)]
        {
            false
        }
        #[cfg(not(windows))]
        {
            WIFSIGNALED(self.status())
        }
    }

    pub fn stop_signal(&self) -> libc::c_int {
        assert!(self.stopped(), "Process is not signal stopped");
        #[cfg(windows)]
        {
            unreachable!("Windows processes cannot be stopped")
        }
        #[cfg(not(windows))]
        {
            WSTOPSIG(self.status())
        }
    }

    /// Return the signal code, given that we signal exited.
    pub fn signal_code(&self) -> libc::c_int {
        assert!(self.signal_exited(), "Process is not signal exited");
        #[cfg(windows)]
        {
            unreachable!("Windows processes cannot be signal-exited")
        }
        #[cfg(not(windows))]
        {
            WTERMSIG(self.status())
        }
    }

    /// Return the exit code, given that we normal exited.
    #[cfg(not(windows))]
    pub fn exit_code(&self) -> u8 {
        assert!(self.normal_exited(), "Process is not normal exited");
        u8::try_from(WEXITSTATUS(self.status())).unwrap()
    }

    /// Return the exit code, given that we normal exited.
    ///
    /// Windows exit codes are 32-bit; this returns the full value (0xC000013A for a Ctrl-C
    /// termination, for example). It is only ever called after `normal_exited()`, which holds for
    /// every status that carries an exit code.
    #[cfg(windows)]
    pub fn exit_code(&self) -> u32 {
        assert!(self.normal_exited(), "Process is not normal exited");
        match self.raw_exit {
            Some(code) => code,
            None => (self.status() >> 8) as u32,
        }
    }

    /// Return if this status represents success.
    pub fn is_success(&self) -> bool {
        self.normal_exited() && self.exit_code() as i32 == EXIT_SUCCESS
    }

    /// Return the value appropriate to populate $status.
    pub fn status_value(&self) -> i32 {
        if self.signal_exited() {
            128 + self.signal_code()
        } else if self.normal_exited() {
            // STATUS_UNIX_COMPAT: on Windows `$status` is the low byte of the 32-bit exit code,
            // like `cmd.exe`'s `%ERRORLEVEL%` and like MSYS2 shells wrapping native children.
            // A full 32-bit value (0xC000013A for Ctrl-C, `-1` from a program returning
            // TOO_MANY_ERRORS) otherwise leaks into `$status` and breaks every test and
            // function that compares it against a small number - `contains $status 0 141` in
            // the stock prompt is one example. The raw value stays available through
            // `exit_code()`.
            {
                #[cfg(windows)]
                {
                    let code = self.exit_code();
                    if code == NTSTATUS_CONTROL_C_EXIT {
                        return 128 + SIGINT;
                    }
                    // Windows keeps the low byte in `$?` (cmd.exe semantics, and what MSYS2 does
                    // for its own children). The full 32-bit value is still what `exit_code()`
                    // hands out; this only shapes `$status`.
                    code as u8 as i32
                }
                #[cfg(not(windows))]
                {
                    self.exit_code() as i32
                }
            }
        } else if self.stopped() {
            128 + self.stop_signal()
        } else {
            panic!("Unsupported status value")
        }
    }
}

/// A structure representing a "process" internal to fish. This is backed by a pthread instead of a
/// separate process.
pub struct InternalProc {
    /// An identifier for internal processes.
    /// This is used for logging purposes only.
    internal_proc_id: u64,

    /// If the process has exited, its status code.
    /// Note the presence of a ProcStatus (even if empty) indicates that this process
    /// has exited.
    status: OnceLock<ProcStatus>,
}

impl InternalProc {
    pub fn new() -> Self {
        static NEXT_PROC_ID: AtomicU64 = AtomicU64::new(0);
        Self {
            internal_proc_id: NEXT_PROC_ID.fetch_add(1, Ordering::SeqCst),
            status: OnceLock::new(),
        }
    }

    /// Return if this process has exited.
    pub fn exited(&self) -> bool {
        self.status.get().is_some()
    }

    /// Mark this process as having exited with the given `status`.
    pub fn mark_exited(&self, status: ProcStatus) {
        self.status.set(status).expect("Status already set");
        topic_monitor::principal().post(Topic::InternalExit);
        flog!(
            proc_internal_proc,
            "Internal proc",
            self.internal_proc_id,
            "exited with status",
            status.status_value()
        );
    }

    pub fn get_status(&self) -> ProcStatus {
        *self.status.get().expect("Process has not exited")
    }

    pub fn get_id(&self) -> u64 {
        self.internal_proc_id
    }
}

/// The type of a raw process ID (`libc::pid_t` on Unix).
#[cfg(windows)]
pub type PidT = i32;
#[cfg(not(windows))]
pub type PidT = libc::pid_t;

/// On Unix this aliases `nix`'s `Pid`; on Windows, where there is no `nix`, it is a local
/// wrapper of the same shape (a non-zero `i32` process ID).
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
pub struct NullablePid(pub i32);
#[cfg(windows)]
impl NullablePid {
    pub fn from_raw(pid: i32) -> Self {
        NullablePid(pid)
    }
    pub fn as_raw(&self) -> i32 {
        self.0
    }
}

/// A type-safe equivalent to [`libc::pid_t`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialOrd, PartialEq, Hash)]
pub struct Pid(NonZeroU32);

impl Pid {
    #[inline(always)]
    pub fn new(pid: i32) -> Self {
        Self(
            u32::try_from(pid)
                .ok()
                .and_then(NonZeroU32::new)
                .expect("PID must be greater than zero"),
        )
    }
    #[inline(always)]
    pub fn get(&self) -> i32 {
        self.0.get() as i32
    }
    #[inline(always)]
    pub fn as_pid_t(&self) -> PidT {
        #[allow(clippy::useless_conversion)]
        self.get().into()
    }

    #[inline(always)]
    pub fn as_nullable_pid(&self) -> NullablePid {
        NullablePid::from_raw(self.as_pid_t())
    }

    #[inline(always)]
    // The nix Pid type does not guarantee non-zero values.
    // It is safe to use this on the result of nix's getpid, since getpid does not fail, and the ID
    // of the calling process is never 0.
    pub fn from_nullable_pid_unchecked(pid: NullablePid) -> Self {
        Self::new(pid.as_raw())
    }
}

impl std::fmt::Display for Pid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.get(), f)
    }
}

impl ToWString for Pid {
    fn to_wstring(&self) -> WString {
        self.get().to_wstring()
    }
}

impl fish_printf::ToArg<'static> for Pid {
    fn to_arg(self) -> fish_printf::Arg<'static> {
        self.get().to_arg()
    }
}

/// A structure representing a single fish process. Contains variables for tracking process state
/// and the process argument list. Actually, a fish process can be either a regular external
/// process, an internal builtin which may or may not spawn a fake IO process during execution, a
/// shellscript function or a block of commands to be evaluated by calling eval. Lastly, this
/// process can be the result of an exec command. The role of this process_t is determined by the
/// type field, which can be one of process_type_t::external, process_type_t::builtin,
/// process_type_t::function, process_type_t::exec.
///
/// The process_t contains information on how the process should be started, such as command name
/// and arguments, as well as runtime information on the status of the actual physical process which
/// represents it. Shellscript functions, builtins and blocks of code may all need to spawn an
/// external process that handles the piping and redirecting of IO for them.
///
/// If the process is of type [`ProcessType::External`] or [`ProcessType::Exec`], `argv` is the argument
/// array and `actual_cmd` is the absolute path of the command to execute.
///
/// If the process is of type [`ProcessType::Builtin`], `argv` is the argument vector, and `argv[0]` is
/// the name of the builtin command.
///
/// If the process is of type [`ProcessType::Function`], `argv` is the argument vector, and `argv[0]` is
/// the name of the shellscript function.
#[derive(Default)]
pub struct Process {
    /// Note whether we are the first and/or last in the job
    pub is_first_in_job: bool,
    pub is_last_in_job: bool,

    /// Type of process.
    pub typ: ProcessType,

    /// The expanded variable assignments for this process, as specified by the `a=b cmd` syntax.
    pub variable_assignments: Vec<ConcreteAssignment>,

    /// Actual command to pass to exec in case of ProcessType::External or ProcessType::Exec.
    pub actual_cmd: WString,

    /// Generation counts for reaping.
    pub gens: Cell<GenerationsList>,

    /// Process ID or `None` where not available.
    pub pid: OnceLock<Pid>,

    /// If we are an "internal process," that process.
    pub internal_proc: RefCell<Option<Arc<InternalProc>>>,

    /// File descriptor that pipe output should bind to.
    pub pipe_write_fd: RawFd,

    /// True if process has completed.
    pub completed: RelaxedAtomicBool,

    /// True if process has stopped.
    pub stopped: RelaxedAtomicBool,

    /// If set, this process is (or will become) the pgroup leader.
    /// This is only meaningful for external processes.
    pub leads_pgrp: bool,

    /// Whether we have generated a proc_exit event.
    pub posted_proc_exit: RelaxedAtomicBool,

    /// Reported status value.
    pub status: Cell<ProcStatus>,

    pub last_times: Cell<ProcTimes>,

    argv: Vec<WString>,
    proc_redirection_specs: RedirectionSpecList,

    // The wait handle. This is constructed lazily, and cached.
    // This may be null.
    wait_handle: RefCell<Option<WaitHandleRef>>,
}

#[derive(Default, Clone, Copy)]
pub struct ProcTimes {
    /// Last time of cpu time check, in seconds (per timef).
    pub time: Timepoint,
    /// Number of jiffies spent in process at last cpu time check.
    pub jiffies: ClockTicks,
}

pub struct ConcreteAssignment {
    pub variable_name: WString,
    pub values: Vec<WString>,
}

impl ConcreteAssignment {
    pub fn new(variable_name: WString, values: Vec<WString>) -> Self {
        Self {
            variable_name,
            values,
        }
    }
}

impl Process {
    pub fn new() -> Self {
        Default::default()
    }

    /// Retrieves the associated [`libc::pid_t`], `None` if unset.
    #[inline(always)]
    pub fn pid(&self) -> Option<Pid> {
        self.pid.get().copied()
    }

    #[inline(always)]
    pub fn has_pid(&self) -> bool {
        self.pid().is_some()
    }

    /// Sets the process' pid. Panics if a pid has already been set.
    pub fn set_pid(&self, pid: Pid) {
        self.pid
            .set(pid)
            .expect("Process::set_pid() called more than once!");
    }

    /// Sets `argv`.
    pub fn set_argv(&mut self, argv: Vec<WString>) {
        self.argv = argv;
    }

    /// Returns `argv`.
    pub fn argv(&self) -> &Vec<WString> {
        &self.argv
    }

    /// Returns `argv[0]`.
    pub fn argv0(&self) -> Option<&wstr> {
        self.argv.first().map(|s| s.as_utfstr())
    }

    /// Returns the status.
    #[inline]
    pub fn status(&self) -> ProcStatus {
        self.status.get()
    }

    /// Redirection list getter and setter.
    pub fn redirection_specs(&self) -> &RedirectionSpecList {
        &self.proc_redirection_specs
    }
    pub fn redirection_specs_mut(&mut self) -> &mut RedirectionSpecList {
        &mut self.proc_redirection_specs
    }
    pub fn set_redirection_specs(&mut self, specs: RedirectionSpecList) {
        self.proc_redirection_specs = specs;
    }

    /// Store the current topic generations. That is, right before the process is launched, record
    /// the generations of all topics; then we can tell which generation values have changed after
    /// launch. This helps us avoid spurious waitpid calls.
    pub fn check_generations_before_launch(&self) {
        self.gens
            .set(topic_monitor::principal().current_generations());
    }

    /// Mark that this process was part of a pipeline which was aborted.
    /// The process was never successfully launched; give it a status of EXIT_FAILURE.
    pub fn mark_aborted_before_launch(&self) {
        self.completed.store(true);
        // The status may have already been set to e.g. STATUS_NOT_EXECUTABLE.
        // Only stomp a successful status.
        if self.status().is_success() {
            self.status
                .set(ProcStatus::from_exit_code(libc::EXIT_FAILURE));
        }
    }

    /// Return whether this process type is internal (block, function, or builtin).
    pub fn is_internal(&self) -> bool {
        match self.typ {
            ProcessType::Builtin | ProcessType::Function { .. } | ProcessType::BlockNode(_) => true,
            ProcessType::External | ProcessType::Exec => false,
        }
    }

    /// Return if we match various types.
    pub fn is_builtin(&self) -> bool {
        matches!(self.typ, ProcessType::Builtin)
    }
    pub fn is_function(&self) -> bool {
        matches!(self.typ, ProcessType::Function { .. })
    }
    pub fn is_block_node(&self) -> bool {
        matches!(self.typ, ProcessType::BlockNode(_))
    }
    pub fn is_external(&self) -> bool {
        matches!(self.typ, ProcessType::External)
    }
    pub fn is_exec(&self) -> bool {
        matches!(self.typ, ProcessType::Exec)
    }

    /// Return the wait handle for the process, if it exists.
    pub fn wait_handle(&self) -> Option<WaitHandleRef> {
        self.wait_handle.borrow().clone()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load()
    }

    pub fn is_completed(&self) -> bool {
        self.completed.load()
    }

    /// Create a wait handle for the process.
    /// As a process does not know its job ID, we pass it in.
    /// Note this will return null if the process is not waitable (has no pid).
    pub fn make_wait_handle(&self, jid: InternalJobId) -> Option<WaitHandleRef> {
        let pid = self.pid()?;
        if self.wait_handle.borrow().is_none() {
            self.wait_handle.replace(Some(WaitHandle::new(
                pid,
                jid,
                wbasename(&self.actual_cmd.clone()).to_owned(),
            )));
        }
        self.wait_handle()
    }
}

/// A set of jobs properties. These are immutable: they do not change for the lifetime of the
/// job.
#[derive(Default, Clone, Copy)]
pub struct JobProperties {
    /// Whether the specified job is a part of a subshell, event handler or some other form of
    /// special job that should not be reported.
    pub skip_notification: bool,

    /// Whether the job had the background ampersand when constructed, e.g. /bin/echo foo &
    /// Note that a job may move between foreground and background; this just describes what the
    /// initial state should be.
    pub initial_background: bool,

    /// Whether this job was created as part of an event handler.
    pub from_event_handler: bool,
}

/// Flags associated with the job.
#[derive(Default)]
pub struct JobFlags {
    /// Whether the specified job is completely constructed: every process in the job has been
    /// forked, etc.
    pub constructed: bool,

    /// Whether the user has been notified that this job is stopped (if it is).
    pub notified_of_stop: bool,

    /// Whether the exit status should be negated. This flag can only be set by the not builtin.
    /// Two "not" prefixes on a single job cancel each other out.
    pub negate: bool,

    /// This job is disowned, and should be removed from the active jobs list.
    pub disown_requested: bool,

    // Indicates that we are the "group root." Any other jobs using this tree are nested.
    pub is_group_root: bool,
}

/// The non user-visible, never-recycled job ID.
/// Every job has a unique positive value for this.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct InternalJobId(u64);

/// A struct representing a job. A job is a pipeline of one or more processes.
#[derive(Default)]
pub struct Job {
    /// Set of immutable job properties.
    properties: JobProperties,

    /// The original command which led to the creation of this job. It is used for displaying
    /// messages about job status on the terminal.
    command_str: WString,

    /// All the processes in this job.
    pub processes: Box<[Process]>,

    // The group containing this job.
    // This is never cleared.
    pub group: Option<JobGroupRef>,

    /// A non-user-visible, never-recycled job ID.
    pub internal_job_id: InternalJobId,

    /// Flags associated with the job.
    pub job_flags: RefCell<JobFlags>,
}

impl Job {
    pub fn new(properties: JobProperties, command_str: WString) -> Self {
        static NEXT_INTERNAL_JOB_ID: AtomicU64 = AtomicU64::new(1);
        Job {
            properties,
            command_str,
            internal_job_id: InternalJobId(NEXT_INTERNAL_JOB_ID.fetch_add(1, Ordering::Relaxed)),
            ..Default::default()
        }
    }

    pub fn group(&self) -> &JobGroup {
        self.group.as_ref().unwrap()
    }

    /// Returns the command.
    pub fn command(&self) -> &wstr {
        &self.command_str
    }

    /// Borrow the job's process list.
    pub fn processes(&self) -> &[Process] {
        &self.processes
    }

    /// Get the mutable list of processes.
    pub fn processes_mut(&mut self) -> &mut Box<[Process]> {
        &mut self.processes
    }

    /// A read-only view of external processes running in the job's process list.
    ///
    /// Equivalent to `processes().iter().filter(|p| p.pid.is_some())`.
    #[inline(always)]
    pub fn external_procs(&self) -> impl Iterator<Item = &Process> {
        self.processes.iter().filter(|p| p.has_pid())
    }

    /// Return whether it is OK to reap a given process. Sometimes we want to defer reaping a
    /// process if it is the group leader and the job is not yet constructed, because then we might
    /// also reap the process group and then we cannot add new processes to the group.
    pub fn can_reap(&self, p: &Process) -> bool {
        !(
            // Can't reap twice.
            p.is_completed() ||
            // Can't reap the group leader in an under-construction job.
            (!self.is_constructed() && self.pgid() == p.pid())
        )
    }

    /// Returns a truncated version of the job string. Used when a message has already been emitted
    /// containing the full job string and job ID, but using the job ID alone would be confusing
    /// due to reuse of freed job ids. Prevents overloading the debug comments with the full,
    /// untruncated job string when we don't care what the job is, only which of the currently
    /// running jobs it is.
    pub fn preview(&self) -> WString {
        if self.processes().is_empty() {
            return L!("").to_owned();
        }
        // Note argv0 may be empty in e.g. a block process.
        let procs = self.processes();
        let result = procs.first().unwrap().argv0().unwrap_or(L!("null"));
        result.to_owned() + L!("...")
    }

    /// Return our pgid, or none if we don't have one, or are internal to fish
    /// This never returns fish's own pgroup.
    pub fn pgid(&self) -> Option<Pid> {
        self.group().pgid()
    }

    /// Return the pid of the last external process in the job.
    /// This may be none if the job consists of just internal fish functions or builtins.
    /// This will never be fish's own pid.
    pub fn last_pid(&self) -> Option<Pid> {
        self.external_procs().last().and_then(|proc| proc.pid())
    }

    /// The id of this job.
    /// This is user-visible, is recycled, and may be -1.
    pub fn job_id(&self) -> MaybeJobId {
        self.group().job_id
    }

    /// Access the job flags.
    pub fn flags(&self) -> Ref<'_, JobFlags> {
        self.job_flags.borrow()
    }

    /// Access mutable job flags.
    pub fn flags_mut(&self) -> RefMut<'_, JobFlags> {
        self.job_flags.borrow_mut()
    }

    /// Return if we want job control.
    pub fn wants_job_control(&self) -> bool {
        self.group().wants_job_control()
    }

    pub fn entitled_to_terminal(&self) -> bool {
        self.group().is_foreground() && self.processes().iter().any(|p| !p.is_internal())
    }

    /// Return whether this job is initially going to run in the background, because & was
    /// specified.
    pub fn is_initially_background(&self) -> bool {
        self.properties.initial_background
    }

    /// Mark this job as constructed. The job must not have previously been marked as constructed.
    pub fn mark_constructed(&self) {
        assert!(!self.is_constructed(), "Job was already constructed");
        self.flags_mut().constructed = true;
    }

    /// Return whether we have internal or external procs, respectively.
    /// Internal procs are builtins, blocks, and functions.
    /// External procs include exec and external.
    pub fn has_external_proc(&self) -> bool {
        self.processes().iter().any(|p| !p.is_internal())
    }

    /// Return whether this job, when run, will want a job ID.
    /// Jobs that are only a single internal block do not get a job ID.
    pub fn wants_job_id(&self) -> bool {
        self.processes().len() > 1
            || !self.processes()[0].is_internal()
            || self.is_initially_background()
    }

    // Helper functions to check presence of flags on instances of jobs
    /// The job has been fully constructed, i.e. all its member processes have been launched
    pub fn is_constructed(&self) -> bool {
        self.flags().constructed
    }
    /// The job is complete, i.e. all its member processes have been reaped
    /// Return true if all processes in the job have completed.
    pub fn is_completed(&self) -> bool {
        assert!(!self.processes().is_empty());
        self.processes().iter().all(|p| p.is_completed())
    }
    /// The job is in a stopped state
    /// Return true if all processes in the job are stopped or completed, and there is at least one
    /// stopped process.
    pub fn is_stopped(&self) -> bool {
        let mut has_stopped = false;
        for p in self.processes().iter() {
            if !p.is_completed() && !p.is_stopped() {
                return false;
            }
            has_stopped |= p.is_stopped();
        }
        has_stopped
    }
    /// The job is OK to be externally visible, e.g. to the user via `jobs`
    pub fn is_visible(&self) -> bool {
        !self.is_completed() && self.is_constructed() && !self.flags().disown_requested
    }
    pub fn skip_notification(&self) -> bool {
        self.properties.skip_notification
    }
    #[allow(clippy::wrong_self_convention)]
    pub fn from_event_handler(&self) -> bool {
        self.properties.from_event_handler
    }

    /// Return whether this job's group is in the foreground.
    pub fn is_foreground(&self) -> bool {
        self.group().is_foreground()
    }

    /// Return whether we should post job_exit events.
    pub fn posts_job_exit_events(&self) -> bool {
        // Only report root job exits.
        // For example in `ls | begin ; cat ; end` we don't need to report the cat sub-job.
        if !self.flags().is_group_root {
            return false;
        }

        // Only jobs with external processes post job_exit events.
        self.has_external_proc()
    }

    /// Run ourselves. Returning once we complete or stop.
    pub fn continue_job(&self, parser: &mut Parser, block_io: Option<&IoChain>) {
        flogf!(
            proc_job_run,
            "Run job %d (%s), %s, %s",
            self.job_id(),
            self.command(),
            if self.is_completed() {
                "COMPLETED"
            } else {
                "UNCOMPLETED"
            },
            if parser.scope().is_interactive {
                "INTERACTIVE"
            } else {
                "NON-INTERACTIVE"
            }
        );

        // Wait for the status of our own job to change.
        while !fish_is_unwinding_for_exit() && !self.is_stopped() && !self.is_completed() {
            process_mark_finished_children(parser, /*block_ok=*/ true, block_io);
        }
        if self.is_completed() {
            // Set $status only if we are in the foreground and the last process in the job has
            // finished.
            let procs = self.processes();
            let p = procs.last().unwrap();
            if p.status().normal_exited() || p.status().signal_exited() {
                if let Some(statuses) = self.statuses() {
                    parser.set_last_statuses(statuses);
                    parser.libdata_mut().status_count += 1;
                }
            }
        }
    }

    /// Prepare to resume a stopped job by sending SIGCONT and clearing the stopped flag.
    /// Return true on success, false if we failed to send the signal.
    pub fn resume(&self) -> bool {
        self.flags_mut().notified_of_stop = false;
        // SIGCONT == 18 in the signal table used on Windows.
        #[cfg(windows)]
        let cont_signal = Signal::new(18);
        #[cfg(not(windows))]
        let cont_signal = Signal::SIGCONT;
        if !self.signal(cont_signal) {
            flogf!(
                proc_pgroup,
                "Failed to send SIGCONT to procs in job %s",
                self.command()
            );
            return false;
        }

        // Reset the status of each process instance
        for p in self.processes.iter() {
            p.stopped.store(false);
        }
        true
    }

    /// Send the specified signal to all processes in this job.
    /// Return true on success, false on failure.
    #[cfg(windows)]
    pub fn signal(&self, signal: Signal) -> bool {
        // There are no process groups and no `killpg` on Windows. All that fish itself ever sends
        // is SIGCONT/SIGHUP/SIGKILL during job control, none of which map onto anything here.
        // SIGKILL does have a natural mapping (terminate every process), so keep that one.
        // Whole-job termination will go through a Job Object once external processes can be
        // launched (see doc_internal/windows-port.md section 4).
        // SIGKILL == 9 in the signal table used on Windows (crate::signal).
        if signal.code() != 9 {
            return true;
        }
        // Kill the whole tree through the Job Object when there is one, then any stragglers.
        let mut ok = true;
        if let Some(job) = self.group().native_job() {
            ok &= job.terminate(1).is_ok();
        }
        for p in self.external_procs() {
            if let Some(pid) = p.pid()
                && let Some(child) = take_native_child(pid)
            {
                ok &= child.terminate(1).is_ok();
            }
        }
        ok
    }

    /// Send the specified signal to all processes in this job.
    /// Return true on success, false on failure.
    #[cfg(not(windows))]
    pub fn signal(&self, signal: Signal) -> bool {
        let pgid = self.group().pgid();
        self.signal_impl(signal, pgid)
    }

    /// The platform-specific part of [`Job::signal`].
    #[cfg(not(windows))]
    fn signal_impl(&self, signal: Signal, pgid: Option<Pid>) -> bool {
        if let Some(pgid) = pgid {
            if let Err(err) = killpg(pgid.as_nullable_pid(), signal) {
                perror_nix(&format!("killpg({pgid}, {})", signal.as_str()), err);
                return false;
            }
        } else {
            // This job lives in fish's pgroup and we need to signal procs individually.
            for p in self.external_procs() {
                if !p.is_completed() && kill(p.pid().unwrap().as_nullable_pid(), signal).is_err() {
                    return false;
                }
            }
        }
        true
    }

    /// Returns the statuses for this job.
    pub fn statuses(&self) -> Option<Statuses> {
        let mut st = Statuses::default();
        let mut has_status = false;
        let mut laststatus = 0;
        st.pipestatus.resize(self.processes().len(), 0);
        for (i, p) in self.processes().iter().enumerate() {
            let status = p.status();
            if status.is_empty() {
                // Corner case for if a variable assignment is part of a pipeline.
                // e.g. `false | set foo bar | true` will push 1 in the second spot,
                // for a complete pipestatus of `1 1 0`.
                st.pipestatus[i] = laststatus;
                continue;
            }
            if status.signal_exited() {
                st.kill_signal = Some(RawSignal::new(status.signal_code()));
            }
            laststatus = status.status_value();
            has_status = true;
            st.pipestatus[i] = status.status_value();
        }
        if !has_status {
            return None;
        }
        st.status = if self.flags().negate {
            if laststatus == 0 { 1 } else { 0 }
        } else {
            laststatus
        };
        Some(st)
    }
}

/// Whether this shell is attached to a tty.
pub fn is_interactive_session() -> bool {
    IS_INTERACTIVE_SESSION.load()
}
pub fn set_interactive_session(flag: bool) {
    IS_INTERACTIVE_SESSION.store(flag);
}
static IS_INTERACTIVE_SESSION: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// Whether we are a login shell.
pub fn get_login() -> bool {
    IS_LOGIN.load()
}
pub fn mark_login() {
    IS_LOGIN.store(true);
}
static IS_LOGIN: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// If this flag is set, fish will never fork or run execve. It is used to put fish into a syntax
/// verifier mode where fish tries to validate the syntax of a file but doesn't actually do
/// anything.
pub fn no_exec() -> bool {
    IS_NO_EXEC.load()
}
pub fn mark_no_exec() {
    IS_NO_EXEC.store(true);
}
static IS_NO_EXEC: RelaxedAtomicBool = RelaxedAtomicBool::new(false);

/// The current job control mode.
///
/// Must be one of job_control_t::all, job_control_t::interactive and job_control_t::none.
pub fn get_job_control_mode() -> JobControl {
    unsafe { std::mem::transmute(JOB_CONTROL_MODE.load(Ordering::Relaxed)) }
}
pub fn set_job_control_mode(mode: JobControl) {
    JOB_CONTROL_MODE.store(mode as u8, Ordering::Relaxed);

    // HACK: when fish (or any shell) launches a job with job control, it will put the job into its
    // own pgroup and call tcsetpgrp() to allow that pgroup to own the terminal (making fish a
    // background process). When the job finishes, fish will try to reclaim the terminal via
    // tcsetpgrp(), but as fish is now a background process it will receive SIGTTOU and stop! Ensure
    // that doesn't happen by ignoring SIGTTOU.
    // Note that if we become interactive, we also ignore SIGTTOU.
    if mode == JobControl::All {
        unsafe {
            libc::signal(SIGTTOU, SIG_IGN);
        }
    }
}
static JOB_CONTROL_MODE: AtomicU8 = AtomicU8::new(JobControl::Interactive as u8);

/// Notify the user about stopped or terminated jobs, and delete completed jobs from the job list.
/// If `interactive` is set, allow removing interactive jobs; otherwise skip them.
/// Return whether text was printed to stdout.
pub fn job_reap(parser: &mut Parser, interactive: bool, block_io: Option<&IoChain>) -> bool {
    // Early out for the common case that there are no jobs.
    if parser.jobs().is_empty() {
        return false;
    }

    process_mark_finished_children(parser, /*block_ok=*/ false, block_io);
    process_clean_after_marking(parser, interactive)
}

/// Return the list of background jobs which we should warn the user about, if the user attempts to
/// exit. An empty result (common) means no such jobs.
pub fn jobs_requiring_warning_on_exit(parser: &Parser) -> Vec<Rc<Job>> {
    let mut result = vec![];
    for job in parser.jobs() {
        if !job.is_foreground() && job.is_constructed() && !job.is_completed() {
            result.push(job.clone());
        }
    }
    result
}

/// Print the exit warning for the given jobs, which should have been obtained via
/// jobs_requiring_warning_on_exit().
pub fn print_exit_warning_for_jobs(jobs: &[Rc<Job>]) {
    printf!("%s\n", wgettext!("There are still jobs active:"));
    printf!("\n   PID  %s\n", wgettext!("Command"));
    for j in jobs {
        // Unwrap safety: we can't have a background job that doesn't have an external process and
        // external processes always have a pid set.
        printf!(
            "%6d  %s\n",
            j.external_procs().next().and_then(|p| p.pid()).unwrap(),
            j.command()
        );
    }
    printf!(
        "\n%s\n",
        wgettext!("A second attempt to exit will terminate them."),
    );
    printf!(
        "%s\n",
        wgettext!("Use 'disown PID' to remove jobs from the list without terminating them."),
    );
    reader_schedule_prompt_repaint();
}

/// Use the procfs filesystem to look up how many jiffies of cpu time was used by a given pid. This
/// function is only available on systems with the procfs file entry 'stat', i.e. Linux.
pub fn proc_get_jiffies(inpid: Pid) -> ClockTicks {
    if !*HAVE_PROC_STAT {
        return 0;
    }

    let filename = format!("/proc/{}/stat", inpid);
    let Ok(buf) = fs::read(filename) else {
        return 0;
    };

    let mut timesstrs = buf.split(|c| *c == b' ').skip(13);
    let mut sum = 0;
    for _ in 0..4 {
        let Some(timestr) = timesstrs.next() else {
            return 0;
        };
        let Ok(timestr) = std::str::from_utf8(timestr) else {
            return 0;
        };
        let Ok(time) = str::parse::<u64>(timestr) else {
            return 0;
        };
        sum += time;
    }
    sum
}

/// Update process time usage for all processes by calling the proc_get_jiffies function for every
/// process of every job.
pub fn proc_update_jiffies(parser: &mut Parser) {
    for job in parser.jobs() {
        for p in job.external_procs() {
            p.last_times.replace(ProcTimes {
                time: timef(),
                jiffies: proc_get_jiffies(p.pid().unwrap()),
            });
        }
    }
}

/// Initializations.
pub fn proc_init() {
    signal_set_handlers_once(false);
}

/// Set the status of `proc` to `status`.
fn handle_child_status(job: &Job, proc: &Process, status: ProcStatus) {
    proc.status.set(status);
    if status.stopped() {
        proc.stopped.store(true);
    } else if status.continued() {
        proc.stopped.store(false);
    } else {
        proc.completed.store(true);
    }

    // If the child was killed by SIGINT or SIGQUIT, then cancel the entire group if interactive. If
    // not interactive, we have historically re-sent the signal to ourselves; however don't do that
    // if the signal is trapped (#6649).
    // Note the asymmetry: if the fish process gets SIGINT we will run SIGINT handlers. If a child
    // process gets SIGINT we do not run SIGINT handlers; we just don't exit. This should be
    // rationalized.
    if status.signal_exited() {
        let sig = status.signal_code();
        if [SIGINT, SIGQUIT].contains(&sig) {
            if is_interactive_session() {
                // Mark the job group as cancelled.
                job.group().cancel_with_signal(RawSignal::new(sig));
            } else if !event::is_signal_observed(sig) {
                // Deliver the SIGINT or SIGQUIT signal to ourself since we're not interactive.
                // Windows has no signals to re-deliver.
                #[cfg(not(windows))]
                {
                    let act = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty())
                        .into();

                    unsafe {
                        libc::sigaction(sig, &act, std::ptr::null_mut());
                        libc::kill(libc::getpid(), sig);
                    }
                }
                #[cfg(windows)]
                let _ = sig;
            }
        }
    }
}

/// Wait for any process finishing, or receipt of a signal.
pub fn proc_wait_any(parser: &mut Parser) {
    process_mark_finished_children(parser, /*block_ok=*/ true, /*block_io=*/ None);
    let is_interactive = parser.scope().is_interactive;
    process_clean_after_marking(parser, is_interactive);
}

/// Send SIGHUP to the list `jobs`, excepting those which are in fish's pgroup.
#[cfg(windows)]
pub fn hup_jobs(jobs: &[Rc<Job>]) {
    // Windows has no process groups and no SIGHUP. Jobs are not defined away here; terminating
    // them is left to the Job Object based implementation (doc_internal/windows-port.md §4).
    let _ = jobs;
}

/// Send SIGHUP to the list `jobs`, excepting those which are in fish's pgroup.
#[cfg(not(windows))]
pub fn hup_jobs(jobs: &[Rc<Job>]) {
    let fish_pgrp = getpgrp();
    let mut kill_list = Vec::new();
    for j in jobs {
        let Some(pgid) = j.pgid() else { continue };
        if pgid.as_nullable_pid() != fish_pgrp && !j.is_completed() {
            j.signal(Signal::SIGHUP);
            if j.is_stopped() {
                j.signal(Signal::SIGCONT);
            }

            // For most applications, the above alone is sufficient for the suspended process to
            // exit. But for TUI applications attached to the tty, when we SIGCONT them they might
            // immediately try to re-attach to the tty and end up immediately back in a stopped
            // state! In this case, when the shell exits and gives up control of the tty, the kernel
            // tty driver typically sends SIGHUP + SIGCONT on its own, and with the shell no longer
            // in control of the tty, the child process won't receive SIGTTOU this time around and
            // can properly handle the SIGHUP and exit.
            // Anyway, the fun part of all this is that WSLv1 doesn't do any of this and stopped
            // backgrounded child processes that want tty access will remain stopped with SIGTTOU
            // indefinitely.
            if is_windows_subsystem_for_linux(WSL::V1) {
                kill_list.push(j);
            }
        }
    }

    if !kill_list.is_empty() {
        // Sleep once for all child processes to give them a chance to handle SIGHUP if they can
        // handle SIGHUP+SIGCONT without running into SIGTTOU.
        std::thread::sleep(std::time::Duration::from_millis(50));
        for j in kill_list.drain(..) {
            j.signal(Signal::SIGKILL);
        }
    }
}

/// Add a job to the list of PIDs/PGIDs we wait on even though they are not associated with any
/// jobs. Used to avoid zombie processes after disown.
pub fn add_disowned_job(j: &Job) {
    let mut disowned_pids = DISOWNED_PIDS.lock().unwrap();
    for process in j.external_procs() {
        disowned_pids.push(process.pid().unwrap());
    }
}

// Reap any pids in our disowned list that have exited. This is used to avoid zombies.
#[cfg(not(windows))]
fn reap_disowned_pids() {
    let mut disowned_pids = DISOWNED_PIDS.lock().unwrap();
    // Remove the pid/pgid if it has exited or an error occurs (presumably ECHILD because the child does not exist).
    disowned_pids.retain(
        |pid| match waitpid(pid.as_nullable_pid(), Some(WaitPidFlag::WNOHANG)) {
            Ok(wait_status) => match wait_status {
                WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _) => {
                    flogf!(proc_reap_external, "Reaped disowned PID or PGID %d", pid);
                    false
                }
                _ => true,
            },
            Err(_) => false,
        },
    );
}

/// Windows has no zombies to reap (it does not have the waitpid()/ECHILD model); the list is
/// simply kept for bookkeeping until fish exits.
/// TODO(windows-port): reap via `WaitForSingleObject` on the child handles.
#[cfg(windows)]
fn reap_disowned_pids() {}

/// Native child processes launched on Windows, keyed by pid.
///
/// Windows has no `waitpid`, and fish only keeps the pid in [`Process`], so the process handle used
/// for polling the exit code lives here. Entries are removed once the child is reaped.
#[cfg(windows)]
static NATIVE_CHILDREN: Mutex<Vec<(Pid, fish_sys::windows::Child)>> = Mutex::new(Vec::new());

/// Record a natively spawned child so that it can be reaped later.
#[cfg(windows)]
pub fn register_native_child(pid: Pid, child: fish_sys::windows::Child) {
    NATIVE_CHILDREN.lock().unwrap().push((pid, child));
}

/// Return the exit code of a registered child if it has exited, without removing it.
#[cfg(windows)]
fn native_child_exit_code(pid: Pid) -> Option<Option<u32>> {
    let children = NATIVE_CHILDREN.lock().unwrap();
    let (_, child) = children.iter().find(|(p, _)| *p == pid)?;
    Some(child.try_exit_code())
}

/// Wait up to `timeout_ms` for any registered child to exit. Returns true if one did.
#[cfg(windows)]
fn native_child_signalled(timeout_ms: u32) -> bool {
    let handle = {
        let children = NATIVE_CHILDREN.lock().unwrap();
        children.first().map(|(_, child)| child.handle())
    };
    let Some(handle) = handle else {
        return false;
    };
    fish_sys::windows::wait_handle(handle, timeout_ms) == Some(0)
}

/// Remove a child from the registry, returning it if present.
#[cfg(windows)]
fn take_native_child(pid: Pid) -> Option<fish_sys::windows::Child> {
    let mut children = NATIVE_CHILDREN.lock().unwrap();
    let idx = children.iter().position(|(p, _)| *p == pid)?;
    Some(children.remove(idx).1)
}

/// A list of pids that have been disowned. They are kept around until either they exit or
/// we exit. Poll these from time-to-time to prevent zombie processes from happening (#5342).
static DISOWNED_PIDS: Mutex<Vec<Pid>> = Mutex::new(Vec::new());

/// See if any reapable processes have exited, and mark them accordingly.
/// \param block_ok if no reapable processes have exited, block until one is (or until we receive a
/// signal).
fn process_mark_finished_children(
    parser: &mut Parser,
    block_ok: bool,
    #[cfg_attr(windows, allow(unused_variables))] block_io: Option<&IoChain>,
) {
    // Get the exit and signal generations of all reapable processes.
    // The exit generation tells us if we have an exit; the signal generation allows for detecting
    // SIGHUP and SIGINT.
    // Go through each process and figure out if and how it wants to be reaped.
    let mut reapgens = GenerationsList::invalid();
    for j in parser.jobs() {
        for proc in j.processes().iter() {
            if !j.can_reap(proc) {
                continue;
            }

            let procgens = proc.gens.get();
            if proc.has_pid() {
                // Reaps with a pid.
                reapgens.sigchld = reapgens.sigchld.min(procgens.sigchld);
                reapgens.sighupintterm = reapgens.sighupintterm.min(procgens.sighupintterm);
            }
            if proc.internal_proc.borrow().is_some() {
                // Reaps with an internal process.
                reapgens.internal_exit = reapgens.internal_exit.min(procgens.internal_exit);
                reapgens.sighupintterm = reapgens.sighupintterm.min(procgens.sighupintterm);
            }
        }
    }

    // Windows has no SIGCHLD, so the topic monitor never reports a child exit. Poll the child
    // handles instead; when blocking is allowed, wait (with a short timeout) for one of them and
    // fall through to polling their exit codes.
    // Do not wait on the topic monitor's semaphore when there are external processes: nothing
    // posts to it when they exit, so it would block for a full poll timeout and never learn the
    // child finished.
    #[cfg(windows)]
    let has_external = parser.jobs().iter().any(|j| {
        j.processes()
            .iter()
            .any(|proc| proc.has_pid() && j.can_reap(proc))
    });
    #[cfg(windows)]
    if has_external && block_ok {
        let _ = native_child_signalled(10);
    }
    // A console event (Ctrl-C) may have been recorded by the control handler thread without
    // having been forwarded to the topic monitor yet; do that now, on this thread.
    #[cfg(windows)]
    crate::signal::signal_dispatch_pending();

    // Now check for changes, optionally waiting.
    // On Windows there is no SIGCHLD, and when a native child is running the wait above already
    // provided the delay, so the topic check must not block (otherwise every reaping round would
    // sleep again on a signal that never comes).
    #[cfg(windows)]
    let topic_block_ok = block_ok && !has_external;
    #[cfg(not(windows))]
    let topic_block_ok = block_ok;
    let changed = topic_monitor::principal().check(&mut reapgens, topic_block_ok);
    #[cfg(windows)]
    let changed = changed || has_external;
    if !changed {
        // Nothing changed.
        return;
    }

    // We got some changes. Since we last checked we received SIGCHLD, and or HUP/INT.
    // Update the hup/int generations and reap any reapable processes.
    // We structure this as two loops for some simplicity.
    // First reap all pids.
    // Windows has no SIGCHLD/ waitpid() model; external processes are reaped when their Job Object
    // or process handle signals completion (doc_internal/windows-port.md §4), so this loop is
    // Unix-only for now.
    #[cfg(not(windows))]
    for j in parser.jobs() {
        for proc in j.processes() {
            // Check if it is an external proc (has a pid) and is reapable.
            if !proc.has_pid() || !j.can_reap(proc) {
                continue;
            }
            // Always update the signal hup/int gen.
            // Check for a new sigchild - if we got one then waitpid().
            let mut procgens = proc.gens.get();
            procgens.sighupintterm = reapgens.sighupintterm;
            let got_new_sigchld = procgens.sigchld != reapgens.sigchld;
            if got_new_sigchld {
                procgens.sigchld = reapgens.sigchld;
            }
            proc.gens.set(procgens);

            // Nothing to do if we did not get a new sigchld.
            if !got_new_sigchld {
                continue;
            }

            // Ok, we are reapable. Run waitpid()!
            let mut statusv: libc::c_int = -1;
            let pid = unsafe {
                libc::waitpid(
                    proc.pid().unwrap().as_pid_t(),
                    &mut statusv,
                    WNOHANG | WUNTRACED | WCONTINUED,
                )
            };
            if pid == 0 {
                continue;
            }
            let pid = Pid::new(pid);
            assert_eq!(pid, proc.pid().unwrap(), "Unexpected waitpid() return");

            // The process has stopped or exited! Update its status.
            let status = ProcStatus::from_waitpid(statusv);
            handle_child_status(j, proc, status);
            if status.stopped() {
                j.group().set_is_foreground(false);
            }
            if status.continued() {
                j.flags_mut().notified_of_stop = false;
            }
            if status.normal_exited() || status.signal_exited() {
                flogf!(
                    proc_reap_external,
                    "Reaped external process '%s' (pid %d, status %d)",
                    proc.argv0().unwrap(),
                    pid,
                    proc.status().status_value()
                );

                block_io.map(bufferfill_read_finished_process_output);
            } else {
                assert!(status.stopped() || status.continued());
                flogf!(
                    proc_reap_external,
                    "External process '%s' (pid %d, %s)",
                    proc.argv0().unwrap(),
                    proc.pid().unwrap(),
                    if proc.status().stopped() {
                        "stopped"
                    } else {
                        "continued"
                    }
                );
            }
        }
    }

    // Reap external processes launched natively on Windows.
    #[cfg(windows)]
    {
        for j in parser.jobs() {
            for proc in j.processes() {
                if !proc.has_pid() || !j.can_reap(proc) {
                    continue;
                }
                let pid = proc.pid().unwrap();
                let Some(maybe_code) = native_child_exit_code(pid) else {
                    continue;
                };
                let Some(code) = maybe_code else {
                    continue;
                };
                take_native_child(pid);
                let status = ProcStatus::new_raw_exit(code);
                handle_child_status(j, proc, status);
                flogf!(
                    proc_reap_external,
                    "Reaped external process '%s' (pid %d, status %d)",
                    proc.argv0().unwrap(),
                    pid,
                    proc.status().status_value()
                );
                block_io.map(bufferfill_read_finished_process_output);
            }
        }
    }

    // We are done reaping pids.
    // Reap internal processes.
    for j in parser.jobs() {
        for proc in j.processes() {
            // Does this proc have an internal process that is reapable?
            if proc.internal_proc.borrow().is_none() || !j.can_reap(proc) {
                continue;
            }
            // Always update the signal hup/int gen.
            let mut procgens = proc.gens.get();
            procgens.sighupintterm = reapgens.sighupintterm;
            let got_new_internal_exit = procgens.internal_exit != reapgens.internal_exit;
            if got_new_internal_exit {
                procgens.internal_exit = reapgens.internal_exit;
            }
            proc.gens.set(procgens);

            // Nothing to do if we did not get a new internal exit.
            if !got_new_internal_exit {
                continue;
            }

            // Keep the borrow so we don't keep borrowing again and again and unwrapping again and
            // again below.
            let borrow = proc.internal_proc.borrow();
            let internal_proc = borrow.as_ref().unwrap();
            // Has the process exited?
            if !internal_proc.exited() {
                continue;
            }

            // The process gets the status from its internal proc.
            let status = internal_proc.get_status();
            handle_child_status(j, proc, status);
            flogf!(
                proc_reap_internal,
                "Reaped internal process '%s' (id %u, status %d)",
                proc.argv0().unwrap(),
                internal_proc.get_id(),
                proc.status().status_value(),
            );
        }
    }

    // Remove any zombies.
    reap_disowned_pids();
}

#[cfg_attr(windows, allow(dead_code))]
fn bufferfill_read_finished_process_output(block_io: &IoChain) {
    let Some(stdout) = block_io.io_for_fd(STDOUT_FILENO) else {
        return;
    };
    let Some(stdout) = stdout.as_bufferfill() else {
        return;
    };
    stdout.read_all_available();
}

/// Generate process_exit events for any completed processes in `j`.
fn generate_process_exit_events(j: &Job, out_evts: &mut Vec<Event>) {
    // Historically we have avoided generating events for foreground jobs from event handlers, as an
    // event handler may itself produce a new event.
    if !j.from_event_handler() || !j.is_foreground() {
        for p in j.external_procs() {
            if p.is_completed() && !p.posted_proc_exit.load() {
                p.posted_proc_exit.store(true);
                out_evts.push(Event::process_exit(
                    p.pid().unwrap(),
                    p.status().status_value(),
                ));
            }
        }
    }
}

/// Given a job that has completed, generate job_exit and caller_exit events.
fn generate_job_exit_events(j: &Job, out_evts: &mut Vec<Event>) {
    // Generate proc and job exit events, except for foreground jobs originating in event handlers.
    if !j.from_event_handler() || !j.is_foreground() {
        // job_exit events.
        if j.posts_job_exit_events() {
            if let Some(last_pid) = j.last_pid() {
                out_evts.push(Event::job_exit(last_pid, j.internal_job_id));
            }
        }
    }
    // Generate caller_exit events.
    out_evts.push(Event::caller_exit(j.internal_job_id, j.job_id()));
}

/// Return whether to emit a fish_job_summary call for a process.
fn proc_wants_summary(j: &Job, p: &Process) -> bool {
    // Are we completed with a pid?
    if !p.is_completed() || !p.has_pid() {
        return false;
    }

    // Did we die due to a signal other than SIGPIPE?
    let s = p.status();
    if !s.signal_exited() || s.signal_code() == SIGPIPE {
        return false;
    }

    // Does the job want to suppress notifications?
    // Note we always report crashes.
    if j.skip_notification() && !CRASHSIGNALS.contains(&s.signal_code()) {
        return false;
    }

    true
}

/// Return whether to emit a fish_job_summary call for a job as a whole. We may also emit this for
/// its individual processes.
fn job_wants_summary(j: &Job) -> bool {
    // Do we just skip notifications?
    if j.skip_notification() {
        return false;
    }

    // Do we have a single process which will also report? If so then that suffices for us.
    if j.processes().len() == 1 && proc_wants_summary(j, &j.processes()[0]) {
        return false;
    }

    // Are we foreground?
    // The idea here is to not print status messages for jobs that execute in the foreground (i.e.
    // without & and without being `bg`).
    if j.is_foreground() {
        return false;
    }

    true
}

/// Return whether we want to emit a fish_job_summary call for a job or any of its processes.
fn job_or_proc_wants_summary(j: &Job) -> bool {
    job_wants_summary(j) || j.processes().iter().any(|p| proc_wants_summary(j, p))
}

/// Invoke the fish_job_summary function by executing the given command.
fn call_job_summary(parser: &mut Parser, cmd: &wstr) {
    let event = Event::generic(L!("fish_job_summary").to_owned());
    let b = parser.push_block(Block::event_block(event));
    let saved_status = parser.last_statuses();
    parser.eval(cmd, &IoChain::new());
    parser.set_last_statuses(saved_status);
    parser.pop_block(b);
}

// Return a command which invokes fish_job_summary.
// The process pointer may be null, in which case it represents the entire job.
// Note this implements the arguments which fish_job_summary expects.
fn summary_command(j: &Job, p: Option<&Process>) -> WString {
    let mut buffer = L!("fish_job_summary").to_owned();

    // Job id.
    buffer += &sprintf!(" %s", j.job_id().to_wstring())[..];

    // 1 if foreground, 0 if background.
    buffer += &sprintf!(" %d", if j.is_foreground() { 1 } else { 0 })[..];

    // Command.
    buffer.push(' ');
    buffer += &escape(j.command())[..];

    match p {
        None => {
            // No process, we are summarizing the whole job.
            buffer += if j.is_stopped() {
                L!(" STOPPED")
            } else {
                L!(" ENDED")
            };
        }
        Some(p) => {
            // We are summarizing a process which exited with a signal.
            // Arguments are the signal name and description.
            let sig = RawSignal::new(p.status().signal_code());
            buffer.push(' ');
            buffer += &escape(sig.name())[..];

            buffer.push(' ');
            buffer += &escape(sig.desc())[..];

            // If we have multiple processes, we also append the pid and argv.
            if j.external_procs().count() > 1 {
                // I don't think it's safe to blindly unwrap here because even though we exited with
                // a signal, the job could have contained a fish function?
                let pid = p.pid().map_or("-".to_owned(), |p| p.to_string());
                buffer += &sprintf!(" %s", pid)[..];

                buffer.push(' ');
                buffer += &escape(p.argv0().unwrap())[..];
            }
        }
    }
    buffer
}

// Summarize a list of jobs, by emitting calls to fish_job_summary.
// Note the given list must NOT be the parser's own job list, since the call to fish_job_summary
// could modify it.
fn summarize_jobs(parser: &mut Parser, jobs: &[Rc<Job>]) -> bool {
    if jobs.is_empty() {
        return false;
    }

    for j in jobs {
        if j.is_stopped() {
            call_job_summary(parser, &summary_command(j, None));
        } else {
            // Completed job.
            for p in j.processes().iter() {
                if proc_wants_summary(j, p) {
                    call_job_summary(parser, &summary_command(j, Some(p)));
                }
            }

            // Overall status for the job.
            if job_wants_summary(j) {
                call_job_summary(parser, &summary_command(j, None));
            }
        }
    }
    true
}

/// Remove all disowned jobs whose job chain is fully constructed (that is, do not erase disowned
/// jobs that still have an in-flight parent job). Note we never print statuses for such jobs.
fn remove_disowned_jobs(jobs: &mut Vec<Rc<Job>>) {
    jobs.retain(|j| !j.flags().disown_requested || !j.is_constructed());
}

/// Given that a job has completed, check if it may be wait'ed on; if so add it to the wait handle
/// store. Then mark all wait handles as complete.
fn save_wait_handle_for_completed_job(job: &Job, store: &mut WaitHandleStore) {
    assert!(job.is_completed(), "Job not completed");
    // Are we a background job?
    if !job.is_foreground() {
        for proc in job.processes().iter() {
            if let Some(wh) = proc.make_wait_handle(job.internal_job_id) {
                store.add(wh);
            }
        }
    }

    // Mark all wait handles as complete (but don't create just for this).
    for proc in job.processes().iter() {
        if let Some(wh) = proc.wait_handle() {
            wh.set_status_and_complete(proc.status().status_value());
        }
    }
}

/// Remove completed jobs from the job list, printing status messages as appropriate.
/// Return whether something was printed.
fn process_clean_after_marking(parser: &mut Parser, interactive: bool) -> bool {
    // This function may fire an event handler, we do not want to call ourselves recursively (to
    // avoid infinite recursion).
    if parser.scope().is_cleaning_procs {
        return false;
    }

    let _cleaning = parser.push_scope(|s| s.is_cleaning_procs = true);

    // Remove all disowned jobs.
    remove_disowned_jobs(parser.jobs_mut());

    // Accumulate exit events into a new list, which we fire after the list manipulation is
    // complete.
    let mut exit_events = vec![];

    // Defer processing under-construction jobs or jobs that want a message when we are not
    // interactive.
    let should_process_job = |j: &Job| {
        // Do not attempt to process jobs which are not yet constructed.
        // Do not attempt to process jobs that need to print a status message,
        // unless we are interactive, in which case printing is OK.
        j.is_constructed() && (interactive || !job_or_proc_wants_summary(j))
    };

    // The list of jobs to summarize. Some of these jobs are completed and are removed from the
    // parser's job list, others are stopped and remain in the list.
    let mut jobs_to_summarize = vec![];

    // Handle stopped jobs. These stay in our list.
    for j in parser.jobs() {
        if j.is_stopped()
            && !j.flags().notified_of_stop
            && should_process_job(j)
            && job_wants_summary(j)
        {
            j.flags_mut().notified_of_stop = true;
            jobs_to_summarize.push(j.clone());
        }
    }

    // Generate process_exit events for finished processes.
    for j in parser.jobs() {
        generate_process_exit_events(j, &mut exit_events);
    }

    // Remove completed, processable jobs from our job list.
    let mut completed_jobs = vec![];
    parser.jobs_mut().retain(|j| {
        if !should_process_job(j) || !j.is_completed() {
            return true;
        }
        // We are committed to removing this job.
        // Remember it for summary later, generate exit events, maybe save its wait handle if it
        // finished in the background.
        if job_or_proc_wants_summary(j) {
            jobs_to_summarize.push(j.clone());
        }
        generate_job_exit_events(j, &mut exit_events);
        completed_jobs.push(j.clone());
        false
    });
    for j in completed_jobs {
        save_wait_handle_for_completed_job(&j, parser.mut_wait_handles());
    }

    // Emit calls to fish_job_summary.
    let printed = summarize_jobs(parser, &jobs_to_summarize);

    // Post pending exit events.
    for evt in exit_events {
        event::fire(parser, evt);
    }

    if printed {
        _ = std::io::stdout().flush();
    }

    printed
}

/// Check for /proc/self/stat to see if we are running with Linux-style procfs.
pub static HAVE_PROC_STAT: LazyLock<bool> =
    LazyLock::new(|| fs::metadata("/proc/self/stat").is_ok());

/// The signals that signify crashes to us.
const CRASHSIGNALS: [libc::c_int; 6] = [SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGSYS];
