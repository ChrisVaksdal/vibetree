//! Where VibeTree keeps sockets and state.
//!
//! This is the one place in this crate that reads the process environment.
//! It touches no files.

use std::env;
use std::path::{Path, PathBuf};

use crate::name::Name;

/// Default tmux socket name. VibeTree runs its own tmux server
/// (`tmux -L vibetree`) so its sessions do not mix with yours.
pub const DEFAULT_TMUX_SOCKET: &str = "vibetree";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locations {
    /// Sockets. `$VIBETREE_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/vibetree`,
    /// else `/tmp/vibetree-$USER`.
    pub runtime: PathBuf,
    /// Daemon state and logs. `$VIBETREE_STATE_DIR`, else
    /// `$XDG_STATE_HOME/vibetree`, else `~/.local/state/vibetree`.
    pub state: PathBuf,
    /// `$VIBETREE_TMUX_SOCKET`, else [`DEFAULT_TMUX_SOCKET`].
    pub tmux_socket: String,
}

impl Locations {
    pub fn from_environment() -> Self {
        let variable = |name: &str| env::var_os(name).filter(|value| !value.is_empty());

        let runtime = variable("VIBETREE_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                variable("XDG_RUNTIME_DIR").map(|directory| Path::new(&directory).join("vibetree"))
            })
            .unwrap_or_else(|| {
                let user = env::var("USER").unwrap_or_else(|_| "user".into());
                PathBuf::from(format!("/tmp/vibetree-{user}"))
            });

        let state = variable("VIBETREE_STATE_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                variable("XDG_STATE_HOME").map(|directory| Path::new(&directory).join("vibetree"))
            })
            .or_else(|| variable("HOME").map(|home| Path::new(&home).join(".local/state/vibetree")))
            .unwrap_or_else(|| PathBuf::from("/tmp/vibetree-state"));

        let tmux_socket = env::var("VIBETREE_TMUX_SOCKET")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_TMUX_SOCKET.to_owned());

        Self {
            runtime,
            state,
            tmux_socket,
        }
    }

    pub fn socket(&self, vibetree: &Name) -> PathBuf {
        self.runtime.join(format!("{vibetree}.sock"))
    }

    pub fn state_directory(&self, vibetree: &Name) -> PathBuf {
        self.state.join(vibetree.as_str())
    }
}
