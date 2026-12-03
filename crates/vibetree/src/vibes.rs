//! Commands that act on vibes through the daemon.

use std::ffi::OsString;
use std::io::{IsTerminal, Read};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, anyhow, bail};
use vibetree_core::locations::Locations;
use vibetree_core::protocol::{
    AdoptRequest, DaemonInfo, Request, Response, SpawnRequest, VibeNode,
};
use vibetree_core::{Name, VibePath};

use crate::client::Client;
use crate::located::{self, Located};
use crate::tree_view;

/// A connected daemon plus the config it serves.
pub struct Session {
    pub located: Located,
    pub client: Client,
    pub info: DaemonInfo,
}

impl Session {
    pub fn open(config: Option<&Path>) -> Result<Self> {
        let located = located::load(config)?;
        let locations = Locations::from_environment();
        let client = Client::new(&locations, &located.config.vibetree.name);
        let info =
            client.connect_or_start(&locations, &located.config.vibetree.name, &located.path)?;
        Ok(Self {
            located,
            client,
            info,
        })
    }

    pub fn vibe(&self, request: &Request) -> Result<VibeNode> {
        expect_vibe(self.client.call(request)?)
    }

    pub fn tree(&self) -> Result<Vec<VibeNode>> {
        match self.client.call(&Request::List)? {
            Response::Tree { vibes } => Ok(vibes),
            other => Err(anyhow!("unexpected answer: {other:?}")),
        }
    }
}

