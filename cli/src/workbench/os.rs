//! What the systems do each in their own way when a command is started, spoken to and ended with all it started.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{Group, Owner, Terminal, catch_signals, command, is_there, spawn, spawn_apart, was_told_to_stop};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    Group, Owner, catch_signals, command, is_there, keep_own_pipes, spawn, spawn_apart, was_told_to_stop,
};
