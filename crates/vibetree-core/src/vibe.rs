//! Vibes: the nodes of a vibetree (see DESIGN.md section 2).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::name::{Name, NameError};

/// Path of a vibe inside its vibetree, such as `experts/web-expert`.
/// The empty path is the stem.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VibePath(Vec<Name>);

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VibePathError {
    #[error("empty segment in vibe path")]
    EmptySegment,
    #[error("invalid segment {segment:?} in vibe path: {source}")]
    InvalidSegment { segment: String, source: NameError },
}

impl VibePath {
    pub fn stem() -> Self {
        Self::default()
    }

    pub fn is_stem(&self) -> bool {
        self.0.is_empty()
    }

    pub fn segments(&self) -> &[Name] {
        &self.0
    }

    /// The last segment. `None` for the stem.
    pub fn name(&self) -> Option<&Name> {
        self.0.last()
    }

    /// `None` for the stem.
    pub fn parent(&self) -> Option<VibePath> {
        let (_, parent) = self.0.split_last()?;
        Some(Self(parent.to_vec()))
    }

    pub fn child(&self, name: Name) -> VibePath {
        let mut segments = self.0.clone();
        segments.push(name);
        Self(segments)
    }

    /// Whether `self` is `other` or lies below it.
    pub fn starts_with(&self, other: &VibePath) -> bool {
        self.0.starts_with(&other.0)
    }
}

impl fmt::Display for VibePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for segment in &self.0 {
            if !first {
                formatter.write_str("/")?;
            }
            formatter.write_str(segment.as_str())?;
            first = false;
        }
        Ok(())
    }
}

impl FromStr for VibePath {
    type Err = VibePathError;

    /// Parses `a/b/c`. The empty string is the stem.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() {
            return Ok(Self::stem());
        }
        value
            .split('/')
            .map(|segment| {
                if segment.is_empty() {
                    return Err(VibePathError::EmptySegment);
                }
                Name::new(segment).map_err(|source| VibePathError::InvalidSegment {
                    segment: segment.to_owned(),
                    source,
                })
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

impl Serialize for VibePath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for VibePath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// Globally unique vibe id: `<host>/<vibetree>[/<path>]`.
///
/// The host is part of the id from the start so that subtrees on remote
/// hosts can later join one tree without changing the protocol.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VibeId {
    pub host: Name,
    pub vibetree: Name,
    pub path: VibePath,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VibeIdError {
    #[error("vibe id must have the form <host>/<vibetree>[/<path>]")]
    WrongShape,
    #[error("invalid {part} in vibe id: {source}")]
    InvalidPart {
        part: &'static str,
        source: NameError,
    },
    #[error(transparent)]
    Path(#[from] VibePathError),
}

impl VibeId {
    pub fn new(host: Name, vibetree: Name, path: VibePath) -> Self {
        Self {
            host,
            vibetree,
            path,
        }
    }

    /// Name of the tmux session that hosts this vibe.
    ///
    /// For display and for humans running `tmux ls`. It is not parsed back:
    /// names may contain `-`, so it is ambiguous. Recovery reads the full id
    /// from a tmux session option instead.
    pub fn tmux_session_name(&self) -> String {
        let mut session = format!("vt-{}", self.vibetree);
        for segment in self.path.segments() {
            session.push('-');
            session.push_str(segment.as_str());
        }
        session
    }
}

/// The tmux session of a vibetree's UI. Vibe sessions start with `vt-`,
/// so the two can never collide.
pub fn ui_session_name(vibetree: &str) -> String {
    format!("vtui-{vibetree}")
}

impl fmt::Display for VibeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.host, self.vibetree)?;
        if !self.path.is_stem() {
            write!(formatter, "/{}", self.path)?;
        }
        Ok(())
    }
}

