//! Text rendering of the tree for `vibetree ls`.

use std::path::Path;

use vibetree_core::VibeStatus;
use vibetree_core::protocol::{Origin, VibeNode};

const NAME_WIDTH: usize = 26;
const RUNNER_WIDTH: usize = 8;
const STATUS_WIDTH: usize = 16;

#[derive(Clone, Copy)]
enum Style {
    Plain,
    Bold,
    Dim,
    Green,
    Yellow,
    Red,
    Cyan,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Bold => "\x1b[1m",
            Self::Dim => "\x1b[2m",
            Self::Green => "\x1b[32m",
            Self::Yellow => "\x1b[1;33m",
            Self::Red => "\x1b[31m",
            Self::Cyan => "\x1b[36m",
        }
    }
}

struct Painter {
    color: bool,
}

impl Painter {
    /// `text` padded to `width` columns, then styled, so colors never break
    /// the alignment.
    fn cell(&self, text: &str, width: usize, style: Style) -> String {
        let padded = format!("{text:<width$}");
        self.paint(&padded, style)
    }

    fn paint(&self, text: &str, style: Style) -> String {
        if !self.color || matches!(style, Style::Plain) || text.is_empty() {
            return text.to_owned();
        }
        format!("{}{text}\x1b[0m", style.code())
    }
}

pub fn status_text(status: VibeStatus) -> String {
    match status {
        VibeStatus::Dormant => "dormant".into(),
        VibeStatus::Starting => "starting".into(),
        VibeStatus::Running => "running".into(),
        VibeStatus::NeedsInput => "needs input".into(),
        VibeStatus::Idle => "idle".into(),
        VibeStatus::Exited { code: Some(code) } if code != 0 => format!("failed ({code})"),
        VibeStatus::Exited { .. } => "exited".into(),
    }
}

fn status_style(status: VibeStatus) -> Style {
    match status {
        VibeStatus::NeedsInput => Style::Yellow,
        VibeStatus::Running | VibeStatus::Starting => Style::Green,
        VibeStatus::Idle => Style::Cyan,
        VibeStatus::Exited { code: Some(code) } if code != 0 => Style::Red,
        VibeStatus::Dormant | VibeStatus::Exited { .. } => Style::Dim,
    }
}

