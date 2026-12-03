//! Git operations for worktrees (see DESIGN.md 3.7 and 3.8).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// Directory inside each repository that holds VibeTree's worktrees.
pub const WORKTREES_DIRECTORY: &str = ".worktrees";

async fn output(directory: &Path, arguments: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .context("cannot run git")
}

/// Runs git and returns trimmed stdout, or fails with git's message.
pub async fn run(directory: &Path, arguments: &[&str]) -> Result<String> {
    let output = output(directory, arguments).await?;
    if !output.status.success() {
        bail!(
            "git {}: {}",
            arguments.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub async fn succeeds(directory: &Path, arguments: &[&str]) -> bool {
    output(directory, arguments)
        .await
        .is_ok_and(|output| output.status.success())
}

pub async fn has_origin(repository: &Path) -> bool {
    succeeds(repository, &["remote", "get-url", "origin"]).await
}

/// Fetches `origin`. Failures (offline, no access) are returned for the
/// caller to report, not to stop on.
pub async fn fetch(repository: &Path) -> Result<()> {
    run(repository, &["fetch", "--quiet", "origin"])
        .await
        .map(drop)
}

pub async fn local_branch_exists(repository: &Path, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    succeeds(repository, &["show-ref", "--verify", "--quiet", &reference]).await
}

pub async fn remote_branch_exists(repository: &Path, branch: &str) -> bool {
    let reference = format!("refs/remotes/origin/{branch}");
    succeeds(repository, &["show-ref", "--verify", "--quiet", &reference]).await
}

pub async fn is_valid_branch_name(repository: &Path, branch: &str) -> bool {
    succeeds(repository, &["check-ref-format", "--branch", branch]).await
}

/// The configured default branch, else `origin/HEAD`, else `main` or
/// `master` if they exist, else the branch checked out in the repository.
pub async fn default_branch(repository: &Path, configured: Option<&str>) -> Result<String> {
    if let Some(branch) = configured {
        return Ok(branch.to_owned());
    }
    if let Ok(reference) = run(
        repository,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .await
        && let Some(branch) = reference.strip_prefix("origin/")
    {
        return Ok(branch.to_owned());
    }
    for candidate in ["main", "master"] {
        if local_branch_exists(repository, candidate).await {
            return Ok(candidate.to_owned());
        }
    }
    let current = run(repository, &["branch", "--show-current"]).await?;
    if current.is_empty() {
        bail!(
            "cannot determine the default branch of {}",
            repository.display()
        );
    }
    Ok(current)
}

/// How a new worktree gets its branch (DESIGN.md 3.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchPlan {
    /// Create `branch` from `base`.
    New { branch: String, base: String },
    /// Check out an existing local branch.
    Existing { branch: String },
    /// Create a local branch tracking `origin/<branch>`.
    Track { branch: String },
}

impl BranchPlan {
    pub fn branch(&self) -> &str {
        match self {
            Self::New { branch, .. } | Self::Existing { branch } | Self::Track { branch } => branch,
        }
    }
}

pub async fn plan_branch(
    repository: &Path,
    branch: &str,
    base: Option<&str>,
    default_branch: &str,
) -> Result<BranchPlan> {
    if !is_valid_branch_name(repository, branch).await {
        bail!("{branch:?} is not a valid branch name");
    }
    if local_branch_exists(repository, branch).await {
        if base.is_some() {
            bail!("branch {branch} already exists, so --base does not apply");
        }
        return Ok(BranchPlan::Existing {
            branch: branch.to_owned(),
        });
    }
    if remote_branch_exists(repository, branch).await {
        if base.is_some() {
            bail!("branch {branch} exists on origin, so --base does not apply");
        }
        return Ok(BranchPlan::Track {
            branch: branch.to_owned(),
        });
    }
    let base = match base {
        Some(base) => base.to_owned(),
        None if remote_branch_exists(repository, default_branch).await => {
            format!("origin/{default_branch}")
        }
        None => default_branch.to_owned(),
    };
    Ok(BranchPlan::New {
        branch: branch.to_owned(),
        base,
    })
}

pub fn worktree_path(repository: &Path, name: &str) -> PathBuf {
    repository.join(WORKTREES_DIRECTORY).join(name)
}

/// Adds a worktree that also works inside a container, where the
/// repository is mounted at another path.
///
/// Not with `--relative-paths`: that sets `extensions.relativeWorktrees` in
/// the repository, and git before 2.48 (Ubuntu 24.04 has 2.43) then refuses
/// the whole repository, main checkout included. Instead the worktree is
/// added with absolute paths and only its `.git` file is made relative,
/// which every git version understands. The repository's own record of the
/// worktree stays absolute; inside a container `git worktree list` shows
/// the host path, which is harmless.
pub async fn add_worktree(repository: &Path, path: &Path, plan: &BranchPlan) -> Result<()> {
    ensure_excluded(repository).await?;
    let path_text = path.to_string_lossy();
    let mut arguments = vec!["-c", "worktree.useRelativePaths=false", "worktree", "add"];
    let remote_reference;
    match plan {
        BranchPlan::New { branch, base } => {
            arguments.extend(["-b", branch, &path_text, base]);
        }
        BranchPlan::Existing { branch } => {
            arguments.extend([&path_text, branch.as_str()]);
        }
        BranchPlan::Track { branch } => {
            remote_reference = format!("origin/{branch}");
            arguments.extend(["--track", "-b", branch, &path_text, &remote_reference]);
        }
    }
    run(repository, &arguments).await?;
    make_link_relative(path).await
}

/// Rewrites a worktree's `.git` file (`gitdir: <path>`) with a path
/// relative to the worktree.
async fn make_link_relative(worktree: &Path) -> Result<()> {
    let file = worktree.join(".git");
    let text = tokio::fs::read_to_string(&file)
        .await
        .with_context(|| format!("cannot read {}", file.display()))?;
    let target = Path::new(
        text.trim()
            .strip_prefix("gitdir:")
            .with_context(|| format!("{} is not a worktree link", file.display()))?
            .trim(),
    );
    if target.is_relative() {
        return Ok(());
    }
    let relative = relative_path(&worktree.canonicalize()?, &target.canonicalize()?);
    tokio::fs::write(&file, format!("gitdir: {}\n", relative.display()))
        .await
        .with_context(|| format!("cannot write {}", file.display()))
}

/// The path from directory `from` to `to`; both absolute and canonical.
fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut path: PathBuf = std::iter::repeat_n("..", from.len() - common).collect();
    path.extend(&to[common..]);
    path
}

/// Undoes `--relative-paths` worktrees, which older VibeTree versions made:
/// removes `extensions.relativeWorktrees`, so git before 2.48 (as in many
/// devcontainers) can open the repository again, and keeps each worktree
/// working with an absolute record in the repository and a relative link
/// in the worktree. Returns what it changed.
pub async fn drop_relative_worktrees_extension(repository: &Path) -> Result<Vec<String>> {
    let enabled = run(
        repository,
        &["config", "--get", "extensions.relativeWorktrees"],
    )
    .await
    .is_ok_and(|value| value == "true");
    if !enabled {
        return Ok(Vec::new());
    }
    let mut changes = Vec::new();
    let listing = run(repository, &["worktree", "list", "--porcelain"]).await?;
    let main = repository.canonicalize()?;
    for worktree in listing
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|worktree| worktree.canonicalize().is_ok_and(|path| path != main))
    {
        let link = worktree.join(".git");
        let Ok(text) = tokio::fs::read_to_string(&link).await else {
            continue; // a missing worktree; `git worktree prune` deals with it
        };
        let Some(target) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
            continue;
        };
        let administrative = worktree.join(target).canonicalize()?;
        let record = administrative.join("gitdir");
        tokio::fs::write(&record, format!("{}\n", link.canonicalize()?.display()))
            .await
            .with_context(|| format!("cannot write {}", record.display()))?;
        make_link_relative(&worktree).await?;
        changes.push(format!("kept {} working", worktree.display()));
    }
    run(
        repository,
        &["config", "--unset", "extensions.relativeWorktrees"],
    )
    .await?;
    changes.push("removed extensions.relativeWorktrees".to_owned());
    Ok(changes)
}

