//! The terminal UI (DESIGN.md 4): the tree, previews, pinned vibes and
//! actions, with two ways to show a vibe (DESIGN.md 3.4):
//! - swap: the vibe's pane is swapped into a slot left of the tree
//! - switch: the terminal switches to the vibe's own session; `prefix t`
//!   comes back, `prefix T` opens the tree as a popup
//!
//! Both are prototypes; `a` switches between them at runtime.

mod tmux;
mod view;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use vibetree_core::locations::Locations;
use vibetree_core::protocol::{Origin, Request, Response, SpawnRequest, VibeNode};
use vibetree_core::{Name, VibePath, VibeStatus, ui_session_name};

use crate::vibes::{self, Session, display, inside_server};
use tmux::{Slot, Tmux};

const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const MESSAGE_LIFETIME: Duration = Duration::from_secs(6);
const UI_STATE_FILE_NAME: &str = "ui.json";

/// Pane titles in the UI window: what each pane is, and on the focused one
/// a marker plus the way back to the tree.
const PANE_BORDER_FORMAT: &str = concat!(
    "#{?pane_active,#[fg=black#,bg=yellow#,bold] KEYS GO HERE #[default] ,  }",
    "#{?#{==:#{@vibetree_role},ui},tree,",
    "#{?#{==:#{@vibetree_role},slot},no vibe open,",
    "#{s|^[^/]*/[^/]*/||:@vibetree_id}#{?#{==:#{@vibetree_role},shell}, (shell),}}}",
    "#{?pane_active,#{?#{==:#{@vibetree_role},ui},,",
    "   #[fg=yellow]#{prefix} t: back to the tree#[default]},} ",
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachMode {
    Swap,
    Switch,
}

pub struct Options {
    pub attach_mode: Option<AttachMode>,
    /// Running in a `display-popup` opened by this tmux client: Enter
    /// switches it to the vibe and closes the popup.
    pub popup_client: Option<String>,
}

/// `vibetree` with no command: opens the UI session, starting it when
/// needed, in this terminal.
pub fn launch(config: Option<&Path>) -> Result<()> {
    let session = Session::open(config)?;
    let socket = session.info.tmux_socket.clone();
    let name = ui_session_name(session.info.vibetree.as_str());
    let tmux = Tmux::new(&socket);
    let target = format!("={name}");
    // A UI session whose UI has exited (older versions left it behind as a
    // dead pane) is replaced.
    let alive = tmux
        .run(&[
            "list-panes",
            "-s",
            "-t",
            &target,
            "-F",
            "#{@vibetree_role} #{pane_dead}",
        ])
        .is_ok_and(|panes| panes.lines().any(|line| line == "ui 0"));
    if !alive {
        let _ = tmux.run(&["kill-session", "-t", &target]);
        let executable = std::env::current_exe()?;
        let config_path = session.located.path.to_string_lossy().into_owned();
        let root = session.located.root.to_string_lossy().into_owned();
        // Without TMUX, so the UI does not believe it runs in another server.
        let status = Command::new("tmux")
            .args(["-L", &socket, "new-session", "-d", "-s", &name, "-c", &root])
            .arg(&executable)
            .args(["-f", &config_path, "ui"])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .status()?;
        if !status.success() {
            return Err(anyhow!("cannot start the UI session"));
        }
    }
    vibes::attach_session(&socket, &target)
}

pub fn run(config: Option<&Path>, options: Options) -> Result<()> {
    let session = Session::open(config)?;
    let mut app = App::new(session, options)?;
    let mut terminal = ratatui::init();
    let result = app.run(&mut terminal);
    if let Some(slot) = app.slot.take() {
        slot.close(&app.tmux);
    }
    ratatui::restore();
    result?;
    // Outside VibeTree's server there is nothing to switch: attach once the
    // terminal is ours again.
    if let Some(target) = app.attach_after_exit {
        vibes::attach_session(&app.session.info.tmux_socket, &target)?;
    }
    Ok(())
}

/// A modal input at the bottom of the screen.
enum Input {
    Spawn(SpawnForm),
    Send {
        path: VibePath,
        pane: String,
        text: String,
    },
    ConfirmRemove {
        path: VibePath,
    },
}

pub struct SpawnForm {
    pub parent: VibePath,
    /// Name, repository, prompt.
    pub fields: [String; 3],
    pub focus: usize,
}

pub const SPAWN_LABELS: [&str; 3] = ["name", "repository", "prompt"];

/// Work that blocks on the daemon, run after the next draw so the screen
/// says what is happening.
enum Pending {
    Spawn(SpawnRequest),
    Remove { path: VibePath, force: bool },
}

pub struct App {
    session: Session,
    tmux: Tmux,
    nodes: Vec<VibeNode>,
    selected: Option<VibePath>,
    pinned: BTreeSet<VibePath>,
    attach_mode: AttachMode,
    /// Whether swap mode is possible: only in a pane of VibeTree's server.
    own_pane: Option<String>,
    popup_client: Option<String>,
    slot: Option<Slot>,
    input: Option<Input>,
    pending: Option<Pending>,
    message: Option<(String, bool, Instant)>,
    previews: Vec<(VibePath, String)>,
    last_refresh: Option<Instant>,
    attach_after_exit: Option<String>,
    /// Redraw every cell on the next frame, not only the changed ones.
    repaint: bool,
    /// Whether keys typed now reach the tree: whether its pane is the
    /// active one. (Not terminal focus events: those also fire when the
    /// whole terminal loses focus, and only while tmux knows it has it.)
    has_focus: bool,
    /// The tmux prefix key, for hints such as `C-Space t`.
    prefix: String,
    quit: bool,
}

impl App {
    fn new(session: Session, options: Options) -> Result<Self> {
        let tmux = Tmux::new(&session.info.tmux_socket);
        let own_pane = inside_server(&session.info.tmux_socket)
            .then(|| std::env::var("TMUX_PANE").ok())
            .flatten()
            .filter(|_| options.popup_client.is_none());
        let attach_mode = match (options.attach_mode, &own_pane) {
            (_, None) => AttachMode::Switch,
            (Some(mode), Some(_)) => mode,
            (None, Some(_)) => AttachMode::Swap,
        };
        let mut app = Self {
            pinned: load_pinned(&session),
            session,
            tmux,
            nodes: Vec::new(),
            selected: None,
            attach_mode,
            own_pane,
            popup_client: options.popup_client,
            slot: None,
            input: None,
            pending: None,
            message: None,
            previews: Vec::new(),
            last_refresh: None,
            attach_after_exit: None,
            repaint: false,
            has_focus: true,
            prefix: String::new(),
            quit: false,
        };
        app.prefix = app
            .tmux
            .run(&["show-options", "-gv", "prefix"])
            .unwrap_or_else(|_| "prefix".into());
        if let Some(pane) = app.own_pane.clone() {
            app.prepare_ui_window(&pane);
            // Take over a vibe a previous run left in the slot.
            app.slot = Slot::find(&app.tmux, &pane).ok().flatten();
        }
        app.refresh();
        Ok(app)
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            if std::mem::take(&mut self.repaint) {
                terminal.clear()?;
            }
            terminal.draw(|frame| view::draw(frame, self))?;
            if let Some(pending) = self.pending.take() {
                self.execute(pending);
                continue;
            }
            if event::poll(Duration::from_millis(250))? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => self.key(key),
                    _ => {}
                }
            }
            self.check_focus();
            if self
                .last_refresh
                .is_none_or(|last| last.elapsed() >= REFRESH_INTERVAL)
            {
                self.refresh();
            }
        }
        Ok(())
    }

    /// In the UI session: the UI pane closes when the UI quits, `prefix t`
    /// focuses it, and every pane in the window is labelled, with the
    /// focused one marked, so it is always clear where keys go.
    fn prepare_ui_window(&mut self, pane: &str) {
        let ui_session = ui_session_name(self.session.info.vibetree.as_str());
        let in_ui_session = self
            .tmux
            .run(&["display-message", "-p", "-t", pane, "#{session_name}"])
            .is_ok_and(|session| session == ui_session);
        if !in_ui_session {
            return;
        }
        let config_path = self.session.located.path.to_string_lossy().into_owned();
        let result = self.tmux.run(&[
            "set-option",
            "-p",
            "-t",
            pane,
            "remain-on-exit",
            "off",
            ";",
            "set-option",
            "-p",
            "-t",
            pane,
            "@vibetree_role",
            "ui",
            ";",
            "set-option",
            "-t",
            pane,
            "@vibetree_tree_pane",
            pane,
            ";",
            "set-option",
            "-t",
            pane,
            "@vibetree_config",
            &config_path,
            ";",
            "set-option",
            "-s",
            "focus-events",
            "on",
            ";",
            "set-option",
            "-w",
            "-t",
            pane,
            "pane-border-status",
            "top",
            ";",
            "set-option",
            "-w",
            "-t",
            pane,
            "pane-active-border-style",
            "fg=yellow",
            ";",
            "set-option",
            "-w",
            "-t",
            pane,
            "pane-border-format",
            PANE_BORDER_FORMAT,
        ]);
        if let Err(error) = result {
            self.error(format!("cannot prepare the UI window: {error:#}"));
        }
    }

    fn check_focus(&mut self) {
        if let Some(pane) = &self.own_pane {
            self.has_focus = self
                .tmux
                .run(&["display-message", "-p", "-t", pane, "#{pane_active}"])
                .map_or(true, |active| active == "1");
        }
    }

    // -- data ----------------------------------------------------------------

    fn refresh(&mut self) {
        self.last_refresh = Some(Instant::now());
        match self.session.tree() {
            Ok(nodes) => self.nodes = nodes,
            Err(error) => self.error(format!("{error:#}")),
        }
        let rows = self.rows();
        if self
            .selected
            .as_ref()
            .is_none_or(|selected| !rows.iter().any(|node| &node.path == selected))
        {
            self.selected = rows
                .iter()
                .find(|node| node.runner.is_some())
                .or(rows.first())
                .map(|node| node.path.clone());
        }
        if let Some(slot) = &self.slot
            && !slot.is_intact(&self.tmux)
        {
            self.slot = None;
        }

        // Previews: the selected vibe (switch mode only, swap mode shows the
        // real pane), then pinned ones.
        let mut wanted: Vec<VibePath> = Vec::new();
        if self.attach_mode == AttachMode::Switch
            && let Some(selected) = &self.selected
        {
            wanted.push(selected.clone());
        }
        for path in &self.pinned {
            if !wanted.contains(path) {
                wanted.push(path.clone());
            }
        }
        self.previews = wanted
            .into_iter()
            .filter_map(|path| {
                let pane = self.node(&path)?.pane.clone()?;
                Some((path, self.tmux.capture(&pane)))
            })
            .collect();
        if self
            .message
            .as_ref()
            .is_some_and(|(_, _, shown)| shown.elapsed() > MESSAGE_LIFETIME)
        {
            self.message = None;
        }
    }

    /// The rows of the tree: every node but a stem that runs nothing.
    pub fn rows(&self) -> Vec<&VibeNode> {
        let hide_stem = self.hides_stem();
        self.nodes
            .iter()
            .filter(|node| !(hide_stem && node.path.is_stem()))
            .collect()
    }

    pub fn hides_stem(&self) -> bool {
        self.nodes
            .iter()
            .any(|node| node.path.is_stem() && node.runner.is_none())
    }

    fn node(&self, path: &VibePath) -> Option<&VibeNode> {
        self.nodes.iter().find(|node| &node.path == path)
    }

    pub fn selected_node(&self) -> Option<&VibeNode> {
        self.selected.as_ref().and_then(|path| self.node(path))
    }

    pub fn selected_index(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.rows().iter().position(|node| &node.path == selected)
    }

    pub fn nodes(&self) -> &[VibeNode] {
        &self.nodes
    }

    pub fn pinned(&self) -> &BTreeSet<VibePath> {
        &self.pinned
    }

    pub fn previews(&self) -> &[(VibePath, String)] {
        &self.previews
    }

    pub fn attach_mode(&self) -> AttachMode {
        self.attach_mode
    }

    pub fn is_popup(&self) -> bool {
        self.popup_client.is_some()
    }

    pub fn vibetree_name(&self) -> &Name {
        &self.session.info.vibetree
    }

    /// The pane currently swapped into the slot.
    pub fn shown_pane(&self) -> Option<&str> {
        self.slot.as_ref().and_then(Slot::shown)
    }

    pub fn message(&self) -> Option<(&str, bool)> {
        self.message
            .as_ref()
            .map(|(text, is_error, _)| (text.as_str(), *is_error))
    }

    pub fn has_focus(&self) -> bool {
        self.has_focus
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The vibe whose pane is in the slot.
    pub fn shown_node(&self) -> Option<&VibeNode> {
        let shown = self.shown_pane()?;
        self.nodes
            .iter()
            .find(|node| node.pane.as_deref() == Some(shown))
    }

    pub fn needs_input_count(&self) -> usize {
        self.nodes
            .iter()
            .filter(|node| node.status == Some(VibeStatus::NeedsInput))
            .count()
    }

    fn note(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false, Instant::now()));
    }

    fn error(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true, Instant::now()));
    }

    // -- keys ----------------------------------------------------------------

    fn key(&mut self, key: KeyEvent) {
        if self.input.is_some() {
            self.input_key(key);
            return;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc if self.is_popup() => self.quit = true,
            KeyCode::Char('c') if control => self.quit = true,
            KeyCode::Char('l') if control => self.repaint = true,
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Char('n') => self.jump_to_waiting(),
            KeyCode::Home | KeyCode::Char('g') => self.move_selection(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.move_selection(isize::MAX),
            KeyCode::Enter => self.show_selected(false),
            KeyCode::Char('t') => self.show_selected(true),
            KeyCode::Char('S') => self.start_selected(),
            KeyCode::Char('x') => self.stop_selected(),
            KeyCode::Char('X') => self.ask_remove(),
            KeyCode::Char('s') => self.open_spawn_form(),
            KeyCode::Char('m') => self.open_send(),
            KeyCode::Char('p') => self.toggle_pin(),
            KeyCode::Char('a') => self.toggle_attach_mode(),
            KeyCode::Char('r') => self.refresh(),
            _ => {}
        }
    }

    fn move_selection(&mut self, step: isize) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let current = self.selected_index().unwrap_or(0) as isize;
        let last = rows.len() as isize - 1;
        let next = current.saturating_add(step).clamp(0, last) as usize;
        self.selected = Some(rows[next].path.clone());
        if self.attach_mode == AttachMode::Switch {
            self.refresh();
        }
    }

    /// Selects the next vibe that needs input, after the current one.
    fn jump_to_waiting(&mut self) {
        let rows = self.rows();
        let start = self.selected_index().map_or(0, |index| index + 1);
        let found = (0..rows.len())
            .map(|offset| &rows[(start + offset) % rows.len()])
            .find(|node| node.status == Some(VibeStatus::NeedsInput))
            .map(|node| node.path.clone());
        match found {
            Some(path) => self.selected = Some(path),
            None => self.note("nothing needs input"),
        }
    }

    fn toggle_attach_mode(&mut self) {
        if self.own_pane.is_none() {
            self.error("swap mode needs the UI to run inside VibeTree's tmux server");
            return;
        }
        self.attach_mode = match self.attach_mode {
            AttachMode::Swap => AttachMode::Switch,
            AttachMode::Switch => AttachMode::Swap,
        };
        if self.attach_mode == AttachMode::Switch
            && let Some(slot) = self.slot.take()
        {
            slot.close(&self.tmux);
        }
        let mode = match self.attach_mode {
            AttachMode::Swap => "swap: vibes open left of the tree",
            AttachMode::Switch => "switch: vibes open full screen, prefix t comes back",
        };
        self.note(format!("attach mode {mode}"));
        self.refresh();
    }

    fn toggle_pin(&mut self) {
        let Some(node) = self.selected_node() else {
            return;
        };
        if node.runner.is_none() {
            self.error("groups cannot be pinned");
            return;
        }
        let path = node.path.clone();
        if !self.pinned.remove(&path) {
            self.pinned.insert(path);
        }
        if let Err(error) = save_pinned(&self.session, &self.pinned) {
            self.error(format!("cannot save pins: {error:#}"));
        }
        self.refresh();
    }

    // -- actions -------------------------------------------------------------

    /// Shows the selected vibe (or its companion shell), starting it first
    /// when it is not running.
    fn show_selected(&mut self, companion: bool) {
        let Some(node) = self.selected_node().cloned() else {
            return;
        };
        if node.runner.is_none() {
            return;
        }
        let node = if companion {
            let shell_path = if node.origin == Origin::Companion {
                node.path.clone()
            } else {
                node.path.child(Name::new("shell").expect("valid name"))
            };
            match self.node(&shell_path) {
                Some(shell) => shell.clone(),
                None => {
                    self.error(format!("{} has no companion shell", display(&node.path)));
                    return;
                }
            }
        } else {
            node
        };

        let node = if node.pane.is_none() || node.status.is_some_and(|status| status.has_failed()) {
            match self.request_vibe(Request::Start {
                vibe: node.path.clone(),
            }) {
                Some(node) => node,
                None => return,
            }
        } else {
            node
        };
        let Some(pane) = node.pane.clone() else {
            self.error(format!("{} has no pane", display(&node.path)));
            return;
        };

        let result = match self.attach_mode {
            AttachMode::Swap => self.swap_in(&pane),
            AttachMode::Switch if self.is_popup() => {
                let client = self.popup_client.clone();
                self.quit = true;
                self.tmux.switch_to(client.as_deref(), &pane)
            }
            AttachMode::Switch if self.own_pane.is_some() => self.tmux.switch_to(None, &pane),
            AttachMode::Switch => {
                self.attach_after_exit = Some(pane);
                self.quit = true;
                Ok(())
            }
        };
        if let Err(error) = result {
            self.error(format!("{error:#}"));
        }
        self.refresh();
    }

    fn swap_in(&mut self, pane: &str) -> Result<()> {
        let own_pane = self
            .own_pane
            .clone()
            .ok_or_else(|| anyhow!("not inside VibeTree's tmux server"))?;
        if self.slot.is_none() {
            self.slot = Some(Slot::open(&self.tmux, &own_pane)?);
        }
        let slot = self.slot.as_mut().expect("slot just opened");
        slot.show(&self.tmux, pane)
    }

    /// Before stopping or removing a vibe, takes its panes out of the slot
    /// so the placeholder does not die with the vibe's session.
    fn release(&mut self, path: &VibePath) {
        let panes: Vec<String> = self
            .nodes
            .iter()
            .filter(|node| node.path.starts_with(path))
            .filter_map(|node| node.pane.clone())
            .collect();
        if let Some(slot) = &mut self.slot
            && slot
                .shown()
                .is_some_and(|shown| panes.iter().any(|pane| pane == shown))
            && let Err(error) = slot.give_back(&self.tmux)
        {
            let message = format!("{error:#}");
            self.error(message);
        }
    }

    fn start_selected(&mut self) {
        let Some(node) = self.selected_node() else {
            return;
        };
        let path = node.path.clone();
        if let Some(node) = self.request_vibe(Request::Start { vibe: path }) {
            self.note(format!("started {}", display(&node.path)));
        }
        self.refresh();
    }

    fn stop_selected(&mut self) {
        let Some(node) = self.selected_node() else {
            return;
        };
        let path = node.path.clone();
        self.release(&path);
        if let Some(node) = self.request_vibe(Request::Stop { vibe: path }) {
            self.note(format!("stopped {}", display(&node.path)));
        }
        self.refresh();
    }

    fn ask_remove(&mut self) {
        let Some(node) = self.selected_node() else {
            return;
        };
        if node.origin != Origin::Spawned {
            self.error("only spawned vibes can be removed; declared ones live in vibetree.toml");
            return;
        }
        self.input = Some(Input::ConfirmRemove {
            path: node.path.clone(),
        });
    }

    fn open_spawn_form(&mut self) {
        let Some(node) = self.selected_node() else {
            return;
        };
        let parent = match node.origin {
            Origin::Companion => node.path.parent().unwrap_or_default(),
            _ => node.path.clone(),
        };
        self.input = Some(Input::Spawn(SpawnForm {
            parent,
            fields: Default::default(),
            focus: 0,
        }));
    }

    fn open_send(&mut self) {
        let Some(node) = self.selected_node() else {
            return;
        };
        match (&node.pane, node.status) {
            (Some(pane), Some(status)) if !matches!(status, VibeStatus::Exited { .. }) => {
                self.input = Some(Input::Send {
                    path: node.path.clone(),
                    pane: pane.clone(),
                    text: String::new(),
                });
            }
            _ => self.error(format!("{} is not running", display(&node.path))),
        }
    }

    fn request_vibe(&mut self, request: Request) -> Option<VibeNode> {
        match self.session.vibe(&request) {
            Ok(node) => Some(node),
            Err(error) => {
                self.error(format!("{error:#}"));
                None
            }
        }
    }

    fn execute(&mut self, pending: Pending) {
        match pending {
            Pending::Spawn(request) => {
                if let Some(node) = self.request_vibe(Request::Spawn(request)) {
                    self.note(format!("spawned {}", display(&node.path)));
                    self.selected = Some(node.path);
                }
            }
            Pending::Remove { path, force } => {
                self.release(&path);
                match self.session.client.call(&Request::Remove {
                    vibe: path.clone(),
                    force,
                }) {
                    Ok(Response::Done { note }) => self.note(format!(
                        "removed {}{}",
                        display(&path),
                        note.filter(|note| !note.is_empty())
                            .map_or(String::new(), |note| format!(": {note}"))
                    )),
                    Ok(other) => self.error(format!("unexpected answer: {other:?}")),
                    Err(error) => self.error(format!("{error:#}  (F to force)")),
                }
            }
        }
        self.refresh();
    }

    // -- modal input ---------------------------------------------------------

    fn input_key(&mut self, key: KeyEvent) {
        let Some(input) = self.input.take() else {
            return;
        };
        if key.code == KeyCode::Esc {
            return;
        }
        self.input = match input {
            Input::ConfirmRemove { path } => {
                match key.code {
                    KeyCode::Char('y') => {
                        self.note(format!("removing {}", display(&path)));
                        self.pending = Some(Pending::Remove { path, force: false });
                    }
                    KeyCode::Char('F') => {
                        self.note(format!("removing {} with its unsaved work", display(&path)));
                        self.pending = Some(Pending::Remove { path, force: true });
                    }
                    _ => {}
                }
                None
            }
            Input::Send {
                path,
                pane,
                mut text,
            } => match key.code {
                KeyCode::Enter => {
                    match self.tmux.send_line(&pane, &text) {
                        Ok(()) => self.note(format!("sent to {}", display(&path))),
                        Err(error) => self.error(format!("{error:#}")),
                    }
                    None
                }
                code => {
                    edit(&mut text, code);
                    Some(Input::Send { path, pane, text })
                }
            },
            Input::Spawn(mut form) => match key.code {
                KeyCode::Tab | KeyCode::Down => {
                    form.focus = (form.focus + 1) % form.fields.len();
                    Some(Input::Spawn(form))
                }
                KeyCode::BackTab | KeyCode::Up => {
                    form.focus = (form.focus + form.fields.len() - 1) % form.fields.len();
                    Some(Input::Spawn(form))
                }
                KeyCode::Enter => match spawn_request(&form) {
                    Ok(request) => {
                        self.note(format!("spawning {} (creating the worktree)", request.name));
                        self.pending = Some(Pending::Spawn(request));
                        None
                    }
                    Err(error) => {
                        self.error(error);
                        Some(Input::Spawn(form))
                    }
                },
                code => {
                    edit(&mut form.fields[form.focus], code);
                    Some(Input::Spawn(form))
                }
            },
        };
    }

    /// The modal line(s) to draw, if any: (title, fields with focus).
    pub fn input_view(&self) -> Option<view::InputView<'_>> {
        Some(match self.input.as_ref()? {
            Input::Spawn(form) => view::InputView::Spawn(form),
            Input::Send { path, text, .. } => view::InputView::Send { path, text },
            Input::ConfirmRemove { path } => view::InputView::ConfirmRemove { path },
        })
    }
}

