use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use vibetree_core::locations::Locations;
use vibetreed::daemon::{Daemon, host_name, log};

/// The VibeTree daemon. Usually started by `vibetree`, not by hand.
#[derive(Parser)]
#[command(name = "vibetreed", version)]
struct Arguments {
    /// The vibetree.toml to serve.
    #[arg(long)]
    config: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let result = async {
        let daemon = Daemon::open(
            &arguments.config,
            &Locations::from_environment(),
            host_name(),
        )?;
        vibetreed::server::serve(daemon).await
    }
    .await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log(format!("error: {error:#}"));
            ExitCode::FAILURE
        }
    }
}