/// Parses a vibe path argument. `/` is the stem.
pub fn parse_vibe(text: &str) -> Result<VibePath, String> {
    text.trim_matches('/')
        .parse()
        .map_err(|error| format!("{error}"))
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

pub fn display(path: &VibePath) -> String {
    if path.is_stem() {
        "stem".to_owned()
    } else {
        path.to_string()
    }
}

pub fn list(config: Option<&Path>) -> Result<()> {
    let session = Session::open(config)?;
    let vibes = session.tree()?;
    println!(
        "{} on {}  (tmux -L {})",
        session.info.vibetree, session.info.host, session.info.tmux_socket
    );
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let text = tree_view::render(&vibes, &session.located.root, now(), color);
    if !text.is_empty() {
        println!("{text}");
    }
    Ok(())
}

fn print_started(node: &VibeNode) {
    println!(
        "{}: {}{}",
        display(&node.path),
        node.status.map(tree_view::status_text).unwrap_or_default(),
        node.tmux_session
            .as_ref()
            .map_or(String::new(), |session| format!(
                "  (tmux session {session})"
            ))
    );
    if let Some(worktree) = &node.worktree {
        println!(
            "  worktree {}  branch {}",
            worktree.path.display(),
            worktree.branch
        );
    }
}

pub fn start(config: Option<&Path>, vibe: VibePath) -> Result<()> {
    let session = Session::open(config)?;
    print_started(&session.vibe(&Request::Start { vibe })?);
    Ok(())
}

pub fn stop(config: Option<&Path>, vibe: VibePath) -> Result<()> {
    let session = Session::open(config)?;
    let node = session.vibe(&Request::Stop { vibe })?;
    println!(
        "{}: {}",
        display(&node.path),
        node.status.map(tree_view::status_text).unwrap_or_default()
    );
    Ok(())
}

/// Types a message into a vibe through the daemon, which refuses it while
/// the vibe starts, waits for a person, or is not running (DESIGN.md 3.5).
/// The text comes from the arguments, or from stdin when there are none or
/// the only one is `-`.
pub fn send(config: Option<&Path>, vibe: VibePath, text: &[String]) -> Result<()> {
    let stdin = std::io::stdin();
    let is_terminal = stdin.is_terminal();
    let text = message_text(text, &mut stdin.lock(), is_terminal)?;
    let request = Request::Send { vibe, text };
    let bridge = bridge_socket(
        config,
        located::config_path(config),
        std::env::var_os("VIBETREE_SOCKET"),
    )?;
    let node = match bridge {
        Some(socket) => expect_vibe(Client::at(socket).call(&request)?)?,
        None => Session::open(config)?.vibe(&request)?,
    };
    println!(
        "sent to {}: {}",
        display(&node.path),
        node.status.map(tree_view::status_text).unwrap_or_default()
    );
    Ok(())
}

/// The daemon socket to use instead of the config: `VIBETREE_SOCKET`, when
/// no vibetree.toml is found and none was given. That is a vibe in a
/// container, whose workspace is the repository, not the vibetree root.
/// Only as a fallback: an agent testing with its own daemon inherits its
/// vibe's `VIBETREE_SOCKET`, which points at the live one.
fn bridge_socket(
    file: Option<&Path>,
    config: Result<PathBuf>,
    socket: Option<OsString>,
) -> Result<Option<PathBuf>> {
    match (config, file, socket) {
        (Ok(_), _, _) => Ok(None),
        (Err(_), None, Some(socket)) => Ok(Some(PathBuf::from(socket))),
        (Err(error), _, _) => Err(error),
    }
}

fn expect_vibe(response: Response) -> Result<VibeNode> {
    match response {
        Response::Vibe(node) => Ok(node),
        other => Err(anyhow!("unexpected answer: {other:?}")),
    }
}

/// What `vibetree send` sends. Stdin is read only when it is not a
/// terminal, so a forgotten message fails instead of waiting for input.
fn message_text(
    arguments: &[String],
    stdin: &mut impl Read,
    stdin_is_terminal: bool,
) -> Result<String> {
    let from_stdin = arguments.is_empty() || arguments == ["-"];
    let text = if from_stdin {
        if stdin_is_terminal {
            bail!("say what to send: vibetree send <vibe> \"text\", or pipe the text in");
        }
        let mut input = String::new();
        stdin
            .read_to_string(&mut input)
            .map_err(|error| anyhow!("cannot read the message from stdin: {error}"))?;
        input
    } else {
        arguments.join(" ")
    };
    // A trailing newline from a pipe or heredoc would add an empty line to
    // the message before Enter.
    let text = text.trim_end().to_owned();
    if text.trim().is_empty() {
        bail!("nothing to send: the message is empty");
    }
    Ok(text)
}

pub struct SpawnArguments {
    pub parent: VibePath,
    pub name: Name,
    pub repository: Option<Name>,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub prompt: Option<String>,
    pub prompt_file: Option<PathBuf>,
    pub attach: bool,
}

pub fn spawn(config: Option<&Path>, arguments: SpawnArguments) -> Result<()> {
    let prompt = match (arguments.prompt, arguments.prompt_file) {
        (Some(prompt), None) => Some(prompt),
        (None, Some(file)) => Some(
            std::fs::read_to_string(&file)
                .map_err(|error| anyhow!("cannot read {}: {error}", file.display()))?,
        ),
        (None, None) => None,
        (Some(_), Some(_)) => bail!("use --prompt or --prompt-file, not both"),
    };
    let session = Session::open(config)?;
    let node = session.vibe(&Request::Spawn(SpawnRequest {
        parent: arguments.parent,
        name: arguments.name,
        repository: arguments.repository,
        branch: arguments.branch,
        base: arguments.base,
        prompt,
    }))?;
    print_started(&node);
    if arguments.attach {
        attach_node(&session, &node)?;
    }
    Ok(())
}

pub fn adopt(
    config: Option<&Path>,
    parent: VibePath,
    worktree: PathBuf,
    name: Option<Name>,
) -> Result<()> {
    let session = Session::open(config)?;
    let node = session.vibe(&Request::Adopt(AdoptRequest {
        parent,
        worktree,
        name,
    }))?;
    print_started(&node);
    Ok(())
}

pub fn remove(config: Option<&Path>, vibe: VibePath, force: bool) -> Result<()> {
    let session = Session::open(config)?;
    let shown = display(&vibe);
    match session.client.call(&Request::Remove { vibe, force })? {
        Response::Done { note } => {
            println!(
                "removed {shown}{}",
                note.filter(|note| !note.is_empty())
                    .map_or(String::new(), |note| format!(": {note}"))
            );
            Ok(())
        }
        other => Err(anyhow!("unexpected answer: {other:?}")),
    }
}

/// Starts the vibe if needed, then attaches this terminal to its session.
pub fn attach(config: Option<&Path>, vibe: VibePath) -> Result<()> {
    let session = Session::open(config)?;
    let node = session.vibe(&Request::Start { vibe })?;
    attach_node(&session, &node)
}

fn attach_node(session: &Session, node: &VibeNode) -> Result<()> {
    let tmux_session = node
        .tmux_session
        .clone()
        .ok_or_else(|| anyhow!("{} has no tmux session", display(&node.path)))?;
    attach_session(&session.info.tmux_socket, &format!("={tmux_session}"))
}

/// Whether this process runs inside a pane of the tmux server `socket`.
pub fn inside_server(socket: &str) -> bool {
    std::env::var_os("TMUX").is_some_and(|current| {
        let current = current.to_string_lossy();
        let server = current.split(',').next().unwrap_or_default();
        Path::new(server).file_name().and_then(|name| name.to_str()) == Some(socket)
    })
}

/// Shows `target` (a session or pane) in this terminal: switches the
/// client when already inside VibeTree's server, else replaces this
/// process with `tmux attach`, so tmux never nests.
pub fn attach_session(socket: &str, target: &str) -> Result<()> {
    if inside_server(socket) {
        let status = Command::new("tmux")
            .args(["-L", socket, "switch-client", "-t", target])
            .status()?;
        if !status.success() {
            bail!("tmux switch-client failed");
        }
        return Ok(());
    }
    let error = Command::new("tmux")
        .args(["-L", socket, "attach-session", "-t", target])
        .env_remove("TMUX")
        .exec();
    Err(anyhow!("cannot run tmux: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(arguments: &[&str], stdin: &str, is_terminal: bool) -> Result<String, String> {
        let arguments: Vec<String> = arguments
            .iter()
            .map(|&argument| argument.to_owned())
            .collect();
        message_text(&arguments, &mut stdin.as_bytes(), is_terminal)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn the_message_comes_from_the_arguments_or_stdin() {
        assert_eq!(
            text(&["please", "rebase"], "ignored", false).unwrap(),
            "please rebase"
        );
        assert_eq!(text(&["one argument"], "", true).unwrap(), "one argument");
        // A pipe or heredoc: its trailing newline is dropped, inner lines stay.
        assert_eq!(
            text(&[], "first\n  second\n", false).unwrap(),
            "first\n  second"
        );
        assert_eq!(text(&["-"], "from stdin\n", false).unwrap(), "from stdin");
    }

    #[test]
    fn containers_reach_the_daemon_through_vibetree_socket() {
        let found = || Ok(PathBuf::from("/tree/vibetree.toml"));
        let missing = || Err(anyhow!("no vibetree.toml found"));
        let socket = || Some(OsString::from("/claude/vibetree/run/test.sock"));

        // No config in reach: the socket the daemon gave the vibe.
        assert_eq!(
            bridge_socket(None, missing(), socket()).unwrap(),
            Some(PathBuf::from("/claude/vibetree/run/test.sock"))
        );
        // A config wins, so a test daemon is never bypassed for the live one.
        assert_eq!(bridge_socket(None, found(), socket()).unwrap(), None);
        // An explicit --file that cannot be read is an error, not a fallback.
        let file = Path::new("/elsewhere/vibetree.toml");
        assert!(bridge_socket(Some(file), missing(), socket()).is_err());
        // Outside a vibe the config error stands.
        let error = bridge_socket(None, missing(), None).unwrap_err();
        assert!(error.to_string().contains("no vibetree.toml"), "{error}");
    }

    #[test]
    fn a_missing_or_empty_message_is_refused() {
        let missing = text(&[], "", true).unwrap_err();
        assert!(missing.contains("say what to send"), "{missing}");
        let empty = text(&[], " \n\n", false).unwrap_err();
        assert!(empty.contains("nothing to send"), "{empty}");
        assert!(text(&[""], "", true).is_err());
    }
}
