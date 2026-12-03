# VibeTree: Design

Status: draft, 2026-12-03

## 1. Purpose

VibeTree is a terminal tool for one developer who runs many Claude Code agents, terminals and scripts across several repositories. Each one has a place in a tree of roles and tasks. Work can run in git worktrees, optionally inside containers, on the local machine or on remote VMs.

The loop it is built around:

1. See what needs attention (blocked, waiting for input, finished, failing).
2. Attach to it, act, detach.
3. Start new work under the right role, by hand or through an orchestrating agent.

Anything that does not serve that loop is out of scope until it does.

The tree is meant to be configurable and modular: roles, teams and what they run are declared in config, not built into the tool.

### Non-goals

- Multi-user or team use. Single user, own machines, own SSH keys.
- Replacing tmux. tmux hosts every PTY.
- Replacing Claude Code's UI. Agents are the real interactive `claude` CLI.
- Mandatory LLM orchestration. The stem can run nothing.

## 2. Concepts

### 2.1 Glossary

| Term | Meaning |
|---|---|
| **VibeTree** | The tool. |
| **vibetree** | One instance: a tree of vibes, plus the repos it may use. Defined by a `vibetree.toml`. |
| **stem** | The root vibe of a vibetree. It can run something (such as an orchestrator) or nothing. |
| **vibe** | Any node in the tree. It has a purpose (a role or a task), optionally a runner, and optionally children. |
| **runner** | What a vibe runs: `claude`, `shell`, `command`, or nothing (a pure group). |
| **declared vibe** | A vibe defined in `vibetree.toml`. Typically a long-lived role or team. |
| **spawned vibe** | A vibe created at runtime from a template, typically a task. |
| **template** | Part of a declared vibe: how its spawned children are made (runner, repo, prompt, branch prefix). |
| **repo** | A git repository a vibe can run in. A resource, not a level of the tree. |
| **host** | A machine running `vibetreed`. Local, or a VM reached over SSH or VPN. |
| **environment** | Where a repo's vibes run: the host, or a container (devcontainer, compose service or image). |

### 2.2 Example

```
vibetree "orbit"
 └─ stem                           runner: claude (orchestrator), or none
     ├─ router                     claude, start = always
     ├─ experts                    group
     │   ├─ web-expert             claude @ orbit-web
     │   └─ firmware-expert        claude @ orbit-firmware
     ├─ housekeeping               group, takes handoffs (see 3.6)
     │   └─ (spawned per handoff)
     ├─ work-force                 group with a template
     │   ├─ layout-42              spawned: claude @ orbit-web, worktree agent/layout-42
     │   │   └─ shell              companion shell, same worktree
     │   └─ tests-43               spawned: claude @ orbit-web, worktree agent/tests-43
     └─ fw-watch                   command: cargo watch @ orbit-firmware
```

Typical roles (all of them are just config):

- **router / summarizer**: routes questions and handoffs, summarizes state.
- **expert team**: agents in different repos, ready to answer questions about them.
- **housekeeping team**: agents in different repos that pick up handoffs and deferred tasks from workers or orchestrators, when you ask for it.
- **work-force**: agents in one or more repos working on tasks.

### 2.3 Rules

- **Declared vs spawned.** Declared vibes come from config and are always in the tree, even when nothing runs. Spawned vibes are created under a declared vibe that has a template, and are persisted by the daemon until removed.
- **Spawned vibes can spawn.** A spawned vibe's children use the template of its nearest ancestor that has one.
- **Roles start instances on demand.** A declared role does not mean a process that runs all day. Long-lived `claude` sessions fill their context, compact and get worse. A role is a declaration (prompt, repo, runner). Its runner starts when it is needed, or a fresh child is spawned per question or handoff. `start = "always"` keeps a runner going where that pays off (a router, a watcher script).
- **A vibe runs in one place**: a repo's main checkout, a worktree of a repo, or (without a repo) the vibetree root on the host.
- **Companion shell.** A `claude` vibe in a repo gets a child vibe `shell` (runner `shell`, same directory) in the same tmux session, unless configured off.

### 2.4 Ids

A vibe id is the host, the vibetree and the path of the vibe in the tree:

```
devbox/orbit                          the stem
devbox/orbit/experts/web-expert
devbox/orbit/work-force/layout-42
```

The host is part of the id from the start, so subtrees on remote hosts can later join one tree without changing the protocol.

## 3. Architecture

```
┌──────────── vibetree (TUI + CLI) ────────────┐
│ tree · previews · widgets · keybindings       │
└──────────────┬───────────────────────────────┘
               │ JSON-RPC over unix socket
               │ (remote: same protocol over `ssh host vibetree proxy`)
┌──────────────▼─────────── vibetreed ─────────┐
│ state store · config loader · MCP server      │
│ event bus ◄── `vibetree hook` from each agent │
│ summarizer (Haiku, event-driven)              │
└───┬──────────────┬────────────────┬──────────┘
    ▼              ▼                ▼
  tmux        docker / devcontainer   git worktree
```

### 3.1 Processes and crates

Cargo workspace:

