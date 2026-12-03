//! Thin wrapper around the `tmux` command line, on VibeTree's own tmux
//! server (`tmux -L <socket>`).
//!
//! Sessions and panes are tagged with user options so the daemon can find
//! them again after a restart:
//! - pane option `@vibetree_id`: the full vibe id. A pane option, because
//!   the UI swaps panes into its own window (DESIGN.md 3.4).
//! - pane option `@vibetree_role`: `main` or `shell`
//! - pane option `@vibetree_environment`: `host` or `container`, where the
//!   pane's process was started. It belongs to the process, not to the
//!   config, which may have moved the repository since.
//! - session option `@vibetree_session_id`: the vibe whose home the session
//!   is, so a pane swapped elsewhere still knows where it belongs
//! - pane option `@vibetree_started`: when the pane's runner started, in
//!   seconds since the Unix epoch. `vibetree container-exec` moves it to
//!   when the container was ready. tmux keeps it across daemon restarts,
//!   and tmux has no start time of its own for a pane.
//!
//! Sessions made before pane ids existed carry `@vibetree_id` as a session
//! option; `#{@vibetree_id}` falls back to it, so they keep working.
//!
//! Panes are always addressed by id (`%3`), never by window index, because
//! the user's tmux.conf may change `base-index`.

use std::path::Path;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

pub const ROLE_MAIN: &str = "main";
pub const ROLE_SHELL: &str = "shell";
/// Also set by `vibetree container-exec`, which spells it out.
const STARTED_OPTION: &str = "@vibetree_started";

const ENVIRONMENT_HOST: &str = "host";
const ENVIRONMENT_CONTAINER: &str = "container";

/// Environment variables that must not leak from the daemon's own
/// environment into vibe sessions.
const SCRUBBED_VARIABLES: [&str; 4] = ["TMUX", "TMUX_PANE", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"];

#[derive(Debug, Clone)]
pub struct Tmux {
    socket: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    pub session: String,
    /// Empty when the pane does not belong to a vibe.
    pub vibe_id: String,
    /// The vibe whose home this pane's session is. Empty for sessions that
    /// are not vibe sessions, and for sessions made by older versions.
    pub session_vibe_id: String,
    /// Empty when the pane was not created by VibeTree.
    pub role: String,
    pub pane_id: String,
    pub dead: bool,
    pub dead_status: Option<i32>,
    /// Last output in the pane's window, in seconds since the Unix epoch.
    /// Per window: a companion shell in a split counts too.
    pub activity: Option<u64>,
    /// Set by `vibetree container-exec` while it prepares the container.
    pub preparing: bool,
    /// The pane's process was started in a container rather than on the
    /// host.
    pub container: bool,
    /// When the runner started (`@vibetree_started`). Missing on panes
    /// made by older versions.
    pub started: Option<u64>,
    /// When the process exited, for a dead pane (`pane_dead_time`).
    pub dead_since: Option<u64>,
    /// The pane's process id (`pane_pid`).
    pub process: Option<u32>,
}

/// Where the companion shell goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionPlacement {
    Window,
    Split,
}

#[derive(Clone, Copy)]
pub struct NewSession<'a> {
    pub name: &'a str,
    pub vibe_id: &'a str,
    pub directory: &'a Path,
    pub environment: &'a [(String, String)],
    /// Empty: the user's default shell.
    pub command: &'a [String],
    pub window_name: &'a str,
    /// `command` runs in a container (through `vibetree container-exec`).
    pub container: bool,
}

