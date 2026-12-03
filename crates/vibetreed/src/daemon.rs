//! The daemon's model of one vibetree: declared vibes from config, spawned
//! vibes from state, and live status from tmux.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use vibetree_core::config::{
    Config, DEFAULT_BRANCH_PREFIX, Prompt, Repository, RepositoryChoice, ShellLocation,
    StartPolicy, Template,
};
use vibetree_core::locations::Locations;
use vibetree_core::protocol::{
    AdoptRequest, DaemonInfo, Origin, PROTOCOL_VERSION, SpawnRequest, VibeNode, Worktree,
};
use vibetree_core::{Name, Runner, VibeId, VibePath, VibeStatus, name};

use crate::git;
use crate::state::{STATE_FILE_NAME, SpawnedSpec, State, VibeRecord, now};
use crate::tmux::{CompanionPlacement, NewSession, Pane, ROLE_MAIN, ROLE_SHELL, Tmux};

/// Name of the automatic companion shell child.
pub const COMPANION_NAME: &str = "shell";

/// The supervisor does not restart an `always` vibe more often than this.
const RESTART_INTERVAL: Duration = Duration::from_secs(30);

pub fn log(message: impl AsRef<str>) {
    eprintln!("[{}] {}", now(), message.as_ref());
}

pub struct Daemon {
    config_path: PathBuf,
    config_directory: PathBuf,
    config: Config,
    config_modified: Option<SystemTime>,
    home: Option<PathBuf>,
    claude_directory: Option<PathBuf>,
    host: Name,
    tmux: Tmux,
    socket_path: PathBuf,
    state_path: PathBuf,
    state: State,
    last_started: HashMap<VibePath, Instant>,
}

/// The effective definition of a vibe, declared or spawned.
#[derive(Debug, Clone)]
struct Spec {
    path: VibePath,
    origin: Origin,
    description: Option<String>,
    runner: Option<Runner>,
    repository: Option<Name>,
    /// Declared with `worktree = true`.
    wants_worktree: bool,
    start: StartPolicy,
    prompt: Option<Prompt>,
    arguments: Vec<String>,
    companion_shell: ShellLocation,
    worktree: Option<Worktree>,
}

/// Live tmux facts about one vibe.
#[derive(Debug, Default)]
struct Live<'a> {
    main: Option<&'a Pane>,
    shell: Option<&'a Pane>,
}

impl Live<'_> {
    fn status(&self) -> VibeStatus {
        match self.main {
            None => VibeStatus::Dormant,
            Some(pane) if pane.dead => VibeStatus::Exited {
                code: pane.dead_status,
            },
            Some(_) => VibeStatus::Running,
        }
    }

    fn session(&self) -> Option<&str> {
        self.main.or(self.shell).map(|pane| pane.session.as_str())
    }
}

