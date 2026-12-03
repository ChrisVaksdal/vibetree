# VibeTree: Design

Status: draft, 2026-12-03

## 1. Purpose

VibeTree is a terminal tool for one developer who runs many Claude Code agents across several repositories. Each agent works on its own git worktree, optionally inside a container. They may run on the local machine or on remote VMs.

The loop it is built around:

1. See which agents need attention (blocked, waiting for input, finished, failing).
2. Attach to one, act, detach.
3. Spawn new work into a repo or a task, by hand or through an orchestrating agent.

Anything that does not serve that loop is out of scope until it does.

### Non-goals

- Multi-user or team use. Single user, own machines, own SSH keys.
- Replacing tmux. tmux hosts every PTY.
- Replacing Claude Code's UI. Agents are the real interactive `claude` CLI.
- Mandatory LLM orchestration. The root orchestrator is optional.

## 2. Concepts

| Concept | Description |
|---|---|
| Host | A machine running `vibetreed`. Local, or a VM reached over SSH or VPN. |
| Workspace | A named set of repositories plus config, defined in `vibetree.toml`. |
| Agent | One `claude` process in one tmux session. It has a kind, a parent, a working directory and a status. |
| Agent kind | `orchestrator` (root, optional), `repository` (one per repo), `task` (one per worktree/branch). |
| Environment | Where an agent runs: `host` (plain process) or `container` (devcontainer or compose service). |
| Event | A status change reported by a Claude Code hook in an agent. |

Tree shape:

```
workspace
 └─ orchestrator        (optional)
     ├─ repository: orbit-web
     │   ├─ task #42 layout-agent    worktree agent/layout-42
     │   └─ task #43 test-agent      worktree agent/tests-43
     └─ repository: orbit-api
```

Agent ids are globally unique and include the host: `<host>/<workspace>/<agent>`. That makes remote tree branches possible later without changing the protocol.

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
- `vibetreed`: daemon. Owns state, tmux, worktrees, containers, MCP server, summarizer.
- `vibetree`: single binary for the TUI (`vibetree`), the CLI (`vibetree spawn`, `vibetree ls`, and so on), the hook entry point (`vibetree hook <event>`) and the remote bridge (`vibetree proxy`).

Libraries: `ratatui` + `crossterm` (TUI), `tokio` (async), `serde` + `toml` (config), `rmcp` or similar for the MCP server (to be evaluated).

### 3.2 tmux layout

- Each agent runs in its own detached tmux session named `vt-<workspace>-<agent>`. Sessions survive daemon restarts, closed terminals and dropped SSH connections.
- Each agent session also has a **companion shell**: a plain shell in the agent's worktree.
  - Placement is configurable: `window` (a second tab in the agent session, the default), `split` (beside the agent) or `none`.
  - By default it runs **on the host**, even when the agent runs in a container. That is where git credentials, SSH keys and tools that devcontainers often lack are available.
  - A container shell in the same worktree opens on demand (key `e`). It is a separate window, created on first use.
- The UI runs in a tmux session `vt-ui-<workspace>`. The right side runs the ratatui app (tree and widgets).
- Previews in the tree come from `tmux capture-pane -p`, refreshed on events and on a slow timer.
- The tmux status bar of the UI session is the bottom bar (windows: agents, editor, notes).

#### Attaching: two candidates, both prototyped in M3

**A. swap-pane.** The agent's pane is swapped into the left slot of the UI window, and the previous one is swapped back.

| Pros | Cons |
|---|---|
| Tree and agent are visible together, as in the Figma | Panes physically move between sessions. A crash mid-swap leaves panes in the wrong session, so recovery logic is needed |
| The left pane is the real PTY, not a mirror | Every swap resizes the pane, so the Claude UI reflows and redraws |
| One screen, no context switch | Moves one pane only. A companion shell in a `split` does not come along, and tabs do not exist in the left slot |
| | Breaks the "each agent owns its session" model that makes recovery simple |

**B. switch-client.** Attaching switches the tmux client to the agent's own session. A key returns to the UI session.

| Pros | Cons |
|---|---|
| Nothing moves. Very robust, trivial recovery | The tree is not visible while attached |
| The agent session keeps its own layout, so the companion shell works as a tab or a split | Feels like separate screens, not one workspace |
| Same mechanism for remote agents (`ssh -t host tmux attach`) | Needs another way to notice other agents while attached |
| No resize churn: each session keeps its size | |

B's main con is mitigated by:

- a status line in every agent session showing a needs-input count and the next agent (`n` jumps there), and
- the tree as a `tmux display-popup` overlay on a hotkey, usable from any agent session.

Current lean: B, because the companion shell and remote attach both fit it without extra work. M3 decides with both prototypes in hand.

### 3.3 Status from hooks

Every agent is started with generated Claude Code settings that install hooks, plus environment variables:

- `VIBETREE_AGENT_ID`
- `VIBETREE_SOCKET` (bind-mounted into containers)

Each hook runs `vibetree hook <event>`, which reads the hook JSON from stdin and forwards it to the daemon.

