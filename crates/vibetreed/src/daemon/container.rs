//! Vibes in containers (DESIGN.md 3.8). The daemon decides where a vibe
//! runs and hands the pane a [`ContainerPlan`]; `vibetree container-exec`
//! then starts the container and enters it, in the pane.
//!
//! Hooks and the MCP server run inside the container, so they need the
//! `vibetree` binary and the daemon's socket there. Both go into
//! `~/.claude/vibetree/`, a folder every container that runs Claude Code
//! with the host's configuration already mounts.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use tokio::process::Command;
use vibetree_core::config::ResolvedEnvironment;
use vibetree_core::protocol::ContainerPlan;

use super::{Daemon, Spec, log, vibetree_executable};
use crate::tmux::Pane;

/// Label on a vibe's own container (`isolate = true`): the vibe id.
const VIBE_LABEL: &str = "vibetree.vibe";

/// Folder under the Claude configuration folder that VibeTree uses.
const BRIDGE_FOLDER: &str = "vibetree";

/// Where the daemon is with the container socket.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum ContainerSocket {
    #[default]
    Unwanted,
    /// A container vibe needs it; the server has not bound it yet.
    Requested(PathBuf),
    Listening,
}

/// What container vibes use from the host, as host paths.
pub struct Bridge {
    pub executable: PathBuf,
    pub socket: PathBuf,
}

impl Daemon {
    /// The environment a vibe's repository runs in. Vibes without a
    /// repository run on the host.
    pub(super) fn environment(&self, spec: &Spec) -> ResolvedEnvironment {
        let Some(repository) = spec
            .repository
            .as_ref()
            .and_then(|name| self.config.repository(name.as_str()))
        else {
            return ResolvedEnvironment::Host;
        };
        repository.resolve_environment(&repository.directory(&self.root()), Path::exists)
    }

    /// Whether any repository runs its vibes in a container.
    fn uses_containers(&self) -> bool {
        let root = self.root();
        self.config.repositories.iter().any(|repository| {
            repository
                .resolve_environment(&repository.directory(&root), Path::exists)
                .is_container()
        })
    }

    /// Whether a living pane of this vibetree was started in a container.
    fn runs_in_a_container(&self, panes: &[Pane]) -> bool {
        let known: Vec<String> = self
            .all_paths()
            .iter()
            .map(|path| self.vibe_id(path))
            .collect();
        panes
            .iter()
            .any(|pane| pane.container && !pane.dead && known.contains(&pane.vibe_id))
    }

    fn bridge_directory(&self) -> Result<PathBuf> {
        self.claude_directory
            .as_ref()
            .map(|directory| directory.join(BRIDGE_FOLDER))
            .ok_or_else(|| anyhow!("no Claude configuration folder (HOME is not set)"))
    }

    /// Puts `vibetree` into the bridge folder and asks the server
    /// to listen on the bridge socket.
    pub(super) fn bridge(&mut self) -> Result<Bridge> {
        let directory = self.bridge_directory()?;
        let executable = directory.join("bin").join("vibetree");
        install_static_executable(&executable)?;
        let socket = directory
            .join("run")
            .join(format!("{}.sock", self.config.vibetree.name));
        if self.container_socket == ContainerSocket::Unwanted {
            self.container_socket = ContainerSocket::Requested(socket.clone());
        }
        Ok(Bridge { executable, socket })
    }

    /// After a restart: hooks of container vibes that still run need the
    /// bridge socket again. That includes a vibe started in a container
    /// whose repository has since moved to the host: its hooks still call
    /// the bridge until it restarts.
    pub(super) fn prepare_bridge_if_used(&mut self, panes: &[Pane]) {
        if (self.uses_containers() || self.runs_in_a_container(panes))
            && let Err(error) = self.bridge()
        {
            log(format!("containers: {error:#}"));
        }
    }

    /// The socket the server should start listening on, once.
    pub fn take_container_socket(&mut self) -> Option<PathBuf> {
        match std::mem::take(&mut self.container_socket) {
            ContainerSocket::Requested(path) => {
                self.container_socket = ContainerSocket::Listening;
                Some(path)
            }
            other => {
                self.container_socket = other;
                None
            }
        }
    }

