//! Orchestration through MCP (DESIGN.md 3.5): what an orchestrating vibe
//! may do, and what it is told about the tree.
//!
//! The scope is a guardrail, not a security boundary: an agent with a shell
//! can run the `vibetree` CLI. It keeps a well-meaning orchestrator inside
//! the subtrees it was given.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use vibetree_core::config::RepositoryChoice;
use vibetree_core::protocol::{Request, VibeNode};
use vibetree_core::{Runner, VibePath, VibeStatus};

use super::{Daemon, display_path, now};

/// How long Claude Code gets to take in pasted text before Enter.
const PASTE_SETTLE: Duration = Duration::from_millis(150);

/// Most lines `Screen` returns.
const MAXIMUM_SCREEN_LINES: usize = 400;

/// Why a message to a vibe that waits for an answer is refused, and what to
/// do instead. A person (`vibetree send`, the TUI's `m`) and an orchestrator
/// (send_message) both read it.
fn needs_input_refusal(path: &VibePath) -> String {
    let argument = if path.is_stem() {
        "/".to_owned()
    } else {
        path.to_string()
    };
    format!(
        "{} is waiting for an answer (a permission prompt, or a dialog such as folder trust), which only a person can give: open it with Enter in the TUI, or `vibetree attach {argument}`, and answer it there. An orchestrator cannot answer it; tell the person which vibe waits.",
        display_path(path)
    )
}

impl Daemon {
    /// The subtrees `caller` may control. Empty: it is not an orchestrator.
    fn orchestrates(&self, caller: &VibePath) -> Vec<VibePath> {
        self.config
            .vibe(caller)
            .map(|vibe| vibe.orchestrates.clone())
            .unwrap_or_default()
    }

    /// Checks a request from an orchestrating vibe against its scope.
    pub fn authorize(&self, caller: &VibePath, request: &Request) -> Result<()> {
        let scope = self.orchestrates(caller);
        if scope.is_empty() {
            bail!(
                "{} does not orchestrate; set `orchestrates` in vibetree.toml",
                display_path(caller)
            );
        }
        let in_scope = |target: &VibePath| scope.iter().any(|root| target.starts_with(root));
        let scope_text = || {
            scope
                .iter()
                .map(display_path)
                .collect::<Vec<_>>()
                .join(", ")
        };
        // Acting on a vibe: inside the scope, and never on the caller or
        // the vibes it runs under, which would end its own session.
        let control = |target: &VibePath| -> Result<()> {
            if caller.starts_with(target) {
                bail!(
                    "{} cannot act on itself or the vibes above it",
                    display_path(caller)
                );
            }
            if !in_scope(target) {
                bail!(
                    "{} is outside what {} orchestrates ({})",
                    display_path(target),
                    display_path(caller),
                    scope_text()
                );
            }
            Ok(())
        };
        match request {
            Request::Ping
            | Request::List
            | Request::Screen { .. }
            | Request::Briefing
            | Request::Feedback(_) => Ok(()),
            Request::Start { vibe } | Request::Stop { vibe } | Request::Send { vibe, .. } => {
                control(vibe)
            }
            Request::Remove { vibe, force } => {
                if *force {
                    bail!(
                        "only a person can remove a worktree with unsaved work (the TUI or `vibetree remove --force`)"
                    );
                }
                control(vibe)
            }
            Request::Spawn(spawn) => {
                if in_scope(&spawn.parent) {
                    Ok(())
                } else {
                    Err(anyhow!(
                        "{} is outside what {} orchestrates ({})",
                        display_path(&spawn.parent),
                        display_path(caller),
                        scope_text()
                    ))
                }
            }
            Request::Adopt(_) | Request::Shutdown | Request::Event(_) | Request::As { .. } => {
                bail!("not available to orchestrating vibes")
            }
        }
    }

    /// Types `text` into a vibe: pasted (so several lines stay one
    /// message), then Enter.
    pub async fn send(&mut self, path: &VibePath, text: &str) -> Result<VibeNode> {
        let node = self.node_for(path).await?;
        let pane = match (node.status, &node.pane) {
            (Some(VibeStatus::NeedsInput), _) => bail!(needs_input_refusal(path)),
            // A dialog may be up (folder trust), whose default answer quits.
            (Some(VibeStatus::Starting), _) => bail!(
                "{} is still starting; send once it is idle (wait_for_vibes waits for that)",
                display_path(path)
            ),
            (Some(VibeStatus::Exited { .. }) | Some(VibeStatus::Dormant), _) | (_, None) => {
                bail!("{} is not running; start it first", display_path(path))
            }
            (_, Some(pane)) => pane.clone(),
        };
        if text.trim().is_empty() {
            bail!("nothing to send");
        }
        self.tmux.paste(&pane, text).await?;
        tokio::time::sleep(PASTE_SETTLE).await;
        self.tmux.press_enter(&pane).await?;

        // The vibe has work now. Without this, a waiting orchestrator could
        // see the old idle status before Claude's first hook arrives.
        if node.runner == Some(Runner::Claude) {
            let record = self.state.record(path);
            record.hook_status = Some(VibeStatus::Running);
            record.hook_status_since = Some(now());
            self.save()?;
        }
        self.node_for(path).await
    }

