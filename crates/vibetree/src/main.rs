mod client;
mod config_check;
mod container;
mod feedback;
mod guard;
mod hook;
mod located;
mod mcp;
mod setup;
mod tree_view;
mod ui;
mod vibes;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use vibetree_core::locations::Locations;
use vibetree_core::protocol::Request;
use vibetree_core::{Name, VibePath};

use crate::client::{Client, LOG_FILE_NAME};
use crate::vibes::{SpawnArguments, parse_vibe};

#[derive(Parser)]
#[command(
    name = "vibetree",
    version,
    about = "Terminal orchestrator for Claude Code agents"
)]
struct Arguments {
    /// Config file. Default: the nearest vibetree.toml in this directory or above.
    #[arg(long, short, global = true)]
    file: Option<PathBuf>,

    /// Without a command: open the UI in VibeTree's tmux server.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the UI in this terminal (`vibetree` alone opens it in tmux).
    Ui {
        /// Run as the popup of this tmux client (used by `prefix T`).
        #[arg(long, value_name = "CLIENT")]
        popup: Option<String>,
    },
    /// Show the tree with statuses.
    #[command(alias = "list")]
    Ls,
    /// Start a vibe's runner. Vibe paths look like `experts/web-expert`; `/` is the stem.
    Start {
        #[arg(value_parser = parse_vibe)]
        vibe: VibePath,
    },
    /// Stop a vibe's runner. Its worktree stays.
    Stop {
        #[arg(value_parser = parse_vibe)]
        vibe: VibePath,
    },
    /// Type a message into a vibe and press Enter, as an orchestrator's
    /// send_message does.
    ///
    /// `vibetree send work-force/layout-42 "rebase on main"`. Without text,
    /// or with `-`, the message is read from stdin. Refused (exit code 1)
    /// while the vibe starts, waits for a person, or is not running.
    Send {
        #[arg(value_parser = parse_vibe)]
        vibe: VibePath,
        /// The message. Several words are joined with spaces.
        text: Vec<String>,
    },
    /// Attach this terminal to a vibe's tmux session, starting it if needed.
    Attach {
        #[arg(value_parser = parse_vibe)]
        vibe: VibePath,
    },
    /// Spawn a vibe under a parent, from the nearest template.
    Spawn(Spawn),
    /// Turn an existing worktree into a spawned vibe.
    Adopt {
        #[arg(value_parser = parse_vibe)]
        parent: VibePath,
        worktree: PathBuf,
        /// Default: the worktree's directory name.
        #[arg(long)]
        name: Option<Name>,
    },
    /// Remove a spawned vibe and its worktree; deletes the branch if merged.
    Remove {
        #[arg(value_parser = parse_vibe)]
        vibe: VibePath,
        /// Remove even with uncommitted or unpushed work.
        #[arg(long)]
        force: bool,
    },
    /// Create a vibetree.toml for the git repositories in a directory.
    Init {
        /// Default: the current directory.
        directory: Option<PathBuf>,
        #[arg(long)]
        name: Option<Name>,
    },
    /// Manage repositories in the config.
    #[command(subcommand)]
    Repo(RepoCommand),
    /// Work with the configuration.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Control the daemon.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Report a bug, friction or an idea about VibeTree itself.
    ///
    /// `vibetree feedback "the tree froze when ..."`, or `-` to read stdin.
    /// `--list` shows what is open, `--resolve <id> <note>` closes a report.
    Feedback {
        /// What happened. With --resolve: how it was resolved.
        text: Vec<String>,
        #[arg(long, short, value_enum, default_value = "friction")]
        kind: KindArgument,
        /// Show open reports.
        #[arg(long, conflicts_with = "resolve")]
        list: bool,
        /// With --list: resolved reports too.
        #[arg(long, requires = "list")]
        all: bool,
        /// Resolve the report with this id.
        #[arg(long, value_name = "ID")]
        resolve: Option<String>,
    },
    /// Forward a Claude Code hook event to the daemon (run by Claude Code).
    #[command(hide = true)]
    Hook,
    /// The MCP server of an orchestrating vibe (run by Claude Code).
    #[command(hide = true)]
    Mcp,
    /// Refuse git push, pull and fetch (a Claude Code PreToolUse hook).
    #[command(hide = true)]
    Guard,
    /// Run a command in a vibe's container (run in the vibe's tmux pane).
    #[command(hide = true, name = "container-exec")]
    ContainerExec {
        /// The daemon's container plan, as JSON.
        plan: String,
        /// The command; none for a shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum KindArgument {
    Bug,
    Friction,
    Idea,
}

impl From<KindArgument> for vibetree_core::feedback::FeedbackKind {
    fn from(kind: KindArgument) -> Self {
        match kind {
            KindArgument::Bug => Self::Bug,
            KindArgument::Friction => Self::Friction,
            KindArgument::Idea => Self::Idea,
        }
    }
}

#[derive(Args)]
struct Spawn {
    #[arg(value_parser = parse_vibe)]
    parent: VibePath,
    name: Name,
    #[arg(long = "repo")]
    repository: Option<Name>,
    /// Default: the template's branch prefix plus the name.
    #[arg(long)]
    branch: Option<String>,
    /// Base for a new branch. Default: origin/<default branch>.
    #[arg(long)]
    base: Option<String>,
    /// First message to a claude runner.
    #[arg(long, conflicts_with = "prompt_file")]
    prompt: Option<String>,
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    /// Attach to the new vibe afterwards.
    #[arg(long, short)]
    attach: bool,
}

#[derive(Subcommand)]
enum RepoCommand {
    /// Add a repository by local path or git URL (cloned into the root).
    Add {
        source: String,
        #[arg(long)]
        name: Option<Name>,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate vibetree.toml and check it against the filesystem.
    Check,
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Start the daemon if it is not running.
    Start,
    /// Stop the daemon. Vibe sessions keep running in tmux.
    Stop,
    /// Show whether the daemon runs.
    Status,
    /// Stop the daemon and start it again, on the installed version. Vibe
    /// sessions keep running in tmux.
    Restart {
        /// Every running daemon, of every vibetree (after a deploy).
        #[arg(long)]
        all: bool,
    },
}

fn main() -> ExitCode {
    // Hooks must never fail or print to stdout, not even on bad arguments.
    if std::env::args().nth(1).as_deref() == Some("hook") {
        return hook::run();
    }
    let arguments = Arguments::parse();
    let file = arguments.file.as_deref();
    let Some(command) = arguments.command else {
        return exit(ui::launch(file).map(|()| ExitCode::SUCCESS));
    };
    let result = match command {
        Command::Ui { popup } => ui::run(
            file,
            ui::Options {
                popup_client: popup,
            },
        ),
        Command::Ls => vibes::list(file),
        Command::Start { vibe } => vibes::start(file, vibe),
        Command::Stop { vibe } => vibes::stop(file, vibe),
        Command::Send { vibe, text } => vibes::send(file, vibe, &text),
        Command::Attach { vibe } => vibes::attach(file, vibe),
        Command::Spawn(spawn) => vibes::spawn(
            file,
            SpawnArguments {
                parent: spawn.parent,
                name: spawn.name,
                repository: spawn.repository,
                branch: spawn.branch,
                base: spawn.base,
                prompt: spawn.prompt,
                prompt_file: spawn.prompt_file,
                attach: spawn.attach,
            },
        ),
        Command::Adopt {
            parent,
            worktree,
            name,
        } => vibes::adopt(file, parent, worktree, name),
        Command::Remove { vibe, force } => vibes::remove(file, vibe, force),
        Command::Init { directory, name } => setup::init(directory, name),
        Command::Repo(RepoCommand::Add { source, name }) => {
            setup::add_repository(file, &source, name)
        }
        Command::Config(ConfigCommand::Check) => return exit(config_check::run(file)),
        Command::Daemon(command) => daemon(file, command),
        Command::Feedback {
            text,
            kind,
            list,
            all,
            resolve,
        } => match (list, resolve) {
            (true, _) => feedback::list(all),
            (false, Some(id)) => feedback::resolve(&id, &text),
            (false, None) => feedback::report(file, kind.into(), &text),
        },
        Command::Hook => return hook::run(),
        Command::Mcp => return mcp::run(),
        Command::Guard => return guard::run(),
        Command::ContainerExec { plan, command } => return exit(container::run(&plan, command)),
    };
    exit(result.map(|()| ExitCode::SUCCESS))
}

fn exit(result: Result<ExitCode>) -> ExitCode {
    result.unwrap_or_else(|error| {
        eprintln!("error: {error:#}");
        ExitCode::FAILURE
    })
}

fn daemon(file: Option<&std::path::Path>, command: DaemonCommand) -> Result<()> {
    if let DaemonCommand::Restart { all: true } = command {
        return client::restart_all(&Locations::from_environment());
    }
    let located = located::load(file)?;
    let locations = Locations::from_environment();
    let name = &located.config.vibetree.name;
    let client = Client::new(&locations, name);
    let log = locations.state_directory(name).join(LOG_FILE_NAME);
    match command {
        DaemonCommand::Start => {
            let info = client.connect_or_start(&locations, name, &located.path)?;
            println!(
                "daemon for {} runs (process {})",
                info.vibetree, info.process_id
            );
        }
        DaemonCommand::Stop => match client.ping() {
            None => println!("daemon for {name} is not running"),
            Some(_) => {
                client.call(&Request::Shutdown)?;
                println!("daemon for {name} stopped; vibe sessions keep running in tmux");
            }
        },
        DaemonCommand::Restart { .. } => {
            let old = client::restart(&client, &locations, name, &located.path)?;
            let info = client.connect_or_start(&locations, name, &located.path)?;
            match old {
                Some(old) => println!(
                    "daemon for {name} restarted (process {} was {})",
                    info.process_id, old.process_id
                ),
                None => println!("daemon for {name} started (process {})", info.process_id),
            }
        }
        DaemonCommand::Status => match client.ping() {
            None => println!("daemon for {name} is not running"),
            Some(info) => {
                println!("daemon for {} runs", info.vibetree);
                println!("  process  {}", info.process_id);
                println!("  config   {}", info.config.display());
                println!("  host     {}", info.host);
                println!("  tmux     tmux -L {}", info.tmux_socket);
                println!("  socket   {}", locations.socket(name).display());
                println!("  log      {}", log.display());
            }
        },
    }
    Ok(())
}
