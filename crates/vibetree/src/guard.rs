//! The git guard: agents commit locally, the operator talks to remotes.
//!
//! A `PreToolUse` check that refuses Bash commands running `git push`,
//! `git pull` or `git fetch` (and `git remote update`, which fetches).
//! `vibetree hook` applies it in every vibe; `vibetree guard` applies it in
//! any Claude Code session that registers it, such as VibeTree's own
//! repository (`.claude/settings.json`).
//!
//! Permission rules cannot do this: a pattern such as `git -C * push*` also
//! matches `git -C repo commit -m "push fix"`. The guard reads the command
//! the way a shell splits it, so text inside quotes is never a subcommand.
//! It is a guardrail, not a security boundary: a script can still push.

use std::io::Read;
use std::process::ExitCode;

use serde_json::Value;

/// git subcommands that talk to a remote and belong to the operator.
const OPERATOR_SUBCOMMANDS: [&str; 3] = ["push", "pull", "fetch"];

/// git options before the subcommand that take a separate value.
const OPTIONS_WITH_VALUE: [&str; 6] = [
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--config-env",
];

/// `vibetree guard`: reads a `PreToolUse` payload and denies operator-only
/// git commands. Prints nothing for anything else.
pub fn run() -> ExitCode {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_ok()
        && let Some(decision) = decision_for(&input)
    {
        println!("{decision}");
    }
    ExitCode::SUCCESS
}

/// The hook output that denies the tool call in `payload`, if it must be
/// denied.
pub fn decision_for(payload: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(payload).ok()?;
    if payload.get("hook_event_name")?.as_str()? != "PreToolUse"
        || payload.get("tool_name")?.as_str()? != "Bash"
    {
        return None;
    }
    let command = payload.get("tool_input")?.get("command")?.as_str()?;
    let found = remote_git_command(command)?;
    let reason = format!(
        "`git {found}` talks to a remote, and only the operator pushes, pulls and fetches. Commit locally, then tell the operator the work is ready to push (and mention any amended commits)."
    );
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        })
        .to_string(),
    )
}

/// The first operator-only git subcommand in a shell command line, such as
/// `push` or `remote update`.
pub fn remote_git_command(command: &str) -> Option<String> {
    for words in simple_commands(command) {
        let mut words = words.iter().map(String::as_str).peekable();
        // Leading variable assignments and wrappers: `GIT_DIR=x git push`.
        while let Some(word) = words.peek() {
            if is_assignment(word) || ["sudo", "env", "command", "exec", "nohup"].contains(word) {
                words.next();
            } else {
                break;
            }
        }
        let Some(program) = words.next() else {
            continue;
        };
        if program.rsplit('/').next() != Some("git") {
            continue;
        }
        // Global options come before the subcommand.
        let mut subcommand = None;
        while let Some(word) = words.next() {
            if OPTIONS_WITH_VALUE.contains(&word) {
                words.next();
            } else if word.starts_with('-') {
                continue;
            } else {
                subcommand = Some(word);
                break;
            }
        }
        match subcommand {
            Some(name) if OPERATOR_SUBCOMMANDS.contains(&name) => return Some(name.to_owned()),
            Some("remote") if words.find(|word| !word.starts_with('-')) == Some("update") => {
                return Some("remote update".to_owned());
            }
            _ => {}
        }
    }
    None
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Splits a command line into simple commands (at `;`, `&`, `|`, newlines
/// and parentheses outside quotes), each as its words with quotes removed.
/// `$(...)` and backticks start a new command too, so `echo $(git push)` is
/// seen.
fn simple_commands(line: &str) -> Vec<Vec<String>> {
    let mut commands = vec![Vec::new()];
    let mut word = String::new();
    let mut in_word = false;
    let mut characters = line.chars().peekable();
    let finish_word = |word: &mut String, in_word: &mut bool, commands: &mut Vec<Vec<String>>| {
        if *in_word {
            commands
                .last_mut()
                .expect("never empty")
                .push(std::mem::take(word));
            *in_word = false;
        }
    };
    while let Some(character) = characters.next() {
        match character {
            '\'' => {
                in_word = true;
                for inner in characters.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    word.push(inner);
                }
            }
            '"' => {
                in_word = true;
                while let Some(inner) = characters.next() {
                    match inner {
                        '"' => break,
                        '\\' => {
                            if let Some(escaped) = characters.next() {
                                word.push(escaped);
                            }
                        }
                        _ => word.push(inner),
                    }
                }
            }
            // A backslash before a newline joins lines; it is no word.
            '\\' => {
                if let Some(escaped) = characters.next()
                    && escaped != '\n'
                {
                    in_word = true;
                    word.push(escaped);
                }
            }
            ';' | '&' | '|' | '\n' | '(' | ')' | '`' => {
                finish_word(&mut word, &mut in_word, &mut commands);
                commands.push(Vec::new());
            }
            '$' if characters.peek() == Some(&'(') => {
                characters.next();
                finish_word(&mut word, &mut in_word, &mut commands);
                commands.push(Vec::new());
            }
            character if character.is_whitespace() => {
                finish_word(&mut word, &mut in_word, &mut commands);
            }
            _ => {
                in_word = true;
                word.push(character);
            }
        }
    }
    finish_word(&mut word, &mut in_word, &mut commands);
    commands.retain(|words| !words.is_empty());
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(command: &str) -> Option<String> {
        remote_git_command(command)
    }

    #[test]
    fn finds_remote_commands_however_git_is_called() {
        assert_eq!(found("git push origin main").as_deref(), Some("push"));
        assert_eq!(found("git -C /repo push").as_deref(), Some("push"));
        assert_eq!(
            found("git -c user.name=x pull --rebase").as_deref(),
            Some("pull")
        );
        assert_eq!(
            found("git --no-pager fetch origin").as_deref(),
            Some("fetch")
        );
        assert_eq!(found("/usr/bin/git push").as_deref(), Some("push"));
        assert_eq!(
            found("GIT_SSH_COMMAND=ssh git push").as_deref(),
            Some("push")
        );
        assert_eq!(found("cd /repo && git push").as_deref(), Some("push"));
        assert_eq!(found("git status; git pull").as_deref(), Some("pull"));
        assert_eq!(found("echo $(git fetch)").as_deref(), Some("fetch"));
        assert_eq!(found("(git push)").as_deref(), Some("push"));
        assert_eq!(found("git remote update").as_deref(), Some("remote update"));
        assert_eq!(found("git \\\n  push").as_deref(), Some("push"));
    }

    #[test]
    fn leaves_local_work_alone() {
        assert_eq!(found("git commit -m 'Explain the push rules'"), None);
        assert_eq!(found("git -C /repo commit -m \"git push later\""), None);
        assert_eq!(found("git log --grep push"), None);
        assert_eq!(found("git remote -v"), None);
        assert_eq!(
            found("git remote add origin https://example.com/x.git"),
            None
        );
        assert_eq!(found("echo git push"), None);
        assert_eq!(found("grep -r 'git push' docs"), None);
        assert_eq!(found("cargo test"), None);
    }

    #[test]
    fn denies_through_the_hook_output() {
        let payload = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"git push"}}"#;
        let decision: Value = serde_json::from_str(&decision_for(payload).unwrap()).unwrap();
        assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
        let harmless = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"git status"}}"#;
        assert_eq!(decision_for(harmless), None);
        let other_tool = r#"{"hook_event_name":"PreToolUse","tool_name":"Read","tool_input":{"file_path":"git push"}}"#;
        assert_eq!(decision_for(other_tool), None);
    }
}
