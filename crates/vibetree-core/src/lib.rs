//! Domain types shared by the VibeTree daemon, TUI and CLI.
//!
//! This crate does no I/O. Anything that touches the filesystem, tmux or the
//! network is passed in by the caller.

pub mod config;
pub mod name;
pub mod vibe;

pub use name::Name;
pub use vibe::{Runner, VibeId, VibePath, VibeStatus, WorktreeTag};