- `vibetree-core`: domain types, config schema, RPC protocol. No I/O.
- `vibetreed`: daemon, **one per vibetree**. Owns state, tmux, worktrees, containers, MCP server, summarizer. The CLI starts it in the background on first use; it logs to `~/.local/state/vibetree/<vibetree>/daemon.log` and keeps state in `state.json` next to it. Its socket is `$XDG_RUNTIME_DIR/vibetree/<vibetree>.sock`. One daemon per vibetree keeps vibetrees isolated (a crash or a bad config affects one tree); a remote host simply runs one daemon per vibetree it hosts.
- `vibetree`: single binary for the TUI (`vibetree`), the CLI (`vibetree spawn`, `vibetree ls`, and so on), the hook entry point (`vibetree hook <event>`) and the remote bridge (`vibetree proxy`).

Libraries: `ratatui` + `crossterm` (TUI), `tokio` (async), `serde` + `toml` (config), `toml_edit` (writing config), `rmcp` or similar for the MCP server (to be evaluated).

### 3.2 tmux layout

- VibeTree runs **its own tmux server** (`tmux -L vibetree`), so its sessions do not mix with yours and it can set server options freely. Your `~/.tmux.conf` still applies.
- Each vibe with a runner has its own detached tmux session. Group vibes have none. Sessions survive daemon restarts, closed terminals and dropped SSH connections.
- The session name (`vt-<vibetree>-<path>`) is for display only. Names may contain `-`, so it cannot be parsed back. Each pane carries the full vibe id in the pane option `@vibetree_id` and its role in `@vibetree_role` (`main` or `shell`), and where its process was started in `@vibetree_environment` (`host` or `container`); the session carries `@vibetree_session_id`, the vibe it is home to. Pane options travel with a pane, so a pane the UI swaps into its own window still belongs to its vibe, and stopping the vibe kills it there. Recovery reads those. Panes are addressed by id, never by window index, because `base-index` varies.
- `remain-on-exit` is on, so an exited runner keeps its pane, its last output and its exit status until it is started again.
- **Companion shell** (see 2.3) for `claude` vibes in a repo:
  - Placement is configurable: `window` (a second tab in the same session, the default), `split` (beside the agent) or `none`.
  - By default it runs **on the host**, even when the agent runs in a container. That is where git credentials, SSH keys and tools that devcontainers often lack are available.
  - `companion_shell = { environment = "container" }` puts it in the vibe's container instead. A container shell on demand from the TUI (key `e`) is not built yet.
- The UI runs in a tmux session `vtui-<vibetree>` (vibe sessions start with `vt-`, so the two never collide). `vibetree` with no command opens it, starting it when needed. The ratatui app runs on the right.
- Previews come from `tmux capture-pane -p`, refreshed every second.
- Every vibe session gets `prefix t` (back to the UI session), `prefix T` (the tree as a popup) and a needs-input badge in its status line, which the daemon publishes as the global option `@vibetree_badge_<vibetree>`. The keys are server-wide bindings that read session options, so they do nothing outside vibe sessions.
- The tmux status bar of the UI session is the bottom bar (windows: vibes, editor, notes).

#### Attaching: two candidates, prototyped in M3

**A. swap-pane.** The vibe's pane is swapped into the left slot of the UI window, and the previous one is swapped back.

| Pros | Cons |
|---|---|
| Tree and vibe are visible together, as in the Figma | Panes physically move between sessions. A crash mid-swap leaves panes in the wrong session, so recovery logic is needed |
| The left pane is the real PTY, not a mirror | Every swap resizes the pane, so the Claude UI reflows and redraws |
| One screen, no context switch | Moves one pane only. A companion shell in a `split` does not come along, and tabs do not exist in the left slot |
| | Breaks the "each vibe owns its session" model that makes recovery simple |

**B. switch-client.** Attaching switches the tmux client to the vibe's own session. A key returns to the UI session.

| Pros | Cons |
|---|---|
| Nothing moves. Very robust, trivial recovery | The tree is not visible while attached |
| The session keeps its own layout, so the companion shell works as a tab or a split | Feels like separate screens, not one workspace |
| Same mechanism for remote vibes (`ssh -t host tmux attach`) | Needs another way to notice other vibes while attached |
| No resize churn: each session keeps its size | |

B's main con is mitigated by:

- a status line in every vibe session showing a needs-input count and the next vibe (`n` in the UI jumps there), and
- the tree as a `tmux display-popup` overlay on a hotkey, usable from any session.

#### Decision: swap (M3)

Both were built and tried. **Swap won, because the tree stays visible while working in a vibe**, which is the point of the layout. The switch-mode toggle is gone. Switching remains only where swapping is impossible: Enter in the `prefix T` popup, and `vibetree ui` outside VibeTree's tmux server.

What building swap showed:

- Recovery is solved rather than avoided. The vibe id moved from a session option to a pane option (see the bullets above), so a borrowed pane is never taken for dead and `start = "always"` never restarts it. The UI returns the pane when it quits, finds its slot again after a crash, and makes a new slot if the vibe is stopped from elsewhere while shown.
- Known gap: tmux tracks activity per window, so a `claude` pane inside the UI window takes the UI window's activity. The UI redraws every second, so the quiet fallback (3.3: interrupted with Esc, shown as idle after 15 s) cannot fire for the vibe on display. Hook statuses are unaffected. A content-hash check in the daemon would fix it if it matters.
- Resize churn is real but brief: Claude redraws once on each swap.

