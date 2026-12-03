//! `vibetree hook`: the command Claude Code runs for each hook in a vibe.
//!
//! Rules (DESIGN.md 3.3), from Claude Code's hook semantics:
//! - Print nothing on stdout: on some events it is added to Claude's context.
//!   The one exception is the git guard's decision on `PreToolUse`
//!   (see [`crate::guard`]).
//! - Always exit 0: exit 2 would block a tool call, a prompt, or (on `Stop`)
//!   keep the session running.
//! - Never wait long: the agent is blocked while the hook runs.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::Value;
use vibetree_core::protocol::{HookEvent, Request};

const TIMEOUT: Duration = Duration::from_millis(1500);
/// Hook payloads can hold whole files (tool inputs); only the head matters.
const MAXIMUM_INPUT: u64 = 4 * 1024 * 1024;

pub fn run() -> ExitCode {
    let mut input = String::new();
    if let Err(error) = std::io::stdin()
        .take(MAXIMUM_INPUT)
        .read_to_string(&mut input)
    {
        eprintln!("vibetree hook: {error}");
        return ExitCode::SUCCESS;
    }
    if let Some(decision) = crate::guard::decision_for(&input) {
        println!("{decision}");
    }
    if let Err(error) = forward(&input) {
        // stderr of a hook that exits 0 is not shown to Claude.
        eprintln!("vibetree hook: {error}");
    }
    ExitCode::SUCCESS
}

fn forward(input: &str) -> Result<(), String> {
    let (Some(vibe), Some(socket)) = (
        std::env::var("VIBETREE_VIBE_ID").ok(),
        std::env::var_os("VIBETREE_SOCKET").map(PathBuf::from),
    ) else {
        return Ok(()); // not inside a vibe
    };
    let event = parse(&vibe, input)?;

    let mut stream = UnixStream::connect(&socket).map_err(|error| error.to_string())?;
    stream.set_read_timeout(Some(TIMEOUT)).ok();
    stream.set_write_timeout(Some(TIMEOUT)).ok();
    let mut line =
        serde_json::to_string(&Request::Event(event)).map_err(|error| error.to_string())?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|error| error.to_string())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).ok();
    Ok(())
}

/// Picks the fields the daemon needs from a hook payload.
pub fn parse(vibe: &str, input: &str) -> Result<HookEvent, String> {
    let payload: Value =
        serde_json::from_str(input).map_err(|error| format!("bad payload: {error}"))?;
    let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
    Ok(HookEvent {
        vibe: vibe.to_owned(),
        event: text("hook_event_name").ok_or("payload without hook_event_name")?,
        session_id: text("session_id"),
        transcript_path: text("transcript_path").map(PathBuf::from),
        notification_type: text("notification_type"),
        message: text("message"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_the_fields_the_daemon_uses() {
        let input = r#"{"session_id":"abc","transcript_path":"/t.jsonl","cwd":"/x",
            "hook_event_name":"Notification","message":"Claude needs your permission",
            "notification_type":"permission_prompt","tool_input":{"content":"big"}}"#;
        let event = parse("host/tree/a", input).unwrap();
        assert_eq!(event.event, "Notification");
        assert_eq!(event.session_id.as_deref(), Some("abc"));
        assert_eq!(
            event.notification_type.as_deref(),
            Some("permission_prompt")
        );
        assert_eq!(event.transcript_path, Some(PathBuf::from("/t.jsonl")));
    }

    #[test]
    fn rejects_payloads_without_an_event_name() {
        assert!(parse("host/tree/a", r#"{"session_id":"abc"}"#).is_err());
        assert!(parse("host/tree/a", "not json").is_err());
    }
}
