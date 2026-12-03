//! The daemon's model of one vibetree: declared vibes from config, spawned
//! vibes from state, and live status from tmux.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use vibetree_core::config::{
    Config, DEFAULT_BRANCH_PREFIX, Prompt, Repository, RepositoryChoice, ShellEnvironment,
    ShellLocation, StartPolicy, Template,
};
use vibetree_core::locations::Locations;
use vibetree_core::protocol::{
    AdoptRequest, DaemonInfo, HookEvent, Origin, PROTOCOL_VERSION, SpawnRequest, VibeNode, Worktree,
};
use vibetree_core::{
    Name, Runner, VibeId, VibePath, VibeStatus, WorktreeTag, name, ui_session_name,
};

mod container;
mod orchestration;

use container::ContainerSocket;

use crate::git;
use crate::state::{STATE_FILE_NAME, SpawnedSpec, State, VibeRecord, now};
use crate::tmux::{CompanionPlacement, NewSession, Pane, ROLE_MAIN, ROLE_SHELL, Tmux};

/// Name of the automatic companion shell child.
pub const COMPANION_NAME: &str = "shell";

/// How long a computed worktree tag is reused.
const TAG_LIFETIME: Duration = Duration::from_secs(15);

/// A running `claude` without screen output for this long counts as idle.
const QUIET_AFTER: Duration = Duration::from_secs(15);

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
    /// Last status seen per vibe and since when, for statuses that come from
    /// tmux rather than hooks.
    observed: Mutex<HashMap<VibePath, (VibeStatus, u64)>>,
    worktree_tags: Mutex<HashMap<VibePath, (WorktreeTag, Instant)>>,
    published_badge: Option<String>,
    /// Whether panes from older versions have been tagged and given their
    /// start time (once per run).
    panes_tagged: bool,
    container_socket: ContainerSocket,
    /// The feedback ledger, shared by every vibetree on the machine.
    ledger_path: PathBuf,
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
    companion_environment: ShellEnvironment,
    /// Own container instead of the repository's shared one.
    isolate: bool,
    worktree: Option<Worktree>,
    /// Subtrees it may control through MCP (declared vibes only).
    orchestrates: Vec<VibePath>,
}

/// Live facts about one vibe: its tmux panes, and the latest hook status.
#[derive(Debug, Default)]
struct Live<'a> {
    main: Option<&'a Pane>,
    shell: Option<&'a Pane>,
    /// Latest hook status and since when (`claude` runners only).
    hook: Option<(VibeStatus, u64)>,
    /// The vibe's own session, even while the UI has borrowed its pane.
    home: Option<&'a str>,
    runs_claude: bool,
    /// Current time, for the activity fallback.
    now: u64,
}

