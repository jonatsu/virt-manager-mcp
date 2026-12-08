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
mod image;
mod jobs;
mod manage;
mod mouse;
mod ocrfetch;
mod pull;
mod pulldir;
mod push;
mod record;
mod reload;
mod seed;
mod server;
mod shutdown;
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
use tokio::signal::unix::{Signal, SignalKind, signal};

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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the tokio runtime")?;
    let result = runtime.block_on(run());
    // Dropping the runtime would wait for ever for a blocking task that a stuck libvirt call holds; `run` has already
    // given the copies their time to end.
    runtime.shutdown_timeout(RUNTIME_EXIT_WAIT);
    result
}

/// How long the runtime waits at exit for the blocking tasks that are still running, after `run` has waited for the
/// copies. Short, because a task that outlived `shutdown::COPY_WAIT` is stuck.
const RUNTIME_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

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
    // A missing file is an error only for a path given with `--config`. A reload repeats these steps on the same path.
    let explicit = cli.config.is_some();
    let mut source = reload::Source {
        path: cli.config.or_else(Config::default_path),
        overlay: reload::Overlay {
            uri: cli.uri,
            bind: cli.bind,
            token: std::env::var("VIRTMANAGER_MCP_TOKEN").ok(),
            read_only: cli.read_only,
            allow: cli.allow,
            allow_power: cli.allow_power,
            share: cli.share,
            share_project_dir: cli.share_project_dir,
            ocr_models: None,
        },
    };
    let mut config = source.build(explicit)?;
    let ocr_download = ocr_download(&mut config);
    if ocr_download.is_some() {
        source
            .overlay
            .ocr_models
            .clone_from(&config.display.ocr_models);
    }
    let source = Arc::new(source);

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
        // The sweep command registers no handlers, so a signal ends it as before, and it opens no stream while it logs.
        manage::log_template_problems(&state.hv);
        return sweep::run_command(&state);
    }
    // Before anything opens a libvirt stream, which `log_template_problems` does when it reads the template records,
    // so that no signal takes its default action and ends the process with a stream open. A signal that arrives during
    // the rest of the start waits in the handler, and the first wait in `serve_stdio` or `serve_http` hears it, so the
    // server stops through `shut_down` before it serves a call.
    let mut signals = Signals::register()
        .context("registering the SIGINT, SIGTERM, SIGHUP and SIGUSR1 handlers")?;
    manage::log_template_problems(&state.hv);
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
    let reloading = signals
        .take_reload()
        .map(|signal| tokio::spawn(reload::listen(state.clone(), source.clone(), signal)));

    let served = match cli.transport {
        Transport::Stdio => serve_stdio(state.clone(), &mut signals).await,
        Transport::Http => serve_http(state.clone(), &config, &mut signals).await,
    };
    // A reload that is already running finishes without opening a stream, because `shut_down` sets the shutdown flag.
    if let Some(reloading) = reloading {
        reloading.abort();
    }
    shut_down(&state, &mut signals).await;
    served
}

/// SIGINT, SIGTERM and SIGHUP, which end a server whatever its transport, and SIGUSR1, which reloads the config and
/// never ends the server. Registering them replaces their default action, so the server must stop on its own when one
/// of the first three arrives. A process started with SIGHUP ignored, as `nohup` does, keeps ignoring it, so a detached
/// server survives its terminal closing.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
    /// `None` when SIGHUP was ignored at start.
    hangup: Option<Signal>,
    /// SIGUSR1, which `arrived` does not wait for. `take_reload` hands it to the loop that reloads.
    reload: Option<Signal>,
}

impl Signals {
    /// Registers the handlers. Call it before anything else registers a signal handler, because it reads which signals
    /// the process started with ignored.
    fn register() -> std::io::Result<Self> {
        let ignored = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| signal_ignored(&status, SIGHUP));
        Self::register_with(ignored.unwrap_or(false))
    }

    fn register_with(hangup_ignored: bool) -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: if hangup_ignored {
                None
            } else {
                Some(signal(SignalKind::hangup())?)
            },
            reload: Some(signal(SignalKind::user_defined1())?),
        })
    }

    /// Hands over the SIGUSR1 stream, once. The handler stays registered whoever holds the stream, so SIGUSR1 never
    /// takes its default action, which ends the process.
    fn take_reload(&mut self) -> Option<Signal> {
        self.reload.take()
    }

    /// Returns once one of the signals has arrived since the last return. It can be called again, to wait for another.
    async fn arrived(&mut self) {
        let name = tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            () = recv_if_registered(&mut self.hangup) => "SIGHUP",
        };
        tracing::info!("{name} received");
    }
}