Moving between the tree and a vibe was the hardest part to understand in first use. The rule now: `Enter` goes into a vibe; `Ctrl+Shift+Left` and `Ctrl+Shift+Right` move between the vibe (left) and the tree (right); `prefix t` also comes back to the tree. Where keys go is always shown: the tree's header line and a dimmed tree when it lacks focus (the UI polls tmux's `pane_active`; terminal focus events would also fire when the whole terminal loses focus), a `KEYS GO HERE` pane title in the UI window, and a `prefix t: tree` hint in vibe sessions' status lines.

Why `Ctrl+Shift+arrows`: they need no prefix, so they work even when VibeTree's tmux runs inside the user's own tmux with the same prefix (where the outer tmux takes `prefix t`). They are root-table bindings that act only in the UI window, where there is a column to move to, and pass through (`send-keys`) everywhere else. Plain `Ctrl+arrows` were tried first and dropped: Claude's prompt and the shell use them to jump by word. kitty uses `Ctrl+Shift+arrows` for tabs by default; the desktop launcher (README) unmaps them for the VibeTree window.

### 3.3 Status

| Status | Meaning |
|---|---|
| `dormant` | Declared or persisted, runner not started |
| `starting` | Started, no event yet |
| `running` | Working (`claude`: a turn is in progress; `command`/`shell`: process alive) |
| `needs_input` | `claude` waits for permission or input |
| `idle` | `claude` finished its turn |
| `exited` | Process gone, with exit code when known. Non-zero shows as failed |

Group vibes have no status of their own. The tree shows an aggregate of their children (for example, a needs-input count).

**`claude` vibes** report through Claude Code hooks. Each is started with generated settings that install hooks, plus environment variables:

- `VIBETREE_VIBE_ID`
- `VIBETREE_SOCKET` (in a container: the bridge socket, see 3.8)

Each hook runs `vibetree hook`, which reads the hook JSON from stdin, keeps only the fields the daemon uses (event name, session id, transcript path, notification type) and forwards them over the socket. The status and when it began are kept in daemon state, so they survive a daemon restart.

**tmux decides whether a runner lives; hooks refine what a living `claude` is doing.** A dead pane is `exited` and a missing session is `dormant`, whatever the last hook said. A living `claude` with no hook yet is `starting`.

| Hook | Status |
|---|---|
| `SessionStart`, `Stop`, `StopFailure` | idle |
| `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PermissionDenied` | running |
| `PermissionRequest`, `Elicitation` | needs_input |
| `Notification` with `permission_prompt`, `elicitation_dialog`, `elicitation_url_dialog`, `agent_needs_input` | needs_input |
| `Notification` with `idle_prompt` | idle |
| others | no change |

`PermissionRequest` fires the moment a permission prompt is shown. The `permission_prompt` notification only follows about six seconds later, so it is a fallback.

Hook rules, from Claude Code's hook semantics:

- Print nothing on stdout: for `SessionStart` and `UserPromptSubmit` it is added to Claude's context.
- Always exit 0: exit 2 would block a tool call or a prompt, and on `Stop` it would keep the session running.
- Never wait long: the agent is blocked while a hook runs. `vibetree hook` gives up after 1.5 s; if the daemon is unreachable it exits at once.
- Hooks are passed with `--settings` and add to the user's own hooks, which keep working.

Verified against a real session (2.1.335): `SessionStart → UserPromptSubmit → Stop` gives idle, running, idle; a permission prompt gives needs_input within a second.

**An interrupt (Esc) fires no hook**, not even `idle_prompt` later. The fallback is tmux window activity: Claude redraws its screen every second while it works (measured: output every second through a 26 s command), and an idle Claude stays quiet. So a vibe whose last hook said `running` but whose window has had no output for 15 s is shown as `idle`, from the moment it went quiet. After denying a permission prompt the vibe keeps showing `needs_input`, which is accurate: Claude then waits for instructions. Activity is per tmux window, so with a companion shell in a `split`, output in the shell also counts.

Note: with auto mode on (your Claude settings), Claude rarely asks for permission, so `needs_input` mostly comes from questions and elicitations.

**`command` and `shell` vibes** get process status from tmux (`pane_dead`, `pane_dead_status`).

**When a status began** comes from durable sources, so a daemon restart does not reset the age the tree shows: the hook that set it (daemon state), `pane_dead_time` for `exited`, and for `starting` and `running` the pane option `@vibetree_started`. The daemon sets that option when it creates a pane (tmux has no pane start time of its own), and `vibetree container-exec` moves it to the moment the container is ready. Panes made before the option existed get it once from their process's elapsed time (`ps -o etimes`). Only when no source knows (a `dormant` vibe) does the age count from when the daemon first saw the status.

Claude Code flags used (verified against 2.1.335):

- `--session-id <uuid>`: each `claude` vibe gets a fixed session id, kept in daemon state. When a transcript for it exists under `~/.claude/projects/` (or `$CLAUDE_CONFIG_DIR`), the next start uses `--resume <uuid>` instead, so a vibe continues its conversation after the session ends or the machine reboots. The prompt is only sent to a fresh session.
- `--name <vibetree>/<path>`: display name in the prompt box and `/resume` picker.
- `--settings <file-or-json>` and `--mcp-config`: hooks (M2) and the MCP server (M4), per session.

