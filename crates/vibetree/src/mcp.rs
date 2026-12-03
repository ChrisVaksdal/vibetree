//! `vibetree mcp`: the MCP server of an orchestrating vibe (DESIGN.md 3.5).
//!
//! Claude Code starts it over stdio for vibes with `orchestrates` set. It
//! speaks MCP's JSON-RPC, one message per line, and turns tool calls into
//! daemon requests made on behalf of the vibe (`Request::As`), so the
//! daemon checks each against the vibe's scope.
//!
//! Only the part of MCP that tools need is implemented: `initialize`,
//! `tools/list`, `tools/call` and `ping`.

use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use vibetree_core::feedback::{FeedbackKind, Report, report_id};
use vibetree_core::protocol::{Origin, Request, Response, SpawnRequest, VibeNode};
use vibetree_core::{Name, VibeId, VibePath, VibeStatus};

use crate::client::Client;
use crate::tree_view::{age, status_text};
use crate::vibes::{display, now};

/// Offered when the client asks for a version this server does not know.
const PROTOCOL_VERSION: &str = "2025-06-18";
const KNOWN_PROTOCOL_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

const DEFAULT_SCREEN_LINES: usize = 40;
const DEFAULT_WAIT_SECONDS: u64 = 300;
const MAXIMUM_WAIT_SECONDS: u64 = 1800;
const WAIT_POLL: Duration = Duration::from_secs(2);
/// An idle status this fresh may be the moment between Claude starting and
/// it taking its first prompt, so waiting goes on.
const SETTLED_AFTER_SECONDS: u64 = 3;

