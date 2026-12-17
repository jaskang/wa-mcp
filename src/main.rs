use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};
use wa_mcp::cli::install::InstallOptions;
use wa_mcp::cli::{doctor, install};
use wa_mcp::config::{AppConfig, resolve_http_auth};
use wa_mcp::db::WhatsAppStore;
use wa_mcp::transport::{http, stdio};

#[derive(Debug, Parser)]
#[command(
    name = "wa-mcp",
    version,
    about = "Lightweight, strictly read-only local WhatsApp MCP server for macOS"
)]
struct Cli {
    /// Path to TOML configuration file (default: ~/.config/wa-mcp/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Override WhatsApp App Group container directory
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Check macOS WhatsApp database access, 3-DB identity coverage, and media cache health
    Doctor {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Run the MCP server over stdio or Streamable HTTP
    Serve(ServeArgs),
    /// Install a macOS LaunchAgent to run `wa-mcp serve --http` in the background
    Install {
        /// Bind host (defaults to config value, 127.0.0.1)
        #[arg(long)]
        host: Option<String>,
        /// Bind port (defaults to config value, 8787)
        #[arg(long)]
        port: Option<u16>,
        /// Static Bearer token to embed in LaunchAgent environment (overrides WA_MCP_AUTH_TOKEN / config)
        #[arg(long)]
        auth_token: Option<String>,
        /// Explicitly allow unauthenticated HTTP on loopback hosts only
        #[arg(long)]
        allow_unauthenticated_local: bool,
        /// Preview the LaunchAgent plist with credentials redacted, without installing
        #[arg(long)]
        print_only: bool,
    },
    /// Unload and remove the macOS LaunchAgent
    Uninstall,
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// Serve MCP over stdio (for local CLI/desktop MCP clients)
    #[arg(long, conflicts_with = "http")]
    stdio: bool,

    /// Serve MCP over Streamable HTTP (/mcp + /health)
    #[arg(long, conflicts_with = "stdio")]
    http: bool,

    /// HTTP bind host (overrides config)
    #[arg(long)]
    host: Option<String>,

    /// HTTP bind port (overrides config)
    #[arg(long)]
    port: Option<u16>,

    /// Static Bearer token for HTTP mode (overrides WA_MCP_AUTH_TOKEN and config)
    #[arg(long)]
    auth_token: Option<String>,

    /// Explicitly allow unauthenticated HTTP on loopback hosts (127.0.0.1 / ::1 / localhost) only
    #[arg(long)]
    allow_unauthenticated_local: bool,
}

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // Tokio stdin can remain blocked in read(2) after the MCP client sends SIGTERM.
    // Bound the runtime drain after the service has released its snapshot.
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

async fn run() -> Result<()> {
    let cli = Cli::parse();

    // Always write logs to stderr so stdio MCP JSON-RPC frames on stdout are never corrupted.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr).with_target(false))
        .init();

    // Sweep any stale snapshot directories left behind by previously killed processes
    wa_mcp::db::cleanup_stale_snapshots();

    let (mut cfg, config_path) = AppConfig::load_with_path(cli.config.as_deref())?;
    if let Some(ref dir) = cli.data_dir {
        let s = dir.to_string_lossy();
        if s.trim().is_empty() {
            bail!("--data-dir cannot be empty");
        }
        cfg.whatsapp.data_dir = Some(s.into_owned());
    }

    match cli.command {
        Commands::Doctor { json } => {
            let store = WhatsAppStore::new(cfg)?;
            doctor::run_doctor(&store, json)
        }
        Commands::Serve(args) => {
            if args.http {
                let host = args.host.unwrap_or(cfg.server.host.clone());
                let port = args.port.unwrap_or(cfg.server.port);
                let allow_unauth =
                    args.allow_unauthenticated_local || cfg.server.allow_unauthenticated_local;
                let token = resolve_http_auth(
                    args.auth_token,
                    cfg.server.auth_token.clone(),
                    &host,
                    allow_unauth,
                )?;

                let store = Arc::new(WhatsAppStore::new(cfg.clone())?);
                store.check_access()?;
                let result = http::run_http(
                    Arc::clone(&store),
                    host,
                    port,
                    token,
                    cfg.server.allowed_hosts,
                )
                .await;
                store.clear_snapshot();
                result
            } else if args.stdio {
                let store = Arc::new(WhatsAppStore::new(cfg)?);
                store.check_access()?;
                let result = stdio::run_stdio(Arc::clone(&store)).await;
                store.clear_snapshot();
                result
            } else {
                bail!("Specify a transport: `wa-mcp serve --stdio` or `wa-mcp serve --http`")
            }
        }
        Commands::Install {
            host,
            port,
            auth_token,
            allow_unauthenticated_local,
            print_only,
        } => {
            let h = host.unwrap_or(cfg.server.host.clone());
            let p = port.unwrap_or(cfg.server.port);
            let embed_token =
                auth_token.is_some() || std::env::var_os("WA_MCP_AUTH_TOKEN").is_some();
            let data_dir = cfg
                .whatsapp
                .data_dir
                .as_ref()
                .filter(|dir| {
                    cli.data_dir.is_some()
                        || std::env::var_os("WA_MCP_DATA_DIR").is_some()
                        || wa_mcp::config::expand_tilde(std::path::Path::new(dir)).is_relative()
                })
                .map(|dir| {
                    std::path::absolute(wa_mcp::config::expand_tilde(std::path::Path::new(dir)))
                })
                .transpose()?;
            let allow_unauth =
                allow_unauthenticated_local || cfg.server.allow_unauthenticated_local;

            install::run_install(&InstallOptions {
                config_path: config_path.as_deref(),
                data_dir: data_dir.as_deref(),
                host: &h,
                port: p,
                auth_token: auth_token.or(cfg.server.auth_token),
                embed_token,
                allow_unauthenticated_local: allow_unauth,
                print_only,
            })
        }
        Commands::Uninstall => install::run_uninstall(),
    }
}