/// `45s`, `12m`, `3h`, `2d`.
pub fn age(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

/// Counts of what the vibes below a group are doing, most urgent first.
fn group_summary(nodes: &[VibeNode], group: &VibeNode, painter: &Painter) -> String {
    let mut needs_input = 0;
    let mut failed = 0;
    let mut running = 0;
    let mut idle = 0;
    let mut total = 0;
    for node in nodes.iter().filter(|node| {
        node.path != group.path
            && node.path.starts_with(&group.path)
            && node.origin != Origin::Companion
    }) {
        let Some(status) = node.status else {
            continue;
        };
        total += 1;
        match status {
            VibeStatus::NeedsInput => needs_input += 1,
            VibeStatus::Running | VibeStatus::Starting => running += 1,
            VibeStatus::Idle => idle += 1,
            status if status.has_failed() => failed += 1,
            _ => {}
        }
    }
    if total == 0 {
        return painter.paint("empty", Style::Dim);
    }
    let parts: Vec<String> = [
        (needs_input, "needs input", Style::Yellow),
        (failed, "failed", Style::Red),
        (running, "running", Style::Green),
        (idle, "idle", Style::Cyan),
    ]
    .into_iter()
    .filter(|(count, _, _)| *count > 0)
    .map(|(count, label, style)| painter.paint(&format!("{count} {label}"), style))
    .collect();
    if parts.is_empty() {
        painter.paint(&format!("{total} dormant"), Style::Dim)
    } else {
        parts.join(", ")
    }
}

/// Renders the tree. The stem is left out when it runs nothing, so the
/// top-level vibes start at the left margin.
pub fn render(nodes: &[VibeNode], root: &Path, now: u64, color: bool) -> String {
    let painter = Painter { color };
    let hide_stem = nodes
        .iter()
        .any(|node| node.path.is_stem() && node.runner.is_none());
    let mut lines = Vec::new();

    for node in nodes {
        if hide_stem && node.path.is_stem() {
            continue;
        }
        let depth = node
            .path
            .segments()
            .len()
            .saturating_sub(usize::from(hide_stem));
        let indent = "  ".repeat(depth);
        let name = node
            .path
            .name()
            .map_or("stem".to_owned(), |name| name.to_string());
        let name_width = NAME_WIDTH.saturating_sub(indent.len()).max(name.len() + 1);

        let Some(status) = node.status else {
            // A group: bold name, then a summary of everything below it.
            lines.push(format!(
                "{indent}{} {}",
                painter.cell(&name, name_width, Style::Bold),
                group_summary(nodes, node, &painter)
            ));
            continue;
        };

        let runner = node.runner.as_ref().map_or("", |runner| runner.kind());
        let mut status_label = status_text(status);
        if let Some(since) = node.status_since
            && status != VibeStatus::Dormant
        {
            status_label.push_str(&format!(" {}", age(now.saturating_sub(since))));
        }

        let mut details = Vec::new();
        match (&node.worktree, &node.repository) {
            (Some(worktree), Some(repository)) => {
                details.push(format!("{repository} @ {}", worktree.branch));
            }
            (None, Some(repository)) if node.origin != Origin::Companion => {
                details.push(repository.to_string());
            }
            _ => {}
        }
        if node.container {
            details.push("container".into());
        }
        if node.always {
            details.push("always".into());
        }
        if node.repository.is_none()
            && let Some(directory) = &node.directory
            && directory != root
        {
            details.push(directory.display().to_string());
        }

        // Pad the status only when details follow, so no line ends in
        // padding (or in padding hidden inside a color code).
        let status_width = if details.is_empty() { 0 } else { STATUS_WIDTH };
        let line = format!(
            "{indent}{} {} {} {}",
            painter.cell(&name, name_width, Style::Plain),
            painter.cell(runner, RUNNER_WIDTH, Style::Dim),
            painter.cell(&status_label, status_width, status_style(status)),
            details.join("  "),
        );
        lines.push(line.trim_end().to_owned());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibetree_core::Runner;
    use vibetree_core::protocol::Worktree;

    fn node(path: &str, runner: Option<Runner>, status: Option<VibeStatus>) -> VibeNode {
        VibeNode {
            path: path.parse().unwrap(),
            origin: Origin::Declared,
            description: None,
            runner,
            repository: None,
            directory: None,
            worktree: None,
            status,
            status_since: None,
            tmux_session: None,
            pane: None,
            worktree_tag: None,
            always: false,
            container: false,
        }
    }

    #[test]
    fn hides_an_empty_stem_and_summarizes_groups() {
        let mut task = node(
            "work-force/try-1",
            Some(Runner::Claude),
            Some(VibeStatus::NeedsInput),
        );
        task.origin = Origin::Spawned;
        task.repository = Some("firmware".parse().unwrap());
        task.worktree = Some(Worktree {
            path: "/src/firmware/.worktrees/try-1".into(),
            branch: "agent/try-1".into(),
        });
        task.status_since = Some(1000);
        let mut shell = node(
            "work-force/try-1/shell",
            Some(Runner::Shell),
            Some(VibeStatus::Running),
        );
        shell.origin = Origin::Companion;
        let nodes = vec![
            node("", None, None),
            node("work-force", None, None),
            task,
            shell,
            node("experts", None, None),
        ];
        let text = render(&nodes, Path::new("/src"), 1000 + 180, false);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "work-force                 1 needs input");
        assert!(lines[1].starts_with("  try-1"), "{}", lines[1]);
        assert!(lines[1].contains("needs input 3m"), "{}", lines[1]);
        assert!(lines[1].ends_with("firmware @ agent/try-1"), "{}", lines[1]);
        assert!(!lines[1].contains("spawned"));
        assert!(lines[2].starts_with("    shell"), "{}", lines[2]);
        assert_eq!(lines[3], "experts                    empty");
    }

    #[test]
    fn keeps_a_stem_that_runs_something() {
        let nodes = vec![
            node("", Some(Runner::Claude), Some(VibeStatus::Idle)),
            node("work-force", None, None),
        ];
        let text = render(&nodes, Path::new("/src"), 0, false);
        assert!(text.starts_with("stem"));
        assert!(text.lines().nth(1).unwrap().starts_with("  work-force"));
    }

    #[test]
    fn colors_do_not_break_alignment() {
        let nodes = vec![node(
            "watch",
            Some(Runner::Command {
                command: "make".into(),
            }),
            Some(VibeStatus::Exited { code: Some(2) }),
        )];
        let plain = render(&nodes, Path::new("/src"), 0, false);
        let colored = render(&nodes, Path::new("/src"), 0, true);
        let stripped = colored
            .replace("\x1b[0m", "")
            .replace("\x1b[2m", "")
            .replace("\x1b[31m", "");
        assert_eq!(plain, stripped);
        assert!(colored.contains("\x1b[31mfailed (2)"));
    }

    #[test]
    fn ages() {
        assert_eq!(age(5), "5s");
        assert_eq!(age(125), "2m");
        assert_eq!(age(7200), "2h");
        assert_eq!(age(200_000), "2d");
    }
}