pub fn run() -> ExitCode {
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vibetree mcp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

struct Server {
    client: Client,
    caller: VibePath,
    /// The caller's full vibe id, as a feedback reporter.
    caller_id: String,
}

fn serve() -> Result<()> {
    let id = std::env::var("VIBETREE_VIBE_ID")
        .map_err(|_| anyhow!("VIBETREE_VIBE_ID is not set; this runs inside a vibe"))?;
    let socket = std::env::var_os("VIBETREE_SOCKET")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("VIBETREE_SOCKET is not set; this runs inside a vibe"))?;
    let caller = id
        .parse::<VibeId>()
        .map_err(|error| anyhow!("{error}"))?
        .path;
    let id = id.clone();
    let server = Server {
        client: Client::at(socket),
        caller,
        caller_id: id,
    };

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => server.handle(&message),
            Err(error) => Some(error_reply(
                Value::Null,
                -32700,
                &format!("parse error: {error}"),
            )),
        };
        if let Some(reply) = reply {
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

impl Server {
    /// The reply to one message; `None` for notifications.
    fn handle(&self, message: &Value) -> Option<Value> {
        let id = message.get("id").cloned()?;
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let parameters = message.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => self.initialize(&parameters),
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => self.call(&parameters),
            _ => return Some(error_reply(id, -32601, &format!("unknown method {method}"))),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn initialize(&self, parameters: &Value) -> Value {
        let requested = parameters
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION);
        let version = if KNOWN_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            PROTOCOL_VERSION
        };
        let instructions = match self.request(Request::Briefing) {
            Ok(Response::Text { text }) => text,
            Ok(_) => String::new(),
            Err(error) => format!("VibeTree is not reachable right now: {error:#}"),
        };
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "vibetree", "version": env!("CARGO_PKG_VERSION") },
            "instructions": instructions,
        })
    }

    fn call(&self, parameters: &Value) -> Value {
        let name = parameters.get("name").and_then(Value::as_str).unwrap_or("");
        let arguments = parameters.get("arguments").cloned().unwrap_or(json!({}));
        let (text, is_error) = match self.tool(name, &Arguments(arguments)) {
            Ok(text) => (text, false),
            Err(error) => (format!("{error:#}"), true),
        };
        json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
    }

    /// A daemon request on behalf of the calling vibe.
    fn request(&self, request: Request) -> Result<Response> {
        self.client.call(&Request::As {
            caller: self.caller.clone(),
            request: Box::new(request),
        })
    }

    fn tree(&self) -> Result<Vec<VibeNode>> {
        match self.request(Request::List)? {
            Response::Tree { vibes } => Ok(vibes),
            other => Err(anyhow!("unexpected answer: {other:?}")),
        }
    }

    fn vibe(&self, request: Request) -> Result<VibeNode> {
        match self.request(request)? {
            Response::Vibe(node) => Ok(node),
            other => Err(anyhow!("unexpected answer: {other:?}")),
        }
    }

    fn tool(&self, name: &str, arguments: &Arguments) -> Result<String> {
        match name {
            "report_feedback" => {
                let text = arguments.text("text")?;
                let kind = match arguments.optional_text("kind")?.as_deref() {
                    None | Some("friction") => FeedbackKind::Friction,
                    Some("bug") => FeedbackKind::Bug,
                    Some("idea") => FeedbackKind::Idea,
                    Some(other) => bail!("kind must be bug, friction or idea, not {other}"),
                };
                let elapsed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                let report = Report {
                    id: report_id(elapsed.as_nanos(), &text),
                    time: elapsed.as_secs(),
                    kind,
                    text,
                    reporter: self.caller_id.clone(),
                    release: None,
                    vibetree: None,
                    directory: None,
                };
                match self.request(Request::Feedback(report))? {
                    Response::Done { note } => Ok(note.unwrap_or_else(|| "recorded".into())),
                    other => bail!("unexpected answer: {other:?}"),
                }
            }
            "list_vibes" => {
                let scope = arguments.optional_path("scope")?.unwrap_or_default();
                let nodes = self.tree()?;
                let lines: Vec<String> = nodes
                    .iter()
                    .filter(|node| node.path.starts_with(&scope))
                    .map(|node| describe(node, &self.caller))
                    .collect();
                Ok(if lines.is_empty() {
                    format!("no vibes under {}", display(&scope))
                } else {
                    lines.join("\n")
                })
            }
            "get_status" => {
                let path = arguments.path("vibe")?;
                let lines = arguments
                    .number("lines")?
                    .unwrap_or(DEFAULT_SCREEN_LINES as u64);
                let node = find(&self.tree()?, &path)?;
                let mut text = describe(&node, &self.caller);
                if node.pane.is_some() {
                    match self.request(Request::Screen {
                        vibe: path,
                        lines: lines as usize,
                    })? {
                        Response::Text { text: screen } => {
                            let _ = write!(text, "\n\nLatest screen:\n{screen}");
                        }
                        other => bail!("unexpected answer: {other:?}"),
                    }
                }
                Ok(text)
            }
            "spawn_vibe" => {
                let node = self.vibe(Request::Spawn(SpawnRequest {
                    parent: arguments.path("parent")?,
                    name: Name::new(arguments.text("name")?)
                        .map_err(|error| anyhow!("name: {error}"))?,
                    repository: arguments
                        .optional_text("repository")?
                        .map(Name::new)
                        .transpose()
                        .map_err(|error| anyhow!("repository: {error}"))?,
                    branch: arguments.optional_text("branch")?,
                    base: arguments.optional_text("base")?,
                    prompt: arguments.optional_text("prompt")?,
                }))?;
                Ok(format!("spawned\n{}", describe(&node, &self.caller)))
            }
            "start_vibe" => {
                let node = self.vibe(Request::Start {
                    vibe: arguments.path("vibe")?,
                })?;
                Ok(format!("started\n{}", describe(&node, &self.caller)))
            }
            "stop_vibe" => {
                let node = self.vibe(Request::Stop {
                    vibe: arguments.path("vibe")?,
                })?;
                Ok(format!(
                    "stopped; its worktree stays\n{}",
                    describe(&node, &self.caller)
                ))
            }
            "send_message" => {
                let node = self.vibe(Request::Send {
                    vibe: arguments.path("vibe")?,
                    text: arguments.text("text")?,
                })?;
                Ok(format!(
                    "sent to {}; use wait_for_vibes to know when it is done",
                    display(&node.path)
                ))
            }
            "list_worktrees" => {
                let repository = arguments.optional_text("repository")?;
                let lines: Vec<String> = self
                    .tree()?
                    .iter()
                    .filter(|node| node.worktree.is_some())
                    .filter(|node| {
                        repository.as_deref().is_none_or(|wanted| {
                            node.repository
                                .as_ref()
                                .is_some_and(|name| name.as_str() == wanted)
                        })
                    })
                    .map(|node| describe(node, &self.caller))
                    .collect();
                Ok(if lines.is_empty() {
                    "no worktrees".to_owned()
                } else {
                    lines.join("\n")
                })
            }
            "remove_worktree" => {
                let path = arguments.path("vibe")?;
                match self.request(Request::Remove {
                    vibe: path.clone(),
                    force: false,
                })? {
                    Response::Done { note } => Ok(format!(
                        "removed {}{}",
                        display(&path),
                        note.filter(|note| !note.is_empty())
                            .map_or(String::new(), |note| format!(": {note}"))
                    )),
                    other => Err(anyhow!("unexpected answer: {other:?}")),
                }
            }
            "wait_for_vibes" => self.wait(arguments),
            _ => bail!("unknown tool {name}"),
        }
    }

    /// Waits until any (or all) of the given vibes stop working.
    fn wait(&self, arguments: &Arguments) -> Result<String> {
        let paths = arguments.paths("vibes")?;
        if paths.is_empty() {
            bail!("vibes: name at least one vibe");
        }
        let all = match arguments.optional_text("until")?.as_deref() {
            None | Some("any") => false,
            Some("all") => true,
            Some(other) => bail!("until: {other:?} is neither \"any\" nor \"all\""),
        };
        let timeout = Duration::from_secs(
            arguments
                .number("timeout_seconds")?
                .unwrap_or(DEFAULT_WAIT_SECONDS)
                .clamp(1, MAXIMUM_WAIT_SECONDS),
        );
        let started = Instant::now();
        loop {
            let tree = self.tree()?;
            let nodes = paths
                .iter()
                .map(|path| find(&tree, path))
                .collect::<Result<Vec<_>>>()?;
            let settled: Vec<bool> = nodes.iter().map(|node| is_settled(node, now())).collect();
            let done = if all {
                settled.iter().all(|settled| *settled)
            } else {
                settled.iter().any(|settled| *settled)
            };
            let timed_out = started.elapsed() >= timeout;
            if done || timed_out {
                let mut text = if done {
                    String::new()
                } else {
                    format!(
                        "still working after {} s; call wait_for_vibes again to keep waiting\n",
                        timeout.as_secs()
                    )
                };
                for node in &nodes {
                    let _ = writeln!(text, "{}", describe(node, &self.caller));
                }
                if nodes
                    .iter()
                    .any(|node| node.status == Some(VibeStatus::NeedsInput))
                {
                    text.push_str(
                        "A vibe needs input: a permission prompt or a dialog (such as folder trust) that only the person can answer. Tell them which vibe.\n",
                    );
                }
                return Ok(text);
            }
            std::thread::sleep(WAIT_POLL);
        }
    }
}