impl FromStr for VibeId {
    type Err = VibeIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut parts = value.splitn(3, '/');
        let (Some(host), Some(vibetree)) = (parts.next(), parts.next()) else {
            return Err(VibeIdError::WrongShape);
        };
        let parse = |part: &'static str, value: &str| {
            Name::new(value).map_err(|source| VibeIdError::InvalidPart { part, source })
        };
        let path = match parts.next() {
            None => VibePath::stem(),
            Some("") => return Err(VibeIdError::WrongShape),
            Some(path) => path.parse()?,
        };
        Ok(Self {
            host: parse("host", host)?,
            vibetree: parse("vibetree", vibetree)?,
            path,
        })
    }
}

impl Serialize for VibeId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for VibeId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// What a vibe runs. A vibe without a runner is a group.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "runner", rename_all = "snake_case")]
pub enum Runner {
    /// The interactive Claude Code CLI.
    Claude,
    /// A plain interactive shell.
    Shell,
    /// A command line, run with `sh -c`.
    Command { command: String },
}

impl Runner {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Shell => "shell",
            Self::Command { .. } => "command",
        }
    }
}

/// Status of a vibe with a runner (see DESIGN.md 3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VibeStatus {
    /// Declared or persisted, runner not started.
    Dormant,
    /// Started, no event received yet.
    Starting,
    Running,
    /// `claude` waits for permission or input.
    NeedsInput,
    /// `claude` finished its turn.
    Idle,
    /// The process is gone. `code` is its exit status, when known.
    Exited {
        code: Option<i32>,
    },
}

impl VibeStatus {
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::NeedsInput)
    }

    pub fn has_failed(self) -> bool {
        matches!(self, Self::Exited { code: Some(code) } if code != 0)
    }
}

/// Cleanup tag shown on vibes with a worktree (see DESIGN.md 3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeTag {
    Active,
    Stopped,
    Merged,
    Dirty,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vibe_path_round_trips() {
        let path: VibePath = "experts/web-expert".parse().unwrap();
        assert_eq!(path.to_string(), "experts/web-expert");
        assert_eq!(path.name().unwrap().as_str(), "web-expert");
        assert_eq!(path.parent().unwrap().to_string(), "experts");
        assert!(path.starts_with(&"experts".parse().unwrap()));
        assert!(path.starts_with(&VibePath::stem()));

        let stem: VibePath = "".parse().unwrap();
        assert!(stem.is_stem());
        assert_eq!(stem.parent(), None);
    }

    #[test]
    fn vibe_path_rejects_bad_segments() {
        assert_eq!(
            "experts//web".parse::<VibePath>(),
            Err(VibePathError::EmptySegment)
        );
        assert!(matches!(
            "experts/web.expert".parse::<VibePath>(),
            Err(VibePathError::InvalidSegment { .. })
        ));
    }

    #[test]
    fn vibe_id_round_trips() {
        let id: VibeId = "devbox/orbit/work-force/layout-42".parse().unwrap();
        assert_eq!(id.host.as_str(), "devbox");
        assert_eq!(id.vibetree.as_str(), "orbit");
        assert_eq!(id.path.to_string(), "work-force/layout-42");
        assert_eq!(id.to_string(), "devbox/orbit/work-force/layout-42");
        assert_eq!(id.tmux_session_name(), "vt-orbit-work-force-layout-42");

        let stem: VibeId = "devbox/orbit".parse().unwrap();
        assert!(stem.path.is_stem());
        assert_eq!(stem.to_string(), "devbox/orbit");
        assert_eq!(stem.tmux_session_name(), "vt-orbit");
    }

    #[test]
    fn vibe_id_rejects_wrong_shape() {
        assert_eq!("devbox".parse::<VibeId>(), Err(VibeIdError::WrongShape));
        assert_eq!(
            "devbox/orbit/".parse::<VibeId>(),
            Err(VibeIdError::WrongShape)
        );
        assert!(matches!(
            "dev.box/orbit".parse::<VibeId>(),
            Err(VibeIdError::InvalidPart { part: "host", .. })
        ));
    }

    #[test]
    fn statuses() {
        assert!(VibeStatus::NeedsInput.needs_attention());
        assert!(VibeStatus::Exited { code: Some(2) }.has_failed());
        assert!(!VibeStatus::Exited { code: Some(0) }.has_failed());
        assert!(!VibeStatus::Exited { code: None }.has_failed());
    }
}
