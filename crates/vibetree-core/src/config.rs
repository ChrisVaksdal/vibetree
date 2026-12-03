//! Vibetree configuration (`vibetree.toml`), see DESIGN.md section 4.
//!
//! Parsing happens in two steps: TOML is deserialized into private `Raw*`
//! types, then validated into the public types. Validation collects every
//! problem it finds instead of stopping at the first one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::name::Name;
use crate::vibe::{Runner, VibePath};

pub const CONFIG_FILE_NAME: &str = "vibetree.toml";
pub const DEFAULT_SUMMARY_MODEL: &str = "claude-haiku-5-5";
pub const DEFAULT_DEBOUNCE_SECONDS: u64 = 20;
pub const DEFAULT_BRANCH_PREFIX: &str = "agent/";

// ---------------------------------------------------------------------------
// Validated configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub vibetree: Vibetree,
    pub summaries: Summaries,
    /// Cache name to mount point inside containers.
    pub caches: BTreeMap<Name, PathBuf>,
    /// Vibetree-wide default, see [`Config::companion_shell`].
    pub companion_shell: CompanionShell,
    pub repositories: Vec<Repository>,
    pub stem: Vibe,
    /// Declared vibes in file order. Parents always come before children.
    pub vibes: Vec<Vibe>,
    pub widgets: Widgets,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Vibetree {
    pub name: Name,
    /// As written in the file. Use [`Config::root`] to resolve it.
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summaries {
    pub enabled: bool,
    pub model: String,
    pub debounce_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellLocation {
    /// A second tmux window (tab) in the vibe's session.
    Window,
    /// A split beside the vibe's pane.
    Split,
    None,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellEnvironment {
    #[default]
    Host,
    Container,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompanionShell {
    pub location: ShellLocation,
    pub environment: ShellEnvironment,
}

impl Default for CompanionShell {
    fn default() -> Self {
        Self {
            location: ShellLocation::Window,
            environment: ShellEnvironment::Host,
        }
    }
}

/// Partial companion shell settings, layered over a default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionShellOverride {
    pub location: Option<ShellLocation>,
    pub environment: Option<ShellEnvironment>,
}

impl CompanionShellOverride {
    pub fn over(self, base: CompanionShell) -> CompanionShell {
        CompanionShell {
            location: self.location.unwrap_or(base.location),
            environment: self.environment.unwrap_or(base.environment),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Repository {
    pub name: Name,
    /// Relative to the vibetree root, or absolute.
    pub path: PathBuf,
    /// `None` means: detect from the repository.
    pub default_branch: Option<String>,
    pub environment: EnvironmentSpec,
    pub caches: Vec<Name>,
    pub devices: Vec<PathBuf>,
    pub companion_shell: CompanionShellOverride,
}

/// Where a repository's vibes run, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvironmentSpec {
    /// Use the repository's devcontainer if it has one, otherwise the host.
    Auto,
    Host,
    /// Path relative to the repository.
    Devcontainer {
        file: PathBuf,
    },
    /// Path relative to the repository.
    Compose {
        file: PathBuf,
        service: String,
    },
    Image {
        image: String,
    },
}

/// Where a repository's vibes run, after looking at the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedEnvironment {
    Host,
    Devcontainer { file: PathBuf },
    Compose { file: PathBuf, service: String },
    Image { image: String },
}

impl ResolvedEnvironment {
    pub fn is_container(&self) -> bool {
        !matches!(self, Self::Host)
    }
}

impl fmt::Display for ResolvedEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host => formatter.write_str("host"),
            Self::Devcontainer { file } => write!(formatter, "devcontainer ({})", file.display()),
            Self::Compose { file, service } => {
                write!(formatter, "compose service {service} ({})", file.display())
            }
            Self::Image { image } => write!(formatter, "image {image}"),
        }
    }
}

/// Devcontainer files looked for by [`EnvironmentSpec::Auto`], in order.
pub const DEVCONTAINER_CANDIDATES: [&str; 2] =
    [".devcontainer/devcontainer.json", ".devcontainer.json"];

impl Repository {
    /// Absolute directory of the repository.
    pub fn directory(&self, vibetree_root: &Path) -> PathBuf {
        vibetree_root.join(&self.path)
    }

    /// Resolves [`EnvironmentSpec`] against the repository on disk.
    ///
    /// `exists` is called with absolute paths. Passing it in keeps this crate
    /// free of I/O.
    pub fn resolve_environment(
        &self,
        repository_directory: &Path,
        exists: impl Fn(&Path) -> bool,
    ) -> ResolvedEnvironment {
        match &self.environment {
            EnvironmentSpec::Auto => DEVCONTAINER_CANDIDATES
                .iter()
                .map(|candidate| repository_directory.join(candidate))
                .find(|candidate| exists(candidate))
                .map_or(ResolvedEnvironment::Host, |file| {
                    ResolvedEnvironment::Devcontainer { file }
                }),
            EnvironmentSpec::Host => ResolvedEnvironment::Host,
            EnvironmentSpec::Devcontainer { file } => ResolvedEnvironment::Devcontainer {
                file: repository_directory.join(file),
            },
            EnvironmentSpec::Compose { file, service } => ResolvedEnvironment::Compose {
                file: repository_directory.join(file),
                service: service.clone(),
            },
            EnvironmentSpec::Image { image } => ResolvedEnvironment::Image {
                image: image.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartPolicy {
    /// Start the runner when it is first needed.
    #[default]
    OnDemand,
    /// Start with the daemon and restart when it exits.
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    Text(String),
    /// Relative to the vibetree root.
    File(PathBuf),
}

/// A declared vibe: the stem, or an entry of `[[vibe]]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Vibe {
    pub path: VibePath,
    pub description: Option<String>,
    /// `None`: a group.
    pub runner: Option<Runner>,
    /// `None`: runs in the vibetree root on the host.
    pub repository: Option<Name>,
    pub worktree: bool,
    pub start: StartPolicy,
    pub prompt: Option<Prompt>,
    pub arguments: Vec<String>,
    pub companion_shell: CompanionShellOverride,
    pub template: Option<Template>,
    /// Subtrees this vibe may control through VibeTree's MCP server
    /// (DESIGN.md 3.5). Empty: no MCP server. The stem is `/`.
    pub orchestrates: Vec<VibePath>,
}

/// How a declared vibe's spawned children are made.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub runner: Runner,
    pub repositories: RepositoryChoice,
    pub worktree: bool,
    pub branch_prefix: String,
    /// Own container per spawned vibe instead of the repository's shared one.
    pub isolate: bool,
    pub prompt: Option<Prompt>,
    pub arguments: Vec<String>,
    pub companion_shell: CompanionShellOverride,
}

/// Which repositories a template may spawn into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepositoryChoice {
    Any,
    Only(Vec<Name>),
}

impl RepositoryChoice {
    pub fn allows(&self, repository: &Name) -> bool {
        match self {
            Self::Any => true,
            Self::Only(names) => names.contains(repository),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Widget {
    SelectedVibe,
    Git,
    System,
    Scratch,
}

impl Widget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SelectedVibe => "selected_vibe",
            Self::Git => "git",
            Self::System => "system",
            Self::Scratch => "scratch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Widgets {
    pub right_rail: Vec<Widget>,
}

impl Default for Widgets {
    fn default() -> Self {
        Self {
            right_rail: vec![
                Widget::SelectedVibe,
                Widget::Git,
                Widget::System,
                Widget::Scratch,
            ],
        }
    }
}

impl Config {
    /// Parses and validates the text of a `vibetree.toml`.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(ConfigError::Syntax)?;
        raw.validate().map_err(ConfigError::Invalid)
    }

    /// The vibetree root: a leading `~` expands to `home`, and a relative
    /// root is relative to the directory that holds the config file.
    pub fn root(&self, config_directory: &Path, home: Option<&Path>) -> PathBuf {
        config_directory
            .join(expand_home(&self.vibetree.root, home))
            .components()
            .filter(|component| *component != Component::CurDir)
            .collect()
    }

    pub fn repository(&self, name: &str) -> Option<&Repository> {
        self.repositories
            .iter()
            .find(|repository| repository.name.as_str() == name)
    }

    /// A declared vibe by path. The empty path is the stem.
    pub fn vibe(&self, path: &VibePath) -> Option<&Vibe> {
        if path.is_stem() {
            return Some(&self.stem);
        }
        self.vibes.iter().find(|vibe| &vibe.path == path)
    }

    /// Declared children of a vibe, in file order.
    pub fn children<'a>(&'a self, parent: &'a VibePath) -> impl Iterator<Item = &'a Vibe> {
        self.vibes
            .iter()
            .filter(move |vibe| vibe.path.parent().as_ref() == Some(parent))
    }

    /// Companion shell settings: the vibetree default, then the repository's
    /// override, then the vibe's or template's own.
    pub fn companion_shell(
        &self,
        own: CompanionShellOverride,
        repository: Option<&Repository>,
    ) -> CompanionShell {
        let base = match repository {
            Some(repository) => repository.companion_shell.over(self.companion_shell),
            None => self.companion_shell,
        };
        own.over(base)
    }
}

fn expand_home(path: &Path, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~"), home) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{0}")]
    Syntax(toml::de::Error),
    #[error("{}", format_issues(.0))]
    Invalid(Vec<Issue>),
}

/// One validation problem, located like `vibe[experts/web-expert].runner`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub location: String,
    pub message: String,
}

