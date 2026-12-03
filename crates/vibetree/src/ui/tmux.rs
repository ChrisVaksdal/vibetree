//! The tmux commands the UI runs itself: previews, sending keys, and the
//! two attach modes (DESIGN.md 3.4).

use std::process::Command;

use anyhow::{Result, anyhow, bail};

/// Pane option marking the placeholder that holds the swap slot.
const ROLE_SLOT: &str = "slot";

/// What the placeholder shows while no vibe is swapped in.
const PLACEHOLDER_COMMAND: &str = "printf '\\n  Select a vibe in the tree and press Enter.\\n'; \
                                   exec tail -f /dev/null";

pub struct Tmux {
    socket: String,
}

impl Tmux {
    pub fn new(socket: impl Into<String>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn run(&self, arguments: &[&str]) -> Result<String> {
        let output = Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(arguments)
            .output()
            .map_err(|error| anyhow!("cannot run tmux: {error}"))?;
        if !output.status.success() {
            bail!("tmux: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    }

    /// The visible screen of a pane, made safe to draw (see [`plain`]).
    pub fn capture(&self, pane: &str) -> String {
        plain(
            &self
                .run(&["capture-pane", "-p", "-J", "-t", pane])
                .unwrap_or_default(),
        )
    }

    /// Types `text` into a pane and presses Enter.
    pub fn send_line(&self, pane: &str, text: &str) -> Result<()> {
        self.run(&["send-keys", "-t", pane, "-l", text])?;
        self.run(&["send-keys", "-t", pane, "Enter"]).map(drop)
    }

    /// Switch mode: moves a client to the pane's session, window and pane.
    /// Without a client name, tmux picks the one attached to this pane.
    pub fn switch_to(&self, client: Option<&str>, pane: &str) -> Result<()> {
        let mut arguments = vec!["switch-client"];
        if let Some(client) = client {
            arguments.extend(["-c", client]);
        }
        arguments.extend(["-t", pane]);
        self.run(&arguments).map(drop)
    }

    pub fn select_pane(&self, pane: &str) -> Result<()> {
        self.run(&["select-pane", "-t", pane]).map(drop)
    }
}

/// Swap mode: the slot to the left of the UI pane where vibes are shown.
///
/// A placeholder pane holds the slot. Showing a vibe swaps its pane with
/// the placeholder, so the placeholder waits in the vibe's own session
/// until the vibe is swapped back. Panes keep their vibe id as a pane
/// option, so the daemon is not confused by where they are.
pub struct Slot {
    placeholder: String,
    /// The vibe pane in the slot, if any.
    shown: Option<String>,
}

impl Slot {
    /// Finds the slot of the UI pane `own_pane`, or makes one. Recovers
    /// from a UI that exited with a vibe swapped in.
    pub fn open(tmux: &Tmux, own_pane: &str) -> Result<Self> {
        match Self::find(tmux, own_pane)? {
            Some(slot) => Ok(slot),
            None => Self::create(tmux, own_pane),
        }
    }

    /// The slot a previous run of the UI in this pane left behind.
    pub fn find(tmux: &Tmux, own_pane: &str) -> Result<Option<Self>> {
        let window = tmux.run(&["display-message", "-p", "-t", own_pane, "#{window_id}"])?;
        let panes = tmux.run(&[
            "list-panes",
            "-a",
            "-F",
            "#{window_id}\t#{pane_id}\t#{@vibetree_role}\t#{@vibetree_slot_of}",
        ])?;
        let mut placeholder = None;
        let mut borrowed = None;
        for line in panes.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            let [pane_window, pane, role, slot_of] = fields.as_slice() else {
                continue;
            };
            if *role == ROLE_SLOT && *slot_of == own_pane {
                placeholder = Some((*pane).to_owned());
            } else if *pane_window == window
                && *pane != own_pane
                && matches!(*role, "main" | "shell")
            {
                borrowed = Some((*pane).to_owned());
            }
        }
        Ok(placeholder.map(|placeholder| Self {
            placeholder,
            shown: borrowed,
        }))
    }

    fn create(tmux: &Tmux, own_pane: &str) -> Result<Self> {
        let placeholder = tmux.run(&[
            "split-window",
            "-h",
            "-b",
            "-d",
            "-l",
            "65%",
            "-t",
            own_pane,
            "-P",
            "-F",
            "#{pane_id}",
            PLACEHOLDER_COMMAND,
        ])?;
        tmux.run(&[
            "set-option",
            "-p",
            "-t",
            &placeholder,
            "@vibetree_role",
            ROLE_SLOT,
            ";",
            "set-option",
            "-p",
            "-t",
            &placeholder,
            "@vibetree_slot_of",
            own_pane,
        ])?;
        Ok(Self {
            placeholder,
            shown: None,
        })
    }

    /// Whether the placeholder still exists. It dies with the vibe session
    /// it waits in when that vibe is stopped from elsewhere.
    pub fn is_intact(&self, tmux: &Tmux) -> bool {
        // Not `display-message -t`: for a missing pane it quietly falls
        // back to the current one.
        tmux.run(&["list-panes", "-a", "-F", "#{pane_id}"])
            .is_ok_and(|panes| panes.lines().any(|pane| pane == self.placeholder))
    }

    pub fn shown(&self) -> Option<&str> {
        self.shown.as_deref()
    }

    /// Puts `pane` in the slot and focuses it.
    pub fn show(&mut self, tmux: &Tmux, pane: &str) -> Result<()> {
        if self.shown.as_deref() != Some(pane) {
            self.give_back(tmux)?;
            tmux.run(&["swap-pane", "-d", "-s", pane, "-t", &self.placeholder])?;
            self.shown = Some(pane.to_owned());
        }
        tmux.select_pane(pane)
    }

    /// Returns the shown pane to its own session.
    pub fn give_back(&mut self, tmux: &Tmux) -> Result<()> {
        if let Some(shown) = self.shown.take() {
            // The pane may be gone (its vibe was stopped elsewhere); then
            // the placeholder went with its session and the slot is empty.
            tmux.run(&["swap-pane", "-d", "-s", &shown, "-t", &self.placeholder])?;
        }
        Ok(())
    }

    /// Gives the shown pane back and removes the placeholder.
    pub fn close(mut self, tmux: &Tmux) {
        let _ = self.give_back(tmux);
        let _ = tmux.run(&["kill-pane", "-t", &self.placeholder]);
    }
}

/// Text whose width every terminal agrees on.
///
/// The preview is drawn by ratatui, which updates only the cells that
/// changed. If ratatui and the terminal count a character's width
/// differently, the cursor drifts, updates land in the wrong cells, and
/// characters stay on screen that ratatui believes are blank. The usual
/// culprits in Claude's screen are emoji with a variation selector
/// (U+FE0F turns a one-column `⚙` into a two-column one in some terminals
/// only) and joined emoji. Those marks are dropped, tabs are expanded and
/// control characters removed.
pub fn plain(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for line in text.lines() {
        let mut column = 0;
        for character in line.chars() {
            match character {
                '\t' => {
                    let spaces = 8 - column % 8;
                    result.extend(std::iter::repeat_n(' ', spaces));
                    column += spaces;
                }
                // Variation selectors, zero-width joiner and spaces,
                // direction marks, the byte order mark.
                '\u{FE00}'..='\u{FE0F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2060}'..='\u{2064}'
                | '\u{FEFF}'
                | '\u{E0100}'..='\u{E01EF}' => {}
                character if character.is_control() => {}
                character => {
                    result.push(character);
                    column += 1;
                }
            }
        }
        result.push('\n');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn drops_marks_that_make_widths_ambiguous() {
        assert_eq!(plain("\u{2699}\u{FE0F} gear"), "\u{2699} gear\n");
        assert_eq!(plain("a\u{200D}b\u{1b}c"), "abc\n");
        assert_eq!(plain("ab\tc"), "ab      c\n");
        assert_eq!(plain("✅ ok\n❯ "), "✅ ok\n❯ \n");
    }
}