/// Adds `.worktrees/` to `.git/info/exclude`, never to `.gitignore`.
async fn ensure_excluded(repository: &Path) -> Result<()> {
    let common = run(
        repository,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    let exclude = Path::new(&common).join("info").join("exclude");
    let line = format!("/{WORKTREES_DIRECTORY}/");
    let existing = tokio::fs::read_to_string(&exclude)
        .await
        .unwrap_or_default();
    if existing
        .lines()
        .any(|existing_line| existing_line.trim() == line)
    {
        return Ok(());
    }
    if let Some(parent) = exclude.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&line);
    updated.push('\n');
    tokio::fs::write(&exclude, updated)
        .await
        .with_context(|| format!("cannot write {}", exclude.display()))
}

/// The shared `.git` directory of a repository or any of its worktrees.
pub async fn common_directory(path: &Path) -> Result<PathBuf> {
    let common = run(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    Ok(PathBuf::from(common))
}

pub async fn current_branch(path: &Path) -> Result<Option<String>> {
    let branch = run(path, &["branch", "--show-current"]).await?;
    Ok((!branch.is_empty()).then_some(branch))
}

/// Why removing this worktree would lose work. Empty when it is safe.
pub async fn unsaved_work(worktree: &Path, default_branch: &str) -> Result<Vec<String>> {
    let mut reasons = Vec::new();
    let status = run(worktree, &["status", "--porcelain"]).await?;
    if !status.is_empty() {
        reasons.push(format!("{} uncommitted change(s)", status.lines().count()));
    }
    let count = run(
        worktree,
        &[
            "rev-list",
            "--count",
            "HEAD",
            "--not",
            "--remotes",
            default_branch,
        ],
    )
    .await?;
    if count != "0" {
        reasons.push(format!(
            "{count} commit(s) neither pushed nor merged into {default_branch}"
        ));
    }
    Ok(reasons)
}

pub async fn head_commit(path: &Path) -> Result<String> {
    run(path, &["rev-parse", "HEAD"]).await
}

pub async fn is_ancestor(repository: &Path, ancestor: &str, descendant: &str) -> bool {
    succeeds(
        repository,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
    .await
}

pub async fn remove_worktree(repository: &Path, worktree: &Path, force: bool) -> Result<()> {
    let path = worktree.to_string_lossy();
    let mut arguments = vec!["worktree", "remove"];
    if force {
        arguments.push("--force");
    }
    arguments.push(&path);
    run(repository, &arguments).await.map(drop)
}

/// Deletes `branch` if it is merged into `default_branch`. Returns whether
/// it was deleted.
pub async fn delete_branch_if_merged(
    repository: &Path,
    branch: &str,
    default_branch: &str,
) -> Result<bool> {
    if branch == default_branch
        || !succeeds(
            repository,
            &["merge-base", "--is-ancestor", branch, default_branch],
        )
        .await
    {
        return Ok(false);
    }
    run(repository, &["branch", "-D", branch]).await?;
    Ok(true)
}