/// Whether a vibe has stopped working: idle, waiting for input, exited or
/// not started.
fn is_settled(node: &VibeNode, now: u64) -> bool {
    match node.status {
        Some(VibeStatus::Idle) => node
            .status_since
            .is_none_or(|since| now.saturating_sub(since) >= SETTLED_AFTER_SECONDS),
        Some(VibeStatus::NeedsInput | VibeStatus::Exited { .. } | VibeStatus::Dormant) => true,
        Some(VibeStatus::Running | VibeStatus::Starting) => false,
        None => true,
    }
}

fn find(nodes: &[VibeNode], path: &VibePath) -> Result<VibeNode> {
    nodes
        .iter()
        .find(|node| &node.path == path)
        .cloned()
        .ok_or_else(|| anyhow!("no vibe {}", display(path)))
}

/// One line per vibe, for an agent to read.
fn describe(node: &VibeNode, caller: &VibePath) -> String {
    let mut text = if node.path.is_stem() {
        "/".to_owned()
    } else {
        node.path.to_string()
    };
    match (&node.runner, node.status) {
        (Some(runner), Some(status)) => {
            let _ = write!(text, "  {}  {}", runner.kind(), status_text(status));
            if let Some(since) = node.status_since
                && status != VibeStatus::Dormant
            {
                let _ = write!(text, " for {}", age(now().saturating_sub(since)));
            }
        }
        _ => text.push_str("  group"),
    }
    match (&node.repository, &node.worktree) {
        (Some(repository), Some(worktree)) => {
            let _ = write!(text, "  {repository} @ {}", worktree.branch);
        }
        (Some(repository), None) => {
            let _ = write!(text, "  {repository}");
        }
        _ => {}
    }
    if node.container {
        text.push_str("  (in a container)");
    }
    if let Some(tag) = node.worktree_tag {
        let _ = write!(text, "  [{}]", format!("{tag:?}").to_lowercase());
    }
    if node.origin == Origin::Companion {
        text.push_str("  (companion shell)");
    }
    if &node.path == caller {
        text.push_str("  (you)");
    }
    if let Some(description) = &node.description {
        let _ = write!(text, "  role: {description}");
    }
    text
}

