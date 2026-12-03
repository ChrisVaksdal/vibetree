//! The feedback ledger: bug reports, friction and ideas about VibeTree
//! itself, from the operator (`vibetree feedback`) and from orchestrating
//! vibes (the `report_feedback` MCP tool).
//!
//! The ledger is one JSON object per line in `<state>/feedback.jsonl`,
//! shared by every vibetree on the machine. It is only ever appended to:
//! a report is resolved by appending a [`Resolution`] that names it, so
//! several writers never conflict.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::locations::Locations;
use crate::name::Name;

pub const LEDGER_FILE_NAME: &str = "feedback.jsonl";

pub fn ledger_path(locations: &Locations) -> PathBuf {
    locations.state.join(LEDGER_FILE_NAME)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackKind {
    /// Something is wrong.
    Bug,
    /// It works, but it gets in the way.
    #[default]
    Friction,
    Idea,
}

impl FeedbackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Friction => "friction",
            Self::Idea => "idea",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum LedgerRecord {
    Report(Report),
    Resolution(Resolution),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Short and unique enough to type: `vibetree feedback --resolve <id>`.
    pub id: String,
    /// Seconds since the Unix epoch.
    pub time: u64,
    pub kind: FeedbackKind,
    pub text: String,
    /// `operator`, or the vibe id of the vibe that reported it.
    pub reporter: String,
    /// The deployed commit and its subject, when known.
    #[serde(default)]
    pub release: Option<String>,
    #[serde(default)]
    pub vibetree: Option<Name>,
    /// Where the reporter was working.
    #[serde(default)]
    pub directory: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    /// The report it resolves.
    pub id: String,
    pub time: u64,
    /// What became of it: an issue link, a commit, "won't fix: ...".
    pub note: String,
}

/// Name of the file `scripts/deploy` writes beside an installed release's
/// binaries: full commit hash, commit date, subject, one per line.
pub const RELEASE_FILE_NAME: &str = "RELEASE";

/// `<short commit> <subject>` from a [`RELEASE_FILE_NAME`] file's text.
pub fn describe_release(text: &str) -> Option<String> {
    let mut lines = text.lines();
    let commit = lines.next()?.get(..12)?;
    let subject = lines.nth(1).unwrap_or_default();
    Some(format!("{commit} {subject}").trim_end().to_owned())
}

/// The reports of a ledger that no resolution names, oldest first.
pub fn open_reports(records: &[LedgerRecord]) -> Vec<&Report> {
    records
        .iter()
        .filter_map(|record| match record {
            LedgerRecord::Report(report) => Some(report),
            LedgerRecord::Resolution(_) => None,
        })
        .filter(|report| {
            !records.iter().any(|record| {
                matches!(record, LedgerRecord::Resolution(resolution) if resolution.id == report.id)
            })
        })
        .collect()
}

/// A report id from the time (nanoseconds) and anything else that varies:
/// six hexadecimal digits.
pub fn report_id(nanoseconds: u128, salt: &str) -> String {
    // FNV-1a: stable across Rust versions, unlike the standard hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in nanoseconds.to_le_bytes().iter().chain(salt.as_bytes()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:06x}", hash & 0xff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(id: &str) -> LedgerRecord {
        LedgerRecord::Report(Report {
            id: id.into(),
            time: 1,
            kind: FeedbackKind::Bug,
            text: "it broke".into(),
            reporter: "operator".into(),
            release: None,
            vibetree: None,
            directory: None,
        })
    }

    #[test]
    fn releases_are_described_by_commit_and_subject() {
        let text = "0123456789abcdef0123\n2026-12-03 16:00:00 +0100\nAdd deploy scripts\n";
        assert_eq!(
            describe_release(text).as_deref(),
            Some("0123456789ab Add deploy scripts")
        );
        assert_eq!(describe_release(""), None);
    }

    #[test]
    fn resolved_reports_are_not_open() {
        let records = vec![
            report("aaaaaa"),
            report("bbbbbb"),
            LedgerRecord::Resolution(Resolution {
                id: "aaaaaa".into(),
                time: 2,
                note: "fixed in abc".into(),
            }),
        ];
        let open: Vec<&str> = open_reports(&records)
            .iter()
            .map(|report| report.id.as_str())
            .collect();
        assert_eq!(open, ["bbbbbb"]);
    }

    #[test]
    fn records_are_one_tagged_json_object_per_line() {
        let line = serde_json::to_string(&report("abc123")).unwrap();
        assert!(
            line.starts_with(r#"{"record":"report","id":"abc123""#),
            "{line}"
        );
        assert!(!line.contains('\n'));
        let parsed: LedgerRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, report("abc123"));
    }

    #[test]
    fn ids_are_six_hex_digits_and_vary() {
        let first = report_id(1, "a");
        assert_eq!(first.len(), 6);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(first, report_id(2, "a"));
        assert_ne!(first, report_id(1, "b"));
    }
}
