# VibeTree: working on it

VibeTree orchestrates Claude Code agents in tmux. You are probably running inside it while you change it, so the live tool and your work are separate on purpose. DESIGN.md is the source of truth for how it works; change it together with the code.

## Layout

- `crates/vibetree-core`: types, config parsing, protocol, feedback ledger types. No I/O except reading environment variables in `locations`.
- `crates/vibetreed`: the daemon (one per vibetree): tmux, git worktrees, containers, hooks, orchestration.
- `crates/vibetree`: the CLI, the TUI (`ui/`), and the commands Claude Code runs: `hook`, `guard`, `mcp`, `container-exec`.
- `scripts/deploy`, `scripts/rollback`: install a release (see Deploying).

## Build and test

```sh
cargo build
cargo test            # needs tmux and git; integration tests use their own tmux servers
cargo clippy --all-targets
cargo fmt
```

- Every change: clippy clean, formatted, tests passing.
- Integration tests (`crates/vibetreed/tests/daemon.rs`) run real tmux and git, never Claude.
- Testing with a real `claude`: use an isolated `CLAUDE_CONFIG_DIR` or `--no-session-persistence`, and never accept dialogs that change the operator's `~/.claude.json`.
- Test daemons: set `VIBETREE_RUNTIME_DIR`, `VIBETREE_STATE_DIR` and `VIBETREE_TMUX_SOCKET` to scratch values, and stop what you started.

## The live installation is not yours

- **Never** run `tmux -L vibetree kill-server`, stop or restart the operator's daemons, or run `scripts/deploy` or `scripts/rollback`, unless the operator asks you to in this session.
- `~/.local/bin/vibetree` is the installed release, not your build. Run your build as `target/debug/vibetree`.
- Your worktree has its own `target/`. A build there changes nothing that runs.

## Git

The operator pushes, pulls and fetches. Agents work locally. The stem orchestrator merges finished branches into `main`; the operator reviews when they want to and alone decides on deploys.

- One branch per task, off `main`. Commit, branch and edit freely. Split changes into logical commits.
- Ready to hand off means: `git merge-tree --write-tree main HEAD` is clean, and fmt, clippy and the full tests pass on the merged result. The handoff names the files touched, any change to the protocol, `state.json` or `@vibetree_*` pane options, and what must restart after a deploy.
- When `main` has moved and your branch no longer merges cleanly, run `git merge main` in your worktree, resolve, and run the checks again. Merge, do not rebase: a merge needs no approval and keeps the tested commits. Stay available until your branch is on `main`.
- The stem merges with `git merge --no-ff`, and only after the same checks on the merged result, so each task is one merge commit that `git revert -m 1` undoes.
- No Claude attribution in commits or pull requests (no `Co-Authored-By`, no "Generated with").
- Amending a commit that has not been pushed is allowed: tell the operator each time, and remind them before they push.
- Anything else that rewrites history (rebase, reset, squash, deleting a branch with unmerged commits, amending a pushed commit) needs the operator's approval or instruction.
- `git push`, `git pull` and `git fetch` are refused by the git guard (`vibetree guard`, `.claude/settings.json`). Do not work around it; say the work is ready to push.

## Deploying

Only from `main`, only when the operator asks. `scripts/deploy` builds and tests HEAD, installs it as `~/.local/lib/vibetree/releases/<commit>`, flips `current`, and restarts every daemon. It never restarts the tmux server, so vibe sessions survive. `scripts/rollback` flips back.

After a deploy, old and new versions run side by side: hooks use the new binary at once, daemons after their restart, and the TUI and running orchestrators' MCP servers until they restart. So:

- Protocol (`vibetree-core/src/protocol.rs`), `state.json` and `@vibetree_*` tmux pane options only add: new fields get `#[serde(default)]`, new requests are optional to understand, and a reader falls back to the old behaviour when a pane option is missing. Pane options outlive daemons: later releases read them, and older ones after a rollback.
- Changing what an existing field or option means, without changing its type, is allowed only when old readers stay correct; the commit says so.
- A breaking protocol change bumps `PROTOCOL_VERSION` and says in its commit what must restart.
- A change that needs the tmux server restarted (which ends every session) says so in its commit message, prominently.

## Feedback

Bugs and friction with VibeTree go to the ledger, not into code comments:

```sh
vibetree feedback -k bug "what you did, what happened, what you expected"
vibetree feedback --list
vibetree feedback --resolve <id> "issue #12" # when it is handled
```

Orchestrators have the `report_feedback` MCP tool for the same.

## Style

- No abbreviations in identifiers (`configuration` is fine, `cfg` is not; `i`, `tmp` and acronyms such as `MQTT` are fine).
- Comments explain why, in plain sentences. Docs are plain and direct; no em-dashes.
- Error messages say what to do next.
