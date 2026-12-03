//! Domain types shared by the VibeTree daemon, TUI and CLI.
//!
//! This crate does no file, process or network I/O. Anything that touches
//! the filesystem, tmux or the network is passed in by the caller. The one
//! exception is [`locations`], which reads environment variables.

pub mod config;
pub mod feedback;
pub mod locations;
pub mod name;
pub mod protocol;
pub mod vibe;

pub use name::Name;
pub use vibe::{Runner, VibeId, VibePath, VibeStatus, WorktreeTag, ui_session_name};