| Hook | Status |
|---|---|
| `UserPromptSubmit`, `PreToolUse` | running |
| `Notification` (permission or input) | needs input |
| `Stop` | idle (turn finished) |
| `SubagentStop` | updates child counts and summary |
| tmux session gone | exited |

The hook must never block or fail the agent. If the daemon is unreachable it exits 0 at once.

To verify: the exact CLI flags for injecting settings and MCP config per session (`--settings`, `--mcp-config`).

### 3.4 Summaries

- Triggered by `Stop` and `Notification` events, with a debounce per agent (about 20 s). No polling.
- Input: the tail of the agent's transcript (path comes from the hook payload). For agents in containers, the daemon maps the container path to the host path through the `~/.claude` mount (see 3.6).
- Model: Haiku. Output: one line of status plus up to three bullets (done, doing, blocked on).
- Idle agents cost nothing.
- Can be turned off per workspace.

### 3.5 Orchestration through MCP

The daemon exposes an MCP server. Any agent can be given it: the root orchestrator, a repository agent, or none.

| Tool | Purpose |
|---|---|
| `spawn_agent(repository, task, branch?, prompt)` | Create a worktree and start a task agent |
| `list_agents(scope?)` | Tree with statuses |
| `get_status(agent)` / `get_summary(agent)` | State and the latest summary |
| `send_message(agent, text)` | Send input to an agent (`tmux send-keys`) |
| `stop_agent(agent)` | Stop the agent. The worktree stays |
| `list_worktrees(repository?)` | Worktrees with their cleanup tags (see 3.6) |
| `remove_worktree(agent, force?)` | Remove a stopped agent's worktree and, if it is merged, its branch |

Delegation is ordinary tool calls. Without an orchestrator, you do the same things from the TUI or CLI.

### 3.6 Worktrees and containers

#### Environment resolution

Per repository, the first match wins:

1. Explicit config in `vibetree.toml` (`environment = "host"`, a compose service, an image, or a specific devcontainer file).
2. The repo's `.devcontainer/devcontainer.json` (or `.devcontainer.json`), if one exists.
3. The host.

Devcontainers are driven with the `devcontainer` CLI (`devcontainer up`, `devcontainer exec`), so the repo's own lifecycle hooks, features and mounts keep working.

- Default: **one container per repository**, shared by the repository agent and all its task agents.
- A task can opt into its own container (`isolate = true`) when it needs its own ports or services.
- Shared caches are named volumes mounted into every container (npm/pnpm, cargo, pip, ccache, ...).
- Firmware work: device passthrough (`/dev/ttyACM*`, USB probes) is configured per repository. Hardware attached to one machine is a main reason to run part of a tree on a remote host.

#### Worktrees

- Each task agent gets `git worktree add --relative-paths <repo>/.worktrees/<task> -b <branch>`.
- **Worktrees live inside the repo directory**, so the devcontainer's normal workspace mount already contains them. No extra mounts are needed.
- `.worktrees/` is added to `.git/info/exclude`, not to `.gitignore`, so VibeTree never changes the repo's tracked files.
- `--relative-paths` (git 2.48 or newer) matters. By default a worktree's `.git` file holds an absolute host path, and git inside the container then fails because the repo is mounted somewhere else (`/workspaces/<repo>`). Relative paths work on both sides. Fallback for older git: mount the repo at the same absolute path in the container.

#### Shared `~/.claude`

Agents in containers use your host `~/.claude`, bind-mounted read-write. Login, credentials, settings, memory and transcripts are then shared with the host, which is how you work today.

What VibeTree adds:

- The mount itself, if the devcontainer does not already have it. The target path is the container user's home (`/home/vscode/.claude`, `/root/.claude`, ...), plus `~/.claude.json` if it exists.
- A path map from container to host, so the daemon can read the transcript paths that hooks report.
- The `vibetree` binary (static musl build) and the daemon socket directory, both bind-mounted, so hooks work in the container.
- Hooks and the MCP config are passed per session with CLI flags, never written to the shared `~/.claude/settings.json`, so sessions you start outside VibeTree are unaffected.

Caveat: transcripts of container sessions are stored under the container's working directory (for example `projects/-workspaces-orbit-web`), not the host path. That is harmless, but `claude --resume` sees them only from the same path.

#### Cleanup

Worktrees are never removed automatically. Each worktree node in the tree carries a tag:

| Tag | Meaning |
|---|---|
| `active` | Agent running or idle |
| `stopped` | Agent stopped, worktree kept |
| `merged` | Branch merged into the default branch (`git branch --merged`, or the upstream pull request merged) |
| `dirty` | Uncommitted or unpushed changes |

Removal is manual: from the TUI (`X`, with confirmation), or by an orchestrator or sub-orchestrator through `remove_worktree`. A `dirty` worktree is refused unless `force` is set, and the TUI shows what would be lost.

Containers come in v1. v0 runs agents on the host.

### 3.7 Remote hosts

