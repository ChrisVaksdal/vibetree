//! Talking to `vibetreed`, starting it when needed.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use vibetree_core::Name;
use vibetree_core::locations::Locations;
use vibetree_core::protocol::{DaemonInfo, Request, Response};

const START_TIMEOUT: Duration = Duration::from_secs(5);
pub const LOG_FILE_NAME: &str = "daemon.log";

pub struct Client {
    socket: PathBuf,
}

impl Client {
    pub fn new(locations: &Locations, vibetree: &Name) -> Self {
        Self {
            socket: locations.socket(vibetree),
        }
    }

    /// A client for a known socket, such as `VIBETREE_SOCKET` inside a vibe.
    pub fn at(socket: PathBuf) -> Self {
        Self { socket }
    }

    /// Sends one request. Fails if no daemon is listening.
    pub fn request(&self, request: &Request) -> Result<Response> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("no daemon at {}", self.socket.display()))?;
        let mut line = serde_json::to_string(request)?;
        line.push('\n');
        stream.write_all(line.as_bytes())?;
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply)?;
        if reply.is_empty() {
            bail!("the daemon closed the connection without answering");
        }
        serde_json::from_str(&reply).context("cannot parse the daemon's answer")
    }

    /// Like [`Client::request`], but turns [`Response::Error`] into an error.
    pub fn call(&self, request: &Request) -> Result<Response> {
        match self.request(request)? {
            Response::Error { message } => Err(anyhow!(message)),
            response => Ok(response),
        }
    }

    pub fn ping(&self) -> Option<DaemonInfo> {
        match self.request(&Request::Ping) {
            Ok(Response::Pong(info)) => Some(info),
            _ => None,
        }
    }

    /// Returns the running daemon for `config_path`, starting one if needed.
    pub fn connect_or_start(
        &self,
        locations: &Locations,
        vibetree: &Name,
        config_path: &Path,
    ) -> Result<DaemonInfo> {
        if let Some(info) = self.ping() {
            return check_same_config(info, config_path);
        }
        start_daemon(locations, vibetree, config_path)?;
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(info) = self.ping() {
                return check_same_config(info, config_path);
            }
            thread::sleep(Duration::from_millis(50));
        }
        bail!(
            "the daemon did not start; see {}",
            locations
                .state_directory(vibetree)
                .join(LOG_FILE_NAME)
                .display()
        )
    }
}

fn check_same_config(info: DaemonInfo, config_path: &Path) -> Result<DaemonInfo> {
    if info.config != config_path {
        bail!(
            "the daemon for vibetree {} serves {}, not {}; two vibetrees must not share a name",
            info.vibetree,
            info.config.display(),
            config_path.display()
        );
    }
    Ok(info)
}

/// Stops the daemon behind `client`, if one runs, and starts it again with
/// `config_path`. Returns the daemon that was stopped.
pub fn restart(
    client: &Client,
    locations: &Locations,
    vibetree: &Name,
    config_path: &Path,
) -> Result<Option<DaemonInfo>> {
    let old = client.ping();
    if old.is_some() {
        client.call(&Request::Shutdown)?;
        let deadline = Instant::now() + START_TIMEOUT;
        while client.ping().is_some() {
            if Instant::now() > deadline {
                bail!("the daemon for {vibetree} did not stop");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    client.connect_or_start(locations, vibetree, config_path)?;
    Ok(old)
}

/// Restarts every daemon that answers on a socket in the runtime folder,
/// each with the config it serves.
pub fn restart_all(locations: &Locations) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(&locations.runtime) else {
        println!("no daemons run");
        return Ok(());
    };
    let mut restarted = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "sock") {
            continue;
        }
        let client = Client::at(path);
        let Some(info) = client.ping() else {
            continue;
        };
        restart(&client, locations, &info.vibetree, &info.config)?;
        let new = client
            .ping()
            .ok_or_else(|| anyhow!("the daemon for {} did not come back", info.vibetree))?;
        println!(
            "daemon for {} restarted (process {} was {})",
            info.vibetree, new.process_id, info.process_id
        );
        restarted += 1;
    }
    if restarted == 0 {
        println!("no daemons run");
    }
    Ok(())
}

/// `vibetreed` next to this executable, else from `PATH`.
fn daemon_executable() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|executable| {
            executable
                .parent()
                .map(|directory| directory.join("vibetreed"))
        })
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("vibetreed"))
}

/// Starts the daemon in its own process group, logging to the state
/// directory, so it outlives this command and the terminal.
pub fn start_daemon(locations: &Locations, vibetree: &Name, config_path: &Path) -> Result<()> {
    let state_directory = locations.state_directory(vibetree);
    std::fs::create_dir_all(&state_directory)
        .with_context(|| format!("cannot create {}", state_directory.display()))?;
    let log_path = state_directory.join(LOG_FILE_NAME);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    Command::new(daemon_executable())
        // Never keep a folder that may be deleted, such as a worktree.
        .current_dir("/")
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("cannot start vibetreed")?;
    Ok(())
}
