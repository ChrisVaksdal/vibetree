# VibeTree

A terminal-based orchestrator for Claude Code agents: one tree of agents, shells and commands across repositories, git worktrees and devcontainers, hosted in tmux, on local or remote machines.

- Design: [DESIGN.md](DESIGN.md)
- Example config: [vibetree.example.toml](vibetree.example.toml)
- Raw ideas: [IDEAS.md](IDEAS.md)

## Status

v0 in progress: config, daemon and CLI work (M0, M1). Hook-driven statuses (M2), the TUI (M3) and the MCP server (M4) are next. Containers are not used yet: everything runs on the host.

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

For isolated experiments, set `VIBETREE_RUNTIME_DIR`, `VIBETREE_STATE_DIR` and `VIBETREE_TMUX_SOCKET`.
