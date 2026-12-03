# VibeTree

A terminal-based orchestrator for Claude Code agents: one tree of agents, shells and commands across repositories, git worktrees and devcontainers, hosted in tmux, on local or remote machines.

- Design: [DESIGN.md](DESIGN.md)
- Example config: [vibetree.example.toml](vibetree.example.toml)
- Raw ideas: [IDEAS.md](IDEAS.md)

## Status

v0 in progress: config, daemon, CLI, hook-driven statuses and the TUI work (M0 to M3). The MCP server (M4) is next. Containers are not used yet: everything runs on the host.

## Build

```sh
cargo build --release   # target/release/vibetree and vibetreed; keep them in the same directory
cargo test              # needs tmux and git
```

## Use

```sh
cd ~/src/orbit                  # a directory with git repositories
vibetree init                   # writes vibetree.toml with a work-force template
vibetree config check           # validates it and prints the tree
vibetree                        # opens the UI (tmux session vtui-<vibetree>)

vibetree spawn work-force layout-42 --repo orbit-web --prompt "Fix the layout"
vibetree ls                     # the tree with statuses
vibetree attach work-force/layout-42
vibetree stop work-force/layout-42
vibetree remove work-force/layout-42     # refuses unsaved work without --force

vibetree repo add ../orbit-api          # or a git URL, cloned into the root
vibetree adopt work-force ./orbit-web/.worktrees/manual
vibetree daemon status
```

Vibe paths look like `experts/web-expert`; `/` is the stem. The daemon starts on first use and keeps running in the background; vibe sessions live on VibeTree's own tmux server (`tmux -L vibetree ls`) and survive daemon restarts.

### The UI

| Key | Action |
|---|---|
| `j` `k` `g` `G` | Move |
| `Enter` | Open the selected vibe, starting it first if needed |
| `t` | Open its companion shell |
| `n` | Next vibe that needs input |
| `m` | Type a line into the selected vibe |
| `s` | Spawn a vibe under the selected one |
| `S` / `x` | Start / stop |
| `X` | Remove a spawned vibe and its worktree (asks first) |
| `p` | Pin: keep a live preview of the vibe in the side column |
| `a` | Switch attach mode |
| `Ctrl-L` | Redraw the whole screen |
| `q` | Quit (vibes keep running) |

Two attach modes, both prototypes (see DESIGN.md 3.2):

- **swap** (default inside tmux): the vibe's pane moves into a slot left of the tree. Switch panes with your usual tmux keys.
- **switch**: the terminal switches to the vibe's own session. `vibetree ui --attach switch` starts in it.

One rule in both modes: **`Enter` goes into a vibe, `prefix t` comes back to the tree.** In swap mode, `Ctrl+Left` and `Ctrl+Right` also move between the vibe and the tree without a prefix, which matters when VibeTree's tmux runs inside your own tmux with the same prefix (the outer one takes `prefix t`). They pass through everywhere else, so word jumps keep working, except `Ctrl+Right` inside a vibe shown in the UI. The UI always says where your keys go: the tree's header line, a yellow `KEYS GO HERE` on the focused pane's title in the UI window, and a dimmed tree when it does not have the keys. Vibe sessions show `prefix t: tree` in their status line. `prefix T` opens the tree as a popup from any vibe session. The status line shows how many vibes need input. On VibeTree's server these replace tmux's defaults for those keys (clock mode and pane title).

For isolated experiments, set `VIBETREE_RUNTIME_DIR`, `VIBETREE_STATE_DIR` and `VIBETREE_TMUX_SOCKET`.
