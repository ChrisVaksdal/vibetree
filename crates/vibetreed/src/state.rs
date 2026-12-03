//! Daemon state persisted between runs (DESIGN.md 3.7): spawned vibes, and
//! runtime facts about declared vibes such as their Claude session id.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use vibetree_core::config::{ShellEnvironment, ShellLocation};
use vibetree_core::protocol::Worktree;
use vibetree_core::{Name, Runner, VibePath, VibeStatus};

pub const STATE_FILE_NAME: &str = "state.json";
const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    /// Keyed by vibe path. The stem has the empty path.
    pub vibes: BTreeMap<VibePath, VibeRecord>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            vibes: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VibeRecord {
    /// Set for spawned vibes. Declared vibes take their spec from config.
    pub spawned: Option<SpawnedSpec>,
    /// Worktree of a spawned vibe, or of a declared vibe with `worktree = true`.
    pub worktree: Option<Worktree>,
    /// Claude Code session id, so the vibe can be resumed.
    pub claude_session: Option<String>,
    /// Stopped by the user: the supervisor leaves it alone.
    pub held: bool,
    /// Latest Claude Code transcript, as reported by hooks.
    #[serde(default)]
    pub transcript: Option<PathBuf>,
    /// Status from the latest Claude Code hook, and when it began. Cleared
    /// when the runner starts again.
    #[serde(default)]
    pub hook_status: Option<VibeStatus>,
    #[serde(default)]
    pub hook_status_since: Option<u64>,
    /// The commit a VibeTree-created worktree started from, to tell a merged
    /// branch from one with no work yet.
    #[serde(default)]
    pub base_commit: Option<String>,
}

/// Everything needed to start a spawned vibe again after a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnedSpec {
    pub runner: Runner,
    pub repository: Option<Name>,
    pub directory: PathBuf,
    pub arguments: Vec<String>,
    /// First message for a `claude` runner. Only sent to a fresh session.
    pub prompt: Option<String>,
    pub companion_shell: ShellLocation,
    #[serde(default)]
    pub companion_environment: ShellEnvironment,
    /// Runs in its own container rather than the repository's shared one.
    #[serde(default)]
    pub isolate: bool,
    /// Seconds since the Unix epoch.
    pub created: u64,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

impl State {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("cannot parse {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Writes to a temporary file and renames it, so a crash never leaves a
    /// half-written state file.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let temporary = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(&temporary, text)
            .with_context(|| format!("cannot write {}", temporary.display()))?;
        std::fs::rename(&temporary, path)
            .with_context(|| format!("cannot replace {}", path.display()))
    }

    pub fn record(&mut self, path: &VibePath) -> &mut VibeRecord {
        self.vibes.entry(path.clone()).or_default()
    }
}
