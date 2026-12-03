//! `vibetree container-exec`: what a vibe's pane runs when the vibe lives in
//! a container (DESIGN.md 3.8). It runs on the host, inside the pane, so a
//! slow first build shows its progress there and never blocks the daemon:
//!
//! 1. `devcontainer up` starts (or finds) the container.
//! 2. The container's mounts give the map from host to container paths.
//! 3. `devcontainer exec` replaces this process with the command, in the
//!    container, in the vibe's directory.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use vibetree_core::protocol::ContainerPlan;

/// The shell script that `devcontainer exec` runs: change to the vibe's
/// directory, then run the command, or a login shell when there is none.
const ENTER_SCRIPT: &str = r#"cd "$1" || exit 1; shift
if [ "$#" -eq 0 ]; then
  if command -v bash >/dev/null 2>&1; then set -- bash -l; else set -- sh -l; fi
fi
exec "$@""#;

pub fn run(plan: &str, command: Vec<String>) -> Result<ExitCode> {
    let plan: ContainerPlan =
        serde_json::from_str(plan).context("the container plan is not valid JSON")?;
    mark_preparing(true);
    let prepared = prepare(&plan);
    mark_preparing(false);
    let (map, directory) = prepared?;

    let mut exec = Command::new("devcontainer");
    exec.current_dir(&plan.workspace).arg("exec");
    selection_arguments(&mut exec, &plan);
    for (name, value) in &plan.environment {
        exec.arg("--remote-env")
            .arg(format!("{name}={}", map.translate_text(value)));
    }
    exec.args(["sh", "-c", ENTER_SCRIPT, "vibetree", &directory]);
    exec.args(command.iter().map(|argument| map.translate_text(argument)));
    // Only returns on failure.
    let error = exec.exec();
    Err(anyhow!("cannot run devcontainer exec: {error}"))
}

