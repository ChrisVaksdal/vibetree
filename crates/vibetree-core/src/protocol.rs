//! Messages between the CLI or TUI and `vibetreed`.
//!
//! Transport: one connection per request over the daemon's unix socket. The
//! client writes one JSON [`Request`] line, the daemon answers with one JSON
//! [`Response`] line and closes the connection.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::name::Name;
use crate::vibe::{Runner, VibePath, VibeStatus, WorktreeTag};

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Request {
    Ping,
    /// The whole tree, in tree order.
    List,
    Start {
        vibe: VibePath,
    },
    Stop {
        vibe: VibePath,
    },
    Spawn(SpawnRequest),
    Adopt(AdoptRequest),
    /// Remove a spawned vibe and its worktree.
    Remove {
        vibe: VibePath,
        force: bool,
    },
    Shutdown,
    /// A Claude Code hook fired in a vibe (sent by `vibetree hook`).
    Event(HookEvent),
    /// Types text into a vibe and presses Enter. Refused while the vibe
    /// waits for a permission answer, which is for a person to give.
    Send {
        vibe: VibePath,
        text: String,
    },
    /// The last lines of a vibe's screen.
    Screen {
        vibe: VibePath,
        lines: usize,
    },
    /// What an orchestrating vibe needs to know about the tree (its MCP
    /// server's instructions).
    Briefing,
    /// Appends a report to the feedback ledger. The daemon fills in its
    /// release and vibetree when the report has none.
    Feedback(crate::feedback::Report),
    /// A request made by an orchestrating vibe through its MCP server. The
    /// daemon checks it against the vibe's `orchestrates` (DESIGN.md 3.5).
    As {
        caller: VibePath,
        request: Box<Request>,
    },
}

/// The parts of a Claude Code hook payload the daemon uses. The hook
/// command extracts them, so large payloads (tool inputs) never travel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookEvent {
    /// Full vibe id, from `VIBETREE_VIBE_ID`.
    pub vibe: String,
    /// `hook_event_name`, such as `Stop` or `Notification`.
    pub event: String,
    pub session_id: Option<String>,
    pub transcript_path: Option<PathBuf>,
    /// `Notification` only, such as `permission_prompt` or `idle_prompt`.
    pub notification_type: Option<String>,
    /// `Notification` only.
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnRequest {
    pub parent: VibePath,
    pub name: Name,
    pub repository: Option<Name>,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptRequest {
    pub parent: VibePath,
    /// An existing worktree of one of the vibetree's repositories.
    pub worktree: PathBuf,
    /// Default: the worktree's directory name.
    pub name: Option<Name>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Pong(DaemonInfo),
    Tree {
        vibes: Vec<VibeNode>,
    },
    Vibe(VibeNode),
    Done {
        /// What happened, for the user.
        note: Option<String>,
    },
    Text {
        text: String,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub protocol_version: u32,
    pub vibetree: Name,
    pub host: Name,
    /// The config file the daemon serves.
    pub config: PathBuf,
    pub process_id: u32,
    /// tmux socket name (`tmux -L <name>`).
    pub tmux_socket: String,
}

/// Where a vibe in the tree comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// From `vibetree.toml`.
    Declared,
    /// Created at runtime from a template, kept in daemon state.
    Spawned,
    /// The automatic companion shell of its parent.
    Companion,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VibeNode {
    pub path: VibePath,
    pub origin: Origin,
    pub description: Option<String>,
    /// `None`: a group.
    pub runner: Option<Runner>,
    pub repository: Option<Name>,
    /// Where the runner runs, once known.
    pub directory: Option<PathBuf>,
    pub worktree: Option<Worktree>,
    /// `None` for groups.
    pub status: Option<VibeStatus>,
    /// When the status last changed, in seconds since the Unix epoch.
    pub status_since: Option<u64>,
    /// The tmux session, when one exists.
    pub tmux_session: Option<String>,
    /// tmux pane id of the runner, while it has one.
    pub pane: Option<String>,
    /// Cleanup tag, for vibes with a worktree.
    pub worktree_tag: Option<WorktreeTag>,
    /// Whether the daemon keeps this vibe running.
    pub always: bool,
    /// Runs in a container rather than on the host: where its current
    /// process was started, even if the config has moved its repository
    /// since. Without a process, where it would start now.
    #[serde(default)]
    pub container: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
}

/// How `vibetree container-exec` runs a vibe inside a container (DESIGN.md
/// 3.8). The daemon writes it; host paths in the command and environment
/// that lie under `claude_directory` or a mounted folder are translated to
/// container paths once the container is up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerPlan {
    /// The repository: `devcontainer up --workspace-folder`.
    pub workspace: PathBuf,
    /// A devcontainer.json, or a generated one that replaces it.
    pub config: PathBuf,
    pub override_config: bool,
    /// Set for a vibe with its own container; empty for the repository's
    /// shared one, which is the container `devcontainer` itself would pick.
    pub id_labels: Vec<String>,
    /// `--mount` values, applied when the container is created.
    pub mounts: Vec<String>,
    /// The host's Claude configuration folder, which the container mounts.
    pub claude_directory: PathBuf,
    /// Host directory the command runs in.
    pub directory: PathBuf,
    pub environment: Vec<(String, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip_as_tagged_json() {
        let request = Request::Spawn(SpawnRequest {
            parent: "work-force".parse().unwrap(),
            name: Name::new("layout-42").unwrap(),
            repository: None,
            branch: None,
            base: None,
            prompt: Some("Fix the layout".into()),
        });
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.starts_with(r#"{"method":"spawn","parent":"work-force""#));
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);

        let json = serde_json::to_string(&Request::Stop {
            vibe: "".parse().unwrap(),
        })
        .unwrap();
        assert_eq!(json, r#"{"method":"stop","vibe":""}"#);

        let request = Request::As {
            caller: "router".parse().unwrap(),
            request: Box::new(Request::Send {
                vibe: "experts/web".parse().unwrap(),
                text: "Which CSS framework?".into(),
            }),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.starts_with(r#"{"method":"as","caller":"router","request":{"method":"send""#));
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);
    }

    #[test]
    fn responses_round_trip() {
        let response = Response::Vibe(VibeNode {
            path: "fw-watch".parse().unwrap(),
            origin: Origin::Declared,
            description: None,
            runner: Some(Runner::Command {
                command: "make".into(),
            }),
            repository: None,
            directory: None,
            worktree: None,
            status: Some(VibeStatus::Exited { code: Some(1) }),
            status_since: Some(1_800_000_000),
            tmux_session: None,
            pane: None,
            worktree_tag: None,
            always: true,
            container: false,
        });
        let json = serde_json::to_string(&response).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), response);
    }
}
