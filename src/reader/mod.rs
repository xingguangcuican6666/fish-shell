mod history_search;

mod input;
pub mod iothreads;
#[allow(clippy::module_inception)]
mod reader;

#[cfg(windows)]
pub mod win_tty;
mod word_motion;

pub use reader::*;