### 3.4 Summaries

- Triggered by `Stop` and `Notification` events, with a debounce per vibe (about 20 s). No polling.
- Input: the tail of the agent's transcript (path comes from the hook payload). For agents in containers, the daemon maps the container path to the host path through the `~/.claude` mount (see 3.8).
- Model: Haiku. Output: one line of status plus up to three bullets (done, doing, blocked on).
- Idle vibes cost nothing.
- Can be turned off per vibetree.

### 3.5 Orchestration through MCP

A `claude` vibe becomes an orchestrator by declaring what it controls:

```toml
[stem]
runner = "claude"
orchestrates = ["/"]                          # the whole tree

[[vibe]]
name = "router"
runner = "claude"
orchestrates = ["experts", "housekeeping"]    # only these subtrees
```

Such a vibe is started with `--mcp-config` for `vibetree mcp`, a stdio MCP server that forwards each tool call to the daemon as a request on the vibe's behalf (`Request::As`). The daemon checks it against the scope:

- Reading (the tree, screens) is allowed everywhere.
- Acting (start, stop, message, remove) only inside the declared subtrees, and never on the caller itself or the vibes above it, which would end its own session.
- Spawning only under a parent inside the scope.
- Never: force-removing unsaved work (only a person, from the TUI or CLI), adopting worktrees, stopping the daemon.

The scope is a guardrail, not a security boundary: an agent with a shell can run the `vibetree` CLI.

| Tool | Purpose |
|---|---|
| `list_vibes(scope?)` | The tree: runner, status and for how long, repository and branch, worktree tag, role description |
| `get_status(vibe, lines?)` | One vibe plus the latest lines of its screen (its answer, or its question) |
| `spawn_vibe(parent, name, repository?, branch?, base?, prompt?)` | Spawn from the nearest template (3.7) |
| `start_vibe(vibe)` / `stop_vibe(vibe)` | Start a runner; stop it, keeping the worktree |
| `send_message(vibe, text)` | Paste text and press Enter. Refused while the vibe starts or waits for a person |
| `wait_for_vibes(vibes, until?, timeout_seconds?)` | Block until any (or all) stop working: idle, needs input, exited. Replaces polling |
| `list_worktrees(repository?)` | Worktrees with their cleanup tags (3.8) |
| `remove_worktree(vibe)` | Remove a spawned vibe and its worktree; refused when work would be lost |

The read-only tools are pre-allowed (`--allowedTools`); the others go through the vibe's own permission mode. `get_summary` waits for summaries (v1); until then `get_status` returns the screen.

**Briefing.** On connect, the MCP server's `instructions` tell the agent who it is, what it may control, the roles below it with their descriptions and templates, the repositories, and how to work (list first, delegate with self-contained prompts, wait instead of polling, report vibes that need input to the person, never edit the config). It describes roles, not statuses, so it does not go stale. A `prompt_file` adds to it as the first message.

**Sending safely.** `send_message` pastes (bracketed, so several lines stay one message) and then presses Enter. It is refused while the vibe needs input: Enter would answer a permission prompt, or the folder trust dialog, whose default is "No, exit". It is refused while the vibe is still starting for the same reason. After sending, the daemon marks the vibe as running, so a waiting orchestrator does not see the old idle status before Claude's first hook arrives.

**Dialogs before the session starts.** A worker in a repository Claude Code has not been told to trust stops at the folder trust dialog, and no hook fires until someone answers. A `claude` vibe with no hook yet and a still screen for 15 s therefore shows as needs input. Trust covers a whole repository, worktrees included, so answering once per repository is enough.

**Sending without an orchestrator.** `vibetree send <vibe> "text"` (or the text on stdin) and the TUI's `m` make the same `Send` request without `As`, so they meet the same refusals. Like the other CLI commands they act for the person and are not scoped: the scope guards orchestrators' tool calls, and a shell could run `vibetree stop` anyway. A refusal exits with code 1. In a container no `vibetree.toml` is in reach (the workspace is the repository), so when none is found and `--file` is not given, `send` uses `VIBETREE_SOCKET`, the bridge socket the vibe was started with (3.8); there `vibetree` is the bridge copy in the Claude folder (`vibetree/bin/vibetree`), not on `PATH`. A found config always wins, so an agent testing with its own daemon never reaches the live one through the socket its vibe inherited.

Delegation is ordinary tool calls. Without an orchestrator, you do the same things from the TUI or CLI.

### 3.6 Messaging between vibes (placeholder)

Roles are largely defined by what they accept. Spawning alone does not cover "experts answer questions" or "housekeeping picks up handoffs". Planned primitives, not designed yet:

| Primitive | Shape | Typical receiver |
|---|---|---|
| `ask(vibe, question)` | Synchronous: waits for an answer | expert team |
| `handoff(vibe, task)` | Asynchronous: queued, picked up later | housekeeping team |
| `defer(task, until?)` | Parked until you release it, or until a time | your own queue, housekeeping |

To decide later, together with the orchestration hierarchy:

- How a role declares what it accepts (for example `accepts = ["ask"]`).
- Whether a receiver answers in a long-lived session or in a fresh spawned child per message (2.3 leans to the latter).
- Where queues live (daemon state) and how they show in the UI.
- How an answer gets back to an asker that is blocked inside a tool call.

