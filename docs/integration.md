# Integrating parallel work on VibeTree

Status: proposal, 2026-12-03. Written by the merge-strategy coordinator after three
parallel branches (vibetree-send, status-age, container-marker) finished at the same
time. Once the operator agrees, the rules in "Recommendations" move into CLAUDE.md
(short form) and DESIGN.md 3.10 (the release part), and this note can go.

VibeTree has one operator and a handful of agents. The process below is meant to cost
almost nothing on a normal day and only to add steps where we actually got hurt.

## 1. What happened

All three branches forked from `main` at ad734b5 and were finished with three commits
each. Measured with `git merge-tree --write-tree`, read-only:

| Pair | Result |
|---|---|
| vibetree-send + status-age | clean; merged tree passes `cargo clippy --all-targets` |
| vibetree-send + container-marker | clean; merged tree passes `cargo clippy --all-targets` |
| status-age + container-marker | conflict in `vibetreed/src/tmux.rs` (6 hunks) and `vibetreed/src/daemon.rs` (1 hunk, the `pane()` test fixture) |

Any order of all three gives the same two conflicted files and nothing else.

`tests/daemon.rs`, which everyone expected to be the problem, merged cleanly: each
branch appended its tests at a different place. `DESIGN.md` also merged cleanly.

The real conflict is structural. `tmux.rs` reads pane state with one positional
`list-panes` format string, destructures it by position into `Pane`, and writes pane
options in one `tag_pane` call. Both bug fixes added a pane option
(`@vibetree_started` and `@vibetree_environment`), so both had to edit the same three
places:

- the `Pane` struct (status-age adds `started`, `dead_since`, `process`; container-marker
  adds `container`),
- the `FORMAT` string and its destructuring (both insert fields before `#{pane_id}`),
- `tag_pane` (status-age stamps `@vibetree_started`; container-marker adds a `container`
  parameter and sets `@vibetree_environment`).

Every hunk is "both sides added something": the resolution is the union. The only
trap is that the `FORMAT` fields and the destructuring must stay in the same order,
which the compiler does not check (everything is a `&str`); the restart tests in
`tests/daemon.rs` do. Estimated effort: 15 to 30 minutes for the agent that owns one
side, plus a full test run.

None of the three branches changes the wire protocol or `state.json`. container-marker
changes only the doc comment of `VibeNode.container` (its meaning, not its type).
Both tmux branches add pane options that older daemons ignore and newer daemons fall
back from when missing.

## 2. What the workers said

- **vibetree-send**: independent of the others; merge it first since it is the smallest
  and conflicts with nothing. Its CLI works against an old daemon. Would have
  preferred the shared `tmux.rs` pieces in one small refactor merged first, and small
  branches merged sooner. Does not think splitting files or a merge queue helps at
  this size.
- **status-age**: finished. Prefers container-marker first, then resolving on top of it
  itself, because its own side is purely additive and container-marker changes the
  `tag_pane` signature. Root cause: two fixes that each add a pane option, edited by
  hand in the same struct, format string and `tag_pane`. Best fix: read pane options
  by name from one table.
- **container-marker**: finished. Mild preference for status-age first, then resolving
  on top, but says the resolution is the same either way. Same root cause and same fix:
  one table of `@vibetree_*` options that builds both the format and the parse, and a
  `tag_pane` that takes any set of options. Notes that rebasing its branch needs the
  operator's approval while a merge commit does not. Splitting `tests/daemon.rs` would
  not have helped.

All three agree: the conflict came from a missing abstraction in one hot spot, not from
the branch model. None asked for a merge queue or file ownership.

## 3. Recommendations

### 3.1 Branch and integration model

- **One branch per task, off `main`, merged by the operator.** No change from today.
- **Merge when finished, not in batches.** A finished branch that merges cleanly into
  current `main` is merged the same day. The three branches here waited for each other
  only because they finished together; the longer finished work sits, the more it
  conflicts.
