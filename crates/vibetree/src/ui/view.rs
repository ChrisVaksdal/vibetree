//! Drawing the UI.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use vibetree_core::protocol::{Origin, VibeNode};
use vibetree_core::{VibePath, VibeStatus, WorktreeTag};

use super::{App, AttachMode, SPAWN_LABELS, SpawnForm};
use crate::tree_view::{age, status_text};
use crate::vibes::display;

/// Below this width the previews go under the tree instead of beside it.
const SIDE_BY_SIDE_WIDTH: u16 = 100;
const PINNED_HEIGHT: u16 = 8;
const NAME_WIDTH: usize = 22;

pub enum InputView<'a> {
    Spawn(&'a SpawnForm),
    Send { path: &'a VibePath, text: &'a str },
    ConfirmRemove { path: &'a VibePath },
}

pub fn draw(frame: &mut Frame, app: &App) {
    let footer_height = match app.input_view() {
        Some(InputView::Spawn(_)) => 5,
        // The key help wraps in a narrow pane (swap mode).
        None if app.message().is_none() && frame.area().width < SIDE_BY_SIDE_WIDTH => 2,
        _ => 1,
    };
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(0),
        Constraint::Length(footer_height),
    ])
    .areas(frame.area());
    draw_header(frame, app, header);
    draw_body(frame, app, body);
    draw_footer(frame, app, footer);
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![Span::styled(
        format!(" {} ", app.vibetree_name()),
        Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
    )];
    let waiting = app.needs_input_count();
    if waiting > 0 {
        spans.push(Span::styled(
            format!("  {waiting} need input (n)"),
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
    }
    let mode = match (app.is_popup(), app.attach_mode()) {
        (true, _) => "popup",
        (false, AttachMode::Swap) => "swap",
        (false, AttachMode::Switch) => "switch",
    };
    spans.push(Span::styled(
        format!("  attach: {mode}"),
        Style::new().add_modifier(Modifier::DIM),
    ));
    let [title, focus] = Layout::vertical([Constraint::Length(1); 2]).areas(area);
    frame.render_widget(Line::from(spans), title);
    frame.render_widget(focus_line(app), focus);
}

/// Where typed keys go, and how to get them elsewhere.
fn focus_line(app: &App) -> Line<'static> {
    let marker = Style::new()
        .fg(Color::Black)
        .bg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let dim = Style::new().add_modifier(Modifier::DIM);
    if app.has_focus() {
        let mut spans = vec![Span::styled(" KEYS GO HERE ", marker)];
        if let Some(node) = app.selected_node().filter(|node| node.runner.is_some()) {
            let action = match app.attach_mode() {
                AttachMode::Swap => "shows it on the left",
                AttachMode::Switch => "switches to it",
            };
            spans.push(Span::raw(format!(
                " Enter on {}: {action}, keys then go there",
                display(&node.path)
            )));
        }
        if let Some(shown) = app.shown_node() {
            spans.push(Span::styled(
                format!("   Ctrl+Left: into {}", display(&shown.path)),
                dim,
            ));
        }
        Line::from(spans)
    } else {
        let target = app
            .shown_node()
            .map_or("another pane".to_owned(), |node| display(&node.path));
        Line::from(vec![
            Span::styled(format!(" keys go to {target}.  "), dim),
            Span::styled(
                "Ctrl+Right",
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" or {} t: back to the tree", app.prefix()), dim),
        ])
    }
}

fn draw_body(frame: &mut Frame, app: &App, area: Rect) {
    let previews = app.previews();
    if previews.is_empty() {
        draw_tree(frame, app, area);
        return;
    }
    let selected_preview = app.attach_mode() == AttachMode::Switch
        && previews
            .first()
            .is_some_and(|(path, _)| Some(path) == app.selected_node().map(|node| &node.path));

    if area.width >= SIDE_BY_SIDE_WIDTH {
        let [tree, side] =
            Layout::horizontal([Constraint::Percentage(40), Constraint::Min(0)]).areas(area);
        draw_tree(frame, app, tree);
        draw_previews(frame, app, side, selected_preview);
    } else {
        let pinned_count = previews.len() - usize::from(selected_preview);
        let wanted = PINNED_HEIGHT * pinned_count as u16
            + if selected_preview {
                PINNED_HEIGHT * 2
            } else {
                0
            };
        let below = wanted.min(area.height / 2);
        let [tree, side] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(below)]).areas(area);
        draw_tree(frame, app, tree);
        draw_previews(frame, app, side, selected_preview);
    }
}