### 3.7 Creating repos and vibes

**Repos** are declared in `vibetree.toml`. They change rarely and belong in version control.

- `vibetree init` scans the vibetree root for git repos and writes a first `vibetree.toml`.
- `vibetree repo add <path | git-url> [--name x]` clones the repo if given a URL, appends a `[[repository]]` entry (keeping comments and formatting) and prints the environment it detected. Key `A` in the TUI does the same.
- Agents do not edit the config. There is no MCP tool for adding repos.

**Declared vibes** are edited in `vibetree.toml`. The daemon reloads the file on change.

**Spawned vibes** are created at runtime and persisted in daemon state (`~/.local/state/vibetree/`), never in the config. After a restart or reboot they are still listed, `dormant` or `exited`, with their worktrees.

```
vibetree spawn <parent> <name> [--repo R] [--branch B] [--base REF] [--prompt TEXT | --prompt-file F]
   TUI:  s  → form: name, repo, branch, base, prompt
   MCP:  spawn_vibe(parent, name, repository?, branch?, base?, prompt?)
```

The parent's nearest template decides the runner and defaults. If the template has a worktree, the branch is chosen like this:

| Case | What happens |
|---|---|
| No `--branch` | New branch `<branch_prefix><name>` (default prefix `agent/`) from `origin/<default_branch>`, after a fetch |
| `--branch` is a new name | New branch from `--base` |
| `--branch` exists locally | Check out the existing branch in a new worktree |
| `--branch` exists only on the remote | Create a local branch that tracks the remote one |
| Branch already checked out elsewhere | Refuse with a clear error (git allows one worktree per branch) |

Without a prompt, a `claude` vibe starts interactively and waits for you. With one, the prompt is sent as the first message.

In the CLI, vibe paths are written like `work-force/layout-42`, and `/` is the stem. The name `shell` is reserved for companion shells.

`vibetree adopt <parent> <worktree-path>` turns an existing worktree into a spawned vibe, so work started by hand can join the tree.

### 3.8 Worktrees and containers

#### Environment resolution

Per repository, the first match wins:

1. Explicit config in `vibetree.toml` (`environment = "host"`, an image, or a specific devcontainer file). A compose service is accepted by the config but not run yet: describe it in a devcontainer.json (`dockerComposeFile`, `service`) instead.
2. The repo's `.devcontainer/devcontainer.json` (or `.devcontainer.json`), if one exists.
3. The host.

Devcontainers are driven with the `devcontainer` CLI (`devcontainer up`, `devcontainer exec`), so the repo's own lifecycle hooks, features and mounts keep working. An image environment gets a generated devcontainer.json (the image, the Claude folder mounted at `/vibetree/claude` with `CLAUDE_CONFIG_DIR` pointing there, and the configured devices) passed with `--override-config`.

- Default: **one container per repository**, shared by every vibe that runs in that repo. It is the container `devcontainer` itself picks for the repository (by its `devcontainer.local_folder` label), so VS Code and VibeTree share it.
- A template can opt its spawned vibes into their own container (`isolate = true`) when they need their own ports or services. Such a container carries only the label `vibetree.vibe=<vibe id>`, so VS Code never picks it, and it is removed with its vibe.
- Shared caches are named volumes (`vibetree-cache-<name>`) passed as `--mount`. Like every mount, they apply when a container is created, not to one that exists already.
- Firmware work: device passthrough (`/dev/ttyACM*`, USB probes) is configured per repository for image environments. A devcontainer declares its own devices in `runArgs`. Hardware attached to one machine is a main reason to run part of a tree on a remote host.

#### Running a vibe in a container

The daemon never waits for a container. A container vibe's pane runs `vibetree container-exec <plan>` on the host, where the plan (`ContainerPlan`) holds the workspace, the devcontainer config, labels, mounts, the vibe's directory and environment, and its command in host paths. In the pane, it:

1. runs `devcontainer up`, whose log stays visible in the pane (a first build can take minutes). A failing lifecycle command (`postCreateCommand`, `postAttachCommand`) is shown as a warning, since the container still runs;
2. reads the container's bind mounts (`docker inspect`) to map host paths to container paths, and refuses a container that does not mount the Claude folder;
3. checks that the bridge's `vibetree` runs in the container, and warns if it does not;
4. replaces itself with `devcontainer exec`, which applies `remoteUser` and `remoteEnv`, changes to the vibe's directory, and runs the command, or a login shell when there is none.

`devcontainer exec` gives the program a real terminal, follows tmux resizes and passes the exit status back, so an exited runner looks the same as on the host.

Where a vibe runs is decided once, when it starts. Its panes record it (`@vibetree_environment`), and everything about a running vibe goes by that record, not by the config: the container marker in the tree and in `list_vibes`, and whether the daemon opens the bridge socket after a restart. A vibe started on the host whose repository then moves to a container keeps running on the host, shown as such, until it restarts; the same holds the other way round. A vibe without a process shows where it would start now. Panes from versions before the record count as container panes when their start command is `vibetree container-exec`.

#### Worktrees