/// Tool arguments, with errors an agent can act on.
struct Arguments(Value);

impl Arguments {
    fn optional_text(&self, key: &str) -> Result<Option<String>> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => bail!("{key}: expected a string"),
        }
    }

    fn text(&self, key: &str) -> Result<String> {
        self.optional_text(key)?
            .ok_or_else(|| anyhow!("{key} is required"))
    }

    fn optional_path(&self, key: &str) -> Result<Option<VibePath>> {
        self.optional_text(key)?
            .map(|text| parse_path(key, &text))
            .transpose()
    }

    fn path(&self, key: &str) -> Result<VibePath> {
        parse_path(key, &self.text(key)?)
    }

    fn paths(&self, key: &str) -> Result<Vec<VibePath>> {
        match self.0.get(key) {
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| match item {
                    Value::String(text) => parse_path(key, text),
                    _ => bail!("{key}: expected a list of vibe paths"),
                })
                .collect(),
            Some(Value::String(text)) => Ok(vec![parse_path(key, text)?]),
            _ => bail!("{key}: expected a list of vibe paths"),
        }
    }

    fn number(&self, key: &str) -> Result<Option<u64>> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| anyhow!("{key}: expected a whole number")),
        }
    }
}

/// `work-force/try-1`; `/` or an empty string is the stem.
fn parse_path(key: &str, text: &str) -> Result<VibePath> {
    text.trim()
        .trim_matches('/')
        .parse()
        .map_err(|error| anyhow!("{key}: {error}"))
}

