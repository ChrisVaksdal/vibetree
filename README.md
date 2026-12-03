# VibeTree

A terminal-based orchestrator for Claude Code agents: one tree of agents, shells and commands across repositories, git worktrees and devcontainers, hosted in tmux, on local or remote machines.

- Design: [DESIGN.md](DESIGN.md)
- Example config: [vibetree.example.toml](vibetree.example.toml)
- Raw ideas: [IDEAS.md](IDEAS.md)

## Status

v0 is complete: config, daemon, CLI, hook-driven statuses, the TUI and orchestration through MCP (M0 to M4). v1 has started with containers: a repository with a devcontainer runs its vibes in it (DESIGN.md 3.8).

Containers need the `devcontainer` CLI (`npm install -g @devcontainers/cli`), and the devcontainer must mount `~/.claude`. Set `environment = "host"` on a repository to keep its vibes on the host.

## Build and install

```sh
cargo build             # development build in target/
cargo test              # needs tmux and git
scripts/deploy          # from main: build, test, install as the current release, restart daemons
scripts/rollback        # back to the previous release
```

Releases live in `~/.local/lib/vibetree`, with `vibetree` and `vibetreed` linked from `~/.local/bin` (DESIGN.md 3.10). Working on VibeTree: see CLAUDE.md.

## Feedback

```sh
vibetree feedback -k bug "what happened"   # kinds: bug, friction (default), idea
vibetree feedback --list
vibetree feedback --resolve <id> "issue #3"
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
vibetree send work-force/layout-42 "rebase on main"   # or pipe the text in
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
| `m` | Send a line to the selected vibe (refused while it waits for you) |
| `s` | Spawn a vibe under the selected one |
| `S` / `x` | Start / stop |
| `X` | Remove a spawned vibe and its worktree (asks first) |
| `p` | Pin: keep a live preview of the vibe in the side column |
| `Ctrl+Shift+Left` / `Right` | Into the open vibe / back to the tree |
| `Ctrl-L` | Redraw the whole screen |
| `q` | Quit (vibes keep running) |

`Enter` opens a vibe on the left, next to the tree, and your keys go to it. `Ctrl+Shift+Right` brings them back to the tree, `Ctrl+Shift+Left` goes into the open vibe again. These need no prefix and do nothing outside the UI window, so `Ctrl+arrows` keep jumping by word in Claude and the shell. The UI always says where your keys go: the tree's header line, a yellow `KEYS GO HERE` on the focused pane's title, and a dimmed tree when it does not have them.

From a vibe's own session, `prefix t` goes to the UI and `prefix T` opens the tree as a popup; the status line shows how many vibes need input. On VibeTree's server these replace tmux's defaults for those keys (clock mode and pane title). If you run VibeTree inside your own tmux with the same prefix, the outer tmux takes them; run it in its own terminal instead (see below).

### An orchestrator

Give a `claude` vibe MCP tools to spawn, steer and wait for other vibes:

```toml
[stem]
runner = "claude"
orchestrates = ["/"]       # or only some subtrees, such as ["work-force"]
```

Start it (`Enter` on the stem in the UI, or `vibetree start /`) and talk to it. It learns the tree, the roles and their templates from the MCP server, delegates with `spawn_vibe`, and waits with `wait_for_vibes`. It cannot force-remove unsaved work or answer a vibe's permission prompts; those stay with you, and the needs-input badge shows them. See DESIGN.md 3.5.

### Desktop launcher (kitty)

`~/.local/share/applications/vibetree.desktop` opens the UI in its own kitty window. kitty uses `Ctrl+Shift+Left/Right` for tabs, so the launcher unmaps them for that window only:

```ini
[Desktop Entry]
Type=Application
Name=VibeTree
Comment=Claude Code agents in a tree
Exec=kitty --class vibetree --title VibeTree --directory /path/to/vibetree-root -o "map ctrl+shift+left" -o "map ctrl+shift+right" /home/you/.local/bin/vibetree
Icon=utilities-terminal
Terminal=false
Categories=Development;
```

Closing the window leaves the UI session and every vibe running; the next launch picks them up.

For isolated experiments, set `VIBETREE_RUNTIME_DIR`, `VIBETREE_STATE_DIR` and `VIBETREE_TMUX_SOCKET`.