- A vibe with a worktree gets `git worktree add <repo>/.worktrees/<name> -b <branch>`, after which VibeTree rewrites the worktree's `.git` file to a relative path (`gitdir: ../../.git/worktrees/<name>`).
- **Worktrees live inside the repo directory**, so the devcontainer's normal workspace mount already contains them. No extra mounts are needed.
- `.worktrees/` is added to `.git/info/exclude`, not to `.gitignore`, so VibeTree never changes the repo's tracked files.
- Relative links matter. By default a worktree's `.git` file holds an absolute host path, and git inside the container then fails, because the repo is mounted somewhere else (`/workspaces/<repo>`). A relative link works on both sides. Not `git worktree add --relative-paths`, though: that also sets `extensions.relativeWorktrees` in the repository, and git before 2.48 (Ubuntu 24.04 ships 2.43) then refuses the **whole repository**, main checkout included. VibeTree used it until v1 and broke git in such devcontainers; the daemon now removes the extension on start and keeps those worktrees working. The repository's record of each worktree stays absolute, so `git worktree list` in a container shows host paths, which is harmless.
- Declared vibes run in the repo's main checkout unless they set `worktree = true`. Template vibes get a worktree unless the template sets `worktree = false`.

#### Shared `~/.claude`

Agents in containers use your host `~/.claude`, bind-mounted read-write. Login, credentials, settings, memory and transcripts are then shared with the host, which is how you work today.

A devcontainer must mount it itself (`"mounts": ["source=${localEnv:HOME}/.claude,target=/home/<user>/.claude,type=bind"]`, usually with `CLAUDE_CONFIG_DIR` in `remoteEnv`). VibeTree cannot add a mount to a container that exists, and an existing container is exactly the one it should share with VS Code.

**The bridge.** Hooks and the MCP server run inside the container and need `vibetree` and the daemon's socket. Both go into `~/.claude/vibetree/`, which the container already mounts, so no extra mount is needed:

