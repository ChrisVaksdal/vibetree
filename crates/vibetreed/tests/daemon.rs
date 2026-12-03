//! Integration tests against real tmux and git, each on its own tmux server
//! and in its own temporary directory. Runners are `command` and `shell`
//! only, so no Claude session is ever started.

use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use vibetree_core::locations::Locations;
use vibetree_core::protocol::{Origin, SpawnRequest, VibeNode};
use vibetree_core::{Name, VibePath, VibeStatus};
use vibetreed::daemon::Daemon;
use vibetreed::tmux::Tmux;

struct Fixture {
    directory: TempDir,
    locations: Locations,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.locations.tmux_socket, "kill-server"])
            .output();
    }
}

fn git(directory: &Path, arguments: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {arguments:?}");
}

const CONFIG: &str = r#"
[vibetree]
name = "test"
root = "."

[[repository]]
name = "web"

[[vibe]]
name = "work-force"
template = { runner = "command", command = "echo working; exec sleep 600", repositories = ["web"] }

[[vibe]]
name = "watchers"
template = { runner = "command", command = "exit 0", worktree = false }

[[vibe]]
name = "failing"
runner = "command"
command = "exit 7"

[[vibe]]
name = "console"
runner = "shell"
repository = "web"

[[vibe]]
name = "agent"
runner = "claude"
"#;

fn fixture(name: &str) -> Fixture {
    fixture_with(name, CONFIG)
}

fn fixture_with(name: &str, config: &str) -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("web");
    std::fs::create_dir(&repository).unwrap();
    git(&repository, &["init", "-q", "-b", "main"]);
    git(
        &repository,
        &["commit", "-q", "--allow-empty", "-m", "init"],
    );
    std::fs::write(directory.path().join("vibetree.toml"), config).unwrap();
    let locations = Locations {
        runtime: directory.path().join("run"),
        state: directory.path().join("state"),
        tmux_socket: format!("vt-test-{name}-{}", std::process::id()),
    };
    Fixture {
        directory,
        locations,
    }
}

impl Fixture {
    fn root(&self) -> PathBuf {
        self.directory.path().canonicalize().unwrap()
    }

    fn open(&self) -> Daemon {
        Daemon::open(
            &self.directory.path().join("vibetree.toml"),
            &self.locations,
            Name::new("testhost").unwrap(),
        )
        .unwrap()
    }
}

fn path(value: &str) -> VibePath {
    value.parse().unwrap()
}

fn spawn_request(parent: &str, name: &str) -> SpawnRequest {
    SpawnRequest {
        parent: path(parent),
        name: Name::new(name).unwrap(),
        repository: None,
        branch: None,
        base: None,
        prompt: None,
    }
}

async fn find(daemon: &Daemon, vibe: &str) -> VibeNode {
    daemon
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|node| node.path == path(vibe))
        .unwrap_or_else(|| panic!("{vibe} not listed"))
}

/// Waits until a short-lived command has exited.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

#[tokio::test]
async fn lists_declared_tree_in_order() {
    let fixture = fixture("list");
    let daemon = fixture.open();
    let paths: Vec<String> = daemon
        .list()
        .await
        .unwrap()
        .iter()
        .map(|node| node.path.to_string())
        .collect();
    assert_eq!(
        paths,
        ["", "work-force", "watchers", "failing", "console", "agent"]
    );
    let failing = find(&daemon, "failing").await;
    assert_eq!(failing.status, Some(VibeStatus::Dormant));
    assert_eq!(find(&daemon, "work-force").await.status, None);
}