- **The branch owner resolves conflicts, by merging `main` into its branch.** When a
  branch no longer merges cleanly, the operator asks its agent to run
  `git merge main` in its own worktree (main is a local branch, so no fetch is
  needed), resolve, run the full checks, and report. The agent knows its own change
  best; the operator should never hand-resolve agent code.
- **Merge, not rebase, for integration.** Rebasing a finished branch rewrites history,
  which CLAUDE.md reserves for the operator, and re-runs each commit's resolution
  separately. A merge commit records one resolution, is allowed without approval, and
  keeps the tested commits. History on `main` stays readable because branches are short
  (three commits here). The operator merges into `main` with `git merge --no-ff` so each
  task stays one unit that `git revert -m 1` can undo. Rebasing remains fine for an agent
  tidying its own unpushed work before handoff.
- **Before handoff, the agent states the merge base and checks against `main`.** "Ready"
  means: `git merge-tree --write-tree main HEAD` is clean, and fmt, clippy and tests pass
  on that merged tree (or on the branch after `git merge main`). The handoff message
  names the files touched, any protocol, `state.json` or pane-option change, and what
  must restart after deploy.
- **No merge queue, no CI gate beyond `scripts/deploy`.** With one operator merging a few
  branches a day, the operator is the queue. `scripts/deploy` already builds and tests
  `main` before installing.

Diagram of the normal path:

```
agent: branch off main -> commits -> merge-tree vs main clean? -- no --> git merge main, resolve, test
                                              | yes                         |
                                              v                             v
                         handoff: files, compat notes, restart needs  <------
                                              |
operator: review -> git merge --no-ff into main -> (when wanted) scripts/deploy
```

### 3.2 Planning parallel tasks

Hot spots today, by how many recent tasks touched them: `vibetreed/src/tmux.rs`
(427 lines), `vibetreed/src/daemon.rs` (1931 lines), `vibetreed/tests/daemon.rs`
(771 lines, 30 tests), `DESIGN.md`.

- **Fix the cause in `tmux.rs` before the next pane-option task.** One small refactor,
  merged on its own: declare the `@vibetree_*` pane options and tmux variables a `Pane`
  reads in one table, build the `list-panes` format and the parse from it, and give
  `tag_pane` a list of `(option, value)` pairs. Adding a pane option then becomes one
  line in one place, and two branches that each add one stop conflicting. This is what
  all three workers proposed independently. It is worth doing first because both
  current fixes are the third and fourth pane options; there will be more.
- **Do not split `tests/daemon.rs` or `tmux.rs` now.** The test file merged cleanly
  because tests are appended in different places, and the measured `tmux.rs` conflict
  was about one shared structure, which splitting the file would not change.
  `daemon.rs` at nearly 2000 lines is the candidate for a split later, along its existing
  `daemon/` submodules, but only when a task needs it, not as a process measure.
- **Shared test fixtures stay helpers.** The one `daemon.rs` conflict was the `pane()`
  fixture that builds a `Pane` field by field. If `Pane` gets `Default` (or the fixture
  uses `..Default::default()`), adding a field no longer touches it.
- **The orchestrator checks for overlap before starting parallel workers.** For each
  task it names the files and structures it expects to change. If two tasks will both
  change the same struct, format, protocol type or `DESIGN.md` section, it either runs
  them one after another, or pulls the shared change into a first small task that is
  merged before the others start. It does not ban shared files: appending to
  `tests/daemon.rs` or `DESIGN.md` is fine.

### 3.3 Versions and release identification

Today a release is a commit hash in `releases/<commit>/RELEASE`, and `PROTOCOL_VERSION`
is 1. Recommendation: **keep commit hashes; no semantic version numbers and no
separate changelog file.**

- One operator deploys from `main` and nobody else installs VibeTree. A version number
  would answer "which code is this?", which the commit already answers, and would add a
  bump step to every deploy. The `--no-ff` merge commits on `main` already are the
  changelog: `git log --first-parent --oneline <old>..<new>` lists the tasks between two
  releases. `scripts/deploy` could print exactly that, which is cheap and useful.