- Every host runs its own `vibetreed`. There is no central server.
- `vibetree connect <ssh-host>` runs `ssh <host> vibetree proxy`, a stdio bridge to the remote daemon socket. Authentication, VPN and keys come from SSH. No open ports, no custom auth.
- Attaching to a remote agent runs `ssh -t <host> tmux attach -t <session>`. The companion shell comes along, because it lives in the same remote session.
- Later (federation): a local daemon mounts a remote daemon's subtree into its own tree, so one workspace can have branches on several hosts. Host-qualified agent ids keep this possible.

## 4. Configuration

Per workspace, in `vibetree.toml` (can be checked into a meta repository):

```toml
[workspace]
name = "orbit"
root = "~/src/orbit"

[orchestrator]
enabled = true
prompt_file = "prompts/orchestrator.md"

[summaries]
enabled = true
model = "claude-haiku-5-5"
debounce_seconds = 20

[caches]
cargo = "/usr/local/cargo/registry"
pnpm = "/root/.local/share/pnpm/store"

[companion_shell]
location = "window"                # window | split | none
environment = "host"               # host | container

[[repository]]
name = "orbit-web"
path = "orbit-web"
default_branch = "main"
# No environment set: uses .devcontainer/ if present, otherwise the host.
caches = ["pnpm"]

[[repository]]
name = "orbit-firmware"
path = "orbit-firmware"
environment = { compose = "docker-compose.yml", service = "dev" }
devices = ["/dev/ttyACM0"]
caches = ["cargo"]
companion_shell = { location = "split" }   # per-repository override

[[repository]]
name = "orbit-tools"
path = "orbit-tools"
environment = "host"               # ignore the repo's devcontainer

[widgets]
right_rail = ["system", "git", "selected_task", "scratch"]
```

Global user config (`~/.config/vibetree/config.toml`): keybindings, theme, known remote hosts, default Claude flags.

## 5. UI

Layout (from the Figma):

- **Left**: the focused terminal. Defaults to the orchestrator, or the first repository agent. (With attach mode B, see 3.2, this is the preview, and attaching switches to the agent's session.)
- **Middle**: the agent tree. Each node shows name, kind, status, branch, environment (host or container) and a summary line. Task nodes also show the worktree cleanup tag (`stopped`, `merged`, `dirty`) clearly, so finished work is easy to spot. Agents that need input sort to the top of their level and raise a badge in the bottom bar.
- **Right rail**: widgets that follow the selection:
  - `selected_task`: summary, checklist, what it blocks and what blocks it.
  - `git`: the selected agent's worktree (branch, ahead/behind, changed files).
  - `system`: host totals plus CPU and memory of the selected container.
  - `scratch`: a notes and todo file for the workspace, readable by agents.

Keyboard first, mouse optional:

| Key | Action |
|---|---|
| `j` / `k` | Move selection (previews the selected agent) |
| `Enter` | Attach the selected agent in the left pane |
| `p` | Pin the left pane (selection stops changing it) |
| `n` | Next agent that needs input |
| `s` | Spawn a task under the selected repository |
| `m` | Send a message to the selected agent |
| `t` | Open the selected agent's companion shell (host) |
| `e` | Open a shell in the selected agent's container |
| `x` | Stop the selected agent |
| `X` | Remove the selected worktree (asks first, refuses `dirty` without force) |
| `Home` | Back to the orchestrator |

No clock widget. The terminal already shows the time.

## 6. Milestones

### v0: local tree

- [ ] M0. Cargo workspace, core types, config loading, `vibetree.toml` validation.
- [ ] M1. Daemon: socket, state store, spawn and stop agents in tmux with companion shells, git worktrees (relative paths, inside the repo), recovery of existing `vt-*` sessions after restart.
- [ ] M2. `vibetree hook` and event bus: hook-driven statuses.
- [ ] M3. TUI: tree, capture-pane previews, pin, needs-input badge, worktree tags and manual removal. Prototype both attach modes (swap-pane and switch-client plus popup tree), then pick one and record why.
- [ ] M4. MCP server and the optional orchestrator, including `list_worktrees` and `remove_worktree`.

### v1

- [ ] Containers: environment resolution, the devcontainer CLI, one container per repository, `isolate`, shared caches, device passthrough, shared `~/.claude` with the path map, container shell (`e`).
- [ ] Event-driven Haiku summaries.
- [ ] Widgets: git, system, selected task, scratch.
- [ ] Remote: `vibetree proxy` and `vibetree connect`.

### Later

- Federation: remote subtrees inside one workspace tree.
- A native PTY backend, only if tmux becomes a real limit.

## 7. Open questions

1. Attach mode: swap-pane or switch-client (see 3.2). M3 decides.
2. Container user and UID: devcontainers often run as `vscode` (UID 1000). If your host UID differs, files in the shared `~/.claude` and in worktrees get the wrong owner. Check `updateRemoteUserUID` on your devcontainers.
3. Devcontainers whose `postCreateCommand` already installs or configures Claude Code: VibeTree must not fight that setup.

Decided:

- Containers share the host `~/.claude` (3.6).
- Worktrees are removed manually only, with clear tags (3.6).
- Every agent session has a companion shell, on the host by default (3.2).