#[tokio::test]
async fn spawns_into_a_worktree_and_removes_it() {
    let fixture = fixture("spawn");
    let mut daemon = fixture.open();

    let node = daemon
        .spawn(spawn_request("work-force", "layout-42"))
        .await
        .unwrap();
    assert_eq!(node.origin, Origin::Spawned);
    assert_eq!(node.status, Some(VibeStatus::Running));
    let worktree = node.worktree.clone().unwrap();
    assert_eq!(worktree.branch, "agent/layout-42");
    assert_eq!(
        worktree.path,
        fixture.root().join("web/.worktrees/layout-42")
    );
    assert!(worktree.path.join(".git").is_file());

    // The worktree uses relative paths and is excluded, not ignored.
    let git_file = std::fs::read_to_string(worktree.path.join(".git")).unwrap();
    assert!(!git_file.contains(&fixture.root().to_string_lossy().to_string()));
    let exclude = std::fs::read_to_string(fixture.root().join("web/.git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|line| line == "/.worktrees/"));
    assert!(!fixture.root().join("web/.gitignore").exists());

    // Duplicate names and the reserved companion name are refused.
    assert!(
        daemon
            .spawn(spawn_request("work-force", "layout-42"))
            .await
            .is_err()
    );
    assert!(
        daemon
            .spawn(spawn_request("work-force", "shell"))
            .await
            .is_err()
    );

    let note = daemon
        .remove(&path("work-force/layout-42"), false)
        .await
        .unwrap();
    assert!(
        note.contains("deleted merged branch agent/layout-42"),
        "{note}"
    );
    assert!(!worktree.path.exists());
    assert!(
        daemon
            .list()
            .await
            .unwrap()
            .iter()
            .all(|node| node.path != path("work-force/layout-42"))
    );
}

#[tokio::test]
async fn refuses_to_remove_unsaved_work_without_force() {
    let fixture = fixture("dirty");
    let mut daemon = fixture.open();
    let node = daemon
        .spawn(spawn_request("work-force", "wip"))
        .await
        .unwrap();
    let worktree = node.worktree.unwrap().path;
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", "wip"]);
    std::fs::write(worktree.join("notes.txt"), "draft").unwrap();

    let error = daemon
        .remove(&path("work-force/wip"), false)
        .await
        .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("1 uncommitted change(s)"), "{message}");
    assert!(
        message.contains("1 commit(s) neither pushed nor merged"),
        "{message}"
    );
    assert!(worktree.exists());

    let note = daemon.remove(&path("work-force/wip"), true).await.unwrap();
    assert!(note.contains("kept branch agent/wip"), "{note}");
    assert!(!worktree.exists());
}

#[tokio::test]
async fn reports_exit_codes_and_holds_stopped_vibes() {
    let fixture = fixture("exit");
    let mut daemon = fixture.open();
    daemon.start(&path("failing")).await.unwrap();
    settle().await;
    assert_eq!(
        find(&daemon, "failing").await.status,
        Some(VibeStatus::Exited { code: Some(7) })
    );

    daemon.stop(&path("failing")).await.unwrap();
    assert_eq!(
        find(&daemon, "failing").await.status,
        Some(VibeStatus::Dormant)
    );
    assert!(
        daemon.start(&path("work-force")).await.is_err(),
        "groups have nothing to run"
    );
}

#[tokio::test]
async fn spawns_without_worktree_and_lists_last_pane() {
    let fixture = fixture("noworktree");
    let mut daemon = fixture.open();
    let node = daemon
        .spawn(spawn_request("watchers", "once"))
        .await
        .unwrap();
    assert!(node.worktree.is_none());
    assert_eq!(node.directory.unwrap(), fixture.root());
    settle().await;
    // The only pane on the server is listed last; it must not be dropped.
    assert_eq!(
        find(&daemon, "watchers/once").await.status,
        Some(VibeStatus::Exited { code: Some(0) })
    );
}

#[tokio::test]
async fn recovers_sessions_and_spawned_vibes_after_restart() {
    let fixture = fixture("recover");
    {
        let mut daemon = fixture.open();
        daemon
            .spawn(spawn_request("work-force", "task"))
            .await
            .unwrap();
        daemon.start(&path("console")).await.unwrap();
    }
    let daemon = fixture.open();
    let task = find(&daemon, "work-force/task").await;
    assert_eq!(task.origin, Origin::Spawned);
    assert_eq!(task.status, Some(VibeStatus::Running));
    assert_eq!(
        find(&daemon, "console").await.status,
        Some(VibeStatus::Running)
    );
    assert!(daemon.orphans().await.unwrap().is_empty());

    // Sessions carry the full vibe id and pane roles.
    let panes = Tmux::new(fixture.locations.tmux_socket.clone())
        .panes()
        .await
        .unwrap();
    assert!(
        panes
            .iter()
            .any(|pane| pane.vibe_id == "testhost/test/work-force/task" && pane.role == "main")
    );
}

#[tokio::test]
async fn status_ages_survive_a_daemon_restart() {
    let fixture = fixture("age");
    let (console, failing) = {
        let mut daemon = fixture.open();
        daemon.start(&path("console")).await.unwrap();
        daemon.start(&path("failing")).await.unwrap();
        settle().await;
        (
            find(&daemon, "console").await,
            find(&daemon, "failing").await,
        )
    };
    assert_eq!(console.status, Some(VibeStatus::Running));
    assert_eq!(failing.status, Some(VibeStatus::Exited { code: Some(7) }));
    // Ages are in whole seconds: wait until a fresh guess would differ.
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;

    let daemon = fixture.open();
    let restarted = find(&daemon, "console").await;
    assert_eq!(restarted.status, Some(VibeStatus::Running));
    assert_eq!(restarted.status_since, console.status_since);
    assert_eq!(
        find(&daemon, "failing").await.status_since,
        failing.status_since
    );
}

#[tokio::test]
async fn panes_from_older_versions_get_their_start_time() {
    let fixture = fixture("older-age");
    let mut daemon = fixture.open();
    daemon.start(&path("console")).await.unwrap();
    let started = find(&daemon, "console").await.status_since.unwrap();
    let pane = find(&daemon, "console").await.pane.unwrap();
    // As older versions left it: no start time on the pane.
    tmux(
        &fixture,
        &["set-option", "-p", "-u", "-t", &pane, "@vibetree_started"],
    );
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;

    let mut daemon = fixture.open();
    daemon.tick().await.unwrap();
    let recovered = find(&daemon, "console").await.status_since.unwrap();
    // From the process's elapsed time, which `ps` rounds to whole seconds.
    assert!(
        recovered.abs_diff(started) <= 1,
        "started {started}, recovered {recovered}"
    );
}

#[tokio::test]
async fn records_hook_events_for_claude_vibes() {
    use vibetree_core::protocol::HookEvent;

    let fixture = fixture("events");
    let mut daemon = fixture.open();
    let event = |vibe: &str, name: &str| HookEvent {
        vibe: vibe.to_owned(),
        event: name.to_owned(),
        session_id: Some("session-2".into()),
        transcript_path: Some("/transcripts/session-2.jsonl".into()),
        ..HookEvent::default()
    };

    daemon
        .event(event("testhost/test/agent", "PermissionRequest"))
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.locations.state.join("test/state.json")).unwrap(),
    )
    .unwrap();
    let record = &state["vibes"]["agent"];
    assert_eq!(record["hook_status"]["status"], "needs_input");
    assert_eq!(record["claude_session"], "session-2");
    assert_eq!(record["transcript"], "/transcripts/session-2.jsonl");

    // tmux decides life: without a session the vibe is dormant.
    assert_eq!(
        find(&daemon, "agent").await.status,
        Some(VibeStatus::Dormant)
    );

    assert!(daemon.event(event("otherhost/test/agent", "Stop")).is_err());
    assert!(
        daemon
            .event(event("testhost/test/console", "Stop"))
            .is_err()
    );
    assert!(
        daemon
            .event(event("testhost/test/missing", "Stop"))
            .is_err()
    );
}

