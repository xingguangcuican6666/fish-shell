//! Minimal stand-in for `crate::tty_handoff` on Windows.
//!
//! Windows has no controlling terminal that a child process could take over the way a Unix
//! foreground process group does, so there is nothing to hand off and no terminal protocols
//! (bracketed paste, focus reporting, kitty keyboard, ...) to toggle around child processes.
//! All of these are therefore no-ops here; the shell keeps whatever modes the console was
//! started with. `TtyHandoff` keeps the same shape so the reader code is unchanged.

use crate::prelude::*;
use std::sync::OnceLock;

pub const SCROLL_CONTENT_UP_TERMINFO_CODE: &str = "indn";
pub const XTGETTCAP_QUERY_OS_NAME: &str = "query-os-name";

/// Terminal capability probes used by the input decoder. The Windows console supports none of
/// the queried protocols, so these caches are never populated by us.
pub static TERMINAL_OS_NAME: OnceLock<Option<WString>> = OnceLock::new();
pub static XTVERSION: OnceLock<WString> = OnceLock::new();

/// Mark the kitty keyboard protocol as supported. The Windows console has no such protocol.
pub fn maybe_set_kitty_keyboard_capability() {}

/// Mark the scroll-up capability as supported. Not applicable on the Windows console.
pub fn maybe_set_scroll_content_up_capability() {}

/// The "tty has been handed off" scope. On Windows this only remembers whether the caller
/// believes protocols are active, so enable/disable stay balanced.
pub struct TtyHandoff {
    protocols_active: bool,
}

impl TtyHandoff {
    pub fn new(_on_write: fn()) -> Self {
        Self {
            protocols_active: false,
        }
    }

    /// Mark terminal modes as enabled. No-op.
    pub fn enable_tty_protocols(&mut self) {
        self.protocols_active = true;
    }

    /// Mark terminal modes as disabled. No-op.
    pub fn disable_tty_protocols(&mut self) {
        self.protocols_active = false;
    }

    /// Transfer to the given job group, if it wants to own the terminal. No-op: there is no
    /// terminal ownership on Windows.
    pub fn to_job_group(&mut self, _jg: &crate::proc::JobGroupRef) {}

    /// Save the current tty modes into the owning job group. No-op.
    pub fn save_tty_modes(&mut self) {}
}

/// Windows has no tty ownership by process groups. These functions only report that tty
/// protocols are inactive.
pub fn initialize_tty_protocols(_vars: &dyn crate::env::Environment) {}

pub fn get_tty_protocols_active() -> bool {
    false
}

pub fn deactivate_tty_protocols() {}
