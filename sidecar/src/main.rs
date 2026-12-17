mod account;
mod anthropic;
mod client;
mod history;
mod index;
mod inner_names;
mod mcp;
mod process;
mod registry;
mod rundir;
mod server;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use index::{ClaudeDirs, Store};
use registry::{Registry, Settings};
use server::AppState;

const PARENT_POLL: Duration = Duration::from_secs(1);
const TESTED_CLI: &str = "2.1.331";
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(
    version,
    about = "Serves maki's Anthropic requests through the claude CLI",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    serve: Serve,
}

#[derive(Subcommand)]
enum Command {
    /// Asks the running sidecar named by MAKI_CLAUDE_AGENT_PORT and MAKI_CLAUDE_AGENT_TOKEN, and prints its answer.
    Client { query: Query },
}

#[derive(Clone, Copy, ValueEnum)]
enum Query {
    Models,
    Usage,
}

impl Query {
    fn path(self) -> &'static str {
        match self {
            Self::Models => "/v1/models",
            Self::Usage => "/usage",
        }
    }
}

#[derive(clap::Args)]
struct Serve {
    #[arg(long, default_value = "claude")]
    claude: PathBuf,
    #[arg(long, default_value_t = process::LONG_CACHE_TTL.as_secs(), hide = true)]
    session_max_age_secs: u64,
    #[arg(long)]
    state_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 600, hide = true)]
    silence_timeout_secs: u64,
    #[arg(long, default_value_t = 30, hide = true)]
    usage_fresh_secs: u64,
}

#[derive(Serialize)]
struct Ready<'a> {
    port: u16,
    token: &'a str,
    version: &'static str,
}

fn ready_line(addr: SocketAddr, token: &str) -> String {
    serde_json::to_string(&Ready {
        port: addr.port(),
        token,
        version: env!("CARGO_PKG_VERSION"),
    })
    .expect("serialize ready line")
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reuses the port and token from the environment, which lets the plugin restart the sidecar behind the base URL maki already holds.
fn listen_config() -> std::io::Result<(u16, String)> {
    let port = match std::env::var(client::PORT_ENV) {
        Ok(port) => port.parse().map_err(|_| {
            std::io::Error::other(format!("{} is not a port: {port}", client::PORT_ENV))
        })?,
        Err(_) => 0,
    };
    let token = std::env::var(client::TOKEN_ENV)
        .ok()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(random_token);
    Ok((port, token))
}

async fn parent_gone() {
    let parent = std::os::unix::process::parent_id();
    loop {
        tokio::time::sleep(PARENT_POLL).await;
        if std::os::unix::process::parent_id() != parent {
            return;
        }
    }
}

fn cli_version(output: &str) -> Option<&str> {
    output.split_whitespace().next()
}

async fn check_cli_version(claude: PathBuf) {
    let run = tokio::process::Command::new(&claude)
        .arg("--version")
        .kill_on_drop(true)
        .output();
    let found = match tokio::time::timeout(VERSION_TIMEOUT, run).await {
        Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout).into_owned(),
        Ok(Err(err)) => {
            warn!("could not run {} --version: {err}", claude.display());
            return;
        }
        Err(_) => {
            warn!("{} --version didn't answer", claude.display());
            return;
        }
    };
    match cli_version(&found) {
        Some(TESTED_CLI) => {}
        version => warn!(
            "{} is version {}, but this sidecar was tested with {TESTED_CLI}",
            claude.display(),
            version.unwrap_or("unknown")
        ),
    }
}

async fn serve(args: Serve) -> std::io::Result<()> {
    tokio::spawn(check_cli_version(args.claude.clone()));
    let cwd = std::env::current_dir()?.canonicalize()?;
    let state_dir = args.state_dir.unwrap_or_else(index::default_state_dir);
    let store = Store::new(&state_dir, &cwd, ClaudeDirs::from_env())?;
    let settings = Settings {
        claude: args.claude,
        cwd,
        session_max_age: Duration::from_secs(args.session_max_age_secs),
        silence_timeout: Duration::from_secs(args.silence_timeout_secs),
        usage_fresh: Duration::from_secs(args.usage_fresh_secs),
    };
    let registry = Arc::new(Registry::new(settings, store)?);
    registry.spawn_reaper();
    let (port, token) = listen_config()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    println!("{}", ready_line(listener.local_addr()?, &token));
    let state = AppState {
        registry,
        token: token.into(),
    };
    tokio::select! {
        served = axum::serve(listener, server::router(state)) => served,
        () = parent_gone() => {
            info!("maki is gone, stopping");
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            EnvFilter::try_from_env("MAKI_CLAUDE_AGENT_LOG")
                .unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let result = match cli.command {
        Some(Command::Client { query }) => {
            client::run(query.path()).await.map(|out| println!("{out}"))
        }
        None => serve(cli.serve).await.map_err(|err| err.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("maki-claude-agent: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_line_is_one_json_line() {
        let line = ready_line(SocketAddr::from((Ipv4Addr::LOCALHOST, 4242)), "abc");
        assert_eq!(
            line,
            format!(
                r#"{{"port":4242,"token":"abc","version":"{}"}}"#,
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn cli_version_is_the_first_word() {
        assert_eq!(cli_version("2.1.331 (Claude Code)\n"), Some("2.1.331"));
        assert_eq!(cli_version(""), None);
    }

    #[test]
    fn token_is_random_hex() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