fn tmux(fixture: &Fixture, arguments: &[&str]) -> String {
    let output = Command::new("tmux")
        .args(["-L", &fixture.locations.tmux_socket])
        .args(arguments)
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(output.status.success(), "tmux {arguments:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[tokio::test]
async fn a_pane_borrowed_by_the_ui_stays_with_its_vibe() {
    let fixture = fixture("borrowed");
    let mut daemon = fixture.open();
    let node = daemon
        .spawn(spawn_request("work-force", "task"))
        .await
        .unwrap();
    let home = node.tmux_session.clone().unwrap();
    let pane = node.pane.clone().unwrap();

    // What the UI does in swap mode: a placeholder goes home, the pane
    // comes into the UI window.
    let placeholder = tmux(
        &fixture,
        &[
            "new-session",
            "-d",
            "-s",
            "ui",
            "-P",
            "-F",
            "#{pane_id}",
            "sleep 600",
        ],
    );
    tmux(
        &fixture,
        &["swap-pane", "-d", "-s", &pane, "-t", &placeholder],
    );

    let borrowed = find(&daemon, "work-force/task").await;
    assert_eq!(borrowed.status, Some(VibeStatus::Running));
    assert_eq!(borrowed.tmux_session.as_deref(), Some(home.as_str()));
    assert_eq!(borrowed.pane.as_deref(), Some(pane.as_str()));
    assert_eq!(
        borrowed.worktree_tag,
        Some(vibetree_core::WorktreeTag::Active)
    );

    // Stopping kills the pane in the UI window too.
    daemon.stop(&path("work-force/task")).await.unwrap();
    // (With no sessions left the server exits, so list-panes may fail.)
    let output = Command::new("tmux")
        .args(["-L", &fixture.locations.tmux_socket])
        .args(["list-panes", "-a", "-F", "#{pane_id}"])
        .output()
        .unwrap();
    let panes = String::from_utf8_lossy(&output.stdout);
    assert!(!panes.lines().any(|line| line == pane), "{panes}");
    assert_eq!(
        find(&daemon, "work-force/task").await.status,
        Some(VibeStatus::Dormant)
    );
}

#[tokio::test]
async fn tags_a_stopped_worktree_merged_only_after_new_work_lands() {
    let fixture = fixture("tags");
    let mut daemon = fixture.open();
    let node = daemon
        .spawn(spawn_request("work-force", "task"))
        .await
        .unwrap();
    let worktree = node.worktree.unwrap().path;
    daemon.stop(&path("work-force/task")).await.unwrap();
    // No work yet: the branch tip is the default branch, but not "merged".
    assert_eq!(
        find(&daemon, "work-force/task").await.worktree_tag,
        Some(vibetree_core::WorktreeTag::Stopped)
    );

    let mut daemon = fixture.open(); // a fresh tag cache
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", "work"]);
    git(
        &fixture.root().join("web"),
        &["merge", "-q", "--ff-only", "agent/task"],
    );
    assert_eq!(
        find(&daemon, "work-force/task").await.worktree_tag,
        Some(vibetree_core::WorktreeTag::Merged)
    );
    std::fs::write(worktree.join("draft.txt"), "x").unwrap();
    daemon = fixture.open();
    assert_eq!(
        find(&daemon, "work-force/task").await.worktree_tag,
        Some(vibetree_core::WorktreeTag::Dirty)
    );
}

#[tokio::test]
async fn tags_sessions_from_older_versions_before_the_ui_borrows_them() {
    let fixture = fixture("older");
    let mut daemon = fixture.open();
    // A session as older versions made it: the vibe id on the session only.
    let pane = tmux(
        &fixture,
        &[
            "new-session",
            "-d",
            "-s",
            "vt-test-console",
            "-P",
            "-F",
            "#{pane_id}",
            "sleep 600",
        ],
    );
    let id = "testhost/test/console";
    tmux(&fixture, &["set-option", "-t", &pane, "@vibetree_id", id]);
    tmux(
        &fixture,
        &["set-option", "-p", "-t", &pane, "@vibetree_role", "main"],
    );
    assert_eq!(
        find(&daemon, "console").await.status,
        Some(VibeStatus::Running)
    );

    daemon.tick().await.unwrap();
    let placeholder = tmux(
        &fixture,
        &[
            "new-session",
            "-d",
            "-s",
            "ui",
            "-P",
            "-F",
            "#{pane_id}",
            "sleep 600",
        ],
    );
    tmux(
        &fixture,
        &["swap-pane", "-d", "-s", &pane, "-t", &placeholder],
    );
    let console = find(&daemon, "console").await;
    assert_eq!(console.status, Some(VibeStatus::Running));
    assert_eq!(console.tmux_session.as_deref(), Some("vt-test-console"));
}

const ORCHESTRATED: &str = r#"
[vibetree]
name = "test"
root = "."

[[repository]]
name = "web"

[stem]
runner = "claude"
orchestrates = ["/"]

[[vibe]]
name = "work-force"
description = "Does the work"
template = { runner = "shell", repositories = ["web"] }

[[vibe]]
name = "lead"
runner = "claude"
orchestrates = ["work-force"]
"#;

fn as_caller(
    caller: &str,
    request: vibetree_core::protocol::Request,
) -> (VibePath, vibetree_core::protocol::Request) {
    (path(caller), request)
}

#[tokio::test]
async fn orchestrators_act_only_inside_their_scope() {
    use vibetree_core::protocol::Request;
    let fixture = fixture_with("scope", ORCHESTRATED);
    let daemon = fixture.open();
    let allowed = |caller: &str, request: Request| {
        let (caller, request) = as_caller(caller, request);
        daemon
            .authorize(&caller, &request)
            .map_err(|error| error.to_string())
    };

    let spawn = |parent: &str| Request::Spawn(spawn_request(parent, "task"));
    assert!(allowed("lead", spawn("work-force")).is_ok());
    assert!(allowed("lead", Request::List).is_ok());
    let outside = allowed("lead", spawn("")).unwrap_err();
    assert!(
        outside.contains("outside what lead orchestrates (work-force)"),
        "{outside}"
    );
    let itself = allowed("lead", Request::Stop { vibe: path("lead") }).unwrap_err();
    assert!(itself.contains("cannot act on itself"), "{itself}");

    // The stem orchestrates everything, but not itself.
    assert!(allowed("", Request::Stop { vibe: path("lead") }).is_ok());
    assert!(allowed("", Request::Stop { vibe: path("") }).is_err());

    let forced = allowed(
        "",
        Request::Remove {
            vibe: path("work-force/task"),
            force: true,
        },
    )
    .unwrap_err();
    assert!(forced.contains("only a person"), "{forced}");
    assert!(allowed("", Request::Shutdown).is_err());
    let not_an_orchestrator = allowed("work-force", Request::List).unwrap_err();
    assert!(
        not_an_orchestrator.contains("does not orchestrate"),
        "{not_an_orchestrator}"
    );

    let briefing = daemon.briefing(&path("lead"));
    assert!(
        briefing.contains("You may control: work-force and below"),
        "{briefing}"
    );
    assert!(
        briefing.contains("- work-force (group): Does the work"),
        "{briefing}"
    );
    assert!(
        briefing.contains("spawn_vibe here makes a shell vibe in web, on its own git worktree"),
        "{briefing}"
    );
}

#[tokio::test]
async fn sends_text_as_one_paste_and_reads_the_screen() {
    let fixture = fixture_with("send", ORCHESTRATED);
    let mut daemon = fixture.open();
    let error = daemon
        .send(&path("work-force"), "hello")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("not running"), "{error}");

    daemon
        .spawn(spawn_request("work-force", "shell-task"))
        .await
        .unwrap();
    let task = path("work-force/shell-task");
    // Let the shell print its prompt and switch on bracketed paste.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    daemon
        .send(&task, "echo first-$((40+2))\necho second-$((50+5))")
        .await
        .unwrap();
    let mut screen = String::new();
    for _ in 0..30 {
        screen = daemon.screen(&task, 50).await.unwrap();
        if screen.contains("second-55") {
            break;
        }
        settle().await;
    }
    assert!(screen.contains("first-42"), "{screen}");
    assert!(screen.contains("second-55"), "{screen}");
}

/// `vibetree send` makes a plain `Send`, as a person; `send_message` wraps
/// it in `As`. Both meet the same refusals, and only `As` is scoped.
#[tokio::test]
async fn people_and_orchestrators_send_through_the_same_checks() {
    use vibetree_core::protocol::{Request, Response};
    use vibetreed::server::dispatch;
    let fixture = fixture_with("send-cli", ORCHESTRATED);
    let mut daemon = fixture.open();
    let send = |vibe: &str, text: &str| Request::Send {
        vibe: path(vibe),
        text: text.into(),
    };
    let error = |response: Response| match response {
        Response::Error { message } => message,
        other => panic!("expected a refusal, got {other:?}"),
    };

    // Not running: refused for a person as for an orchestrator.
    let person = error(dispatch(&mut daemon, send("work-force", "hello")).await);
    assert!(
        person.contains("is not running; start it first"),
        "{person}"
    );
    let orchestrator = error(
        dispatch(
            &mut daemon,
            Request::As {
                caller: path(""),
                request: Box::new(send("work-force", "hello")),
            },
        )
        .await,
    );
    assert_eq!(person, orchestrator);

    daemon
        .spawn(spawn_request("work-force", "shell-task"))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let empty = error(dispatch(&mut daemon, send("work-force/shell-task", "  \n")).await);
    assert!(empty.contains("nothing to send"), "{empty}");

    // lead orchestrates work-force only, so its companion shell is outside
    // its scope. A person is not scoped: the same send reaches the daemon's
    // own checks.
    let scoped = error(
        dispatch(
            &mut daemon,
            Request::As {
                caller: path("lead"),
                request: Box::new(send("lead/shell", "hello")),
            },
        )
        .await,
    );
    assert!(
        scoped.contains("outside what lead orchestrates"),
        "{scoped}"
    );
    let unscoped = error(dispatch(&mut daemon, send("lead/shell", "hello")).await);
    assert!(!unscoped.contains("orchestrates"), "{unscoped}");

    // A person's message arrives.
    match dispatch(
        &mut daemon,
        send("work-force/shell-task", "echo cli-$((6*7))"),
    )
    .await
    {
        Response::Vibe(node) => assert_eq!(node.path, path("work-force/shell-task")),
        other => panic!("expected the vibe, got {other:?}"),
    }
    let mut screen = String::new();
    for _ in 0..30 {
        screen = daemon
            .screen(&path("work-force/shell-task"), 50)
            .await
            .unwrap();
        if screen.contains("cli-42") {
            break;
        }
        settle().await;
    }
    assert!(screen.contains("cli-42"), "{screen}");
}

fn git_output(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[tokio::test]
async fn worktrees_need_no_git_extension_and_old_ones_are_repaired() {
    let fixture = fixture("portable");
    let repository = fixture.root().join("web");

    // An older version's worktree: made with --relative-paths.
    let old = repository.join(".worktrees/old");
    git(
        &repository,
        &[
            "worktree",
            "add",
            "--relative-paths",
            "-b",
            "agent/old",
            old.to_str().unwrap(),
        ],
    );
    assert_eq!(
        git_output(
            &repository,
            &["config", "--get", "extensions.relativeWorktrees"]
        ),
        "true"
    );

    let mut daemon = fixture.open();
    daemon.tick().await.unwrap();
    assert_eq!(
        git_output(
            &repository,
            &["config", "--get", "extensions.relativeWorktrees"]
        ),
        ""
    );
    assert_eq!(
        git_output(&old, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "agent/old"
    );

    let node = daemon
        .spawn(spawn_request("work-force", "new"))
        .await
        .unwrap();
    let worktree = node.worktree.unwrap().path;
    for path in [&old, &worktree] {
        let link = std::fs::read_to_string(path.join(".git")).unwrap();
        assert!(link.starts_with("gitdir: ../../.git/worktrees/"), "{link}");
    }
    assert_eq!(
        git_output(
            &repository,
            &["config", "--get", "extensions.relativeWorktrees"]
        ),
        ""
    );
    assert_eq!(
        git_output(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "agent/new"
    );
    // The repository still knows both worktrees.
    let listing = git_output(&repository, &["worktree", "list"]);
    assert!(
        listing.contains("agent/old") && listing.contains("agent/new"),
        "{listing}"
    );
}

/// tmux ignores `-c` once its server's own folder is deleted, which a
/// removed worktree did when the server had been started from it. The
/// daemon starts the server from `/`, and refuses to start vibes on a
/// server that lost its folder.
#[tokio::test]
async fn a_tmux_server_without_its_folder_is_reported() {
    let fixture = fixture("lost-folder");
    let mut daemon = fixture.open();
    daemon.start(&path("console")).await.unwrap();
    let server_directory = |daemon: &Daemon| {
        let process = Command::new("tmux")
            .args([
                "-L",
                daemon.tmux().socket(),
                "display-message",
                "-p",
                "#{pid}",
            ])
            .output()
            .unwrap();
        let process = String::from_utf8_lossy(&process.stdout).trim().to_owned();
        std::fs::read_link(format!("/proc/{process}/cwd")).unwrap()
    };
    assert_eq!(server_directory(&daemon), Path::new("/"));
    daemon.stop(&path("console")).await.unwrap();

    // A server started by someone else, from a folder that then goes away.
    let _ = Command::new("tmux")
        .args(["-L", daemon.tmux().socket(), "kill-server"])
        .output();
    let doomed = fixture.root().join("doomed");
    std::fs::create_dir(&doomed).unwrap();
    let started = Command::new("tmux")
        .args([
            "-L",
            daemon.tmux().socket(),
            "new-session",
            "-d",
            "-s",
            "other",
        ])
        .current_dir(&doomed)
        .status()
        .unwrap();
    assert!(started.success());
    std::fs::remove_dir(&doomed).unwrap();

    let error = daemon.start(&path("console")).await.unwrap_err();
    assert!(error.to_string().contains("kill-server"), "{error:#}");
}

/// `CONFIG` with the `web` repository in an image environment.
fn config_in_container() -> String {
    CONFIG.replacen(
        "name = \"web\"\n",
        "name = \"web\"\nenvironment = { image = \"debian:stable\" }\n",
        1,
    )
}

/// The container marker belongs to the process: a vibe started on the host
/// keeps showing the host after its repository moves to a container, also
/// across a daemon restart, until it starts again.
#[tokio::test]
async fn the_container_marker_follows_the_process_not_the_config() {
    let fixture = fixture("marker");
    {
        let mut daemon = fixture.open();
        daemon.start(&path("console")).await.unwrap();
        assert!(!find(&daemon, "console").await.container);
    }
    std::fs::write(
        fixture.directory.path().join("vibetree.toml"),
        config_in_container(),
    )
    .unwrap();

    let mut daemon = fixture.open();
    let console = find(&daemon, "console").await;
    assert_eq!(console.status, Some(VibeStatus::Running));
    assert!(!console.container, "started on the host");
    // A stopped vibe shows where it would start now.
    daemon.stop(&path("console")).await.unwrap();
    assert!(find(&daemon, "console").await.container);
}

/// The reverse: a vibe started in a container stays marked after its
/// repository moves back to the host. Panes are made by hand, so no
/// container is started; one carries the tag, one is from an older
/// version that only shows `vibetree container-exec` in its start command.
#[tokio::test]
async fn a_vibe_started_in_a_container_stays_marked_after_moving_to_the_host() {
    let fixture = fixture("marker-reverse");
    let daemon = fixture.open();
    let new_pane = |session: &str, command: &str| {
        tmux(
            &fixture,
            &[
                "new-session",
                "-d",
                "-s",
                session,
                "-P",
                "-F",
                "#{pane_id}",
                command,
            ],
        )
    };
    let tag = |pane: &str, vibe: &str, option: &str, value: &str| {
        tmux(&fixture, &["set-option", "-p", "-t", pane, option, value]);
        tmux(
            &fixture,
            &[
                "set-option",
                "-t",
                pane,
                "@vibetree_session_id",
                &format!("testhost/test/{vibe}"),
            ],
        );
    };

    // Tagged by this version.
    let tagged = new_pane("vt-test-console", "sleep 600");
    tag(&tagged, "console", "@vibetree_id", "testhost/test/console");
    tag(&tagged, "console", "@vibetree_role", "main");
    tag(&tagged, "console", "@vibetree_environment", "container");

    // An older version's container pane: `vibetree container-exec` (a
    // stand-in that only sleeps) and no environment tag.
    let bin = fixture.root().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let executable = bin.join("vibetree");
    std::fs::write(&executable, "#!/bin/sh\nexec sleep 600\n").unwrap();
    std::fs::set_permissions(
        &executable,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let command = format!(
        "{} container-exec '{{}}' -- sh",
        executable.to_string_lossy()
    );
    let older = new_pane("vt-test-failing", &command);
    tag(&older, "failing", "@vibetree_id", "testhost/test/failing");
    tag(&older, "failing", "@vibetree_role", "main");

    for vibe in ["console", "failing"] {
        let node = find(&daemon, vibe).await;
        assert_eq!(node.status, Some(VibeStatus::Running), "{vibe}");
        assert!(node.container, "{vibe} was started in a container");
    }

    // A host pane is not marked, whatever the config says.
    tmux(
        &fixture,
        &[
            "set-option",
            "-p",
            "-t",
            &tagged,
            "@vibetree_environment",
            "host",
        ],
    );
    std::fs::write(
        fixture.directory.path().join("vibetree.toml"),
        config_in_container(),
    )
    .unwrap();
    let daemon = fixture.open();
    assert!(!find(&daemon, "console").await.container);
}