impl Tmux {
    pub fn new(socket: impl Into<String>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn socket(&self) -> &str {
        &self.socket
    }

    async fn run<I, S>(&self, arguments: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut command = Command::new("tmux");
        command.arg("-L").arg(&self.socket).args(arguments);
        // A server started by this command keeps this folder as its own.
        // If that folder is deleted (a removed worktree), tmux 3.8 ignores
        // `-c` and starts every new pane in the deleted folder.
        command.current_dir("/");
        for variable in SCRUBBED_VARIABLES {
            command.env_remove(variable);
        }
        let output = command.output().await.context("cannot run tmux")?;
        if !output.status.success() {
            bail!("tmux: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    }

    /// All panes on the server. Empty when no server is running.
    /// The server's own folder, if it has been deleted. tmux then starts
    /// new panes there whatever `-c` says, until the server restarts.
    pub async fn lost_directory(&self) -> Option<String> {
        let process = self.run(["display-message", "-p", "#{pid}"]).await.ok()?;
        let directory = std::fs::read_link(format!("/proc/{}/cwd", process.trim())).ok()?;
        let directory = directory.to_string_lossy().into_owned();
        directory.strip_suffix(" (deleted)").map(str::to_owned)
    }

    pub async fn panes(&self) -> Result<Vec<Pane>> {
        // The pane id goes last: it is never empty, so trimming the output
        // cannot drop an empty trailing field.
        //
        // Panes from versions before `@vibetree_environment` are told apart
        // by their start command instead: a container pane runs
        // `vibetree container-exec`. tmux matches it, so the command itself
        // (a prompt can hold newlines) never reaches this output.
        const FORMAT: &str = "#{session_name}\t#{@vibetree_id}\t#{@vibetree_session_id}\t#{@vibetree_role}\t#{pane_dead}\t#{pane_dead_status}\t#{window_activity}\t#{@vibetree_preparing}\t#{@vibetree_environment}\t#{m:*vibetree container-exec *,#{pane_start_command}}\t#{@vibetree_started}\t#{pane_dead_time}\t#{pane_pid}\t#{pane_id}";
        let output = match self.run(["list-panes", "-a", "-F", FORMAT]).await {
            Ok(output) => output,
            Err(error) if is_no_server(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        Ok(output
            .lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                let [
                    session,
                    vibe_id,
                    session_vibe_id,
                    role,
                    dead,
                    dead_status,
                    activity,
                    preparing,
                    environment,
                    started_by_container_exec,
                    started,
                    dead_since,
                    process,
                    pane_id,
                ] = fields.as_slice()
                else {
                    return None;
                };
                Some(Pane {
                    session: (*session).to_owned(),
                    vibe_id: (*vibe_id).to_owned(),
                    session_vibe_id: (*session_vibe_id).to_owned(),
                    role: (*role).to_owned(),
                    pane_id: (*pane_id).to_owned(),
                    dead: *dead == "1",
                    dead_status: dead_status.parse().ok(),
                    activity: activity.parse().ok(),
                    preparing: !preparing.is_empty(),
                    container: started_in_container(environment, started_by_container_exec),
                    started: started.parse().ok(),
                    dead_since: dead_since.parse().ok(),
                    process: process.parse().ok(),
                })
            })
            .collect())
    }

    /// Creates a detached session and returns the id of its pane.
    ///
    /// `remain-on-exit` is set server-wide in the same tmux invocation, so
    /// even a command that exits at once leaves its pane and exit status.
    pub async fn new_session(&self, session: &NewSession<'_>) -> Result<String> {
        let mut arguments: Vec<String> = [
            "start-server",
            ";",
            "set-option",
            "-gw",
            "remain-on-exit",
            "on",
            ";",
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            session.name,
            "-n",
            session.window_name,
            "-c",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        arguments.push(session.directory.to_string_lossy().into_owned());
        for (name, value) in session.environment {
            arguments.push("-e".into());
            arguments.push(format!("{name}={value}"));
        }
        arguments.extend(session.command.iter().cloned());

        let pane_id = self.run(&arguments).await?;
        // Without -p or -w, set-option on a pane target sets the option of
        // the pane's session. (`=name` is not accepted here: set-option
        // takes a pane target.)
        self.run([
            "set-option",
            "-t",
            &pane_id,
            "@vibetree_session_id",
            session.vibe_id,
        ])
        .await?;
        self.tag_pane(&pane_id, session.vibe_id, ROLE_MAIN, session.container)
            .await?;
        Ok(pane_id)
    }

    /// Adds a companion shell to the session `shell.name` and returns its
    /// pane id. A window gets `shell.window_name`.
    pub async fn add_companion(
        &self,
        shell: &NewSession<'_>,
        main_pane: &str,
        placement: CompanionPlacement,
    ) -> Result<String> {
        let NewSession {
            name: session,
            vibe_id,
            directory,
            environment,
            command,
            window_name,
            container,
        } = *shell;
        let directory = directory.to_string_lossy().into_owned();
        let session_target = format!("={session}:");
        let mut arguments: Vec<String> = match placement {
            CompanionPlacement::Window => vec![
                "new-window".into(),
                "-d".into(),
                "-t".into(),
                session_target,
                "-n".into(),
                window_name.into(),
            ],
            CompanionPlacement::Split => vec![
                "split-window".into(),
                "-d".into(),
                "-h".into(),
                "-t".into(),
                main_pane.into(),
            ],
        };
        arguments.extend([
            "-P".into(),
            "-F".into(),
            "#{pane_id}".into(),
            "-c".into(),
            directory,
        ]);
        for (name, value) in environment {
            arguments.push("-e".into());
            arguments.push(format!("{name}={value}"));
        }
        arguments.extend(command.iter().cloned());
        let pane_id = self.run(&arguments).await?;
        self.tag_pane(&pane_id, vibe_id, ROLE_SHELL, container)
            .await?;
        Ok(pane_id)
    }

    async fn tag_pane(
        &self,
        pane_id: &str,
        vibe_id: &str,
        role: &str,
        container: bool,
    ) -> Result<()> {
        let environment = if container {
            ENVIRONMENT_CONTAINER
        } else {
            ENVIRONMENT_HOST
        };
        let started = crate::state::now().to_string();
        self.run([
            "set-option",
            "-p",
            "-t",
            pane_id,
            "@vibetree_id",
            vibe_id,
            ";",
            "set-option",
            "-p",
            "-t",
            pane_id,
            "@vibetree_role",
            role,
            ";",
            "set-option",
            "-p",
            "-t",
            pane_id,
            "@vibetree_environment",
            environment,
            ";",
            "set-option",
            "-p",
            "-t",
            pane_id,
            STARTED_OPTION,
            &started,
        ])
        .await
        .map(drop)
    }

    /// Records when a pane's runner started, for panes made by versions
    /// that did not.
    pub async fn set_started(&self, pane_id: &str, started: u64) -> Result<()> {
        self.run([
            "set-option",
            "-p",
            "-t",
            pane_id,
            STARTED_OPTION,
            &started.to_string(),
        ])
        .await
        .map(drop)
    }

    /// Gives a pane from an older version its pane-level vibe id, and its
    /// session the home mark. Its session still holds the id at this point.
    pub async fn tag_older_pane(&self, pane: &Pane) -> Result<()> {
        self.run([
            "set-option",
            "-p",
            "-t",
            &pane.pane_id,
            "@vibetree_id",
            &pane.vibe_id,
            ";",
            "set-option",
            "-t",
            &pane.pane_id,
            "@vibetree_session_id",
            &pane.vibe_id,
        ])
        .await
        .map(drop)
    }

    /// Kills one pane; a pane that is already gone is not an error.
    pub async fn kill_pane(&self, pane_id: &str) -> Result<()> {
        match self.run(["kill-pane", "-t", pane_id]).await {
            Err(error) if !is_no_server(&error) && !error.to_string().contains("can't find") => {
                Err(error)
            }
            _ => Ok(()),
        }
    }

    pub async fn kill_session(&self, session: &str) -> Result<()> {
        let target = format!("={session}");
        match self.run(["kill-session", "-t", &target]).await {
            Ok(_) => Ok(()),
            Err(error) if is_no_server(&error) || error.to_string().contains("can't find") => {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Pastes text into a pane as one paste (bracketed when the program
    /// asked for it), so several lines arrive as one message.
    pub async fn paste(&self, pane_id: &str, text: &str) -> Result<()> {
        self.run([
            "set-buffer",
            "-b",
            "vibetree-send",
            "--",
            text,
            ";",
            "paste-buffer",
            "-p",
            "-d",
            "-b",
            "vibetree-send",
            "-t",
            pane_id,
        ])
        .await
        .map(drop)
    }

    pub async fn press_enter(&self, pane_id: &str) -> Result<()> {
        self.run(["send-keys", "-t", pane_id, "Enter"])
            .await
            .map(drop)
    }

    /// The last `lines` lines of a pane, scrollback included, without
    /// trailing blank lines.
    pub async fn capture_tail(&self, pane_id: &str, lines: usize) -> Result<String> {
        let start = format!("-{lines}");
        let text = self
            .run(["capture-pane", "-p", "-J", "-S", &start, "-t", pane_id])
            .await?;
        let all: Vec<&str> = text.trim_end().lines().collect();
        Ok(all[all.len().saturating_sub(lines)..].join("\n"))
    }

    pub async fn capture(&self, pane_id: &str) -> Result<String> {
        self.run(["capture-pane", "-p", "-t", pane_id]).await
    }

    /// Sets a session option through any pane of the session.
    pub async fn set_session_option(&self, pane_id: &str, name: &str, value: &str) -> Result<()> {
        self.run(["set-option", "-t", pane_id, name, value])
            .await
            .map(drop)
    }

    pub async fn global_option(&self, name: &str) -> Result<String> {
        self.run(["show-options", "-gqv", name]).await
    }

    pub async fn set_global_option(&self, name: &str, value: &str) -> Result<()> {
        match self.run(["set-option", "-g", name, value]).await {
            Err(error) if is_no_server(&error) => Ok(()),
            result => result.map(drop),
        }
    }

    /// Binds `prefix + key` to a command, on this server only.
    pub async fn bind(&self, key: &str, command: &[&str]) -> Result<()> {
        let mut arguments = vec!["bind-key", key];
        arguments.extend_from_slice(command);
        self.run(arguments).await.map(drop)
    }

    /// Binds a key without the prefix, on this server only.
    pub async fn bind_root(&self, key: &str, command: &[&str]) -> Result<()> {
        let mut arguments = vec!["bind-key", "-n", key];
        arguments.extend_from_slice(command);
        self.run(arguments).await.map(drop)
    }

    /// Removes a root binding that an earlier VibeTree version made,
    /// leaving the user's own bindings alone.
    pub async fn unbind_root_if_ours(&self, key: &str) -> Result<()> {
        let binding = self
            .run(["list-keys", "-T", "root", key])
            .await
            .unwrap_or_default();
        if binding.contains("@vibetree_") {
            self.run(["unbind-key", "-n", key]).await?;
        }
        Ok(())
    }

    pub async fn kill_server(&self) -> Result<()> {
        match self.run(["kill-server"]).await {
            Err(error) if !is_no_server(&error) => Err(error),
            _ => Ok(()),
        }
    }
}

/// No server, or one that shut down while the command ran: killing the
/// last pane ends the server, and a kill-session racing it gets "server
/// exited unexpectedly".
fn is_no_server(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("no server running")
        || message.contains("error connecting to")
        || message.contains("server exited unexpectedly")
}

/// Whether a pane's process was started in a container: its
/// `@vibetree_environment` tag, or for an untagged pane from an older
/// version, whether tmux matched its start command to `container-exec`.
fn started_in_container(environment: &str, started_by_container_exec: &str) -> bool {
    match environment {
        ENVIRONMENT_CONTAINER => true,
        ENVIRONMENT_HOST => false,
        _ => started_by_container_exec == "1",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_tag_wins_over_the_start_command() {
        assert!(started_in_container("container", "0"));
        assert!(!started_in_container("host", "1"));
        assert!(started_in_container("", "1"));
        assert!(!started_in_container("", "0"));
    }
}
