//! Commands that act on vibes through the daemon.

use std::io::IsTerminal;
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
        match self.client.call(request)? {
            Response::Vibe(node) => Ok(node),
            other => Err(anyhow!("unexpected answer: {other:?}")),
        }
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