    /// The last `lines` lines of a vibe's screen and scrollback.
    pub async fn screen(&self, path: &VibePath, lines: usize) -> Result<String> {
        let node = self.node_for(path).await?;
        let pane = node
            .pane
            .ok_or_else(|| anyhow!("{} has no screen; it is not running", display_path(path)))?;
        self.tmux
            .capture_tail(&pane, lines.clamp(1, MAXIMUM_SCREEN_LINES))
            .await
    }

    /// The MCP server's instructions for an orchestrating vibe: its scope,
    /// the roles below it, and how to work with them. Statuses are left out
    /// on purpose: they change, `list_vibes` has them.
    pub fn briefing(&self, caller: &VibePath) -> String {
        let scope = self.orchestrates(caller);
        let mut text = String::new();
        let _ = writeln!(
            text,
            "You are {} in the vibetree {:?}: a tree of Claude Code agents, shells and commands, each called a vibe, managed by VibeTree. The tools here let you delegate work to other vibes.",
            display_path(caller),
            self.config.vibetree.name.as_str(),
        );
        let _ = writeln!(
            text,
            "\nYou may control: {}. Reading the tree and screens is allowed everywhere.",
            scope
                .iter()
                .map(|path| if path.is_stem() {
                    "the whole tree".to_owned()
                } else {
                    format!("{path} and below")
                })
                .collect::<Vec<_>>()
                .join(", ")
        );

        let _ = writeln!(text, "\nRoles (declared vibes) you can work with:");
        let declared = std::iter::once(&self.config.stem).chain(&self.config.vibes);
        for vibe in declared.filter(|vibe| scope.iter().any(|root| vibe.path.starts_with(root))) {
            if vibe.path.is_stem() && vibe.template.is_none() {
                continue;
            }
            let _ = write!(text, "- {}", display_path(&vibe.path));
            if let Some(runner) = &vibe.runner {
                let _ = write!(text, " ({} runner)", runner.kind());
            } else {
                let _ = write!(text, " (group)");
            }
            if let Some(description) = &vibe.description {
                let _ = write!(text, ": {description}");
            }
            let _ = writeln!(text);
            if let Some(template) = &vibe.template {
                let repositories = match &template.repositories {
                    RepositoryChoice::Any => "any repository".to_owned(),
                    RepositoryChoice::Only(names) => names
                        .iter()
                        .map(|name| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                };
                let _ = writeln!(
                    text,
                    "  spawn_vibe here makes a {} vibe in {repositories}{}",
                    template.runner.kind(),
                    if template.worktree {
                        format!(
                            ", on its own git worktree and branch {}<name>",
                            template.branch_prefix
                        )
                    } else {
                        String::new()
                    }
                );
            }
        }

        let repositories: Vec<&str> = self
            .config
            .repositories
            .iter()
            .map(|repository| repository.name.as_str())
            .collect();
        if !repositories.is_empty() {
            let _ = writeln!(text, "\nRepositories: {}.", repositories.join(", "));
        }

        text.push_str(
            "\nHow to work:
- Call list_vibes first: it shows every vibe and what it is doing now.
- Delegate with spawn_vibe under a role that has a template. Give a short, clear name and a self-contained prompt: the new vibe starts with no context but its repository.
- After spawning or sending a message, call wait_for_vibes instead of polling list_vibes. It returns when a vibe is idle, needs input, or has exited.
- get_status shows a vibe's latest screen; read it to see results or questions.
- A vibe that needs input waits for a person: a permission prompt, or a dialog such as trusting a new repository's folder. Tell the person which vibe; you cannot answer it.
- stop_vibe stops a runner and keeps its worktree. remove_worktree removes a finished vibe and its worktree, and only when nothing would be lost; otherwise it reports what is unsaved, and the person decides.
- Do not create or edit vibetree.toml; roles and repositories are the person's to change.
- When VibeTree itself fails or gets in the way (a tool errors, a status is wrong, a vibe will not start), tell report_feedback what you did, what happened and what you expected. Reports about the work in a repository belong elsewhere.
",
        );
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_needs_input_refusal_says_how_to_answer() {
        let refusal = needs_input_refusal(&"work-force/layout-42".parse().unwrap());
        assert!(
            refusal.starts_with("work-force/layout-42 is waiting for an answer"),
            "{refusal}"
        );
        assert!(
            refusal.contains("`vibetree attach work-force/layout-42`"),
            "{refusal}"
        );
        assert!(refusal.contains("tell the person which vibe"), "{refusal}");
        // The stem is `/` on the command line.
        let stem = needs_input_refusal(&VibePath::stem());
        assert!(stem.starts_with("stem is waiting"), "{stem}");
        assert!(stem.contains("`vibetree attach /`"), "{stem}");
    }
}
