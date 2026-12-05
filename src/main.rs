use std::{ffi::OsString, io::Write, path::PathBuf};

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Clone, Copy, ValueEnum)]
enum ReportFormat {
    Text,
    Json,
    Junit,
}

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
    /// Build explicitly authored synthetic test data; never import live traces.
    Fixture {
        #[command(subcommand)]
        command: FixtureCommand,
    },
    /// Run an agent using the stdio-client adapter and a local strict mock.
    Run {
        #[arg(long)]
        suite: PathBuf,
        #[arg(long, default_value_t = 10000)]
        timeout_ms: u64,
        /// A new private directory for per-case workspaces and sanitized traces.
        #[arg(long)]
        artifacts: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "text")]
        format: ReportFormat,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<OsString>,
    },
    /// Check business invariants in local recordings (no commands in YAML).
    Test {
        #[arg(long)]
        suite: PathBuf,
        #[arg(long, value_enum, default_value = "text")]
        format: ReportFormat,
        /// Also save the report to a new file, without overwriting existing files.
        #[arg(long)]
        out: Option<PathBuf>,
    },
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

#[derive(Subcommand)]
enum FixtureCommand {
    /// Validate a local YAML spec and create a new provenance-marked JSONL file.
    Build {
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() {
    let command = Cli::parse().command;
    let configuration_error_code = if matches!(
        command,
        Commands::Test { .. } | Commands::Run { .. } | Commands::Fixture { .. }
    ) {
        2
    } else {
        1
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("cannot create runtime");
    let result = runtime.block_on(async {
        match command {
            Commands::Fixture {
                command: FixtureCommand::Build { spec, out },
            } => {
                let summary = agent_blackbox::fixture::build(&spec, &out)?;
                println!("{}", serde_json::to_string_pretty(&summary)?);
                Ok(0)
            }
            Commands::Run {
                suite,
                timeout_ms,
                artifacts,
                format,
                out,
                command,
            } => {
                let report =
                    agent_blackbox::runner::run(&suite, &command, timeout_ms, artifacts.as_deref())
                        .await?;
                render(&report, format, out.as_deref())
            }
            Commands::Record { out, command } => agent_blackbox::proxy::record(&out, &command)
                .await
                .map(|()| 0),
            Commands::Replay { recording } => {
                agent_blackbox::replay::serve(&recording).await.map(|()| 0)
            }
            Commands::Inspect { recording } => {
                agent_blackbox::replay::inspect(&recording).map(|()| 0)
            }
            Commands::Test { suite, format, out } => test(&suite, format, out.as_deref()),
        }
    });
    // Tokio stdin uses a blocking OS read. A server may exit while the client
    // keeps stdin open; don't wait forever for that runtime worker on shutdown.
    runtime.shutdown_timeout(std::time::Duration::from_millis(100));
    match result {
        Ok(code) => std::process::exit(code.into()),
        Err(error) => {
            eprintln!("blackbox: {error:#}");
            std::process::exit(configuration_error_code);
        }
    }
}

fn test(
    path: &std::path::Path,
    format: ReportFormat,
    out: Option<&std::path::Path>,
) -> anyhow::Result<u8> {
    let report = agent_blackbox::suite::run(path)?;
    render(&report, format, out)
}

fn render(
    report: &agent_blackbox::suite::Report,
    format: ReportFormat,
    out: Option<&std::path::Path>,
) -> anyhow::Result<u8> {
    let output = match format {
        ReportFormat::Text => report.text(),
        ReportFormat::Json => format!("{}\n", serde_json::to_string_pretty(&report)?),
        ReportFormat::Junit => report.junit(),
    };
    if let Some(path) = out {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).map_err(|_| {
            anyhow::anyhow!("cannot create report (existing files are never overwritten)")
        })?;
        file.write_all(output.as_bytes())?;
    }
    std::io::stdout().write_all(output.as_bytes())?;
    Ok(report.exit_code())
}