impl Live<'_> {
    /// tmux decides whether a runner exists and lives; hooks refine what a
    /// living `claude` is doing.
    fn status(&self) -> VibeStatus {
        match self.main {
            None => VibeStatus::Dormant,
            Some(pane) if pane.dead => VibeStatus::Exited {
                code: pane.dead_status,
            },
            // Its container is being built or started: quiet, but no one
            // needs to answer anything.
            Some(pane) if pane.preparing => VibeStatus::Starting,
            Some(_) => match self.hook {
                Some((VibeStatus::Running, _)) if self.quiet_since().is_some() => VibeStatus::Idle,
                Some((status, _)) => status,
                // No hook yet and a still screen: Claude waits on a dialog
                // before the session starts (folder trust, login).
                None if self.runs_claude && self.quiet_since().is_some() => VibeStatus::NeedsInput,
                None if self.runs_claude => VibeStatus::Starting,
                None => VibeStatus::Running,
            },
        }
    }

    /// When a `claude` runner went quiet, if it has been quiet for
    /// [`QUIET_AFTER`]. Claude redraws its screen every second while it
    /// works, so a "running" vibe that has gone quiet was interrupted (Esc
    /// fires no hook).
    fn quiet_since(&self) -> Option<u64> {
        let activity = self.main?.activity?;
        (self.runs_claude && self.now.saturating_sub(activity) >= QUIET_AFTER.as_secs())
            .then_some(activity)
    }

    /// When `status` began, from durable sources: the hook that set it
    /// (kept in daemon state), or what tmux reports about the pane. None
    /// when neither knows, for example for a dormant vibe.
    fn since(&self, status: VibeStatus) -> Option<u64> {
        if let Some((hook_status, since)) = self.hook
            && hook_status == status
        {
            return Some(since);
        }
        let pane = self.main?;
        match status {
            VibeStatus::Exited { .. } => pane.dead_since,
            VibeStatus::Starting | VibeStatus::Running => pane.started,
            VibeStatus::Idle | VibeStatus::NeedsInput => self.quiet_since(),
            VibeStatus::Dormant => None,
        }
    }

    fn is_alive(&self) -> bool {
        self.main.is_some_and(|pane| !pane.dead)
    }

    fn session(&self) -> Option<&str> {
        self.home
            .or_else(|| self.main.or(self.shell).map(|pane| pane.session.as_str()))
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
            observed: Mutex::new(HashMap::new()),
            worktree_tags: Mutex::new(HashMap::new()),
            published_badge: None,
            panes_tagged: false,
            container_socket: ContainerSocket::default(),
            ledger_path: vibetree_core::feedback::ledger_path(locations),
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
            let companion = self
                .config
                .companion_shell(vibe.companion_shell, repository);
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
                companion_shell: companion.location,
                companion_environment: companion.environment,
                isolate: false,
                worktree: record.and_then(|record| record.worktree.clone()),
                orchestrates: vibe.orchestrates.clone(),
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
            companion_environment: spawned.companion_environment,
            isolate: spawned.isolate,
            worktree: record.worktree.clone(),
            orchestrates: Vec::new(),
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
        let record = self.state.vibes.get(path);
        let mut live = Live {
            hook: record.and_then(|record| record.hook_status.zip(record.hook_status_since)),
            runs_claude: self
                .spec(path)
                .is_some_and(|spec| spec.runner == Some(Runner::Claude)),
            now: now(),
            ..Live::default()
        };
        live.home = panes
            .iter()
            .find(|pane| pane.session_vibe_id == id)
            .map(|pane| pane.session.as_str());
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
            status_since: spec
                .runner
                .as_ref()
                .map(|_| self.status_since(&spec.path, live)),
            tmux_session: live.session().map(str::to_owned),
            pane: live.main.map(|pane| pane.pane_id.clone()),
            worktree_tag: None,
            always: spec.start == StartPolicy::Always,
            // Where its process was started, not where the config would
            // start it now; that only counts before it has a process.
            container: spec.runner.is_some()
                && live.main.map_or_else(
                    || self.environment(spec).is_container(),
                    |pane| pane.container,
                ),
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
            status_since: None,
            tmux_session: live.session().map(str::to_owned),
            pane: live.shell.map(|pane| pane.pane_id.clone()),
            worktree_tag: None,
            always: false,
            container: live.shell.map_or_else(
                || {
                    spec.companion_environment == ShellEnvironment::Container
                        && self.environment(spec).is_container()
                },
                |pane| pane.container,
            ),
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
            let mut node = self.node(&spec, &live);
            node.worktree_tag = self.worktree_tag(&spec, &live).await;
            nodes.push(node);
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

    /// When the current status began: from the hook or tmux (see
    /// [`Live::since`]), otherwise from when this daemon first saw it.
    fn status_since(&self, path: &VibePath, live: &Live<'_>) -> u64 {
        let status = live.status();
        if let Some(since) = live.since(status) {
            return since;
        }
        let mut observed = self
            .observed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match observed.get(path) {
            Some((seen, since)) if *seen == status => *since,
            _ => {
                let since = now();
                observed.insert(path.clone(), (status, since));
                since
            }
        }
    }

    /// The cleanup tag of a vibe's worktree (DESIGN.md 3.8). Git is asked
    /// at most every [`TAG_LIFETIME`] per vibe, since the TUI polls often.
    async fn worktree_tag(&self, spec: &Spec, live: &Live<'_>) -> Option<WorktreeTag> {
        let worktree = spec.worktree.as_ref()?;
        if live.is_alive() {
            return Some(WorktreeTag::Active);
        }
        if let Some((tag, computed)) = self.lock_tags().get(&spec.path)
            && computed.elapsed() < TAG_LIFETIME
        {
            return Some(*tag);
        }
        let tag = self.compute_tag(spec, worktree).await;
        self.lock_tags()
            .insert(spec.path.clone(), (tag, Instant::now()));
        Some(tag)
    }

    fn lock_tags(&self) -> std::sync::MutexGuard<'_, HashMap<VibePath, (WorktreeTag, Instant)>> {
        self.worktree_tags
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn compute_tag(&self, spec: &Spec, worktree: &Worktree) -> WorktreeTag {
        let Some(repository) = spec
            .repository
            .as_ref()
            .and_then(|name| self.config.repository(name.as_str()))
        else {
            return WorktreeTag::Stopped;
        };
        let repository_directory = repository.directory(&self.root());
        let Ok(default_branch) =
            git::default_branch(&repository_directory, repository.default_branch.as_deref()).await
        else {
            return WorktreeTag::Stopped;
        };
        if git::unsaved_work(&worktree.path, &default_branch)
            .await
            .is_ok_and(|reasons| !reasons.is_empty())
        {
            return WorktreeTag::Dirty;
        }
        let Ok(tip) = git::head_commit(&worktree.path).await else {
            return WorktreeTag::Stopped;
        };
        let base = self
            .state
            .vibes
            .get(&spec.path)
            .and_then(|record| record.base_commit.clone());
        let has_work = match base {
            Some(base) => tip != base,
            None => git::head_commit(&repository_directory)
                .await
                .is_ok_and(|default_tip| default_tip != tip),
        };
        if has_work && git::is_ancestor(&repository_directory, &tip, &default_branch).await {
            WorktreeTag::Merged
        } else {
            WorktreeTag::Stopped
        }
    }

    /// Sessions made before vibe ids were pane options carry the id only on
    /// the session. Copies it onto their panes and marks the session as
    /// the vibe's home, so the UI can borrow those panes safely.
    async fn tag_older_panes(&self) -> Result<()> {
        for pane in self.tmux.panes().await? {
            if pane.vibe_id.is_empty() || pane.role.is_empty() || !pane.session_vibe_id.is_empty() {
                continue;
            }
            self.tmux.tag_older_pane(&pane).await?;
            log(format!("tagged pane {} of {}", pane.pane_id, pane.vibe_id));
        }
        Ok(())
    }

    /// Panes made before `@vibetree_started` existed get it from their
    /// process's start time, so a daemon restart after an upgrade does not
    /// reset their status age. A pane in a container then counts its
    /// container's preparation as running.
    async fn record_older_start_times(&self) -> Result<()> {
        for pane in self.tmux.panes().await? {
            if pane.vibe_id.is_empty() || pane.role.is_empty() || pane.dead {
                continue;
            }
            if pane.started.is_some() {
                continue;
            }
            let Some(process) = pane.process else {
                continue;
            };
            let Some(started) = process_started(process).await else {
                continue;
            };
            self.tmux.set_started(&pane.pane_id, started).await?;
            log(format!(
                "recorded the start time of pane {} of {}",
                pane.pane_id, pane.vibe_id
            ));
        }
        Ok(())
    }

    /// Undoes `--relative-paths` worktrees from older versions, which made
    /// git before 2.48 (as in Ubuntu 24.04 devcontainers) refuse the
    /// repository. See [`git::drop_relative_worktrees_extension`].
    async fn repair_repositories(&self) {
        let root = self.root();
        for repository in &self.config.repositories {
            let directory = repository.directory(&root);
            if !directory.join(".git").exists() {
                continue;
            }
            match git::drop_relative_worktrees_extension(&directory).await {
                Ok(changes) => {
                    for change in changes {
                        log(format!("{}: {change}", repository.name));
                    }
                }
                Err(error) => log(format!(
                    "{}: cannot remove extensions.relativeWorktrees: {error:#}",
                    repository.name
                )),
            }
        }
    }

    /// Gives sessions that were made by an older version, or before a
    /// daemon restart, the current keys, options and badge. Idempotent.
    async fn configure_existing_sessions(&self) {
        let Ok(panes) = self.tmux.panes().await else {
            return;
        };
        let prefix = format!("{}/{}/", self.host, self.config.vibetree.name);
        let mut done = std::collections::HashSet::new();
        for pane in panes {
            // The home mark, not the pane's own id: a pane the UI borrowed
            // sits in the UI session.
            let home = &pane.session_vibe_id;
            if (home.starts_with(&prefix) || home == prefix.trim_end_matches('/'))
                && done.insert(pane.session.clone())
                && let Err(error) = self.configure_session(&pane.pane_id).await
            {
                log(format!(
                    "{}: cannot configure tmux session: {error:#}",
                    pane.session
                ));
            }
        }
    }

    /// The status-line badge: how many vibes need input, and the first one.
    fn badge(nodes: &[VibeNode]) -> String {
        let waiting: Vec<&VibeNode> = nodes
            .iter()
            .filter(|node| node.status == Some(VibeStatus::NeedsInput))
            .collect();
        match waiting.first() {
            None => String::new(),
            Some(first) => format!(
                "#[fg=yellow,bold]{} need input: {}#[default] ",
                waiting.len(),
                display_path(&first.path)
            ),
        }
    }

    /// Publishes the badge as a global tmux option that vibe sessions show
    /// in their status line.
    async fn publish_badge(&mut self) -> Result<()> {
        let nodes = self.list().await?;
        let badge = Self::badge(&nodes);
        if self.published_badge.as_ref() != Some(&badge) {
            self.tmux
                .set_global_option(&self.badge_option(), &badge)
                .await?;
            self.published_badge = Some(badge);
        }
        Ok(())
    }

    fn badge_option(&self) -> String {
        format!("@vibetree_badge_{}", self.config.vibetree.name)
    }

    pub fn ui_session(&self) -> String {
        ui_session_name(self.config.vibetree.name.as_str())
    }

    /// Options, status line and key bindings for a new vibe session.
    async fn configure_session(&self, pane_id: &str) -> Result<()> {
        let config = self.config_path.to_string_lossy();
        self.tmux
            .set_session_option(pane_id, "@vibetree_config", &config)
            .await?;
        self.tmux
            .set_session_option(pane_id, "@vibetree_ui", &self.ui_session())
            .await?;
        let status_right = self
            .tmux
            .global_option("status-right")
            .await
            .unwrap_or_default();
        self.tmux
            .set_session_option(
                pane_id,
                "status-right",
                &format!(
                    "#{{E:{}}}#[dim]#{{prefix}} t: tree#[default] {status_right}",
                    self.badge_option()
                ),
            )
            .await?;
        self.tmux
            .set_session_option(pane_id, "status-interval", "2")
            .await?;
        bind_keys(&self.tmux).await
    }

    /// Supervision plus the needs-input badge.
    pub async fn tick(&mut self) -> Result<()> {
        if !self.panes_tagged {
            self.tag_older_panes().await?;
            self.record_older_start_times().await?;
            self.configure_existing_sessions().await;
            self.repair_repositories().await;
            let panes = self.tmux.panes().await?;
            self.prepare_bridge_if_used(&panes);
            self.panes_tagged = true;
        }
        self.supervise().await?;
        self.publish_badge().await
    }

    // -- feedback ---------------------------------------------------------------

    /// Appends a report to the feedback ledger. Returns a note for the
    /// reporter.
    pub fn feedback(&self, mut report: vibetree_core::feedback::Report) -> Result<String> {
        use std::io::Write as _;
        if report.text.trim().is_empty() {
            bail!("the report is empty");
        }
        if report.release.is_none() {
            report.release = installed_release();
        }
        if report.vibetree.is_none() {
            report.vibetree = Some(self.config.vibetree.name.clone());
        }
        let id = report.id.clone();
        let mut line =
            serde_json::to_string(&vibetree_core::feedback::LedgerRecord::Report(report))?;
        line.push('\n');
        if let Some(directory) = self.ledger_path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.ledger_path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .with_context(|| format!("cannot write {}", self.ledger_path.display()))?;
        log(format!("feedback {id} recorded"));
        Ok(format!(
            "recorded as {id} in {}",
            self.ledger_path.display()
        ))
    }

    // -- hook events -----------------------------------------------------------

    /// Records a Claude Code hook event (DESIGN.md 3.3).
    pub fn event(&mut self, event: HookEvent) -> Result<()> {
        let id: VibeId = event
            .vibe
            .parse()
            .map_err(|error| anyhow!("bad vibe id {:?}: {error}", event.vibe))?;
        if id.host != self.host || id.vibetree != self.config.vibetree.name {
            bail!("event for {id}, which this daemon does not serve");
        }
        let path = id.path;
        if self.spec(&path).and_then(|spec| spec.runner) != Some(Runner::Claude) {
            bail!(
                "event for {}, which is not a claude vibe",
                display_path(&path)
            );
        }

        let record = self.state.record(&path);
        let mut changed = false;
        if let Some(status) = status_for_event(&event)
            && record.hook_status != Some(status)
        {
            record.hook_status = Some(status);
            record.hook_status_since = Some(now());
            changed = true;
            log(format!(
                "{}: {status:?} after {}",
                display_path(&path),
                event.event
            ));
        }
        // A new session id (after /clear, for example) is the one to resume.
        if let Some(session) = event.session_id
            && record.claude_session.as_ref() != Some(&session)
        {
            record.claude_session = Some(session);
            changed = true;
        }
        let transcript = event
            .transcript_path
            .map(|path| host_transcript(path, self.claude_directory.as_deref()));
        if let Some(transcript) = transcript
            && record.transcript.as_ref() != Some(&transcript)
        {
            record.transcript = Some(transcript);
            changed = true;
        }
        if changed {
            self.save()?;
        }
        Ok(())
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
        if live.is_alive() {
            return Ok(self.node(&spec, &live));
        }
        if let Some(session) = live.session() {
            self.tmux.kill_session(session).await?;
        }

        if let Some(lost) = self.tmux.lost_directory().await {
            bail!(
                "VibeTree's tmux server runs in {lost}, which was deleted, so tmux would start {} there instead of in its own folder. Restart the server: quit the UI, run `tmux -L {} kill-server`, then open VibeTree again (claude vibes resume)",
                display_path(path),
                self.tmux.socket()
            );
        }
        let spec = self.ensure_declared_worktree(spec).await?;
        let directory = self.directory(&spec)?;
        if !directory.is_dir() {
            bail!("{} does not exist", directory.display());
        }

        let id = self.vibe_id(path);
        let session = self.free_session_name(&panes, path, &id);

        // In a container, hooks and the MCP server reach the daemon through
        // the bridge folder, and the pane runs `vibetree container-exec`.
        let resolved = self.environment(&spec);
        let (executable, socket) = if resolved.is_container() {
            let bridge = self.bridge()?;
            (bridge.executable, bridge.socket)
        } else {
            (vibetree_executable(), self.socket_path.clone())
        };
        let environment = vec![
            ("VIBETREE_VIBE_ID".to_owned(), id.clone()),
            (
                "VIBETREE_SOCKET".to_owned(),
                socket.to_string_lossy().into_owned(),
            ),
            (
                "VIBETREE_TMUX_SOCKET".to_owned(),
                self.tmux.socket().to_owned(),
            ),
        ];
        let mut command = self.command(&spec, &runner, &executable, &socket)?;
        let mut companion_command = Vec::new();
        let companion_in_container =
            resolved.is_container() && spec.companion_environment == ShellEnvironment::Container;
        if resolved.is_container() {
            let plan = self.container_plan(&spec, &resolved, &directory, &environment)?;
            command = container_command(&plan, &command)?;
            if companion_in_container {
                companion_command = container_command(&plan, &[])?;
            }
        }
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
                container: resolved.is_container(),
            })
            .await?;

        if let Err(error) = self.configure_session(&main_pane).await {
            log(format!("{id}: cannot configure tmux session: {error:#}"));
        }

        if Self::has_companion(&spec) {
            let placement = match spec.companion_shell {
                ShellLocation::Split => CompanionPlacement::Split,
                _ => CompanionPlacement::Window,
            };
            if let Err(error) = self
                .tmux
                .add_companion(
                    &NewSession {
                        name: &session,
                        vibe_id: &id,
                        directory: &directory,
                        environment: &environment,
                        command: &companion_command,
                        window_name: ROLE_SHELL,
                        container: companion_in_container,
                    },
                    &main_pane,
                    placement,
                )
                .await
            {
                log(format!("{id}: no companion shell: {error:#}"));
            }
        }

        let record = self.state.record(path);
        record.held = false;
        record.hook_status = None;
        record.hook_status_since = None;
        self.lock_tags().remove(path);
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
        self.kill(path).await?;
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
                .any(|pane| pane.session == name && owner(pane) != id)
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
    fn command(
        &mut self,
        spec: &Spec,
        runner: &Runner,
        executable: &Path,
        socket: &Path,
    ) -> Result<Vec<String>> {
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
                // These two take several values each, so they go before
                // flags that take one: the prompt must not end up in them.
                if !spec.orchestrates.is_empty() {
                    let id = self.vibe_id(&spec.path);
                    command.extend([
                        "--mcp-config".to_owned(),
                        mcp_config(&id, socket, executable),
                        "--allowedTools".to_owned(),
                        READ_ONLY_TOOLS
                            .iter()
                            .map(|tool| format!("mcp__vibetree__{tool}"))
                            .collect::<Vec<_>>()
                            .join(","),
                    ]);
                }
                command.extend(["--name".to_owned(), display_name]);
                command.extend(["--settings".to_owned(), hook_settings(executable)]);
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
        let base_commit = git::head_commit(&worktree.path).await.ok();
        let record = self.state.record(&spec.path);
        record.worktree = Some(worktree.clone());
        record.base_commit = base_commit;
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
        let companion = self
            .config
            .companion_shell(template.companion_shell, repository);
        self.state.vibes.insert(
            path.clone(),
            VibeRecord {
                spawned: Some(SpawnedSpec {
                    runner: template.runner.clone(),
                    repository: repository_name,
                    directory,
                    arguments: template.arguments.clone(),
                    prompt,
                    companion_shell: companion.location,
                    companion_environment: companion.environment,
                    isolate: template.isolate,
                    created: now(),
                }),
                base_commit: match &worktree {
                    Some(worktree) => git::head_commit(&worktree.path).await.ok(),
                    None => None,
                },
                worktree,
                claude_session: None,
                held: false,
                ..VibeRecord::default()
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
        let companion = self.config.companion_shell(
            template.companion_shell,
            self.config.repository(repository_name.as_str()),
        );
        self.state.vibes.insert(
            path.clone(),
            VibeRecord {
                spawned: Some(SpawnedSpec {
                    runner: template.runner.clone(),
                    repository: Some(repository_name),
                    directory: worktree_path.clone(),
                    arguments: template.arguments.clone(),
                    prompt: None,
                    companion_shell: companion.location,
                    companion_environment: companion.environment,
                    isolate: template.isolate,
                    created: now(),
                }),
                worktree: Some(Worktree {
                    path: worktree_path,
                    branch,
                }),
                claude_session: None,
                held: false,
                ..VibeRecord::default()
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

        if let Some(note) = self.remove_own_container(&spec).await {
            notes.push(note);
        }
        self.state.vibes.remove(path);
        self.save()?;
        log(format!("removed {}", self.vibe_id(path)));
        Ok(notes.join(", "))
    }

    async fn kill(&self, path: &VibePath) -> Result<()> {
        let panes = self.tmux.panes().await?;
        let live = self.live(&panes, path);
        // The UI may have borrowed a pane into its own window.
        for pane in [live.main, live.shell].into_iter().flatten() {
            self.tmux.kill_pane(&pane.pane_id).await?;
        }
        if let Some(session) = live.session() {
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
                    && !self.live(&panes, path).is_alive()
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

/// The hook events VibeTree listens to.
pub const HOOK_EVENTS: [&str; 11] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "PermissionDenied",
    "Elicitation",
    "Notification",
    "Stop",
    "StopFailure",
];

/// What a hook event says about a `claude` runner. `None`: no change.
pub fn status_for_event(event: &HookEvent) -> Option<VibeStatus> {
    match event.event.as_str() {
        "SessionStart" | "Stop" | "StopFailure" => Some(VibeStatus::Idle),
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure"
        | "PermissionDenied" => Some(VibeStatus::Running),
        // Fires when the permission prompt is shown, about six seconds before
        // the matching `permission_prompt` notification.
        "PermissionRequest" | "Elicitation" => Some(VibeStatus::NeedsInput),
        "Notification" => match event.notification_type.as_deref() {
            Some(
                "permission_prompt"
                | "elicitation_dialog"
                | "elicitation_url_dialog"
                | "agent_needs_input",
            ) => Some(VibeStatus::NeedsInput),
            // Sent 60 seconds after a turn ends; the vibe is already idle.
            Some("idle_prompt") => Some(VibeStatus::Idle),
            _ => None,
        },
        _ => None,
    }
}

/// `vibetree` next to this executable, else from `PATH`.
/// `VIBETREE_EXECUTABLE` overrides it. In an installed release, the stable
/// `current` path (see [`stable_path`]).
fn vibetree_executable() -> PathBuf {
    if let Some(executable) = std::env::var_os("VIBETREE_EXECUTABLE") {
        return PathBuf::from(executable);
    }
    std::env::current_exe()
        .ok()
        .and_then(|executable| {
            executable
                .parent()
                .map(|directory| directory.join("vibetree"))
        })
        .filter(|candidate| candidate.is_file())
        .map(stable_path)
        .unwrap_or_else(|| PathBuf::from("vibetree"))
}

/// The installed release this daemon runs (see `scripts/deploy`), if it
/// runs from one.
fn installed_release() -> Option<String> {
    let executable = std::env::current_exe().ok()?;
    let text = std::fs::read_to_string(
        executable
            .parent()?
            .join(vibetree_core::feedback::RELEASE_FILE_NAME),
    )
    .ok()?;
    vibetree_core::feedback::describe_release(&text)
}

/// `<root>/current/<name>` for `<root>/releases/<commit>/<name>`, when that
/// exists (`scripts/deploy`). Hooks and key bindings outlive a deploy, so
/// they must name the release that is current, not the one that was.
fn stable_path(executable: PathBuf) -> PathBuf {
    let candidate = (|| {
        let release = executable.parent()?;
        let releases = release.parent()?;
        if releases.file_name()? != "releases" {
            return None;
        }
        let current = releases
            .parent()?
            .join("current")
            .join(executable.file_name()?);
        current.exists().then_some(current)
    })();
    candidate.unwrap_or(executable)
}

/// Server-wide key bindings. They read the session options set by
/// `configure_session`, so they do nothing outside vibe sessions and work
/// for several vibetrees on one tmux server.
/// - `prefix t`: back to the vibetree's UI, starting it when needed
/// - `prefix T`: the tree as a popup over the current vibe
async fn bind_keys(tmux: &Tmux) -> Result<()> {
    let executable = shell_quote(&vibetree_executable().to_string_lossy());
    let tmux_command = format!("tmux -L {}", shell_quote(tmux.socket()));
    // run-shell expands formats before handing the line to sh. The checks
    // keep the keys inert in sessions that are not vibe sessions.
    // Inside the UI session `@vibetree_tree_pane` is set: focus the tree.
    // In a vibe session: switch to the UI session, then focus its tree.
    let to_ui = format!(
        "if [ -n '#{{@vibetree_tree_pane}}' ]; then \
           {tmux_command} select-pane -t '#{{@vibetree_tree_pane}}'; exit 0; fi; \
         [ -n '#{{@vibetree_ui}}' ] || exit 0; \
         {tmux_command} has-session -t '=#{{@vibetree_ui}}' 2>/dev/null || \
         {tmux_command} new-session -d -s '#{{@vibetree_ui}}' {executable} -f '#{{@vibetree_config}}' ui; \
         {tmux_command} switch-client -c '#{{client_name}}' -t '=#{{@vibetree_ui}}'; \
         tree=$({tmux_command} show-options -qv -t '=#{{@vibetree_ui}}' @vibetree_tree_pane); \
         [ -z \"$tree\" ] || {tmux_command} select-pane -t \"$tree\""
    );
    let popup = format!(
        "[ -n '#{{@vibetree_config}}' ] || exit 0; \
         {tmux_command} display-popup -c '#{{client_name}}' -w 90% -h 85% -E \
         \"{executable} -f '#{{@vibetree_config}}' ui --popup '#{{client_name}}'\""
    );
    tmux.bind("t", &["run-shell", "-b", &to_ui]).await?;
    tmux.bind("T", &["run-shell", "-b", &popup]).await?;

    // Ctrl+Shift+arrows move between the columns of the UI window: the
    // vibe on the left, the tree on the right. They need no prefix, so they
    // also work when VibeTree's tmux runs inside another tmux. Everywhere
    // else they pass through to the program. (Plain Ctrl+arrows were tried
    // first; they took word jumps from Claude's prompt and the shell.)
    let in_ui = "#{@vibetree_tree_pane}";
    let on_tree = "#{==:#{pane_id},#{@vibetree_tree_pane}}";
    let to_tree = format!("#{{&&:{in_ui},#{{!:{on_tree}}}}}");
    let to_vibe = format!("#{{&&:{on_tree},#{{>:#{{window_panes}},1}}}}");
    tmux.bind_root(
        "C-S-Right",
        &[
            "if-shell",
            "-F",
            &to_tree,
            "select-pane -R",
            "send-keys C-S-Right",
        ],
    )
    .await?;
    tmux.bind_root(
        "C-S-Left",
        &[
            "if-shell",
            "-F",
            &to_vibe,
            "select-pane -L",
            "send-keys C-S-Left",
        ],
    )
    .await?;
    for key in ["C-Left", "C-Right"] {
        tmux.unbind_root_if_ours(key).await?;
    }
    Ok(())
}

/// The vibe a pane's session belongs to. Sessions from older versions only
/// carry the vibe id itself.
fn owner(pane: &Pane) -> &str {
    if pane.session_vibe_id.is_empty() {
        &pane.vibe_id
    } else {
        &pane.session_vibe_id
    }
}

/// MCP tools that only read, allowed without a permission prompt. Tools
/// that change something go through the vibe's own permission mode.
pub const READ_ONLY_TOOLS: [&str; 5] = [
    "list_vibes",
    "get_status",
    "list_worktrees",
    "wait_for_vibes",
    // Writes only the feedback ledger.
    "report_feedback",
];

/// `--mcp-config` JSON for an orchestrating vibe: `vibetree mcp`, told who
/// it serves and where the daemon is.
pub fn mcp_config(vibe_id: &str, socket: &Path, executable: &Path) -> String {
    serde_json::json!({
        "mcpServers": {
            "vibetree": {
                "type": "stdio",
                "command": executable,
                "args": ["mcp"],
                "env": {
                    "VIBETREE_VIBE_ID": vibe_id,
                    "VIBETREE_SOCKET": socket,
                },
            }
        }
    })
    .to_string()
}

/// The pane command for a vibe in a container: the host's `vibetree`
/// starts the container, then runs `command` inside it (a shell if empty).
/// When a process started, in seconds since the Unix epoch, from its
/// elapsed time as `ps` reports it. None when `ps` cannot tell.
async fn process_started(process: u32) -> Option<u64> {
    let output = tokio::process::Command::new("ps")
        .args(["-o", "etimes=", "-p", &process.to_string()])
        .output()
        .await
        .ok()?;
    let elapsed: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some(now().saturating_sub(elapsed))
}

fn container_command(
    plan: &vibetree_core::protocol::ContainerPlan,
    command: &[String],
) -> Result<Vec<String>> {
    let mut wrapped = vec![
        vibetree_executable().to_string_lossy().into_owned(),
        "container-exec".to_owned(),
        serde_json::to_string(plan)?,
    ];
    if !command.is_empty() {
        wrapped.push("--".to_owned());
        wrapped.extend(command.iter().cloned());
    }
    Ok(wrapped)
}

/// Single-quotes a string for `sh -c`.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `--settings` JSON that sends every relevant hook to `vibetree hook`.
/// Passed per session, so the user's own settings stay untouched; Claude
/// Code adds these hooks to the user's own.
pub fn hook_settings(executable: &Path) -> String {
    let command = format!("{} hook", shell_quote(&executable.to_string_lossy()));
    let handlers = serde_json::json!([{ "hooks": [{ "type": "command", "command": command }] }]);
    let hooks: serde_json::Map<String, serde_json::Value> = HOOK_EVENTS
        .iter()
        .map(|event| ((*event).to_owned(), handlers.clone()))
        .collect();
    serde_json::json!({ "hooks": hooks }).to_string()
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

/// A transcript path as the host sees it. Hooks in a container report the
/// container's path into the shared Claude folder; the part from
/// `projects/` on is the same on both sides.
fn host_transcript(path: PathBuf, claude_directory: Option<&Path>) -> PathBuf {
    let Some(claude_directory) = claude_directory else {
        return path;
    };
    if path.starts_with(claude_directory) {
        return path;
    }
    let components: Vec<_> = path.components().collect();
    match components
        .iter()
        .rposition(|component| component.as_os_str() == "projects")
    {
        Some(index) => components[index..]
            .iter()
            .fold(claude_directory.to_path_buf(), |host, component| {
                host.join(component)
            }),
        None => path,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_releases_are_named_by_their_current_link() {
        let root = tempfile::tempdir().unwrap();
        let release = root.path().join("releases").join("abc123");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::write(release.join("vibetree"), "").unwrap();
        let executable = release.join("vibetree");
        // No current link yet: the release itself.
        assert_eq!(stable_path(executable.clone()), executable);
        std::os::unix::fs::symlink("releases/abc123", root.path().join("current")).unwrap();
        assert_eq!(
            stable_path(executable),
            root.path().join("current").join("vibetree")
        );
        // Outside an installation: unchanged.
        let built = PathBuf::from("/src/vibetree/target/release/vibetree");
        assert_eq!(stable_path(built.clone()), built);
    }

    #[test]
    fn container_transcripts_map_to_the_host_claude_folder() {
        let host = Path::new("/home/me/.claude");
        assert_eq!(
            host_transcript(
                PathBuf::from("/home/ubuntu/.claude/projects/-workspaces-web/abc.jsonl"),
                Some(host)
            ),
            PathBuf::from("/home/me/.claude/projects/-workspaces-web/abc.jsonl")
        );
        let on_host = PathBuf::from("/home/me/.claude/projects/-home-me-web/abc.jsonl");
        assert_eq!(host_transcript(on_host.clone(), Some(host)), on_host);
        let elsewhere = PathBuf::from("/tmp/t.jsonl");
        assert_eq!(host_transcript(elsewhere.clone(), Some(host)), elsewhere);
    }

    fn event(name: &str, notification_type: Option<&str>) -> HookEvent {
        HookEvent {
            event: name.to_owned(),
            notification_type: notification_type.map(str::to_owned),
            ..HookEvent::default()
        }
    }

    #[test]
    fn maps_hook_events_to_statuses() {
        assert_eq!(
            status_for_event(&event("SessionStart", None)),
            Some(VibeStatus::Idle)
        );
        assert_eq!(
            status_for_event(&event("UserPromptSubmit", None)),
            Some(VibeStatus::Running)
        );
        assert_eq!(
            status_for_event(&event("PermissionRequest", None)),
            Some(VibeStatus::NeedsInput)
        );
        assert_eq!(
            status_for_event(&event("PostToolUse", None)),
            Some(VibeStatus::Running)
        );
        assert_eq!(
            status_for_event(&event("Stop", None)),
            Some(VibeStatus::Idle)
        );
        assert_eq!(
            status_for_event(&event("Notification", Some("permission_prompt"))),
            Some(VibeStatus::NeedsInput)
        );
        assert_eq!(
            status_for_event(&event("Notification", Some("idle_prompt"))),
            Some(VibeStatus::Idle)
        );
        assert_eq!(
            status_for_event(&event("Notification", Some("auth_success"))),
            None
        );
        assert_eq!(status_for_event(&event("SubagentStop", None)), None);
    }

    fn pane(dead: bool, dead_status: Option<i32>) -> Pane {
        Pane {
            session: "s".into(),
            vibe_id: "h/t/a".into(),
            session_vibe_id: "h/t/a".into(),
            role: ROLE_MAIN.into(),
            pane_id: "%1".into(),
            dead,
            dead_status,
            activity: Some(1000),
            preparing: false,
            container: false,
            started: Some(800),
            dead_since: dead.then_some(950),
            process: None,
        }
    }

    #[test]
    fn tmux_decides_life_and_hooks_refine_it() {
        let alive = pane(false, None);
        let dead = pane(true, Some(1));
        let live = |main, hook, runs_claude| Live {
            main,
            shell: None,
            hook,
            home: None,
            runs_claude,
            now: 1005,
        };
        let waiting = Some((VibeStatus::NeedsInput, 5));

        assert_eq!(live(None, waiting, true).status(), VibeStatus::Dormant);
        assert_eq!(
            live(Some(&dead), waiting, true).status(),
            VibeStatus::Exited { code: Some(1) }
        );
        assert_eq!(
            live(Some(&alive), waiting, true).status(),
            VibeStatus::NeedsInput
        );
        assert_eq!(
            live(Some(&alive), None, true).status(),
            VibeStatus::Starting
        );
        assert_eq!(
            live(Some(&alive), None, false).status(),
            VibeStatus::Running
        );
        assert!(live(Some(&alive), waiting, true).is_alive());

        // Running, but the screen has been quiet: interrupted.
        let working = Some((VibeStatus::Running, 900));
        assert_eq!(
            live(Some(&alive), working, true).status(),
            VibeStatus::Running
        );
        let quiet = Live {
            now: 1000 + QUIET_AFTER.as_secs(),
            ..live(Some(&alive), working, true)
        };
        assert_eq!(quiet.status(), VibeStatus::Idle);
        assert_eq!(quiet.quiet_since(), Some(1000));
        // Only running is second-guessed, and only for claude.
        let asking = Live {
            hook: waiting,
            ..quiet
        };
        assert_eq!(asking.status(), VibeStatus::NeedsInput);
        assert!(!live(Some(&dead), None, true).is_alive());
        // No hook yet: starting, until a still screen says a dialog is up.
        let stuck = Live {
            hook: None,
            ..quiet
        };
        assert_eq!(stuck.status(), VibeStatus::NeedsInput);
        // Unless the pane is still preparing its container.
        let preparing = Pane {
            preparing: true,
            ..alive.clone()
        };
        let building = Live {
            main: Some(&preparing),
            ..stuck
        };
        assert_eq!(building.status(), VibeStatus::Starting);
    }

    #[test]
    fn status_ages_come_from_hooks_and_tmux() {
        let alive = pane(false, None);
        let dead = pane(true, Some(1));
        let live = |main, hook, runs_claude| Live {
            main,
            shell: None,
            hook,
            home: None,
            runs_claude,
            now: 1005,
        };
        let since = |live: &Live<'_>| live.since(live.status());

        // Shell and command vibes: from the pane, never from the daemon.
        assert_eq!(since(&live(Some(&alive), None, false)), Some(800));
        assert_eq!(since(&live(Some(&dead), None, false)), Some(950));
        assert_eq!(since(&live(None, None, false)), None);
        let older = Pane {
            started: None,
            ..alive.clone()
        };
        assert_eq!(since(&live(Some(&older), None, false)), None);

        // claude: from the hook while it agrees with tmux.
        let working = Some((VibeStatus::Running, 900));
        assert_eq!(since(&live(Some(&alive), working, true)), Some(900));
        assert_eq!(since(&live(Some(&dead), working, true)), Some(950));
        assert_eq!(since(&live(Some(&alive), None, true)), Some(800));
        let quiet = Live {
            now: 1000 + QUIET_AFTER.as_secs(),
            ..live(Some(&alive), working, true)
        };
        assert_eq!(since(&quiet), Some(1000));
    }

    #[test]
    fn hook_settings_register_every_event_quietly() {
        let settings: serde_json::Value =
            serde_json::from_str(&hook_settings(Path::new("vibetree"))).unwrap();
        for event in HOOK_EVENTS {
            let command = settings["hooks"][event][0]["hooks"][0]["command"]
                .as_str()
                .unwrap();
            assert!(command.ends_with("' hook"), "{command}");
        }
        assert_eq!(shell_quote("/it's/here"), r"'/it'\''s/here'");
    }
}