fn edit(text: &mut String, code: KeyCode) {
    match code {
        KeyCode::Char(character) => text.push(character),
        KeyCode::Backspace => {
            text.pop();
        }
        _ => {}
    }
}

fn spawn_request(form: &SpawnForm) -> Result<SpawnRequest, String> {
    let [name, repository, prompt] = &form.fields;
    let name = Name::new(name.trim()).map_err(|error| format!("name: {error}"))?;
    let repository = match repository.trim() {
        "" => None,
        text => Some(Name::new(text).map_err(|error| format!("repository: {error}"))?),
    };
    let prompt = Some(prompt.trim().to_owned()).filter(|prompt| !prompt.is_empty());
    Ok(SpawnRequest {
        parent: form.parent.clone(),
        name,
        repository,
        branch: None,
        base: None,
        prompt,
    })
}

// -- pinned vibes, kept per vibetree -----------------------------------------

fn ui_state_path(session: &Session) -> PathBuf {
    Locations::from_environment()
        .state_directory(&session.info.vibetree)
        .join(UI_STATE_FILE_NAME)
}

fn load_pinned(session: &Session) -> BTreeSet<VibePath> {
    let Ok(text) = std::fs::read_to_string(ui_state_path(session)) else {
        return BTreeSet::new();
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| value.get("pinned").cloned())
        .and_then(|pinned| serde_json::from_value(pinned).ok())
        .unwrap_or_default()
}

fn save_pinned(session: &Session, pinned: &BTreeSet<VibePath>) -> Result<()> {
    let path = ui_state_path(session);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(&serde_json::json!({ "pinned": pinned }))?;
    std::fs::write(path, text)?;
    Ok(())
}