impl fmt::Display for Issue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.location, self.message)
    }
}

fn format_issues(issues: &[Issue]) -> String {
    issues
        .iter()
        .map(Issue::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Default)]
struct Issues(Vec<Issue>);

impl Issues {
    fn push(&mut self, location: impl Into<String>, message: impl Into<String>) {
        self.0.push(Issue {
            location: location.into(),
            message: message.into(),
        });
    }

    fn name(&mut self, location: &str, value: &str) -> Option<Name> {
        Name::new(value)
            .map_err(|error| self.push(location, error.to_string()))
            .ok()
    }
}

// ---------------------------------------------------------------------------
// Raw (deserialized, unvalidated) configuration
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    vibetree: RawVibetree,
    #[serde(default)]
    summaries: RawSummaries,
    #[serde(default)]
    caches: BTreeMap<String, PathBuf>,
    #[serde(default)]
    companion_shell: CompanionShellOverride,
    #[serde(default, rename = "repository")]
    repositories: Vec<RawRepository>,
    stem: Option<RawVibe>,
    #[serde(default, rename = "vibe")]
    vibes: Vec<RawVibe>,
    #[serde(default)]
    widgets: RawWidgets,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVibetree {
    name: String,
    root: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSummaries {
    enabled: Option<bool>,
    model: Option<String>,
    debounce_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepository {
    name: String,
    path: Option<PathBuf>,
    default_branch: Option<String>,
    /// Either a keyword string or a table; converted by hand for clear errors.
    environment: Option<toml::Value>,
    #[serde(default)]
    caches: Vec<String>,
    #[serde(default)]
    devices: Vec<PathBuf>,
    #[serde(default)]
    companion_shell: CompanionShellOverride,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RunnerKind {
    Claude,
    Shell,
    Command,
}

/// Used for both `[stem]` (no name, no parent) and `[[vibe]]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVibe {
    name: Option<String>,
    parent: Option<String>,
    description: Option<String>,
    runner: Option<RunnerKind>,
    command: Option<String>,
    repository: Option<String>,
    worktree: Option<bool>,
    start: Option<StartPolicy>,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default)]
    companion_shell: CompanionShellOverride,
    template: Option<RawTemplate>,
    #[serde(default)]
    orchestrates: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTemplate {
    runner: Option<RunnerKind>,
    command: Option<String>,
    repository: Option<String>,
    repositories: Option<Vec<String>>,
    worktree: Option<bool>,
    branch_prefix: Option<String>,
    isolate: Option<bool>,
    prompt: Option<String>,
    prompt_file: Option<PathBuf>,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default)]
    companion_shell: CompanionShellOverride,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWidgets {
    right_rail: Option<Vec<Widget>>,
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

impl RawConfig {
    fn validate(self) -> Result<Config, Vec<Issue>> {
        let mut issues = Issues::default();

        let vibetree_name = issues.name("vibetree.name", &self.vibetree.name);
        if self.vibetree.root.as_os_str().is_empty() {
            issues.push("vibetree.root", "must not be empty");
        }

        let summaries = Summaries {
            enabled: self.summaries.enabled.unwrap_or(true),
            model: self
                .summaries
                .model
                .unwrap_or_else(|| DEFAULT_SUMMARY_MODEL.to_owned()),
            debounce_seconds: self
                .summaries
                .debounce_seconds
                .unwrap_or(DEFAULT_DEBOUNCE_SECONDS),
        };
        if summaries.model.trim().is_empty() {
            issues.push("summaries.model", "must not be empty");
        }
        if summaries.debounce_seconds == 0 {
            issues.push("summaries.debounce_seconds", "must be at least 1");
        }

        let mut caches = BTreeMap::new();
        for (name, mount_point) in self.caches {
            let location = format!("caches.{name}");
            let name = issues.name(&location, &name);
            if !mount_point.is_absolute() {
                issues.push(
                    &location,
                    "mount point must be an absolute path in the container",
                );
            }
            if let Some(name) = name {
                caches.insert(name, mount_point);
            }
        }

        let mut repositories: Vec<Repository> = Vec::new();
        let mut seen_repository_names = BTreeSet::new();
        for (index, raw) in self.repositories.into_iter().enumerate() {
            let location = item_location("repository", index, &raw.name);
            if !seen_repository_names.insert(raw.name.clone()) {
                issues.push(
                    format!("{location}.name"),
                    format!("repository {:?} is defined twice", raw.name),
                );
            }
            repositories.extend(validate_repository(&mut issues, &location, raw, &caches));
        }
        let repository_names: BTreeSet<Name> = repositories
            .iter()
            .map(|repository| repository.name.clone())
            .collect();

        let stem = {
            let raw = self.stem.unwrap_or_default();
            if raw.name.is_some() {
                issues.push("stem.name", "the stem has no name");
            }
            if raw.parent.is_some() {
                issues.push("stem.parent", "the stem has no parent");
            }
            validate_vibe(
                &mut issues,
                "stem",
                VibePath::stem(),
                raw,
                &repository_names,
            )
        };

        let mut vibes: Vec<Vibe> = Vec::new();
        for (index, raw) in self.vibes.into_iter().enumerate() {
            let Some(path) = vibe_path(&mut issues, index, &raw, &vibes) else {
                continue;
            };
            let location = format!("vibe[{path}]");
            let vibe = validate_vibe(&mut issues, &location, path, raw, &repository_names);
            vibes.push(vibe);
        }

        // What a vibe orchestrates must exist when the config is read.
        // Spawned vibes appear later, inside these subtrees.
        for vibe in std::iter::once(&stem).chain(&vibes) {
            for target in &vibe.orchestrates {
                if !target.is_stem() && !vibes.iter().any(|declared| &declared.path == target) {
                    let location = if vibe.path.is_stem() {
                        "stem".to_owned()
                    } else {
                        format!("vibe[{}]", vibe.path)
                    };
                    issues.push(
                        format!("{location}.orchestrates"),
                        format!("no declared vibe {target}"),
                    );
                }
            }
        }

        let widgets = match self.widgets.right_rail {
            None => Widgets::default(),
            Some(right_rail) => {
                let mut seen = BTreeSet::new();
                for widget in &right_rail {
                    if !seen.insert(*widget) {
                        issues.push(
                            "widgets.right_rail",
                            format!("{:?} is listed twice", widget.as_str()),
                        );
                    }
                }
                Widgets { right_rail }
            }
        };

        match (issues.0.is_empty(), vibetree_name) {
            (true, Some(name)) => Ok(Config {
                vibetree: Vibetree {
                    name,
                    root: self.vibetree.root,
                },
                summaries,
                caches,
                companion_shell: self.companion_shell.over(CompanionShell::default()),
                repositories,
                stem,
                vibes,
                widgets,
            }),
            _ => Err(issues.0),
        }
    }
}

/// `repository[orbit-web]` when the name is usable, `repository[#2]` otherwise.
fn item_location(kind: &str, index: usize, name: &str) -> String {
    if Name::new(name).is_ok() {
        format!("{kind}[{name}]")
    } else {
        format!("{kind}[#{}]", index + 1)
    }
}

fn validate_repository(
    issues: &mut Issues,
    location: &str,
    raw: RawRepository,
    caches: &BTreeMap<Name, PathBuf>,
) -> Option<Repository> {
    let field = |field: &str| format!("{location}.{field}");

    let name = issues.name(&field("name"), &raw.name);

    let path = raw.path.unwrap_or_else(|| PathBuf::from(&raw.name));
    if path.as_os_str().is_empty() {
        issues.push(field("path"), "must not be empty");
    }

    if let Some(branch) = &raw.default_branch
        && branch.trim().is_empty()
    {
        issues.push(field("default_branch"), "must not be empty");
    }

    let environment = parse_environment(issues, &field("environment"), raw.environment.as_ref());

    let mut repository_caches = Vec::new();
    for cache in &raw.caches {
        match Name::new(cache.as_str()) {
            Ok(cache) if caches.contains_key(&cache) => {
                if repository_caches.contains(&cache) {
                    issues.push(field("caches"), format!("cache {cache:?} is listed twice"));
                } else {
                    repository_caches.push(cache);
                }
            }
            _ => issues.push(
                field("caches"),
                format!("unknown cache {cache:?} (define it under [caches])"),
            ),
        }
    }

    for device in &raw.devices {
        if !device.is_absolute() {
            issues.push(
                field("devices"),
                format!("device {} must be an absolute path", device.display()),
            );
        }
    }

    Some(Repository {
        name: name?,
        path,
        default_branch: raw.default_branch,
        environment: environment?,
        caches: repository_caches,
        devices: raw.devices,
        companion_shell: raw.companion_shell,
    })
}

fn parse_environment(
    issues: &mut Issues,
    location: &str,
    value: Option<&toml::Value>,
) -> Option<EnvironmentSpec> {
    const EXPECTED: &str = "expected \"auto\", \"host\", or a table with one of \
                            devcontainer, compose (with service) or image";

    let Some(value) = value else {
        return Some(EnvironmentSpec::Auto);
    };

    let table = match value {
        toml::Value::String(keyword) => {
            return match keyword.as_str() {
                "auto" => Some(EnvironmentSpec::Auto),
                "host" => Some(EnvironmentSpec::Host),
                other => {
                    issues.push(
                        location,
                        format!("unknown environment {other:?}, {EXPECTED}"),
                    );
                    None
                }
            };
        }
        toml::Value::Table(table) => table,
        _ => {
            issues.push(location, EXPECTED);
            return None;
        }
    };

    let mut string_field = |key: &str| -> Option<String> {
        match table.get(key) {
            None => None,
            Some(toml::Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
            Some(_) => {
                issues.push(format!("{location}.{key}"), "must be a non-empty string");
                None
            }
        }
    };
    let devcontainer = string_field("devcontainer");
    let compose = string_field("compose");
    let service = string_field("service");
    let image = string_field("image");

    for key in table.keys() {
        if !["devcontainer", "compose", "service", "image"].contains(&key.as_str()) {
            issues.push(
                format!("{location}.{key}"),
                format!("unknown field, {EXPECTED}"),
            );
        }
    }

    match (devcontainer, compose, service, image) {
        (Some(file), None, None, None) => {
            let file = PathBuf::from(file);
            check_relative_path(issues, &format!("{location}.devcontainer"), &file);
            Some(EnvironmentSpec::Devcontainer { file })
        }
        (None, Some(file), Some(service), None) => {
            let file = PathBuf::from(file);
            check_relative_path(issues, &format!("{location}.compose"), &file);
            Some(EnvironmentSpec::Compose { file, service })
        }
        (None, Some(_), None, None) => {
            issues.push(location, "compose needs a service");
            None
        }
        (None, None, None, Some(image)) => Some(EnvironmentSpec::Image { image }),
        (None, None, None, None) if table.is_empty() => {
            issues.push(location, EXPECTED);
            None
        }
        (None, None, None, None) => None, // field errors already reported
        _ => {
            issues.push(
                location,
                "set exactly one of devcontainer, compose (with service) or image",
            );
            None
        }
    }
}

/// Path of a `[[vibe]]` entry. Its parent must be declared earlier.
fn vibe_path(
    issues: &mut Issues,
    index: usize,
    raw: &RawVibe,
    declared: &[Vibe],
) -> Option<VibePath> {
    let Some(name) = &raw.name else {
        issues.push(format!("vibe[#{}]", index + 1), "missing name");
        return None;
    };
    let location = item_location("vibe", index, name);
    let name = issues.name(&format!("{location}.name"), name)?;

    let parent = match raw.parent.as_deref() {
        None => VibePath::stem(),
        Some(parent) => match parent.parse::<VibePath>() {
            Ok(parent) if parent.is_stem() => {
                issues.push(
                    format!("{location}.parent"),
                    "must not be empty (omit it for the stem)",
                );
                return None;
            }
            Ok(parent) => parent,
            Err(error) => {
                issues.push(format!("{location}.parent"), error.to_string());
                return None;
            }
        },
    };
    if !parent.is_stem() && !declared.iter().any(|vibe| vibe.path == parent) {
        issues.push(
            format!("{location}.parent"),
            format!(
                "unknown vibe {:?}, a parent must be declared before its children",
                parent.to_string()
            ),
        );
        return None;
    }

    let path = parent.child(name);
    if declared.iter().any(|vibe| vibe.path == path) {
        issues.push(
            format!("vibe[{path}].name"),
            format!("vibe {:?} is declared twice", path.to_string()),
        );
        return None;
    }
    Some(path)
}

fn validate_vibe(
    issues: &mut Issues,
    location: &str,
    path: VibePath,
    raw: RawVibe,
    repositories: &BTreeSet<Name>,
) -> Vibe {
    let field = |field: &str| format!("{location}.{field}");

    let runner = parse_runner(issues, location, raw.runner, raw.command);
    let prompt = parse_prompt(
        issues,
        location,
        runner.as_ref(),
        raw.prompt,
        raw.prompt_file,
    );
    let repository = raw
        .repository
        .and_then(|name| known_repository(issues, &field("repository"), &name, repositories));
    let worktree = raw.worktree.unwrap_or(false);
    let start = raw.start.unwrap_or_default();

    if worktree && repository.is_none() {
        issues.push(field("worktree"), "needs a repository");
    }
    if runner.is_none() {
        if start == StartPolicy::Always {
            issues.push(
                field("start"),
                "a vibe without a runner has nothing to start",
            );
        }
        if !raw.arguments.is_empty() {
            issues.push(
                field("arguments"),
                "a vibe without a runner takes no arguments",
            );
        }
    }
    if let Some(description) = &raw.description
        && description.trim().is_empty()
    {
        issues.push(field("description"), "must not be empty");
    }

    let template = raw
        .template
        .map(|template| validate_template(issues, &field("template"), template, repositories));

    let mut orchestrates = Vec::new();
    for text in &raw.orchestrates {
        match text.trim_matches('/').parse::<VibePath>() {
            Ok(path) => orchestrates.push(path),
            Err(error) => issues.push(field("orchestrates"), format!("{text:?}: {error}")),
        }
    }
    if !orchestrates.is_empty() && runner != Some(Runner::Claude) {
        issues.push(
            field("orchestrates"),
            "only a claude runner can orchestrate",
        );
    }

    Vibe {
        path,
        description: raw.description,
        runner,
        repository,
        worktree,
        start,
        prompt,
        arguments: raw.arguments,
        companion_shell: raw.companion_shell,
        template,
        orchestrates,
    }
}

fn validate_template(
    issues: &mut Issues,
    location: &str,
    raw: RawTemplate,
    repositories: &BTreeSet<Name>,
) -> Template {
    let field = |field: &str| format!("{location}.{field}");

    let runner = parse_runner(
        issues,
        location,
        Some(raw.runner.unwrap_or(RunnerKind::Claude)),
        raw.command,
    )
    .unwrap_or(Runner::Claude);
    let prompt = parse_prompt(issues, location, Some(&runner), raw.prompt, raw.prompt_file);

    let repository_choice = match (raw.repository, raw.repositories) {
        (None, None) => RepositoryChoice::Any,
        (Some(name), None) => RepositoryChoice::Only(
            known_repository(issues, &field("repository"), &name, repositories)
                .into_iter()
                .collect(),
        ),
        (None, Some(names)) => {
            if names.is_empty() {
                issues.push(
                    field("repositories"),
                    "must not be empty (omit it to allow any)",
                );
            }
            RepositoryChoice::Only(
                names
                    .iter()
                    .filter_map(|name| {
                        known_repository(issues, &field("repositories"), name, repositories)
                    })
                    .collect(),
            )
        }
        (Some(_), Some(_)) => {
            issues.push(location, "set repository or repositories, not both");
            RepositoryChoice::Any
        }
    };

    let branch_prefix = raw
        .branch_prefix
        .unwrap_or_else(|| DEFAULT_BRANCH_PREFIX.to_owned());
    if let Err(message) = check_branch_prefix(&branch_prefix) {
        issues.push(field("branch_prefix"), message);
    }

    Template {
        runner,
        repositories: repository_choice,
        worktree: raw.worktree.unwrap_or(true),
        branch_prefix,
        isolate: raw.isolate.unwrap_or(false),
        prompt,
        arguments: raw.arguments,
        companion_shell: raw.companion_shell,
    }
}

fn parse_runner(
    issues: &mut Issues,
    location: &str,
    kind: Option<RunnerKind>,
    command: Option<String>,
) -> Option<Runner> {
    let command_location = format!("{location}.command");
    match (kind, command) {
        (None, None) => None,
        (None, Some(_)) => {
            issues.push(command_location, "needs runner = \"command\"");
            None
        }
        (Some(RunnerKind::Command), Some(command)) if !command.trim().is_empty() => {
            Some(Runner::Command { command })
        }
        (Some(RunnerKind::Command), _) => {
            issues.push(
                command_location,
                "runner \"command\" needs a non-empty command",
            );
            None
        }
        (Some(RunnerKind::Claude), command) | (Some(RunnerKind::Shell), command)
            if command.is_some() =>
        {
            issues.push(command_location, "only used with runner = \"command\"");
            None
        }
        (Some(RunnerKind::Claude), _) => Some(Runner::Claude),
        (Some(RunnerKind::Shell), _) => Some(Runner::Shell),
    }
}

fn parse_prompt(
    issues: &mut Issues,
    location: &str,
    runner: Option<&Runner>,
    text: Option<String>,
    file: Option<PathBuf>,
) -> Option<Prompt> {
    let prompt = match (text, file) {
        (None, None) => return None,
        (Some(_), Some(_)) => {
            issues.push(location, "set prompt or prompt_file, not both");
            return None;
        }
        (Some(text), None) => {
            if text.trim().is_empty() {
                issues.push(format!("{location}.prompt"), "must not be empty");
            }
            Prompt::Text(text)
        }
        (None, Some(file)) => {
            check_relative_path(issues, &format!("{location}.prompt_file"), &file);
            Prompt::File(file)
        }
    };
    if runner != Some(&Runner::Claude) {
        issues.push(location, "a prompt is only used with runner = \"claude\"");
    }
    Some(prompt)
}

fn known_repository(
    issues: &mut Issues,
    location: &str,
    name: &str,
    repositories: &BTreeSet<Name>,
) -> Option<Name> {
    match Name::new(name) {
        Ok(name) if repositories.contains(&name) => Some(name),
        _ => {
            issues.push(
                location,
                format!("unknown repository {name:?} (define it under [[repository]])"),
            );
            None
        }
    }
}

/// A prefix that keeps `<prefix><name>` a valid git branch name.
fn check_branch_prefix(prefix: &str) -> Result<(), String> {
    if prefix.starts_with(['-', '/']) {
        return Err("must not start with '-' or '/'".into());
    }
    if prefix.contains("..") || prefix.contains("//") || prefix.contains("@{") {
        return Err("must not contain '..', '//' or '@{'".into());
    }
    if let Some(invalid) = prefix
        .chars()
        .find(|character| character.is_whitespace() || "~^:?*[\\".contains(*character))
    {
        return Err(format!("must not contain {invalid:?}"));
    }
    Ok(())
}

/// Paths inside a repository or the vibetree must stay inside it.
fn check_relative_path(issues: &mut Issues, location: &str, path: &Path) {
    if path.is_absolute() {
        issues.push(location, "must be a relative path");
    } else if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        issues.push(location, "must not contain '..'");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../vibetree.example.toml");

    /// A valid start: two repositories, no vibes.
    const HEADER: &str = r#"
        [vibetree]
        name = "orbit"
        root = "/src"

        [[repository]]
        name = "orbit-web"

        [[repository]]
        name = "orbit-firmware"
    "#;

    fn parse(body: &str) -> Config {
        Config::parse(&format!("{HEADER}\n{body}")).unwrap()
    }

    /// Issues for a complete config text.
    fn issues_in(text: &str) -> Vec<String> {
        match Config::parse(text) {
            Err(ConfigError::Invalid(issues)) => issues.iter().map(Issue::to_string).collect(),
            other => panic!("expected validation issues, got {other:?}"),
        }
    }

    /// Issues for `body` appended to [`HEADER`].
    fn issues(body: &str) -> Vec<String> {
        issues_in(&format!("{HEADER}\n{body}"))
    }

    fn path(value: &str) -> VibePath {
        value.parse().unwrap()
    }

    #[test]
    fn example_config_is_valid() {
        let config = Config::parse(EXAMPLE).unwrap();
        assert_eq!(config.vibetree.name.as_str(), "orbit");
        assert_eq!(config.repositories.len(), 3);
        assert_eq!(config.stem.runner, Some(Runner::Claude));

        let firmware = config.repository("orbit-firmware").unwrap();
        assert_eq!(
            firmware.environment,
            EnvironmentSpec::Image {
                image: "ghcr.io/orbit/firmware-dev:latest".into()
            }
        );
        assert_eq!(
            config.companion_shell(CompanionShellOverride::default(), Some(firmware)),
            CompanionShell {
                location: ShellLocation::Split,
                environment: ShellEnvironment::Host
            }
        );

        let expert = config.vibe(&path("experts/web-expert")).unwrap();
        assert_eq!(expert.repository.as_ref().unwrap().as_str(), "orbit-web");

        let experts = path("experts");
        let children: Vec<String> = config
            .children(&experts)
            .map(|vibe| vibe.path.to_string())
            .collect();
        assert_eq!(children, ["experts/web-expert", "experts/firmware-expert"]);

        let template = config
            .vibe(&path("work-force"))
            .unwrap()
            .template
            .as_ref()
            .unwrap();
        assert_eq!(template.runner, Runner::Claude);
        assert!(template.worktree);
        assert_eq!(template.branch_prefix, "agent/");

        let watcher = config.vibe(&path("fw-watch")).unwrap();
        assert_eq!(
            watcher.runner,
            Some(Runner::Command {
                command: "cargo watch -x check".into()
            })
        );
        assert_eq!(watcher.start, StartPolicy::Always);
    }

    #[test]
    fn minimal_config_gets_defaults() {
        let config = parse("");
        assert_eq!(config.stem.runner, None);
        assert!(config.vibes.is_empty());
        assert!(config.summaries.enabled);
        assert_eq!(config.summaries.model, DEFAULT_SUMMARY_MODEL);
        assert_eq!(config.widgets, Widgets::default());
        assert_eq!(config.companion_shell, CompanionShell::default());

        let repository = config.repository("orbit-web").unwrap();
        assert_eq!(repository.path, PathBuf::from("orbit-web"));
        assert_eq!(repository.environment, EnvironmentSpec::Auto);
    }

    #[test]
    fn resolves_root() {
        let config = |root: &str| {
            Config::parse(&format!(
                "[vibetree]\nname = \"orbit\"\nroot = \"{root}\"\n"
            ))
            .unwrap()
        };
        let directory = Path::new("/configs");
        let home = Some(Path::new("/home/me"));
        assert_eq!(
            config("~/src/orbit").root(directory, home),
            PathBuf::from("/home/me/src/orbit")
        );
        assert_eq!(config(".").root(directory, home), PathBuf::from("/configs"));
        assert_eq!(
            config("./src").root(directory, home),
            PathBuf::from("/configs/src")
        );
        assert_eq!(config("/src").root(directory, home), PathBuf::from("/src"));
        assert_eq!(
            config("~/x").root(directory, None),
            PathBuf::from("/configs/~/x")
        );
    }

    #[test]
    fn companion_shell_layers() {
        let config = parse("[companion_shell]\nenvironment = \"container\"\n");
        let repository = config.repository("orbit-web").unwrap();
        let own = CompanionShellOverride {
            location: Some(ShellLocation::None),
            environment: None,
        };
        assert_eq!(
            config.companion_shell(own, Some(repository)),
            CompanionShell {
                location: ShellLocation::None,
                environment: ShellEnvironment::Container
            }
        );
    }

    #[test]
    fn auto_environment_prefers_devcontainer_folder() {
        let config = parse("");
        let repository = config.repository("orbit-web").unwrap();
        let directory = Path::new("/src/orbit-web");

        assert_eq!(
            repository.resolve_environment(directory, |_| true),
            ResolvedEnvironment::Devcontainer {
                file: directory.join(".devcontainer/devcontainer.json")
            }
        );
        assert_eq!(
            repository.resolve_environment(directory, |path| path.ends_with(".devcontainer.json")),
            ResolvedEnvironment::Devcontainer {
                file: directory.join(".devcontainer.json")
            }
        );
        assert_eq!(
            repository.resolve_environment(directory, |_| false),
            ResolvedEnvironment::Host
        );
    }

    #[test]
    fn unknown_fields_and_runners_are_syntax_errors() {
        for body in [
            "favourite_colour = \"green\"\n",
            "[[vibe]]\nname = \"a\"\nrunner = \"python\"\n",
        ] {
            let text = format!("{HEADER}\n{body}");
            assert!(
                matches!(Config::parse(&text), Err(ConfigError::Syntax(_))),
                "{body}"
            );
        }
    }

    #[test]
    fn reports_every_problem_at_once() {
        let found = issues_in(
            r#"
            [vibetree]
            name = "my.tree"
            root = "/src"

            [summaries]
            debounce_seconds = 0

            [caches]
            pnpm = "relative/store"

            [widgets]
            right_rail = ["git", "git"]

            [[repository]]
            name = "web"
            caches = ["missing"]

            [[repository]]
            name = "web"
            devices = ["ttyACM0"]
            "#,
        );
        assert_eq!(
            found,
            [
                "vibetree.name: name may only contain letters, digits, '-' and '_' (found '.')",
                "summaries.debounce_seconds: must be at least 1",
                "caches.pnpm: mount point must be an absolute path in the container",
                "repository[web].caches: unknown cache \"missing\" (define it under [caches])",
                "repository[web].name: repository \"web\" is defined twice",
                "repository[web].devices: device ttyACM0 must be an absolute path",
                "widgets.right_rail: \"git\" is listed twice",
            ]
        );
    }

    #[test]
    fn repositories_are_optional() {
        let config = Config::parse("[vibetree]\nname = \"orbit\"\nroot = \"/src\"\n").unwrap();
        assert!(config.repositories.is_empty());
    }

    #[test]
    fn rejects_bad_environments() {
        let found = |environment: &str| {
            issues(&format!(
                "[[repository]]\nname = \"tools\"\nenvironment = {environment}\n"
            ))
        };
        let location = "repository[tools].environment";

        assert_eq!(
            found("{ compose = \"docker-compose.yml\" }"),
            [format!("{location}: compose needs a service")]
        );
        assert_eq!(
            found("{ devcontainer = \"a.json\", image = \"rust:1\" }"),
            [format!(
                "{location}: set exactly one of devcontainer, compose (with service) or image"
            )]
        );
        assert_eq!(
            found("{ devcontainer = \"../elsewhere/devcontainer.json\" }"),
            [format!("{location}.devcontainer: must not contain '..'")]
        );
        assert!(found("\"docker\"")[0].starts_with(&format!("{location}: unknown environment")));
        assert!(
            found("{ dockerfile = \"Dockerfile\" }")[0]
                .starts_with(&format!("{location}.dockerfile: unknown field"))
        );
    }

    #[test]
    fn nested_vibes() {
        let config = parse(
            r#"
            [[vibe]]
            name = "teams"

            [[vibe]]
            name = "web"
            parent = "teams"

            [[vibe]]
            name = "lead"
            parent = "teams/web"
            runner = "claude"
            "#,
        );
        assert_eq!(
            config.vibe(&path("teams/web/lead")).unwrap().runner,
            Some(Runner::Claude)
        );
        assert!(config.vibe(&path("teams/web")).unwrap().runner.is_none());
        assert!(config.vibe(&VibePath::stem()).unwrap().path.is_stem());
    }

    #[test]
    fn rejects_bad_tree_structure() {
        assert_eq!(
            issues("[[vibe]]\nname = \"web\"\nparent = \"teams\"\n"),
            [
                "vibe[web].parent: unknown vibe \"teams\", a parent must be declared before its children"
            ]
        );
        assert_eq!(
            issues("[[vibe]]\nname = \"a\"\n[[vibe]]\nname = \"a\"\n"),
            ["vibe[a].name: vibe \"a\" is declared twice"]
        );
        assert_eq!(
            issues("[[vibe]]\nrunner = \"shell\"\n"),
            ["vibe[#1]: missing name"]
        );
        assert_eq!(
            issues("[stem]\nname = \"root\"\n"),
            ["stem.name: the stem has no name"]
        );
    }

    #[test]
    fn rejects_bad_vibes() {
        let found = issues(
            r#"
            [[vibe]]
            name = "a"
            command = "make"

            [[vibe]]
            name = "b"
            runner = "command"

            [[vibe]]
            name = "c"
            runner = "shell"
            prompt = "hello"

            [[vibe]]
            name = "d"
            start = "always"
            worktree = true

            [[vibe]]
            name = "e"
            runner = "claude"
            repository = "orbit-api"
            prompt = "x"
            prompt_file = "x.md"
            "#,
        );
        assert_eq!(
            found,
            [
                "vibe[a].command: needs runner = \"command\"",
                "vibe[b].command: runner \"command\" needs a non-empty command",
                "vibe[c]: a prompt is only used with runner = \"claude\"",
                "vibe[d].worktree: needs a repository",
                "vibe[d].start: a vibe without a runner has nothing to start",
                "vibe[e]: set prompt or prompt_file, not both",
                "vibe[e].repository: unknown repository \"orbit-api\" (define it under [[repository]])",
            ]
        );
    }

    #[test]
    fn templates() {
        let config = parse(
            r#"
            [[vibe]]
            name = "work-force"
            template = { repositories = ["orbit-web"], branch_prefix = "chris/" }

            [[vibe]]
            name = "watchers"
            template = { runner = "command", command = "make watch", worktree = false }
            "#,
        );
        let template = config
            .vibe(&path("work-force"))
            .unwrap()
            .template
            .clone()
            .unwrap();
        assert_eq!(template.runner, Runner::Claude);
        assert_eq!(template.branch_prefix, "chris/");
        assert!(
            template
                .repositories
                .allows(&Name::new("orbit-web").unwrap())
        );
        assert!(
            !template
                .repositories
                .allows(&Name::new("orbit-firmware").unwrap())
        );

        let template = config
            .vibe(&path("watchers"))
            .unwrap()
            .template
            .clone()
            .unwrap();
        assert!(!template.worktree);
        assert_eq!(template.repositories, RepositoryChoice::Any);
    }

    #[test]
    fn rejects_bad_templates() {
        let found = issues(
            r#"
            [[vibe]]
            name = "a"
            template = { repository = "orbit-web", repositories = ["orbit-web"] }

            [[vibe]]
            name = "b"
            template = { repositories = ["orbit-api"], branch_prefix = "my branch/" }

            [[vibe]]
            name = "c"
            template = { runner = "shell", prompt = "hi" }
            "#,
        );
        assert_eq!(
            found,
            [
                "vibe[a].template: set repository or repositories, not both",
                "vibe[b].template.repositories: unknown repository \"orbit-api\" (define it under [[repository]])",
                "vibe[b].template.branch_prefix: must not contain ' '",
                "vibe[c].template: a prompt is only used with runner = \"claude\"",
            ]
        );
    }

    #[test]
    fn orchestrates_needs_claude_and_declared_targets() {
        let config = Config::parse(&format!(
            "{HEADER}\n[stem]\nrunner = \"claude\"\norchestrates = [\"/\"]\n\
             [[vibe]]\nname = \"experts\"\n\
             [[vibe]]\nname = \"router\"\nrunner = \"claude\"\norchestrates = [\"experts\"]\n"
        ))
        .unwrap();
        assert_eq!(config.stem.orchestrates, vec![VibePath::stem()]);
        assert_eq!(
            config.vibe(&path("router")).unwrap().orchestrates,
            vec![path("experts")]
        );

        assert_eq!(
            issues(
                "[[vibe]]\nname = \"watch\"\nrunner = \"shell\"\norchestrates = [\"/\"]\n\
                 [[vibe]]\nname = \"lead\"\nrunner = \"claude\"\norchestrates = [\"nowhere\"]\n"
            ),
            [
                "vibe[watch].orchestrates: only a claude runner can orchestrate",
                "vibe[lead].orchestrates: no declared vibe nowhere",
            ]
        );
    }
}