impl Daemon {
    pub fn open(config_path: &Path, locations: &Locations, host: Name) -> Result<Self> {
        let config_path = config_path
            .canonicalize()
            .with_context(|| format!("cannot find {}", config_path.display()))?;
        let config_directory = config_path
            .parent()
            .ok_or_else(|| anyhow!("config path has no directory"))?
            .to_path_buf();
        let (config, config_modified) = read_config(&config_path)?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let claude_directory = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".claude")));
        let state_path = locations
            .state_directory(&config.vibetree.name)
            .join(STATE_FILE_NAME);
        let state = State::load(&state_path)?;
        Ok(Self {
            socket_path: locations.socket(&config.vibetree.name),
            tmux: Tmux::new(locations.tmux_socket.clone()),
            config_path,
            config_directory,
            config,
            config_modified,
            home,
            claude_directory,
            host,
            state_path,
            state,
            last_started: HashMap::new(),
        })
    }

    pub fn info(&self) -> DaemonInfo {
        DaemonInfo {
            protocol_version: PROTOCOL_VERSION,
            vibetree: self.config.vibetree.name.clone(),
            host: self.host.clone(),
            config: self.config_path.clone(),
            process_id: std::process::id(),
            tmux_socket: self.tmux.socket().to_owned(),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn tmux(&self) -> &Tmux {
        &self.tmux
    }

    fn root(&self) -> PathBuf {
        self.config
            .root(&self.config_directory, self.home.as_deref())
    }

    fn save(&self) -> Result<()> {
        self.state.save(&self.state_path)
    }

    /// Reloads `vibetree.toml` when it changed on disk. An invalid file is
    /// reported and the previous config stays in use.
    pub fn reload_if_changed(&mut self) {
        let modified = std::fs::metadata(&self.config_path)
            .and_then(|metadata| metadata.modified())
            .ok();
        if modified == self.config_modified {
            return;
        }
        self.config_modified = modified;
        match read_config(&self.config_path) {
            Ok((config, _)) if config.vibetree.name != self.config.vibetree.name => log(format!(
                "ignoring config change: the vibetree name changed to {}, restart the daemon",
                config.vibetree.name
            )),
            Ok((config, _)) => {
                self.config = config;
                log("config reloaded");
            }
            Err(error) => log(format!("ignoring invalid config: {error:#}")),
        }
    }

    fn vibe_id(&self, path: &VibePath) -> String {
        VibeId::new(
            self.host.clone(),
            self.config.vibetree.name.clone(),
            path.clone(),
        )
        .to_string()
    }

    fn repository(&self, name: &Name) -> Result<&Repository> {
        self.config
            .repository(name.as_str())
            .ok_or_else(|| anyhow!("repository {name} is not in the config"))
    }

    fn repository_directory(&self, name: &Name) -> Result<PathBuf> {
        Ok(self.repository(name)?.directory(&self.root()))
    }

    fn spec(&self, path: &VibePath) -> Option<Spec> {
        let record = self.state.vibes.get(path);
        if let Some(vibe) = self.config.vibe(path) {
            let repository = vibe
                .repository
                .as_ref()
                .and_then(|name| self.config.repository(name.as_str()));
            return Some(Spec {
                path: path.clone(),
                origin: Origin::Declared,
                description: vibe.description.clone(),
                runner: vibe.runner.clone(),
                repository: vibe.repository.clone(),
                wants_worktree: vibe.worktree,
                start: vibe.start,
                prompt: vibe.prompt.clone(),
                arguments: vibe.arguments.clone(),
                companion_shell: self
                    .config
                    .companion_shell(vibe.companion_shell, repository)
                    .location,
                worktree: record.and_then(|record| record.worktree.clone()),
            });
        }
        let record = record?;
        let spawned = record.spawned.as_ref()?;
        Some(Spec {
            path: path.clone(),
            origin: Origin::Spawned,
            description: None,
            runner: Some(spawned.runner.clone()),
            repository: spawned.repository.clone(),
            wants_worktree: false,
            start: StartPolicy::OnDemand,
            prompt: spawned.prompt.clone().map(Prompt::Text),
            arguments: spawned.arguments.clone(),
            companion_shell: spawned.companion_shell,
            worktree: record.worktree.clone(),
        })
    }

    /// Where a vibe runs: its worktree, else its repository, else the root.
    fn directory(&self, spec: &Spec) -> Result<PathBuf> {
        if let Some(worktree) = &spec.worktree {
            return Ok(worktree.path.clone());
        }
        if let Some(Some(spawned)) = self
            .state
            .vibes
            .get(&spec.path)
            .map(|record| record.spawned.as_ref())
        {
            return Ok(spawned.directory.clone());
        }
        match &spec.repository {
            Some(repository) => self.repository_directory(repository),
            None => Ok(self.root()),
        }
    }

    /// Declared children first (in file order), then spawned ones.
    fn children(&self, parent: &VibePath) -> Vec<VibePath> {
        let declared = self.config.children(parent).map(|vibe| vibe.path.clone());
        let spawned = self
            .state
            .vibes
            .iter()
            .filter(|(path, record)| {
                record.spawned.is_some()
                    && path.parent().as_ref() == Some(parent)
                    && self.config.vibe(path).is_none()
            })
            .map(|(path, _)| path.clone());
        declared.chain(spawned).collect()
    }

    fn all_paths(&self) -> Vec<VibePath> {
        let mut paths = Vec::new();
        let mut pending = vec![VibePath::stem()];
        while let Some(path) = pending.pop() {
            let mut children = self.children(&path);
            children.reverse();
            pending.extend(children);
            paths.push(path);
        }
        paths
    }

    fn nearest_template(&self, path: &VibePath) -> Option<(&Template, VibePath)> {
        let mut current = Some(path.clone());
        while let Some(path) = current {
            if let Some(template) = self
                .config
                .vibe(&path)
                .and_then(|vibe| vibe.template.as_ref())
            {
                return Some((template, path));
            }
            current = path.parent();
        }
        None
    }

    fn live<'a>(&self, panes: &'a [Pane], path: &VibePath) -> Live<'a> {
        let id = self.vibe_id(path);
        let mut live = Live::default();
        for pane in panes.iter().filter(|pane| pane.vibe_id == id) {
            match pane.role.as_str() {
                ROLE_MAIN => live.main = Some(pane),
                ROLE_SHELL => live.shell = Some(pane),
                _ => {}
            }
        }
        live
    }

    fn has_companion(spec: &Spec) -> bool {
        spec.runner == Some(Runner::Claude)
            && spec.repository.is_some()
            && spec.companion_shell != ShellLocation::None
    }

    fn node(&self, spec: &Spec, live: &Live<'_>) -> VibeNode {
        VibeNode {
            path: spec.path.clone(),
            origin: spec.origin,
            description: spec.description.clone(),
            runner: spec.runner.clone(),
            repository: spec.repository.clone(),
            directory: spec.runner.as_ref().and_then(|_| self.directory(spec).ok()),
            worktree: spec.worktree.clone(),
            status: spec.runner.as_ref().map(|_| live.status()),
            tmux_session: live.session().map(str::to_owned),
            always: spec.start == StartPolicy::Always,
        }
    }

    fn companion_node(&self, spec: &Spec, live: &Live<'_>) -> VibeNode {
        let status = match live.shell {
            None => VibeStatus::Dormant,
            Some(pane) if pane.dead => VibeStatus::Exited {
                code: pane.dead_status,
            },
            Some(_) => VibeStatus::Running,
        };
        VibeNode {
            path: spec
                .path
                .child(Name::new(COMPANION_NAME).expect("valid name")),
            origin: Origin::Companion,
            description: None,
            runner: Some(Runner::Shell),
            repository: spec.repository.clone(),
            directory: self.directory(spec).ok(),
            worktree: None,
            status: Some(status),
            tmux_session: live.session().map(str::to_owned),
            always: false,
        }
    }

    pub async fn list(&self) -> Result<Vec<VibeNode>> {
        let panes = self.tmux.panes().await?;
        let mut nodes = Vec::new();
        for path in self.all_paths() {
            let Some(spec) = self.spec(&path) else {
                continue;
            };
            let live = self.live(&panes, &path);
            nodes.push(self.node(&spec, &live));
            if Self::has_companion(&spec) {
                nodes.push(self.companion_node(&spec, &live));
            }
        }
        Ok(nodes)
    }

    async fn node_for(&self, path: &VibePath) -> Result<VibeNode> {
        let spec = self
            .spec(path)
            .ok_or_else(|| anyhow!("no vibe {}", display_path(path)))?;
        let panes = self.tmux.panes().await?;
        Ok(self.node(&spec, &self.live(&panes, path)))
    }

    /// Vibes whose tmux session is gone from config and state, for the log.
    pub async fn orphans(&self) -> Result<Vec<String>> {
        let prefix = format!("{}/{}", self.host, self.config.vibetree.name);
        let known: Vec<String> = self
            .all_paths()
            .iter()
            .map(|path| self.vibe_id(path))
            .collect();
        let panes = self.tmux.panes().await?;
        let mut orphans: Vec<String> = panes
            .iter()
            .filter(|pane| {
                (pane.vibe_id == prefix || pane.vibe_id.starts_with(&format!("{prefix}/")))
                    && !known.contains(&pane.vibe_id)
            })
            .map(|pane| format!("{} (tmux session {})", pane.vibe_id, pane.session))
            .collect();
        orphans.dedup();
        Ok(orphans)
    }

    // -- start and stop ------------------------------------------------------

    pub async fn start(&mut self, path: &VibePath) -> Result<VibeNode> {
        let spec = self
            .spec(path)
            .ok_or_else(|| anyhow!("no vibe {}", display_path(path)))?;
        let runner = spec
            .runner
            .clone()
            .ok_or_else(|| anyhow!("{} is a group, it has nothing to run", display_path(path)))?;

        let panes = self.tmux.panes().await?;
        let live = self.live(&panes, path);
        if live.status() == VibeStatus::Running {
            return Ok(self.node(&spec, &live));
        }
        if let Some(session) = live.session() {
            self.tmux.kill_session(session).await?;
        }

        let spec = self.ensure_declared_worktree(spec).await?;
        let directory = self.directory(&spec)?;
        if !directory.is_dir() {
            bail!("{} does not exist", directory.display());
        }

        let id = self.vibe_id(path);
        let session = self.free_session_name(&panes, path, &id);
        let environment = vec![
            ("VIBETREE_VIBE_ID".to_owned(), id.clone()),
            (
                "VIBETREE_SOCKET".to_owned(),
                self.socket_path.to_string_lossy().into_owned(),
            ),
            (
                "VIBETREE_TMUX_SOCKET".to_owned(),
                self.tmux.socket().to_owned(),
            ),
        ];
        let command = self.command(&spec, &runner)?;
        let window_name = path
            .name()
            .map_or("stem".to_owned(), |name| name.to_string());

        let main_pane = self
            .tmux
            .new_session(&NewSession {
                name: &session,
                vibe_id: &id,
                directory: &directory,
                environment: &environment,
                command: &command,
                window_name: &window_name,
            })
            .await?;

        if Self::has_companion(&spec) {
            let placement = match spec.companion_shell {
                ShellLocation::Split => CompanionPlacement::Split,
                _ => CompanionPlacement::Window,
            };
            if let Err(error) = self
                .tmux
                .add_companion(&session, &main_pane, placement, &directory, &environment)
                .await
            {
                log(format!("{id}: no companion shell: {error:#}"));
            }
        }

        self.state.record(path).held = false;
        self.save()?;
        self.last_started.insert(path.clone(), Instant::now());
        log(format!("started {id} in tmux session {session}"));
        self.node_for(path).await
    }

    pub async fn stop(&mut self, path: &VibePath) -> Result<VibeNode> {
        let spec = self
            .spec(path)
            .ok_or_else(|| anyhow!("no vibe {}", display_path(path)))?;
        if spec.runner.is_none() {
            bail!("{} is a group, it has nothing to stop", display_path(path));
        }
        let panes = self.tmux.panes().await?;
        if let Some(session) = self.live(&panes, path).session() {
            self.tmux.kill_session(session).await?;
        }
        self.state.record(path).held = true;
        self.save()?;
        log(format!("stopped {}", self.vibe_id(path)));
        self.node_for(path).await
    }

    /// The tmux session name for a vibe, made unique if another vibe already
    /// uses it (`a-b/c` and `a/b-c` give the same name).
    fn free_session_name(&self, panes: &[Pane], path: &VibePath, id: &str) -> String {
        let base = VibeId::new(
            self.host.clone(),
            self.config.vibetree.name.clone(),
            path.clone(),
        )
        .tmux_session_name();
        let taken = |name: &str| {
            panes
                .iter()
                .any(|pane| pane.session == name && pane.vibe_id != id)
        };
        let mut candidate = base.clone();
        let mut counter = 2;
        while taken(&candidate) {
            candidate = format!("{base}-{counter}");
            counter += 1;
        }
        candidate
    }

    /// The command line for a runner. `claude` gets a fixed session id, so it
    /// can be resumed after the session ends or the machine reboots.
    fn command(&mut self, spec: &Spec, runner: &Runner) -> Result<Vec<String>> {
        match runner {
            Runner::Shell => Ok(Vec::new()),
            Runner::Command { command } => Ok(vec!["sh".into(), "-c".into(), command.clone()]),
            Runner::Claude => {
                let existing = self
                    .state
                    .vibes
                    .get(&spec.path)
                    .and_then(|record| record.claude_session.clone());
                let resumable = existing
                    .as_deref()
                    .is_some_and(|session| self.transcript_exists(session));
                let session = existing.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                self.state.record(&spec.path).claude_session = Some(session.clone());

                let display_name =
                    format!("{}/{}", self.config.vibetree.name, display_path(&spec.path));
                let mut command = vec!["claude".to_owned()];
                if resumable {
                    command.extend(["--resume".to_owned(), session]);
                } else {
                    command.extend(["--session-id".to_owned(), session]);
                }
                command.extend(["--name".to_owned(), display_name]);
                command.extend(spec.arguments.iter().cloned());
                if !resumable && let Some(prompt) = &spec.prompt {
                    command.push(self.prompt_text(prompt)?);
                }
                Ok(command)
            }
        }
    }

    fn prompt_text(&self, prompt: &Prompt) -> Result<String> {
        match prompt {
            Prompt::Text(text) => Ok(text.clone()),
            Prompt::File(file) => {
                let path = self.root().join(file);
                std::fs::read_to_string(&path)
                    .with_context(|| format!("cannot read prompt file {}", path.display()))
            }
        }
    }

    /// Whether Claude Code has a transcript for this session id.
    fn transcript_exists(&self, session: &str) -> bool {
        let Some(projects) = self
            .claude_directory
            .as_ref()
            .map(|directory| directory.join("projects"))
        else {
            return false;
        };
        let file_name = format!("{session}.jsonl");
        std::fs::read_dir(projects).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().join(&file_name).is_file())
        })
    }

    /// Creates the worktree of a declared vibe with `worktree = true` on its
    /// first start.
    async fn ensure_declared_worktree(&mut self, mut spec: Spec) -> Result<Spec> {
        if !spec.wants_worktree || spec.worktree.is_some() {
            return Ok(spec);
        }
        let repository_name = spec
            .repository
            .clone()
            .ok_or_else(|| anyhow!("worktree needs a repository"))?;
        let repository = self.repository(&repository_name)?.clone();
        let repository_directory = repository.directory(&self.root());
        let worktree_name = spec
            .path
            .segments()
            .iter()
            .map(Name::as_str)
            .collect::<Vec<_>>()
            .join("-");
        let branch = format!("{DEFAULT_BRANCH_PREFIX}{worktree_name}");
        let worktree = self
            .create_worktree(
                &repository,
                &repository_directory,
                &worktree_name,
                &branch,
                None,
            )
            .await?;
        self.state.record(&spec.path).worktree = Some(worktree.clone());
        self.save()?;
        spec.worktree = Some(worktree);
        Ok(spec)
    }

    async fn create_worktree(
        &self,
        repository: &Repository,
        repository_directory: &Path,
        worktree_name: &str,
        branch: &str,
        base: Option<&str>,
    ) -> Result<Worktree> {
        if git::has_origin(repository_directory).await
            && let Err(error) = git::fetch(repository_directory).await
        {
            log(format!(
                "{}: fetch failed, using local refs: {error:#}",
                repository.name
            ));
        }
        let default_branch =
            git::default_branch(repository_directory, repository.default_branch.as_deref()).await?;
        let plan = git::plan_branch(repository_directory, branch, base, &default_branch).await?;
        let path = git::worktree_path(repository_directory, worktree_name);
        if path.exists() {
            bail!("{} already exists", path.display());
        }
        git::add_worktree(repository_directory, &path, &plan).await?;
        Ok(Worktree {
            path,
            branch: plan.branch().to_owned(),
        })
    }

    // -- spawn, adopt and remove ---------------------------------------------

    /// Repository for a new vibe under `template`.
    fn choose_repository(
        &self,
        template: &Template,
        requested: Option<&Name>,
    ) -> Result<Option<Name>> {
        match (requested, &template.repositories) {
            (Some(name), choice) => {
                self.repository(name)?;
                if !choice.allows(name) {
                    bail!("the template does not allow repository {name}");
                }
                Ok(Some(name.clone()))
            }
            (None, RepositoryChoice::Only(names)) if names.len() == 1 => Ok(Some(names[0].clone())),
            (None, RepositoryChoice::Only(names)) => bail!(
                "choose a repository: {}",
                names
                    .iter()
                    .map(Name::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            (None, RepositoryChoice::Any) if template.worktree => {
                bail!("the template uses worktrees, so a repository is required")
            }
            (None, RepositoryChoice::Any) => Ok(None),
        }
    }

    fn check_new_path(&self, parent: &VibePath, name: &Name) -> Result<VibePath> {
        if self.spec(parent).is_none() {
            bail!("no vibe {}", display_path(parent));
        }
        if name.as_str() == COMPANION_NAME {
            bail!("the name {COMPANION_NAME} is reserved for companion shells");
        }
        let path = parent.child(name.clone());
        if self.spec(&path).is_some() {
            bail!("vibe {path} already exists");
        }
        Ok(path)
    }

    pub async fn spawn(&mut self, request: SpawnRequest) -> Result<VibeNode> {
        let path = self.check_new_path(&request.parent, &request.name)?;
        let (template, _) = self.nearest_template(&request.parent).ok_or_else(|| {
            anyhow!(
                "no template at {} or above; add a template to a declared vibe",
                display_path(&request.parent)
            )
        })?;
        let template = template.clone();
        let repository_name = self.choose_repository(&template, request.repository.as_ref())?;

        let prompt = match (&request.prompt, &template.prompt) {
            (Some(prompt), _) => Some(prompt.clone()),
            (None, Some(prompt)) => Some(self.prompt_text(prompt)?),
            (None, None) => None,
        };
        if prompt.is_some() && template.runner != Runner::Claude {
            bail!("a prompt is only used with the claude runner");
        }

        let (directory, worktree) = match &repository_name {
            Some(name) if template.worktree => {
                let repository = self.repository(name)?.clone();
                let repository_directory = repository.directory(&self.root());
                let branch = request
                    .branch
                    .clone()
                    .unwrap_or_else(|| format!("{}{}", template.branch_prefix, request.name));
                let worktree = self
                    .create_worktree(
                        &repository,
                        &repository_directory,
                        request.name.as_str(),
                        &branch,
                        request.base.as_deref(),
                    )
                    .await?;
                (worktree.path.clone(), Some(worktree))
            }
            _ if request.branch.is_some() || request.base.is_some() => {
                bail!("the template does not use worktrees, so --branch and --base do not apply")
            }
            Some(name) => (self.repository_directory(name)?, None),
            None => (self.root(), None),
        };

        let repository = repository_name
            .as_ref()
            .and_then(|name| self.config.repository(name.as_str()));
        let companion_shell = self
            .config
            .companion_shell(template.companion_shell, repository)
            .location;
        self.state.vibes.insert(
            path.clone(),
            VibeRecord {
                spawned: Some(SpawnedSpec {
                    runner: template.runner.clone(),
                    repository: repository_name,
                    directory,
                    arguments: template.arguments.clone(),
                    prompt,
                    companion_shell,
                    created: now(),
                }),
                worktree,
                claude_session: None,
                held: false,
            },
        );
        self.save()?;
        log(format!("spawned {}", self.vibe_id(&path)));
        self.start(&path).await
    }

    pub async fn adopt(&mut self, request: AdoptRequest) -> Result<VibeNode> {
        let worktree_path = request
            .worktree
            .canonicalize()
            .with_context(|| format!("cannot find {}", request.worktree.display()))?;
        let name = match request.name {
            Some(name) => name,
            None => worktree_path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(name::sanitize)
                .ok_or_else(|| anyhow!("cannot derive a name, pass one"))?,
        };
        let path = self.check_new_path(&request.parent, &name)?;
        if self.state.vibes.values().any(|record| {
            record
                .worktree
                .as_ref()
                .is_some_and(|worktree| worktree.path == worktree_path)
        }) {
            bail!("{} already belongs to a vibe", worktree_path.display());
        }

        let common = git::common_directory(&worktree_path).await?;
        let mut repository_name = None;
        for repository in &self.config.repositories {
            let directory = repository.directory(&self.root());
            if git::common_directory(&directory)
                .await
                .is_ok_and(|other| other == common)
            {
                repository_name = Some(repository.name.clone());
                break;
            }
        }
        let repository_name = repository_name.ok_or_else(|| {
            anyhow!(
                "{} is not a worktree of a repository in this vibetree",
                worktree_path.display()
            )
        })?;
        let branch = git::current_branch(&worktree_path)
            .await?
            .ok_or_else(|| anyhow!("{} has no branch checked out", worktree_path.display()))?;

        let (template, _) = self.nearest_template(&request.parent).ok_or_else(|| {
            anyhow!(
                "no template at {} or above; add a template to a declared vibe",
                display_path(&request.parent)
            )
        })?;
        let template = template.clone();
        if !template.repositories.allows(&repository_name) {
            bail!("the template does not allow repository {repository_name}");
        }
        let companion_shell = self
            .config
            .companion_shell(
                template.companion_shell,
                self.config.repository(repository_name.as_str()),
            )
            .location;
        self.state.vibes.insert(
            path.clone(),
            VibeRecord {
                spawned: Some(SpawnedSpec {
                    runner: template.runner.clone(),
                    repository: Some(repository_name),
                    directory: worktree_path.clone(),
                    arguments: template.arguments.clone(),
                    prompt: None,
                    companion_shell,
                    created: now(),
                }),
                worktree: Some(Worktree {
                    path: worktree_path,
                    branch,
                }),
                claude_session: None,
                held: false,
            },
        );
        self.save()?;
        log(format!("adopted {}", self.vibe_id(&path)));
        self.start(&path).await
    }

    /// Removes a spawned vibe and its worktree. Returns a note for the user.
    pub async fn remove(&mut self, path: &VibePath, force: bool) -> Result<String> {
        let spec = self
            .spec(path)
            .ok_or_else(|| anyhow!("no vibe {}", display_path(path)))?;
        if spec.origin != Origin::Spawned {
            bail!(
                "{} is declared in {}; remove it there",
                display_path(path),
                self.config_path.display()
            );
        }
        if !self.children(path).is_empty() {
            bail!("{path} has spawned children; remove them first");
        }

        let mut notes = Vec::new();
        if let Some(worktree) = &spec.worktree
            && worktree.path.exists()
        {
            let repository_name = spec
                .repository
                .clone()
                .ok_or_else(|| anyhow!("worktree without a repository"))?;
            let repository = self.repository(&repository_name)?.clone();
            let repository_directory = repository.directory(&self.root());
            let default_branch =
                git::default_branch(&repository_directory, repository.default_branch.as_deref())
                    .await?;
            if !force {
                let reasons = git::unsaved_work(&worktree.path, &default_branch).await?;
                if !reasons.is_empty() {
                    bail!(
                        "{} has unsaved work: {}. Use --force to remove it anyway",
                        worktree.path.display(),
                        reasons.join(", ")
                    );
                }
            }
            self.kill(path).await?;
            git::remove_worktree(&repository_directory, &worktree.path, force).await?;
            notes.push(format!("removed worktree {}", worktree.path.display()));
            if git::delete_branch_if_merged(
                &repository_directory,
                &worktree.branch,
                &default_branch,
            )
            .await?
            {
                notes.push(format!("deleted merged branch {}", worktree.branch));
            } else {
                notes.push(format!("kept branch {}", worktree.branch));
            }
        } else {
            self.kill(path).await?;
        }

        self.state.vibes.remove(path);
        self.save()?;
        log(format!("removed {}", self.vibe_id(path)));
        Ok(notes.join(", "))
    }

    async fn kill(&self, path: &VibePath) -> Result<()> {
        let panes = self.tmux.panes().await?;
        if let Some(session) = self.live(&panes, path).session() {
            self.tmux.kill_session(session).await?;
        }
        Ok(())
    }

    // -- supervision ---------------------------------------------------------

    /// Starts `start = "always"` vibes that are not running and not held.
    pub async fn supervise(&mut self) -> Result<()> {
        let panes = self.tmux.panes().await?;
        let due: Vec<VibePath> = self
            .all_paths()
            .into_iter()
            .filter(|path| {
                let Some(spec) = self.spec(path) else {
                    return false;
                };
                spec.runner.is_some()
                    && spec.start == StartPolicy::Always
                    && !self.state.vibes.get(path).is_some_and(|record| record.held)
                    && self.live(&panes, path).status() != VibeStatus::Running
                    && self
                        .last_started
                        .get(path)
                        .is_none_or(|started| started.elapsed() >= RESTART_INTERVAL)
            })
            .collect();
        for path in due {
            if let Err(error) = self.start(&path).await {
                self.last_started.insert(path.clone(), Instant::now());
                log(format!("cannot start {}: {error:#}", self.vibe_id(&path)));
            }
        }
        Ok(())
    }
}

fn read_config(path: &Path) -> Result<(Config, Option<SystemTime>)> {
    let modified = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok();
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let config = Config::parse(&text).map_err(|error| anyhow!("{}:\n{error}", path.display()))?;
    Ok((config, modified))
}

/// `stem` for the stem, the path otherwise.
pub fn display_path(path: &VibePath) -> String {
    if path.is_stem() {
        "stem".to_owned()
    } else {
        path.to_string()
    }
}

/// This machine's name as a [`Name`]: the first label of the host name.
pub fn host_name() -> Name {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .ok()
        .and_then(|text| {
            let first_label = text.trim().split('.').next().unwrap_or_default().to_owned();
            name::sanitize(&first_label)
        })
        .unwrap_or_else(|| Name::new("localhost").expect("valid name"))
}