    /// The plan for running `spec` in its container, with the command and
    /// environment still in host paths.
    pub(super) fn container_plan(
        &self,
        spec: &Spec,
        environment: &ResolvedEnvironment,
        directory: &Path,
        variables: &[(String, String)],
    ) -> Result<ContainerPlan> {
        let repository_name = spec
            .repository
            .as_ref()
            .ok_or_else(|| anyhow!("a container needs a repository"))?;
        let repository = self.repository(repository_name)?;
        let workspace = repository.directory(&self.root());
        let claude_directory = self
            .claude_directory
            .clone()
            .ok_or_else(|| anyhow!("no Claude configuration folder (HOME is not set)"))?;
        let caches: Vec<(String, PathBuf)> = repository
            .caches
            .iter()
            .filter_map(|name| {
                self.config
                    .caches
                    .get(name)
                    .map(|mount_point| (format!("vibetree-cache-{name}"), mount_point.clone()))
            })
            .collect();

        let (config, override_config) = match environment {
            ResolvedEnvironment::Host => bail!("{repository_name} runs on the host"),
            ResolvedEnvironment::Devcontainer { file } => {
                if !repository.devices.is_empty() {
                    log(format!(
                        "{repository_name}: devices apply to image environments only; a devcontainer declares its own in runArgs"
                    ));
                }
                (file.clone(), false)
            }
            ResolvedEnvironment::Image { image } => (
                self.image_config(
                    repository_name.as_str(),
                    image,
                    &claude_directory,
                    &repository.devices,
                )?,
                true,
            ),
            ResolvedEnvironment::Compose { .. } => bail!(
                "compose environments are not supported yet; describe the compose service in a devcontainer.json (dockerComposeFile, service) instead"
            ),
        };

        Ok(ContainerPlan {
            workspace,
            config,
            override_config,
            id_labels: if spec.isolate {
                vec![format!("{VIBE_LABEL}={}", self.vibe_id(&spec.path))]
            } else {
                Vec::new()
            },
            mounts: caches
                .iter()
                .map(|(volume, mount_point)| {
                    format!(
                        "type=volume,source={volume},target={}",
                        mount_point.display()
                    )
                })
                .collect(),
            claude_directory,
            directory: directory.to_path_buf(),
            environment: variables.to_vec(),
        })
    }

    /// A devcontainer.json for `environment = { image = ... }`: the image,
    /// the host's Claude configuration, and the configured devices.
    fn image_config(
        &self,
        repository: &str,
        image: &str,
        claude_directory: &Path,
        devices: &[PathBuf],
    ) -> Result<PathBuf> {
        const CLAUDE_TARGET: &str = "/vibetree/claude";
        let config = serde_json::json!({
            "image": image,
            "mounts": [format!(
                "source={},target={CLAUDE_TARGET},type=bind",
                claude_directory.display()
            )],
            "remoteEnv": { "CLAUDE_CONFIG_DIR": CLAUDE_TARGET },
            "runArgs": devices
                .iter()
                .flat_map(|device| ["--device".to_owned(), device.display().to_string()])
                .collect::<Vec<_>>(),
        });
        let path = self
            .state_path
            .parent()
            .ok_or_else(|| anyhow!("state file has no folder"))?
            .join("containers")
            .join(format!("{repository}.json"));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        std::fs::write(&path, serde_json::to_string_pretty(&config)?)
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(path)
    }

    /// Removes the container of a vibe that had its own. The repository's
    /// shared containers are never removed.
    pub(super) async fn remove_own_container(&self, spec: &Spec) -> Option<String> {
        if !spec.isolate {
            return None;
        }
        let label = format!("label={VIBE_LABEL}={}", self.vibe_id(&spec.path));
        let output = Command::new("docker")
            .args(["ps", "--all", "--quiet", "--filter", &label])
            .output()
            .await
            .ok()?;
        let identifiers: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        if identifiers.is_empty() {
            return None;
        }
        let removed = Command::new("docker")
            .args(["rm", "--force"])
            .args(&identifiers)
            .output()
            .await;
        Some(match removed {
            Ok(output) if output.status.success() => "removed its container".to_owned(),
            _ => format!(
                "could not remove its container ({})",
                identifiers.join(", ")
            ),
        })
    }
}

/// The `vibetree` that runs inside containers: `VIBETREE_CONTAINER_EXECUTABLE`,
/// else the host's own. A static (musl) build runs in any container; a
/// glibc build only where the container's C library is new enough, which
/// `vibetree container-exec` checks.
fn container_executable() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("VIBETREE_CONTAINER_EXECUTABLE") {
        return Ok(PathBuf::from(path));
    }
    let host = vibetree_executable();
    if host.is_absolute() {
        return Ok(host);
    }
    which(&host).ok_or_else(|| anyhow!("cannot find {}", host.display()))
}

fn which(program: &Path) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join(program))
            .find(|candidate| candidate.is_file())
    })
}

/// Copies the container's `vibetree` to `target` when it differs. The copy goes
/// in beside it and is renamed over, so a container running the old one is
/// not disturbed.
fn install_static_executable(target: &Path) -> Result<()> {
    let source = container_executable()?;
    let source_contents =
        std::fs::read(&source).with_context(|| format!("cannot read {}", source.display()))?;
    if std::fs::read(target).is_ok_and(|existing| existing == source_contents) {
        return Ok(());
    }
    let directory = target
        .parent()
        .ok_or_else(|| anyhow!("{} has no folder", target.display()))?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("cannot create {}", directory.display()))?;
    let temporary = target.with_extension("new");
    std::fs::write(&temporary, &source_contents)
        .with_context(|| format!("cannot write {}", temporary.display()))?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&temporary, target)
        .with_context(|| format!("cannot replace {}", target.display()))?;
    log(format!("installed {} for containers", target.display()));
    Ok(())
}