- `bin/vibetree`: a copy of the host's `vibetree` (or `VIBETREE_CONTAINER_EXECUTABLE`), refreshed when it changes. A static musl build runs in any container; a glibc build runs where the container's C library is at least as new as the one it needs (today's build needs 2.39, which Ubuntu 24.04 has).
- `run/<vibetree>.sock`: a second listening socket of the daemon, opened when a container vibe first needs it and again on daemon start if any repository uses a container. It speaks the same protocol. The container user must have the host user's UID (`updateRemoteUserUID`, the default).

What else VibeTree does:

- `vibetree container-exec` rewrites the host Claude folder to its container path in the command and environment: hook commands, the MCP config and `VIBETREE_SOCKET` all point into the bridge.
- Hooks report container paths for transcripts. The daemon rebases them onto the host Claude folder from `projects/` on.
- Hooks and the MCP config are passed per session with CLI flags, never written to the shared `~/.claude/settings.json`, so sessions you start outside VibeTree are unaffected.

Caveat: transcripts of container sessions are stored under the container's working directory (for example `projects/-workspaces-orbit-web`), not the host path. That is harmless, but `claude --resume` sees them only from the same path.

#### Cleanup

Worktrees are never removed automatically. Each vibe with a worktree carries a tag:

| Tag | Meaning |
|---|---|
| `active` | Runner running or idle |
| `stopped` | Runner stopped, worktree kept |
| `merged` | Branch tip is in the default branch, and the branch has commits beyond the base it was created from (so a branch with no work yet is not "merged"). Pull request state is not checked yet |
| `dirty` | Uncommitted changes, or commits neither pushed nor merged |

The daemon computes tags at most every 15 s per vibe, since the UI asks every second.

Removal is manual: from the TUI (`X`, with confirmation), or by an orchestrating vibe through `remove_worktree`. A `dirty` worktree is refused unless `force` is set, and the TUI shows what would be lost. Removing the worktree of a spawned vibe also removes the vibe from the tree.

Shared containers are never removed by VibeTree. A vibe's own container (`isolate`) is removed together with the vibe.

### 3.9 Remote hosts

- Every host runs its own `vibetreed`. There is no central server.
- `vibetree connect <ssh-host>` runs `ssh <host> vibetree proxy`, a stdio bridge to the remote daemon socket. Authentication, VPN and keys come from SSH. No open ports, no custom auth.
- Attaching to a remote vibe runs `ssh -t <host> tmux attach -t <session>`. The companion shell comes along, because it lives in the same remote session.
- Later (federation): a local daemon mounts a remote daemon's subtree into its own tree, so one vibetree can have vibes on several hosts. Host-qualified vibe ids keep this possible.

### 3.10 Operating VibeTree, and developing it with itself

VibeTree is developed inside a vibetree, so the tool in use and the code being changed are kept apart.

**Releases.** `scripts/deploy` builds and tests `main` and installs it under `~/.local/lib/vibetree`:

```
releases/<commit>/vibetree, vibetreed, RELEASE   RELEASE: commit, date, subject
current  -> releases/<commit>
previous    the release before current
~/.local/bin/vibetree, vibetreed -> ~/.local/lib/vibetree/current/...
```

It flips `current` and restarts every running daemon (`vibetree daemon restart --all`). It never restarts the tmux server, the one restart that ends sessions. `scripts/rollback` makes `previous` current. Agents build in their worktrees, which have their own `target/`, so nothing they build is live until the operator deploys.

**Integration.** Each task is a branch off `main`. The stem orchestrator merges finished branches with `git merge --no-ff` once they merge cleanly and pass the checks on the merged result; a branch that conflicts merges `main` into itself first, rather than rebasing (CLAUDE.md, Git). The operator deploys.

**Release identification.** A release is named by its commit, recorded in `releases/<commit>/RELEASE`; there are no version numbers or changelog file. With one operator deploying from `main` the commit already says which code runs, and because every task is one merge commit, `git log --first-parent --oneline <old>..<new>` lists the tasks between two releases.

**Versions side by side.** Hooks run `<install>/current/vibetree`, so they use a new release at once, also in sessions started before it. Daemons use it after their restart; the TUI and the MCP servers of running orchestrators only after they restart. Three things are written by one release and read by others: the protocol between the CLI, TUI, MCP servers and daemon; `state.json`; and the `@vibetree_*` options on tmux panes, which outlive every daemon and are read by later releases and, after a rollback, by older ones. All three only add, with defaults or a fallback when something is missing, and a breaking protocol change bumps `PROTOCOL_VERSION` (rules in CLAUDE.md, Deploying). Nothing yet warns at runtime when the TUI and the daemon run different releases; that is a ledger item.

**The git guard.** The operator pushes, pulls and fetches; agents work locally. `vibetree hook` refuses `git push`, `pull`, `fetch` and `remote update` in every vibe, as a `PreToolUse` decision with the reason. `vibetree guard` does the same for any session that registers it (VibeTree's own `.claude/settings.json`). It splits the command the way a shell does, so `git -C repo push` is caught and a commit message that mentions "push" is not; Claude Code's permission patterns cannot tell those apart. It is a guardrail: a script can still push.

**Feedback.** Bugs, friction and ideas about VibeTree go to `~/.local/state/vibetree/feedback.jsonl`, one JSON record per line, only appended to. `vibetree feedback` reports, lists and resolves (a resolution is a record naming the report); orchestrators use the `report_feedback` MCP tool, which the daemon writes for them, also from inside containers. Reports carry the reporter, the release, the vibetree and the folder. The operator triages open reports into GitHub issues.

## 4. Configuration

One `vibetree.toml` per vibetree (can be checked into a meta repository). Vibes are a flat list: each names its `parent` by path, and a parent must be declared before its children. That keeps deep trees readable in TOML.

```toml
[vibetree]
name = "orbit"
root = "~/src/orbit"            # repository paths are relative to this

[summaries]
enabled = true
model = "claude-haiku-5-5"
debounce_seconds = 20

[caches]                        # name = mount point inside containers
cargo = "/usr/local/cargo/registry"
pnpm = "/root/.local/share/pnpm/store"

[companion_shell]               # default for claude vibes in a repo
location = "window"             # window | split | none
environment = "host"            # host | container

# --- Repos ---------------------------------------------------------------

[[repository]]
name = "orbit-web"
default_branch = "main"         # default: detected
# No environment: uses .devcontainer/ if present, otherwise the host.
caches = ["pnpm"]

[[repository]]
name = "orbit-firmware"
environment = { compose = "docker-compose.yml", service = "dev" }
devices = ["/dev/ttyACM0"]
caches = ["cargo"]
companion_shell = { location = "split" }

# --- Tree ----------------------------------------------------------------

[stem]                          # omit, or omit runner, for no orchestrator
runner = "claude"
prompt_file = "prompts/orchestrator.md"

[[vibe]]
name = "router"
runner = "claude"
arguments = ["--model", "claude-haiku-5-5"]
start = "always"                # always | on_demand (default)

[[vibe]]
name = "experts"                # no runner: a group

[[vibe]]
name = "web-expert"
parent = "experts"
runner = "claude"
repository = "orbit-web"
prompt_file = "prompts/web-expert.md"

[[vibe]]
name = "work-force"
description = "Agents working on tasks"
template = { runner = "claude", repositories = ["orbit-web", "orbit-firmware"], branch_prefix = "agent/" }

[[vibe]]
name = "fw-watch"
runner = "command"
command = "cargo watch -x check"
repository = "orbit-firmware"
start = "always"

[widgets]
right_rail = ["selected_vibe", "git", "system", "scratch"]
```

Vibe fields:

| Field | Meaning |
|---|---|
| `name` | Unique among its siblings |
| `parent` | Path of the parent (`experts`, `teams/web`). Default: the stem |
| `description` | Shown in the tree and given to orchestrators |
| `runner` | `claude`, `shell` or `command`. Omitted: a group |
| `command` | Required for `runner = "command"`, run with `sh -c` |
| `repository` | Repo to run in. Omitted: the vibetree root on the host |
| `worktree` | Run in an own worktree instead of the main checkout (default `false`) |
| `start` | `on_demand` (default) or `always` |
| `prompt` / `prompt_file` | First message to a `claude` runner |
| `arguments` | Extra command-line arguments for the runner |
| `companion_shell` | Override for this vibe |
| `orchestrates` | Subtrees a `claude` vibe may control through MCP (3.5); `"/"` is the whole tree |
| `template` | How spawned children are made: `runner`, `command`, `repository` or `repositories` (allowed set), `worktree` (default `true`), `branch_prefix` (default `agent/`), `isolate`, `prompt_file`, `arguments`, `companion_shell` |

Global user config (`~/.config/vibetree/config.toml`): keybindings, theme, known remote hosts, default Claude flags.

## 5. UI

Layout (from the Figma):

- **Left**: the open vibe, swapped in from its own session (3.2). In the popup the tree takes the left side and a preview of the selected vibe the right.
- **Middle**: the tree. Each vibe shows name, runner, status, repo and branch, environment (host or container) and a summary line. Dormant declared vibes are dimmed. Vibes with a worktree show the cleanup tag (`stopped`, `merged`, `dirty`) clearly. Vibes that need input sort to the top of their level, and their groups and the bottom bar show a badge.
- **Right rail**: widgets that follow the selection:
  - `selected_vibe`: summary, checklist, what it blocks and what blocks it.
  - `git`: the selected vibe's checkout or worktree (branch, ahead/behind, changed files).
  - `system`: host totals plus CPU and memory of the selected container.
  - `scratch`: a notes and todo file for the vibetree, readable by agents.

Keyboard first, mouse optional:

| Key | Action | |
|---|---|---|
| `j` / `k`, `g` / `G` | Move selection | M3 |
| `h` / `l` | Collapse / expand | later |
| `Enter` | Open the selected vibe (starts it if dormant or failed) | M3 |
| `p` | Pin: a live preview of the vibe stays in the side column | M3 |
| `n` | Next vibe that needs input | M3 |
| `s` | Spawn a vibe under the selected one (name, repository, prompt) | M3 |
| `S` | Start without opening | M3 |
| `m` | Send a line to the selected vibe, as `vibetree send` (3.5) | M3 |
| `t` | Open the companion shell (host) | M3 |
| `e` | Open a shell in the selected vibe's container | v1 |
| `x` | Stop the selected vibe | M3 |
| `X` | Remove a spawned vibe and its worktree (asks first; `F` forces past unsaved work) | M3 |
| `Ctrl+Shift+Left` / `Right` | Into the open vibe / back to the tree (tmux keys, no prefix) | M3 |
| `A` | Add a repo | later |

`p` changed meaning while building: with swap mode the left pane only changes on Enter, so "pin the left pane" had nothing to do. Pinning a vibe as a live widget is the useful version.

No clock widget. The terminal already shows the time.

## 6. Milestones

### v0: local tree

- [x] M0. Cargo workspace, core types (names, vibe ids, runners, statuses), config loading and validation of repos and the vibe tree (`vibetree config check`).
- [x] M1. Daemon: socket, state store, declared vibes from config, `spawn` and `adopt` from templates, the `claude`, `shell` and `command` runners in tmux, companion shells, git worktrees (relative paths, inside the repo), recovery after restart, `start = "always"` supervision, config reload, `vibetree init` and `vibetree repo add`. Container environments are resolved but not used yet: everything runs on the host until v1.
- [x] M2. `vibetree hook`: hook-driven statuses for `claude` vibes, with the time each status began; process status for other runners; `ls` with group summaries and colors.
- [x] M3. TUI: tree, capture-pane previews, pin, needs-input badges, worktree tags and manual removal. Both attach modes prototyped; swap chosen (3.2).
- [x] M4. MCP server (3.5) and a stem orchestrator: `orchestrates` scopes, `vibetree mcp`, the briefing, safe sending, `wait_for_vibes`.

### v1

- [x] Developing VibeTree with itself (3.10): releases with deploy and rollback, the git guard, the feedback ledger.
- [x] Containers: environment resolution, the devcontainer CLI, one container per repository, `isolate`, shared caches, devices for image environments, shared `~/.claude` with the bridge and the path map, companion shells in the container.
- [ ] Containers, rest: compose environments, the container shell on demand (`e`), `vibetree container ls` and removal from the TUI.
- [ ] Event-driven Haiku summaries.
- [ ] Widgets: git, system, selected vibe, scratch.
- [ ] Remote: `vibetree proxy` and `vibetree connect`.
- [ ] Messaging between vibes: `ask`, `handoff`, `defer` (3.6).

### Later

- Federation: remote subtrees inside one vibetree.
- A native PTY backend, only if tmux becomes a real limit.

## 7. Open questions

1. Orchestration hierarchy: is the orchestrator the stem's runner, or a vibe beside the router? How far down can vibes orchestrate? Decided together with 3.6.
2. Decided: swap-pane (3.2).
3. Declared vibes in a repo's main checkout share it with you. Fine for read-mostly roles such as experts. Roles that write should set `worktree = true`.
4. Container user and UID: devcontainers often run as `vscode` (UID 1000). If your host UID differs, files in the shared `~/.claude` and in worktrees get the wrong owner. Check `updateRemoteUserUID` on your devcontainers.
5. Devcontainers whose `postCreateCommand` already installs or configures Claude Code: VibeTree must not fight that setup.

Decided:

- Nomenclature: vibetree, stem, vibe, runner, declared and spawned vibes, templates (2.1).
- Roles start instances on demand. `start = "always"` is opt-in (2.3).
- Containers share the host `~/.claude` (3.8).
- Worktrees are removed manually only, with clear tags (3.8).
- `claude` vibes in a repo get a companion shell, on the host by default (3.2).
- Repos live in config, spawned vibes in daemon state (3.7).
- One daemon per vibetree, on its own tmux server (3.1, 3.2).
- `claude` vibes have fixed session ids and resume (3.3).
