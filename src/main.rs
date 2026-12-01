use std::{ffi::OsString, path::PathBuf};

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "blackbox",
    version,
    about = "Record and replay local MCP stdio sessions"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Proxy a child server. Protocol only on stdout; creates a new file.
    Record {
        #[arg(long)]
        out: PathBuf,
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<OsString>,
    },
    /// Strict local mock. Never starts a child or connects to a network.
    Replay {
        #[arg(long)]
        recording: PathBuf,
    },
    /// Print metadata and replay readiness; never print recorded payloads.
    Inspect {
        #[arg(long)]
        recording: PathBuf,
    },
}

fn main() {
    let command = Cli::parse().command;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("cannot create runtime");
    let result = runtime.block_on(async {
        match command {
            Commands::Record { out, command } => {
                agent_blackbox::proxy::record(&out, &command).await
            }
            Commands::Replay { recording } => agent_blackbox::replay::serve(&recording).await,
            Commands::Inspect { recording } => agent_blackbox::replay::inspect(&recording),
        }
    });
    // Tokio stdin uses a blocking OS read. A server may exit while the client
    // keeps stdin open; don't wait forever for that runtime worker on shutdown.
    runtime.shutdown_timeout(std::time::Duration::from_millis(100));
    if let Err(error) = result {
        eprintln!("blackbox: {error:#}");
        std::process::exit(1);
    }
}