fn draw_previews(frame: &mut Frame, app: &App, area: Rect, selected_first: bool) {
    let previews = app.previews();
    let constraints: Vec<Constraint> = previews
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index == 0 && selected_first {
                Constraint::Min(PINNED_HEIGHT)
            } else {
                Constraint::Length(PINNED_HEIGHT)
            }
        })
        .collect();
    let areas = Layout::vertical(constraints).split(area);
    for ((path, text), area) in previews.iter().zip(areas.iter()) {
        let node = app.nodes().iter().find(|node| &node.path == path);
        let pinned = app.pinned().contains(path);
        let mut title = vec![Span::raw(format!(" {}", display(path)))];
        if let Some(status) = node.and_then(|node| node.status) {
            title.push(Span::styled(
                format!("  {}", status_text(status)),
                status_style(status),
            ));
        }
        if pinned {
            title.push(Span::styled(
                "  pinned",
                Style::new().add_modifier(Modifier::DIM),
            ));
        }
        title.push(Span::raw(" "));
        let block = Block::new().borders(Borders::ALL).title(Line::from(title));
        let inner_height = area.height.saturating_sub(2) as usize;
        let lines: Vec<&str> = text.trim_end().lines().collect();
        let visible = lines[lines.len().saturating_sub(inner_height)..].join("\n");
        frame.render_widget(Paragraph::new(visible).block(block), *area);
    }
}

fn draw_tree(frame: &mut Frame, app: &App, area: Rect) {
    let now = crate::vibes::now();
    let hide_stem = app.hides_stem();
    let rows = app.rows();
    let items: Vec<ListItem> = rows
        .iter()
        .map(|node| ListItem::new(row(app, node, hide_stem, now)))
        .collect();
    let mut state = ListState::default().with_selected(app.selected_index());
    // Without focus the tree dims and the selection is only underlined, so
    // it does not look like it takes keys.
    let (border, highlight) = if app.has_focus() {
        (
            Style::new().fg(Color::Yellow),
            Style::new().add_modifier(Modifier::REVERSED),
        )
    } else {
        (
            Style::new().add_modifier(Modifier::DIM),
            Style::new().add_modifier(Modifier::UNDERLINED),
        )
    };
    let list = List::new(items)
        .block(
            Block::new()
                .borders(Borders::ALL)
                .border_style(border)
                .title(" vibes "),
        )
        .highlight_style(highlight);
    frame.render_stateful_widget(list, area, &mut state);
}

fn row<'a>(app: &App, node: &'a VibeNode, hide_stem: bool, now: u64) -> Line<'a> {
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

    let Some(status) = node.status else {
        let mut spans = vec![
            Span::raw(indent),
            Span::styled(
                format!("{name:<width$}", width = NAME_WIDTH + 1),
                Style::new().add_modifier(Modifier::BOLD),
            ),
        ];
        spans.extend(group_summary(app.nodes(), node));
        return Line::from(spans);
    };

    let shown = node.pane.is_some() && node.pane.as_deref() == app.shown_pane();
    let marker = if status == VibeStatus::NeedsInput {
        Span::styled(
            "!",
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )
    } else if shown {
        Span::styled(">", Style::new().fg(Color::Cyan))
    } else if app.pinned().contains(&node.path) {
        Span::raw("*")
    } else {
        Span::raw(" ")
    };
    let name_width = NAME_WIDTH.saturating_sub(indent.len()).max(name.len());
    let name_style = if node.origin == Origin::Companion {
        Style::new().add_modifier(Modifier::DIM)
    } else {
        Style::new()
    };
    let mut status_label = status_text(status);
    if let Some(since) = node.status_since
        && status != VibeStatus::Dormant
    {
        status_label.push_str(&format!(" {}", age(now.saturating_sub(since))));
    }
    let mut spans = vec![
        Span::raw(indent),
        marker,
        Span::styled(format!("{name:<name_width$} "), name_style),
        Span::styled(format!("{status_label:<15}"), status_style(status)),
    ];
    if let Some(tag) = node.worktree_tag
        && tag != WorktreeTag::Active
    {
        let (label, style) = match tag {
            WorktreeTag::Dirty => ("dirty", Style::new().fg(Color::Yellow)),
            WorktreeTag::Merged => ("merged", Style::new().fg(Color::Green)),
            _ => ("stopped", Style::new().add_modifier(Modifier::DIM)),
        };
        spans.push(Span::styled(format!(" [{label}]"), style));
    }
    if let Some(worktree) = &node.worktree {
        spans.push(Span::styled(
            format!(" {}", worktree.branch),
            Style::new().add_modifier(Modifier::DIM),
        ));
    }
    Line::from(spans)
}