fn tools() -> Value {
    let vibe = json!({ "type": "string", "description": "Vibe path, such as work-force/fix-login; / is the stem" });
    json!([
        {
            "name": "list_vibes",
            "description": "The tree of vibes with runner, status and how long it has been in it, repository and branch, worktree tag and role description.",
            "inputSchema": { "type": "object", "properties": {
                "scope": { "type": "string", "description": "Only this vibe and those below it" }
            }},
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "get_status",
            "description": "One vibe's status and the latest lines of its screen: what it is doing, its answer, or the question it asks.",
            "inputSchema": { "type": "object", "required": ["vibe"], "properties": {
                "vibe": vibe,
                "lines": { "type": "integer", "description": "Screen lines to return (default 40, at most 400)" }
            }},
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "spawn_vibe",
            "description": "Create and start a vibe under a role that has a template. With a worktree template it gets its own git worktree and branch.",
            "inputSchema": { "type": "object", "required": ["parent", "name"], "properties": {
                "parent": { "type": "string", "description": "The role to spawn under, such as work-force" },
                "name": { "type": "string", "description": "Short name: letters, digits, - and _" },
                "repository": { "type": "string", "description": "Needed when the template allows several" },
                "branch": { "type": "string", "description": "Existing or new branch; default: the template's prefix plus the name" },
                "base": { "type": "string", "description": "Base for a new branch; default: origin's default branch" },
                "prompt": { "type": "string", "description": "The task, self-contained: the vibe knows nothing else" }
            }}
        },
        {
            "name": "start_vibe",
            "description": "Start a vibe that is not running (a declared role, or a stopped vibe).",
            "inputSchema": { "type": "object", "required": ["vibe"], "properties": { "vibe": vibe }}
        },
        {
            "name": "stop_vibe",
            "description": "Stop a vibe's runner. Its worktree and branch stay.",
            "inputSchema": { "type": "object", "required": ["vibe"], "properties": { "vibe": vibe }}
        },
        {
            "name": "send_message",
            "description": "Type a message into a running vibe and press Enter, as a person would. Refused while it starts or waits for a person's answer.",
            "inputSchema": { "type": "object", "required": ["vibe", "text"], "properties": {
                "vibe": vibe,
                "text": { "type": "string" }
            }}
        },
        {
            "name": "list_worktrees",
            "description": "Vibes with a git worktree, with their cleanup tags: active, stopped, merged, dirty.",
            "inputSchema": { "type": "object", "properties": {
                "repository": { "type": "string" }
            }},
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "remove_worktree",
            "description": "Remove a spawned vibe and its worktree, and its branch if merged. Refused when work would be lost; the reply lists it, and only the person can force it.",
            "inputSchema": { "type": "object", "required": ["vibe"], "properties": { "vibe": vibe }},
            "annotations": { "destructiveHint": true }
        },
        {
            "name": "report_feedback",
            "description": "Report a bug, friction or an idea about VibeTree itself (this tool server, the tree, the daemon, the TUI), not about the work in a repository. Use it when a VibeTree tool fails or behaves unexpectedly, or when something about working through VibeTree gets in the way. Say what you did, what happened and what you expected. The operator triages these reports.",
            "inputSchema": { "type": "object", "required": ["text"], "properties": {
                "text": { "type": "string" },
                "kind": { "type": "string", "enum": ["bug", "friction", "idea"], "description": "Default friction" }
            }}
        },
        {
            "name": "wait_for_vibes",
            "description": "Wait until vibes stop working (idle, needing input, or exited), then return their statuses. Use after spawn_vibe or send_message instead of polling. For claude vibes; shell and command vibes count as working until they exit.",
            "inputSchema": { "type": "object", "required": ["vibes"], "properties": {
                "vibes": { "type": "array", "items": { "type": "string" } },
                "until": { "type": "string", "enum": ["any", "all"], "description": "Return when any (default) or all of them stop" },
                "timeout_seconds": { "type": "integer", "description": "Default 300, at most 1800" }
            }},
            "annotations": { "readOnlyHint": true }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibetree_core::Runner;

    fn node(status: VibeStatus, since: u64) -> VibeNode {
        VibeNode {
            path: "work-force/task".parse().unwrap(),
            origin: Origin::Spawned,
            description: None,
            runner: Some(Runner::Claude),
            repository: None,
            directory: None,
            worktree: None,
            status: Some(status),
            status_since: Some(since),
            tmux_session: None,
            pane: None,
            worktree_tag: None,
            always: false,
            container: false,
        }
    }

    #[test]
    fn a_fresh_idle_is_not_settled_yet() {
        assert!(!is_settled(&node(VibeStatus::Idle, 99), 100));
        assert!(is_settled(&node(VibeStatus::Idle, 90), 100));
        assert!(is_settled(&node(VibeStatus::NeedsInput, 100), 100));
        assert!(!is_settled(&node(VibeStatus::Running, 10), 100));
    }

    #[test]
    fn notifications_get_no_reply_and_unknown_methods_an_error() {
        let server = Server {
            client: Client::at(PathBuf::from("/nonexistent")),
            caller: VibePath::stem(),
            caller_id: "host/tree".into(),
        };
        assert!(
            server
                .handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .is_none()
        );
        let reply = server
            .handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}))
            .unwrap();
        assert_eq!(reply["error"]["code"], -32601);
        let tools = server
            .handle(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}))
            .unwrap();
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn paths_accept_the_stem_as_slash() {
        assert!(parse_path("vibe", "/").unwrap().is_stem());
        assert_eq!(
            parse_path("vibe", "/work-force/a/").unwrap().to_string(),
            "work-force/a"
        );
    }
}
