//! `vibetree feedback`: report a bug, friction or an idea about VibeTree,
//! list what is open, and resolve it once it is handled. See
//! `vibetree_core::feedback` for the ledger.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use vibetree_core::feedback::{
    FeedbackKind, LedgerRecord, RELEASE_FILE_NAME, Report, Resolution, describe_release,
    ledger_path, open_reports, report_id,
};
use vibetree_core::locations::Locations;
use vibetree_core::protocol::{Request, Response};

use crate::client::Client;
use crate::located;
use crate::tree_view::age;

pub fn report(file: Option<&Path>, kind: FeedbackKind, text: &[String]) -> Result<()> {
    let text = if text == ["-"] {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        input
    } else {
        text.join(" ")
    };
    let text = text.trim().to_owned();
    if text.is_empty() {
        bail!("say what happened: vibetree feedback \"the tree froze after ...\"");
    }
    let (seconds, nanoseconds) = clock();
    let report = Report {
        id: report_id(nanoseconds, &text),
        time: seconds,
        kind,
        text,
        reporter: std::env::var("VIBETREE_VIBE_ID").unwrap_or_else(|_| "operator".to_owned()),
        release: own_release(),
        vibetree: located::load(file)
            .ok()
            .map(|located| located.config.vibetree.name),
        directory: std::env::current_dir().ok(),
    };
    let id = report.id.clone();

    let locations = Locations::from_environment();
    let ledger = ledger_path(&locations);
    // Inside a container the host's ledger is out of reach: the daemon
    // writes it.
    if !ledger.parent().is_some_and(Path::exists)
        && let Some(socket) = std::env::var_os("VIBETREE_SOCKET")
    {
        match Client::at(PathBuf::from(socket)).call(&Request::Feedback(report))? {
            Response::Done { note } => println!("{}", note.unwrap_or_default()),
            other => bail!("unexpected answer: {other:?}"),
        }
        return Ok(());
    }
    append(&ledger, &LedgerRecord::Report(report))?;
    println!("recorded as {id} in {}", ledger.display());
    Ok(())
}

pub fn list(all: bool) -> Result<()> {
    let ledger = ledger_path(&Locations::from_environment());
    let records = read(&ledger)?;
    let (now, _) = clock();
    let reports: Vec<&Report> = if all {
        records
            .iter()
            .filter_map(|record| match record {
                LedgerRecord::Report(report) => Some(report),
                LedgerRecord::Resolution(_) => None,
            })
            .collect()
    } else {
        open_reports(&records)
    };
    if reports.is_empty() {
        println!("no open feedback ({})", ledger.display());
        return Ok(());
    }
    for report in reports {
        println!(
            "{}  {:<8}  {:>4} ago  {}",
            report.id,
            report.kind.as_str(),
            age(now.saturating_sub(report.time)),
            report.reporter,
        );
        for line in report.text.lines() {
            println!("    {line}");
        }
        if let Some(release) = &report.release {
            println!("    release: {release}");
        }
        for record in &records {
            if let LedgerRecord::Resolution(resolution) = record
                && resolution.id == report.id
            {
                println!("    resolved: {}", resolution.note);
            }
        }
    }
    Ok(())
}

pub fn resolve(id: &str, note: &[String]) -> Result<()> {
    let note = note.join(" ").trim().to_owned();
    if note.is_empty() {
        bail!("say how it was resolved: an issue link, a commit, \"won't fix: ...\"");
    }
    let ledger = ledger_path(&Locations::from_environment());
    let records = read(&ledger)?;
    let known = records
        .iter()
        .any(|record| matches!(record, LedgerRecord::Report(report) if report.id == id));
    if !known {
        bail!("no report {id} in {}", ledger.display());
    }
    let (seconds, _) = clock();
    append(
        &ledger,
        &LedgerRecord::Resolution(Resolution {
            id: id.to_owned(),
            time: seconds,
            note,
        }),
    )?;
    println!("resolved {id}");
    Ok(())
}

fn append(ledger: &Path, record: &LedgerRecord) -> Result<()> {
    if let Some(directory) = ledger.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("cannot create {}", directory.display()))?;
    }
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    // One write in append mode: concurrent reporters do not interleave.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ledger)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .with_context(|| format!("cannot write {}", ledger.display()))
}

/// Every readable record; a damaged line is skipped, not fatal.
fn read(ledger: &Path) -> Result<Vec<LedgerRecord>> {
    let text = match std::fs::read_to_string(ledger) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(anyhow!(error).context(format!("cannot read {}", ledger.display())));
        }
    };
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect())
}

/// The installed release this command runs from, if any.
fn own_release() -> Option<String> {
    let executable = std::env::current_exe().ok()?;
    let text = std::fs::read_to_string(executable.parent()?.join(RELEASE_FILE_NAME)).ok()?;
    describe_release(&text)
}

/// Seconds, and nanoseconds for ids, since the Unix epoch.
fn clock() -> (u64, u128) {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (elapsed.as_secs(), elapsed.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_and_reads_back_skipping_damaged_lines() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = directory.path().join("state").join("feedback.jsonl");
        let report = Report {
            id: "abc123".into(),
            time: 5,
            kind: FeedbackKind::Idea,
            text: "two\nlines".into(),
            reporter: "operator".into(),
            release: None,
            vibetree: None,
            directory: None,
        };
        append(&ledger, &LedgerRecord::Report(report.clone())).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&ledger)
            .unwrap();
        file.write_all(b"not json\n").unwrap();
        assert_eq!(read(&ledger).unwrap(), [LedgerRecord::Report(report)]);
    }
}