/// Tells the daemon, through a pane option, that this pane is still
/// preparing its container: a quiet build is then `starting`, not a vibe
/// waiting for an answer. When preparation ends, the pane's start time
/// (`@vibetree_started`) moves to now, the moment the runner begins, in
/// the same tmux command so the daemon never sees one without the other.
fn mark_preparing(preparing: bool) {
    let (Ok(socket), Ok(pane)) = (
        std::env::var("VIBETREE_TMUX_SOCKET"),
        std::env::var("TMUX_PANE"),
    ) else {
        return;
    };
    let mut command = Command::new("tmux");
    command.args(["-L", &socket, "set-option", "-p", "-t", &pane]);
    if preparing {
        command.args(["@vibetree_preparing", "1"]);
    } else {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        command.args(["@vibetree_started", &started.to_string()]);
        command.args([";", "set-option", "-p", "-t", &pane]);
        command.args(["-u", "@vibetree_preparing"]);
    }
    let _ = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Starts the container and works out the path map and the directory to
/// run in.
fn prepare(plan: &ContainerPlan) -> Result<(PathMap, String)> {
    let container = up(plan)?;
    let mounts = mounts(&container.container_id)?;
    let map = PathMap::new(&mounts, &plan.claude_directory)?;
    check_bridge(&container.container_id, &map);

    let directory = map.translate_path(&plan.directory).unwrap_or_else(|| {
        eprintln!(
            "vibetree: {} is not mounted in the container; starting in {}",
            plan.directory.display(),
            container.remote_workspace_folder
        );
        container.remote_workspace_folder.clone()
    });
    Ok((map, directory))
}

/// `--workspace-folder`, `--config` and `--id-label`: which container. `up`
/// and `exec` must agree on them.
fn selection_arguments(command: &mut Command, plan: &ContainerPlan) {
    command.arg("--workspace-folder").arg(&plan.workspace);
    command
        .arg(if plan.override_config {
            "--override-config"
        } else {
            "--config"
        })
        .arg(&plan.config);
    for label in &plan.id_labels {
        command.arg("--id-label").arg(label);
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpResult {
    outcome: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    container_id: Option<String>,
    #[serde(default)]
    remote_workspace_folder: Option<String>,
}

struct Container {
    container_id: String,
    remote_workspace_folder: String,
}

/// `devcontainer up`. Its log goes to the pane; its result is the last line
/// of its output.
fn up(plan: &ContainerPlan) -> Result<Container> {
    eprintln!(
        "vibetree: starting the container for {}",
        plan.workspace.display()
    );
    // devcontainer fails without a working folder, and the pane's may be
    // gone; the repository's always exists.
    let mut command = Command::new("devcontainer");
    command.current_dir(&plan.workspace).arg("up");
    selection_arguments(&mut command, plan);
    for mount in &plan.mounts {
        command.arg("--mount").arg(mount);
    }
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("cannot run devcontainer; install it with `npm install -g @devcontainers/cli`")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let result: UpResult = stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str(line).ok())
        .ok_or_else(|| anyhow!("devcontainer up gave no result:\n{stdout}"))?;
    let explanation = || {
        [result.description.as_deref(), result.message.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(": ")
    };
    let Some(container_id) = result.container_id.clone() else {
        bail!("devcontainer up failed: {}", explanation());
    };
    if result.outcome != "success" {
        // A lifecycle command failed (postCreateCommand, postAttachCommand),
        // but the container runs. Say so and carry on.
        eprintln!("vibetree: warning: {}", explanation());
    }
    Ok(Container {
        container_id,
        remote_workspace_folder: result
            .remote_workspace_folder
            .unwrap_or_else(|| "/".to_owned()),
    })
}

/// Hooks and the MCP server run the `vibetree` the daemon put into the
/// Claude folder. A build linked against a newer C library than the
/// container's does not start there: say so, since statuses then stay
/// stale, and carry on.
fn check_bridge(container_id: &str, map: &PathMap) {
    let executable = format!("{}/vibetree/bin/vibetree", map.claude.1);
    let works = Command::new("docker")
        .args(["exec", container_id, &executable, "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !works {
        eprintln!(
            "vibetree: warning: {executable} does not run in this container, so the tree will not see this vibe's status. Install a static build (cargo build --release --target x86_64-unknown-linux-musl) as vibetree and restart the daemon."
        );
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    #[serde(rename = "Type")]
    kind: String,
    source: PathBuf,
    destination: PathBuf,
}

fn mounts(container_id: &str) -> Result<Vec<Mount>> {
    let output = Command::new("docker")
        .args(["inspect", "--format", "{{json .Mounts}}", container_id])
        .stderr(Stdio::inherit())
        .output()
        .context("cannot run docker")?;
    if !output.status.success() {
        bail!("docker inspect {container_id} failed");
    }
    serde_json::from_slice(&output.stdout).context("cannot read the container's mounts")
}

/// Host folders bind-mounted into the container, and where they appear
/// there.
#[derive(Debug)]
struct PathMap {
    /// Longest host path first, so the most specific mount wins.
    binds: Vec<(PathBuf, PathBuf)>,
    /// The Claude folder: (host, container), as text for rewriting JSON
    /// and other arguments that embed paths.
    claude: (String, String),
}

impl PathMap {
    fn new(mounts: &[Mount], claude_directory: &Path) -> Result<Self> {
        let mut binds: Vec<(PathBuf, PathBuf)> = mounts
            .iter()
            .filter(|mount| mount.kind == "bind")
            .map(|mount| (mount.source.clone(), mount.destination.clone()))
            .collect();
        binds.sort_by_key(|(source, _)| std::cmp::Reverse(source.as_os_str().len()));
        let mut map = Self {
            binds,
            claude: (String::new(), String::new()),
        };
        let host = canonical(claude_directory);
        let container = map.translate_path(&host).ok_or_else(|| {
            anyhow!(
                "the container does not mount {} (Claude Code's configuration). Add it to devcontainer.json:\n  \"mounts\": [\"source=${{localEnv:HOME}}/.claude,target=/home/<user>/.claude,type=bind\"]",
                host.display()
            )
        })?;
        map.claude = (host.to_string_lossy().into_owned(), container);
        Ok(map)
    }

    /// The container path of a host path, if a bind mount covers it.
    fn translate_path(&self, host: &Path) -> Option<String> {
        let host = canonical(host);
        self.binds.iter().find_map(|(source, destination)| {
            let rest = host.strip_prefix(source).ok()?;
            let translated = if rest.as_os_str().is_empty() {
                destination.clone()
            } else {
                destination.join(rest)
            };
            Some(translated.to_string_lossy().into_owned())
        })
    }

    /// Rewrites the host Claude folder wherever it appears in `text`: hook
    /// commands, the MCP config and the daemon socket all live under it.
    fn translate_text(&self, text: &str) -> String {
        let (host, container) = &self.claude;
        if host.is_empty() {
            return text.to_owned();
        }
        text.replace(host.as_str(), container)
    }
}

/// Resolves symlinks where possible: docker reports real paths.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> PathMap {
        let mounts = vec![
            Mount {
                kind: "bind".into(),
                source: "/home/me/src/web".into(),
                destination: "/workspaces/web".into(),
            },
            Mount {
                kind: "bind".into(),
                source: "/home/me/.claude".into(),
                destination: "/home/ubuntu/.claude".into(),
            },
            Mount {
                kind: "volume".into(),
                source: "/var/lib/docker/volumes/cache".into(),
                destination: "/cache".into(),
            },
        ];
        PathMap::new(&mounts, Path::new("/home/me/.claude")).unwrap()
    }

    #[test]
    fn translates_paths_under_mounts() {
        let map = map();
        assert_eq!(
            map.translate_path(Path::new("/home/me/src/web/.worktrees/fix")),
            Some("/workspaces/web/.worktrees/fix".to_owned())
        );
        assert_eq!(
            map.translate_path(Path::new("/home/me/src/web")),
            Some("/workspaces/web".to_owned())
        );
        assert_eq!(map.translate_path(Path::new("/home/me/src/webapp")), None);
        assert_eq!(map.translate_path(Path::new("/elsewhere")), None);
    }

    #[test]
    fn rewrites_the_claude_folder_inside_arguments() {
        let map = map();
        assert_eq!(
            map.translate_text(r#"{"command":"'/home/me/.claude/vibetree/bin/vibetree' hook"}"#),
            r#"{"command":"'/home/ubuntu/.claude/vibetree/bin/vibetree' hook"}"#
        );
    }

    #[test]
    fn a_container_without_the_claude_folder_is_refused() {
        let mounts = vec![Mount {
            kind: "bind".into(),
            source: "/home/me/src/web".into(),
            destination: "/workspaces/web".into(),
        }];
        let error = PathMap::new(&mounts, Path::new("/home/me/.claude")).unwrap_err();
        assert!(error.to_string().contains("does not mount"));
    }
}