fn group_summary<'a>(nodes: &[VibeNode], group: &VibeNode) -> Vec<Span<'a>> {
    let mut counts = [0usize; 4];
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
            VibeStatus::NeedsInput => counts[0] += 1,
            status if status.has_failed() => counts[1] += 1,
            VibeStatus::Running | VibeStatus::Starting => counts[2] += 1,
            VibeStatus::Idle => counts[3] += 1,
            _ => {}
        }
    }
    let dim = Style::new().add_modifier(Modifier::DIM);
    if total == 0 {
        return vec![Span::styled("empty", dim)];
    }
    let labels = [
        ("needs input", Style::new().fg(Color::Yellow)),
        ("failed", Style::new().fg(Color::Red)),
        ("running", Style::new().fg(Color::Green)),
        ("idle", Style::new().fg(Color::Cyan)),
    ];
    let mut spans = Vec::new();
    for (count, (label, style)) in counts.iter().zip(labels) {
        if *count > 0 {
            if !spans.is_empty() {
                spans.push(Span::raw(", "));
            }
            spans.push(Span::styled(format!("{count} {label}"), style));
        }
    }
    if spans.is_empty() {
        spans.push(Span::styled(format!("{total} dormant"), dim));
    }
    spans
}

fn status_style(status: VibeStatus) -> Style {
    match status {
        VibeStatus::NeedsInput => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        VibeStatus::Running | VibeStatus::Starting => Style::new().fg(Color::Green),
        VibeStatus::Idle => Style::new().fg(Color::Cyan),
        status if status.has_failed() => Style::new().fg(Color::Red),
        _ => Style::new().add_modifier(Modifier::DIM),
    }
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let key = |text: &'static str| Span::styled(text, Style::new().add_modifier(Modifier::BOLD));
    let dim = Style::new().add_modifier(Modifier::DIM);
    match app.input_view() {
        Some(InputView::Spawn(form)) => {
            let mut lines = vec![Line::from(vec![
                Span::raw(format!(" spawn under {}  ", display(&form.parent))),
                Span::styled("tab next field, enter spawn, esc cancel", dim),
            ])];
            for (index, (label, value)) in SPAWN_LABELS.iter().zip(&form.fields).enumerate() {
                let focused = index == form.focus;
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {label:>10}: "),
                        if focused {
                            Style::new().add_modifier(Modifier::BOLD)
                        } else {
                            dim
                        },
                    ),
                    Span::raw(value.clone()),
                    Span::raw(if focused { "_" } else { "" }),
                ]));
            }
            lines.push(Line::styled(
                "             repository may stay empty when the template allows one",
                dim,
            ));
            frame.render_widget(Paragraph::new(lines), area);
        }
        Some(InputView::Send { path, text }) => {
            frame.render_widget(
                Line::from(vec![
                    Span::raw(format!(" to {}: ", display(path))),
                    Span::raw(text.to_owned()),
                    Span::raw("_"),
                ]),
                area,
            );
        }
        Some(InputView::ConfirmRemove { path }) => {
            frame.render_widget(
                Line::from(vec![
                    Span::styled(
                        format!(" remove {} and its worktree? ", display(path)),
                        Style::new().fg(Color::Yellow),
                    ),
                    key("y"),
                    Span::raw(" yes  "),
                    key("F"),
                    Span::raw(" even with unsaved work  "),
                    key("esc"),
                    Span::raw(" no"),
                ]),
                area,
            );
        }
        None => match app.message() {
            Some((text, is_error)) => {
                let style = if is_error {
                    Style::new().fg(Color::Red)
                } else {
                    Style::new().fg(Color::Green)
                };
                frame.render_widget(Line::styled(format!(" {text}"), style), area);
            }
            None => {
                let help: &[(&'static str, &'static str)] = &[
                    ("enter", "open"),
                    ("t", "shell"),
                    ("n", "next waiting"),
                    ("m", "message"),
                    ("s", "spawn"),
                    ("S", "start"),
                    ("x", "stop"),
                    ("X", "remove"),
                    ("p", "pin"),
                    ("a", "mode"),
                    ("q", "quit"),
                ];
                let mut spans = vec![Span::raw(" ")];
                for (keys, label) in help {
                    spans.push(key(keys));
                    spans.push(Span::styled(format!(" {label}  "), dim));
                }
                frame.render_widget(
                    Paragraph::new(Line::from(spans)).wrap(Wrap { trim: true }),
                    area,
                );
            }
        },
    }
}
