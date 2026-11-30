mod addresses;
mod agent;
mod ansi;
mod capture;
mod config;
mod console;
mod consolelog;
mod dirpull;
mod display;
mod events;
mod firmware;
mod fsops;
mod graphics;
mod guestpath;
mod hypervisor;
#[expect(dead_code, reason = "first caller: create_vm disk_image")]
mod image;
mod jobs;
mod manage;
mod mouse;
mod ocrfetch;
mod pull;
mod pulldir;
mod push;
mod record;
mod seed;
mod server;
mod start;
mod stats;
mod sweep;
mod templates;
mod tpm;
mod transfer;
mod volnames;
mod wait;
mod winsteps;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::extract::{Request, State as AxumState};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use clap::{Parser, ValueEnum};
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use crate::config::Config;
use crate::console::Consoles;
use crate::hypervisor::Hypervisor;
use crate::server::{State, VirtServer};

#[derive(Clone, Copy, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

/// MCP server giving an AI access to running libvirt (virt-manager) VMs through
/// the QEMU guest agent, serial console and graphical display.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file (default: $XDG_CONFIG_HOME/virtmanager-mcp/config.toml).
    #[arg(short, long)]
    config: Option<PathBuf>,
    #[arg(short, long, value_enum, default_value = "stdio")]
    transport: Transport,
    /// libvirt URI, overrides the config file.
    #[arg(long)]
    uri: Option<String>,
    /// HTTP listen address, overrides the config file.
    #[arg(long)]
    bind: Option<String>,
    /// Force read-only mode regardless of the config file.
    #[arg(long)]
    read_only: bool,
    /// Additional VM to allow (repeatable), added to allowed_vms from the config file.
    #[arg(long = "allow", value_name = "VM")]
    allow: Vec<String>,
    /// Additional VM the AI may start and stop (repeatable), added to power_vms.
    #[arg(long = "allow-power", value_name = "VM")]
    allow_power: Vec<String>,
    /// Additional host directory copy_to_vm may read from (repeatable), added to host_share_dirs.
    #[arg(long = "share", value_name = "DIR")]
    share: Vec<PathBuf>,
    /// Let copy_to_vm read from the directory the server was started in (the project directory).
    #[arg(long)]
    share_project_dir: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Delete every expired VM made from a template once, then exit. Meant for a systemd timer, so VMs expire
    /// while no server runs. Needs manage.create and a template in the config.
    Sweep,
}

fn main() -> Result<()> {
    // SAFETY: the tokio runtime, and with it every other thread, starts below.
    unsafe { display::limit_ocr_threads() };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the tokio runtime")?
        .block_on(run())
}

async fn run() -> Result<()> {
    // stdout carries the MCP protocol in stdio mode, so log to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let mut config = match &cli.config {
        Some(p) => Config::load(p, true)?,
        None => match Config::default_path() {
            Some(p) => Config::load(&p, false)?,
            None => Config::default(),
        },
    };
    if let Some(uri) = cli.uri {
        config.uri = uri;
    }
    if let Some(bind) = cli.bind {
        config.http.bind = bind;
    }
    if let Ok(token) = std::env::var("VIRTMANAGER_MCP_TOKEN") {
        config.http.token = Some(token);
    }
    config.read_only |= cli.read_only;
    config.allowed_vms.extend(cli.allow);
    config.power_vms.extend(cli.allow_power);
    config.host_share_dirs.extend(cli.share);
    config.share_project_dir |= cli.share_project_dir;
    config.validate()?;
    let ocr_download = ocr_download(&mut config);

    match empty_allowed_note(&config) {
        Some(EmptyAllowed::NoVm) => {
            tracing::warn!("allowed_vms is empty: no VM will be accessible")
        }
        Some(EmptyAllowed::OwnVmsOnly) => tracing::info!(
            "allowed_vms is empty: only VMs this server creates will be accessible, because VM management is on"
        ),
        None => {}
    }

    hypervisor::start_event_loop()?;
    let hv = Hypervisor::connect(config.clone())?;
    tracing::info!(
        uri = %config.uri,
        read_only = config.read_only,
        allowed = ?config.allowed_vms,
        power = ?config.power_vms,
        shares = ?config.host_share_dirs,
        "connected to libvirt"
    );
    manage::log_template_problems(&hv);
    let state = Arc::new(State {
        hv,
        consoles: Consoles::default(),
        ocr: Default::default(),
        ocr_download: ocr_download.clone(),
        pulls: Default::default(),
        transfers: Default::default(),
        events: Arc::new(events::Events::new(config.limits.max_events)),
        starting: Default::default(),
    });

    if let Some(Command::Sweep) = cli.command {
        return sweep::run_command(&state);
    }
    // The sweep command returned above: only a serving process listens for events.
    events::worker::spawn(state.clone(), state.events.clone())
        .context("listening for libvirt events")?;
    if let Some(download) = &ocr_download {
        download.spawn();
    }
    if !config.host_pull_dirs.is_empty() {
        let pools = state
            .hv
            .pool_targets()
            .context("listing libvirt storage pools to check host_pull_dirs")?;
        let pools: Vec<(String, Vec<PathBuf>)> = pools
            .into_iter()
            .map(|(name, path)| (format!("storage pool {name}"), vec![path]))
            .collect();
        let named: Vec<(&str, &[PathBuf])> = pools
            .iter()
            .map(|(name, paths)| (name.as_str(), paths.as_slice()))
            .collect();
        config::refuse_overlaps(&config.host_pull_dirs, &named)?;
        pulldir::prepare(&config.host_pull_dirs)?;
    }
    sweep::spawn(state.clone())?;

    match cli.transport {
        Transport::Stdio => {
            let service = VirtServer::new(state)
                .serve(rmcp::transport::stdio())
                .await?;
            service.waiting().await?;
        }
        Transport::Http => serve_http(state, &config).await?,
    }
    Ok(())
}

