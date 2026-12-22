//! agentlink-hub
//!
//! Loads config, starts logging, takes the single-instance lock, opens the
//! state database, and serves the admin pipe plus `GET /v1/health`.
//!
//! Wiring for the other packages is in [`wiring`]. HTTP routes other than
//! `/v1/health`, and the remote ingress on `hub.remote_port` (default 18766),
//! belong to `agentlink-gateway`.

mod pairing;
mod remote;
mod wiring;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use agentlink_core::{
    check_port, excluded_ranges, AdminApi, ConfigStore, Error, HubLog, InstanceLock, Paths, StateDb,
};
use agentlink_protocol::{HealthResponse, EXIT_ALREADY_RUNNING, PROTOCOL};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> ExitCode {
    let args = match Args::parse(env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("agentlink-hub: {message}");
            eprintln!("run agentlink-hub --help");
            return ExitCode::from(2);
        }
    };
    if args.help {
        print_help();
        return ExitCode::SUCCESS;
    }
    if args.version {
        println!("agentlink-hub {VERSION}");
        return ExitCode::SUCCESS;
    }

    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::AlreadyRunning) => {
            eprintln!("already running");
            ExitCode::from(EXIT_ALREADY_RUNNING as u8)
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

async fn run(args: Args) -> Result<(), Error> {
    let mut paths = Paths::resolve()?;
    if let Some(config) = args
        .config
        .or_else(|| env::var("AGENTLINK_CONFIG").ok().map(PathBuf::from))
    {
        paths.config_file = config;
        if let Some(parent) = paths.config_file.parent() {
            paths.config_dir = parent.to_path_buf();
        }
    }
    paths.ensure()?;

    // Hold the lock before creating config or logs so a second process
    // stops here instead of writing beside the first one.
    let _lock = InstanceLock::try_acquire(&paths.lock_file)?;

    let mut loaded = ConfigStore::load(&paths)?;
    let layout_warning = loaded.take_layout_warning();
    let config = loaded.snapshot();
    let log_dir = paths.effective_log_dir(&config.logging.folder);
    fs::create_dir_all(&log_dir)?;
    let log = HubLog::open(
        &log_dir,
        config.logging.retention_days,
        config.logging.cap_mb,
        config.logging.audit_retention_days,
    )?;
    log.init_tracing(config.logging.level.as_str())?;
    if let Some(warning) = layout_warning {
        tracing::warn!("{warning}");
    }

    let exclusions = excluded_ranges();
    if let Some(warning) = exclusions.warning {
        tracing::warn!("{warning}");
    }
    check_port(config.network.port, &exclusions.ranges)?;

    let state = StateDb::open(&paths.state_db)?;
    tracing::info!(db = %state.path().display(), "state database ready");

    let store = Arc::new(loaded);
    let api = AdminApi::new(Arc::clone(&store));
    wiring::register_placeholders(&api);
    match pairing::open(state.path(), &log_dir, &config) {
        Ok(service) => {
            pairing::register(&api, service, env::var("AGENTLINK_PAIRING_ORIGIN").ok());
        }
        Err(error) => {
            tracing::error!(%error, "device pairing unavailable");
        }
    }

    fs::write(paths.endpoint_file.clone(), paths.endpoint.display_name())?;

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let health = HealthResponse {
        ok: true,
        hub_version: VERSION.to_string(),
        protocol: PROTOCOL.to_string(),
    };
    let addr = config.socket_addr();
    let health_shutdown = shutdown_rx.clone();
    let health_task = tokio::spawn(async move {
        if let Err(err) = agentlink_core::serve_health(addr, health, health_shutdown).await {
            tracing::error!(error = %err, "health server stopped");
        }
    });
    let pipe_endpoint = paths.endpoint.clone();
    let pipe_shutdown = shutdown_rx.clone();
    let pipe_task = tokio::spawn(async move {
        if let Err(err) = agentlink_core::serve_admin(pipe_endpoint, api, pipe_shutdown).await {
            tracing::error!(error = %err, "admin pipe stopped");
        }
    });

    // The hub is announced first: the remote API does ACL and pairing work on
    // startup and must never delay the "started" line a supervisor watches.
    tracing::info!(
        version = VERSION,
        config = %paths.config_file.display(),
        logs = %log_dir.display(),
        endpoint = paths.endpoint.display_name(),
        listen = %addr,
        "agentlink-hub started"
    );

    // Authenticated remote v1 API on loopback. A failure here is logged and
    // does not stop the hub: health, the admin pipe and the tray stay up.
    let remote_config =
        remote::from_env(&paths, config.hub.remote_port, &config.agents.allowed_roots);
    let remote_shutdown = shutdown_rx.clone();
    let remote_task = match remote::start(remote_config, &log_dir, remote_shutdown).await {
        Ok(started) => {
            tracing::info!(
                listen = %started.listen,
                key = %started.key_file.display(),
                "authenticated v1 API listening on loopback"
            );
            Some(started.task)
        }
        Err(error) => {
            tracing::error!(error = %error, "v1 API not started");
            None
        }
    };
    // agentlink-gateway serves the authenticated /v1 API on loopback above.
    // The remote ingress for tunnels is that same loopback listener.
    // WIRING(agentlink-agents): scan manifests under paths.agents_dir.
    // WIRING(agentlink-supervisor): job-object supervisor.
    // agentlink-pairing stores device tokens in the state database and serves
    // pairing, device-list, self-revocation, and event routes on the v1 API.
    // WIRING(agentlink-reach): Tailscale Funnel by default, Cloudflare when found.
    // WIRING(agentlink-health): the health-check table.
    // WIRING(agentlink-windows): firewall, startup task, yellow consoles, backups.
    // WIRING(agentlink-security): Credential Manager pepper. Config stays secret-free.

    tokio::signal::ctrl_c().await.ok();
    tracing::info!("agentlink-hub stopping");
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), health_task).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), pipe_task).await;
    if let Some(task) = remote_task {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
    }
    let _ = fs::remove_file(&paths.endpoint_file);
    Ok(())
}

struct Args {
    help: bool,
    version: bool,
    config: Option<PathBuf>,
}

impl Args {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut parsed = Self {
            help: false,
            version: false,
            config: None,
        };
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--help" | "-h" => parsed.help = true,
                "--version" | "-V" => parsed.version = true,
                "--config" => {
                    let path = args
                        .next()
                        .ok_or_else(|| "--config needs a path".to_string())?;
                    parsed.config = Some(PathBuf::from(path));
                }
                other if other.starts_with('-') => {
                    return Err(format!("unknown argument {other}"));
                }
                other => return Err(format!("unexpected argument {other}")),
            }
        }
        Ok(parsed)
    }
}

fn print_help() {
    println!(
        "\
agentlink-hub {VERSION}

Usage:
  agentlink-hub [--config <path>]
  agentlink-hub --version
  agentlink-hub --help

Loads %APPDATA%\\AgentLink\\config.toml, writes logs, and listens on the
per-user admin pipe. GET /v1/health is served on 127.0.0.1:18765 by default.
The authenticated v1 API (local AI, agents, MCP) is served on
127.0.0.1:<hub.remote_port> (default 18766) with an owner key at
%LOCALAPPDATA%\\AgentLink\\v1-api.key (see docs/REMOTE-GATEWAY-TRACKER.md).
A second copy exits with \"already running\" and status {EXIT_ALREADY_RUNNING}."
    );
}