/// Waits for `signal`, or for ever when there is none.
async fn recv_if_registered(signal: &mut Option<Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

/// The number of SIGHUP on Linux.
const SIGHUP: u32 = 1;

/// Whether signal number `number` is in the `SigIgn` mask of a `/proc/<pid>/status` text, which holds one bit per
/// signal, signal 1 being the lowest. `None` when the text has no readable `SigIgn` line.
fn signal_ignored(status: &str, number: u32) -> Option<bool> {
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))?;
    let mask = u64::from_str_radix(mask.trim(), 16).ok()?;
    let bit = number.checked_sub(1)?;
    Some(mask.checked_shr(bit)? & 1 == 1)
}

/// Serves one MCP client on stdin and stdout until it closes stdin or a signal arrives.
async fn serve_stdio(state: Arc<State>, signals: &mut Signals) -> Result<()> {
    let service = VirtServer::new(state)
        .serve(rmcp::transport::stdio())
        .await?;
    tokio::select! {
        quit = service.waiting() => {
            quit?;
        }
        () = signals.arrived() => {}
    }
    Ok(())
}

/// Ends the server's work before the process exits: cancels every copy that holds a libvirt stream, aborts the console
/// streams, and waits for both, all within `shutdown::COPY_WAIT`. Work still running then is left, and named in the
/// log. A second signal during the wait skips it. See `crate::shutdown` for why a stream must not be open when the
/// connection closes.
async fn shut_down(state: &Arc<State>, signals: &mut Signals) {
    // Set here, so that the copies are cancelled even when a second signal ends the wait at once.
    state.hv.shutdown.trigger();
    let state = state.clone();
    let ending = tokio::task::spawn_blocking(move || {
        let consoles = state.clone();
        state
            .hv
            .shutdown
            .end(shutdown::COPY_WAIT, "console streams", move || {
                let ended = consoles.consoles.close_all();
                tracing::info!("aborted {ended} console streams");
            })
    });
    let left = tokio::select! {
        ended = ending => match ended {
            Ok(left) => left,
            Err(e) => {
                tracing::error!("shutting down failed: {e}");
                return;
            }
        },
        () = signals.arrived() => {
            tracing::warn!("a signal arrived during the wait, so the server exits without waiting any longer");
            return;
        }
    };
    if left.is_empty() {
        tracing::info!("every copy has ended");
    } else {
        tracing::warn!(
            "left {} unfinished after {} s: {}; libvirt before 12.8.0 may hang when this process exits with a stream \
             open",
            left.len(),
            shutdown::COPY_WAIT.as_secs(),
            left.join(", ")
        );
    }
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

/// Serves MCP clients over HTTP until a signal arrives. It does not wait for open connections to drain, because an
/// event stream stays open as long as its client wants, and the copies must be cancelled before then.
async fn serve_http(state: Arc<State>, config: &Config, signals: &mut Signals) -> Result<()> {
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
    tokio::select! {
        served = axum::serve(listener, app) => served?,
        () = signals.arrived() => {}
    }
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

    #[tokio::test]
    async fn each_of_sigint_sigterm_and_sighup_ends_the_wait_and_the_next_wait_hears_the_next_signal()
     {
        use rustix::process::{Signal as Sent, getpid, kill_process};
        use std::time::Duration;

        // One test raises signals in this process, so that no other test's handler hears them.
        let mut signals = Signals::register_with(false).unwrap();
        // SIGUSR1 reaches the reload stream and never ends the wait for a shutdown signal.
        let mut reload = signals.take_reload().expect("the reload stream is there");
        assert!(
            signals.take_reload().is_none(),
            "the stream is handed over once"
        );
        kill_process(getpid(), Sent::USR1).unwrap();
        tokio::time::timeout(Duration::from_secs(30), reload.recv())
            .await
            .expect("SIGUSR1 did not reach the reload stream")
            .expect("the handler stays registered");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), signals.arrived())
                .await
                .is_err(),
            "SIGUSR1 ended the wait for a shutdown signal"
        );
        for sent in [Sent::INT, Sent::TERM, Sent::HUP] {
            kill_process(getpid(), sent).unwrap();
            tokio::time::timeout(Duration::from_secs(30), signals.arrived())
                .await
                .unwrap_or_else(|_| panic!("signal {sent:?} did not end the wait"));
        }
    }

    #[tokio::test]
    async fn a_sighup_ignored_at_start_gets_no_handler_and_any_other_start_gets_one() {
        assert!(Signals::register_with(true).unwrap().hangup.is_none());
        assert!(Signals::register_with(false).unwrap().hangup.is_some());
        // SIGUSR1 has a handler whether or not SIGHUP was ignored.
        assert!(Signals::register_with(true).unwrap().reload.is_some());
    }

    #[tokio::test]
    async fn a_signal_that_arrives_before_the_first_wait_is_heard_by_it() {
        use rustix::process::{Signal as Sent, getpid, kill_process};
        use std::time::Duration;

        // The signal comes while the server is still starting and nobody waits for it yet. This test does not run with
        // the other that raises signals in this process: it raises SIGUSR1 into a handler of its own.
        let mut early = signal(SignalKind::user_defined1()).unwrap();
        kill_process(getpid(), Sent::USR1).unwrap();
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(30), early.recv())
            .await
            .expect("the signal was lost before the first wait")
            .expect("the handler stays registered");
    }

    #[test]
    fn the_handlers_are_registered_before_any_libvirt_stream_can_open() {
        // `log_template_problems` reads the template records through libvirt streams, and a signal with no handler ends
        // the process with a stream open, which freezes libvirtd before 12.8.0. The start also spawns the work that may
        // copy. The order is in `run`, which needs libvirt, so this reads it from the source.
        let (code, _) = include_str!("main.rs")
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the tests module follows the code");
        let (_, run) = code
            .split_once("async fn run() -> Result<()> {")
            .expect("run is in main.rs");
        let (run, _) = run
            .split_once("\n}\n")
            .expect("run ends before the next item");
        let at = |needle: &str| {
            run.lines()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("run has no line with {needle}"))
        };
        let registered = at("Signals::register()");
        for later in [
            "events::worker::spawn(",
            "sweep::spawn(",
            "pulldir::prepare(",
            "reload::listen(",
            "serve_stdio(",
        ] {
            assert!(registered < at(later), "{later} comes before the handlers");
        }
        // The one registration covers SIGUSR1 too, whose default action ends the process.
        let (_, registering) = code
            .split_once("fn register_with(")
            .expect("Signals registers in register_with");
        let (registering, _) = registering
            .split_once("\n    }\n")
            .expect("register_with ends before the next item");
        assert!(registering.contains("SignalKind::user_defined1()"));
        // The first call of `log_template_problems` that a serving process makes follows the registration. The sweep
        // command's own call comes first and returns, so the last call is the one that is checked.
        let calls: Vec<usize> = run
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains("log_template_problems("))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            calls.len(),
            2,
            "the sweep command and the serving process each log"
        );
        assert!(calls[0] < registered && registered < calls[1]);
        // The sweep command returns before the handlers exist, so a signal still ends it.
        assert!(at("return sweep::run_command(") < registered);
    }

    #[test]
    fn the_ignored_mask_of_proc_status_tells_whether_a_signal_started_ignored() {
        // The mask is in hexadecimal, and bit 0 is signal 1, SIGHUP.
        let status = |mask: &str| {
            format!(
                "Name:\tvirtmanager-mcp\nSigBlk:\t0000000000000000\nSigIgn:\t{mask}\nSigCgt:\t1\n"
            )
        };
        assert_eq!(
            signal_ignored(&status("0000000000000001"), SIGHUP),
            Some(true)
        );
        assert_eq!(
            signal_ignored(&status("0000000000000000"), SIGHUP),
            Some(false)
        );
        // SIGPIPE (13) ignored, as the Rust runtime does, is not SIGHUP.
        assert_eq!(
            signal_ignored(&status("0000000000001000"), SIGHUP),
            Some(false)
        );
        assert_eq!(signal_ignored(&status("0000000000001000"), 13), Some(true));
        assert_eq!(signal_ignored("Name:\tx\n", SIGHUP), None);
        assert_eq!(signal_ignored(&status("not hex"), SIGHUP), None);
    }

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