/// What an empty `allowed_vms` means for access.
#[derive(Debug, PartialEq, Eq)]
enum EmptyAllowed {
    /// No VM is accessible.
    NoVm,
    /// VM management is on, so the VMs this server created stay accessible.
    OwnVmsOnly,
}

/// What the server tells the operator at startup when `allowed_vms` lists no VM, or `None` when it lists one.
fn empty_allowed_note(config: &Config) -> Option<EmptyAllowed> {
    if !config.allowed_vms.is_empty() {
        None
    } else if config.manage.enabled() {
        Some(EmptyAllowed::OwnVmsOnly)
    } else {
        Some(EmptyAllowed::NoVm)
    }
}

/// Points `display.ocr_models` at the download directory when `VIRTMANAGER_OCR_DOWNLOAD=1` and the config leaves it
/// unset, and returns the download to start. A directory the server cannot name leaves OCR off, with a warning.
fn ocr_download(config: &mut Config) -> Option<Arc<ocrfetch::Download>> {
    let dir = ocrfetch::download_dir(
        std::env::var_os(ocrfetch::ENV),
        config.display.ocr_models.is_some(),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
    );
    match dir {
        Ok(None) => None,
        Ok(Some(dir)) => {
            config.display.ocr_models = Some(dir.clone());
            Some(ocrfetch::Download::new(dir))
        }
        Err(e) => {
            tracing::warn!("screen_text stays off: {e:#}");
            None
        }
    }
}

async fn serve_http(state: Arc<State>, config: &Config) -> Result<()> {
    let token = match config.http.token.as_deref() {
        Some(t) if !t.is_empty() => Arc::new(format!("Bearer {t}")),
        _ => bail!("HTTP mode requires http.token in the config file or VIRTMANAGER_MCP_TOKEN"),
    };
    let service: StreamableHttpService<VirtServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(VirtServer::new(state.clone())),
            Default::default(),
            StreamableHttpServerConfig::default(),
        );
    let app = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(token, require_bearer));

    let listener = tokio::net::TcpListener::bind(&config.http.bind)
        .await
        .with_context(|| format!("cannot bind {}", config.http.bind))?;
    tracing::info!("listening on http://{}/mcp", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn require_bearer(
    AxumState(expected): AxumState<Arc<String>>,
    req: Request,
    next: Next,
) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()));
    if ok {
        next.run(req).await
    } else {
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::WWW_AUTHENTICATE, "Bearer")
            .body("unauthorized".into())
            .unwrap()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_allowed_vms_names_the_server_s_own_vms_only_while_management_is_on() {
        let mut config = Config::default();
        assert_eq!(empty_allowed_note(&config), Some(EmptyAllowed::NoVm));
        config.manage.snapshots = true;
        assert_eq!(empty_allowed_note(&config), Some(EmptyAllowed::OwnVmsOnly));
        config.allowed_vms = vec!["vm1".into()];
        assert_eq!(empty_allowed_note(&config), None);
    }
}