- What is missing is not a number but **knowing when versions differ at runtime.** After
  a deploy, the daemon, the TUI, hooks and each orchestrator's MCP server can all run
  different releases (DESIGN.md 3.10). Today nothing checks: `DaemonInfo` carries
  `protocol_version`, but no client compares it. Small, additive fix: add the release
  (commit) to `DaemonInfo` with `#[serde(default)]`, and have the TUI show a short
  "daemon runs <commit>, this TUI <commit>: restart the TUI" note when they differ, and
  refuse with a clear message when `protocol_version` differs.
- **Compatibility rules, written down in one place.** CLAUDE.md covers the protocol and
  `state.json`. Both tmux branches here added a third persisted interface that is not
  mentioned: **tmux pane options** (`@vibetree_*`), which outlive daemons and are read
  by every release that runs later, and by older ones after a rollback. The rule should
  read:
  - Protocol, `state.json` and `@vibetree_*` pane options only add. A new field has a
    default; a new pane option is optional to the reader, and the reader falls back to
    the old behaviour when it is missing (both current branches already do this).
  - A breaking protocol change bumps `PROTOCOL_VERSION` and says in its commit what must
    restart.
  - Changing the meaning of an existing field without changing its type (as
    container-marker does with `VibeNode.container`) is allowed when old readers stay
    correct under the old meaning; the commit says so.
  - The handoff names which of these interfaces the branch touches.

### 3.4 Briefing parallel workers

An orchestrator that starts more than one worker on this repository includes in each
brief:

1. The task and the ledger id.
2. The files and structures it expects the task to touch, and which other workers are
   running and what they touch. Named overlaps get an explicit plan: "status-age also
   adds a pane option in `tmux.rs`; land after it and merge `main`", or "do the
   pane-option table first".
3. The handoff contract from 3.1: clean against `main`, checks passing on the merged tree,
   compatibility notes, restart needs.
4. That a finished worker stays available to merge `main` and resolve conflicts on its own
   branch when asked, rather than being closed as soon as it reports.

The orchestrator tells the operator when a branch is ready, in merge order, rather than
waiting to report all branches at once.

## 4. Merging the current three branches

Recommended order:

1. **agent/vibetree-send.** Smallest, independent, merges cleanly with both others, and
   its merged trees pass clippy. Nothing to restart beyond the TUI.
2. **agent/container-marker.** It merges cleanly onto `main` + vibetree-send.
3. **agent/status-age**, after its agent runs `git merge main` in its worktree, resolves
   `tmux.rs` and the `pane()` fixture as a union (all `Pane` fields; all format fields
   in one consistent order with the destructuring to match; `tag_pane` keeps the
   `container` parameter and sets `@vibetree_role`, `@vibetree_environment` and
   `@vibetree_started` in one chain), and reruns fmt, clippy and the full test suite.

Why container-marker before status-age, when each worker offered to go second: the
resolution is the same either way, so the tie-breaker is which side is easier to replay.
status-age's side of every hunk is purely additive (new fields, a new constant, a new
function, one extra option in `tag_pane`). container-marker's side changes the
`tag_pane` signature and its callers. Adding fields onto a changed signature is less
error-prone than re-threading a signature change through code that has grown, and
status-age is the one that offered to resolve on top. Using a merge commit keeps this
within what agents may do without approval.

Deploy: all three can go out in one deploy after step 3, or after each step. None needs a
tmux server restart; the daemon restart that `scripts/deploy` does is enough, and the TUI
should be restarted for vibetree-send's `m` key. After deploy, panes created by older
releases fall back as described: container-marker matches `vibetree container-exec` in
the start command, and status-age fills `@vibetree_started` once from `ps`.

After the three are merged, the pane-option table refactor (3.2) is the next task, before
any further work that adds a pane option.
