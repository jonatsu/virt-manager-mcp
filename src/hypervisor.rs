//! libvirt connection handling and access control.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::storage_pool::StoragePool;
use virt::sys;

use crate::config::Config;
use crate::manage;
use crate::shutdown::{self, Shutdown};

/// Starts libvirt's default event loop on a background thread. Must run before
/// the connection is opened: the remote driver only delivers stream data
/// (serial console) and keepalives when an event loop is registered.
pub fn start_event_loop() -> Result<()> {
    virt::event::event_register_default_impl().context("registering libvirt event loop")?;
    std::thread::Builder::new()
        .name("libvirt-events".into())
        .spawn(|| {
            loop {
                if let Err(e) = virt::event::event_run_default_impl() {
                    tracing::error!("libvirt event loop: {e}");
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        })?;
    Ok(())
}

/// Runs after a reconnect with the hypervisor, the old and the new connection, and when the old one was last seen
/// alive, while the connection is still locked for writing. It must not call `with_conn`.
pub type ReconnectHook = Box<dyn Fn(&Hypervisor, &Connect, &Connect, u64) + Send + Sync>;

pub struct Hypervisor {
    /// The running config, which a reload replaces as a whole. Read it through `config`.
    config: RwLock<Arc<Config>>,
    conn: RwLock<Connect>,
    on_reconnect: OnceLock<ReconnectHook>,
    /// When `with_conn` last found the connection alive, in epoch seconds.
    alive_at: AtomicU64,
    /// The image copies in flight, which share the disk pool's free space and `manage.max_vms`.
    pub image_reservations: crate::image::Reservations,
    /// Tells every copy that holds a libvirt stream to abort it, because the server is exiting. It is the flag of the
    /// whole process (`shutdown::process`), which the code with no `Hypervisor` at hand also uses.
    pub shutdown: Shutdown,
}

impl Hypervisor {
    pub fn connect(config: Config) -> Result<Self> {
        let conn = open(&config.uri)?;
        Ok(Self {
            config: RwLock::new(Arc::new(config)),
            conn: RwLock::new(conn),
            on_reconnect: OnceLock::new(),
            alive_at: AtomicU64::new(manage::now_epoch()),
            image_reservations: crate::image::Reservations::default(),
            shutdown: shutdown::process().clone(),
        })
    }

    /// The running config as one snapshot. A call takes it once, at its start, and uses it throughout, so that a reload
    /// during the call changes nothing the call sees.
    pub fn config(&self) -> Arc<Config> {
        Arc::clone(
            &self
                .config
                .read()
                .expect("nothing panics while it holds the config lock"),
        )
    }

    /// Reloads the config file as `crate::reload::reload` describes.
    ///
    /// # Errors
    ///
    /// Fails, and leaves the running config as it was, when the file cannot be read or does not pass the checks.
    pub fn reload_config(&self, source: &crate::reload::Source) -> Result<crate::reload::Report> {
        crate::reload::reload(&self.config, source)
    }

    /// Sets the hook every reconnect runs. Only the first call has an effect.
    pub fn set_reconnect_hook(&self, hook: ReconnectHook) {
        if self.on_reconnect.set(hook).is_err() {
            tracing::warn!("a reconnect hook was already set; the new one is ignored");
        }
    }

    /// Opens a new connection to the configured URI, which the caller owns and closes. A long transfer uses one, so
    /// that it holds neither the shared connection nor its lock.
    ///
    /// # Errors
    ///
    /// Fails when libvirt refuses the connection.
    pub fn open_private(&self) -> Result<Connect> {
        open(&self.config().uri)
    }

    /// Runs `f` with a live connection, reconnecting once if libvirtd went away.
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connect) -> Result<T>) -> Result<T> {
        {
            let conn = self.conn.read().unwrap();
            if conn.is_alive().unwrap_or(false) {
                self.alive_at.store(manage::now_epoch(), Ordering::Relaxed);
                return f(&conn);
            }
        }
        let mut conn = self.conn.write().unwrap();
        if !conn.is_alive().unwrap_or(false) {
            self.reconnect(&mut conn)?;
        }
        f(&conn)
    }

    /// Replaces a dead connection, the one path every reconnect takes, so the hook runs under the same write lock as
    /// the swap and no tool sees the new connection before the hook has.
    fn reconnect(&self, conn: &mut Connect) -> Result<()> {
        let uri = self.config().uri.clone();
        tracing::warn!("libvirt connection lost, reconnecting to {uri}");
        let new = open(&uri)?;
        if let Some(hook) = self.on_reconnect.get() {
            // A panic here would poison the connection lock and fail every later tool call, so it stops at the hook.
            let alive_at = self.alive_at.load(Ordering::Relaxed);
            let run = std::panic::AssertUnwindSafe(|| hook(self, conn, &new, alive_at));
            if std::panic::catch_unwind(run).is_err() {
                tracing::error!("the reconnect hook panicked; events may be missing");
            }
        }
        let mut old = std::mem::replace(conn, new);
        let _ = old.close();
        self.alive_at.store(manage::now_epoch(), Ordering::Relaxed);
        Ok(())
    }

    /// Whether config lets the server see `dom`: listed in `allowed_vms`, or created by this server while VM
    /// management is on.
    pub fn is_visible(&self, dom: &Domain) -> bool {
        let config = self.config();
        dom.get_name().is_ok_and(|n| config.is_allowed(&n))
            || (config.manage.enabled() && manage::is_owned(dom))
    }

    /// The target path of every storage pool on the connection that has one, by pool name, resolved where it exists.
    /// Pull directories may not overlap any of them, so a guest cannot replace a VM's disk.
    pub fn pool_targets(&self) -> Result<Vec<(String, PathBuf)>> {
        self.with_conn(|conn| {
            let mut targets = Vec::new();
            for pool in conn.list_all_storage_pools(0)? {
                let name = pool.get_name()?;
                let xml = pool.get_xml_desc(0)?;
                if let Some(path) = pool_target(&xml)? {
                    targets.push((name, resolve_existing(&path)));
                }
            }
            Ok(targets)
        })
    }

    /// Looks up a VM by name, enforcing the allow-list. VMs created by this server
    /// count as allowed while VM management is enabled.
    pub fn lookup(&self, name: &str) -> Result<Domain> {
        let config = self.config();
        let listed = config.is_allowed(name);
        if !listed && !config.manage.enabled() {
            bail!("VM '{name}' is not in allowed_vms");
        }
        let dom = self.with_conn(|conn| {
            Domain::lookup_by_name(conn, name).map_err(|e| {
                if listed {
                    anyhow!("VM '{name}' not found: {}", e.message())
                } else {
                    anyhow!("VM '{name}' is not in allowed_vms and was not created by this server")
                }
            })
        })?;
        if !listed && !manage::is_owned(&dom) {
            bail!("VM '{name}' is not in allowed_vms and was not created by this server");
        }
        Ok(dom)
    }

    /// Looks up a VM by name, enforcing the allow-list and that it is running.
    pub fn domain(&self, name: &str) -> Result<Domain> {
        let dom = self.lookup(name)?;
        if !dom.is_active()? {
            if self.can_power(&dom) {
                bail!("VM '{name}' is not running (start it with start_vm)");
            }
            bail!("VM '{name}' is not running (this server may not start it)");
        }
        Ok(dom)
    }

    /// All VMs (running or not) that are in the allow-list or were created by this server.
    pub fn allowed(&self) -> Result<Vec<Domain>> {
        self.with_conn(|conn| {
            let doms = conn.list_all_domains(0)?;
            Ok(doms.into_iter().filter(|d| self.is_visible(d)).collect())
        })
    }

    /// Whether the AI may start and stop `dom`: listed in power_vms, or created by this server.
    pub fn can_power(&self, dom: &Domain) -> bool {
        let name = dom.get_name().unwrap_or_default();
        let config = self.config();
        config.can_power(&name) || (config.manage.enabled() && manage::is_owned(dom))
    }

    /// Looks up a VM the AI may power on/off.
    pub fn power_domain(&self, name: &str) -> Result<Domain> {
        let dom = self.lookup(name)?;
        if !self.can_power(&dom) {
            bail!("VM '{name}' is not in power_vms");
        }
        Ok(dom)
    }

    /// Whether the enabled management operations may act on `dom`: created by this
    /// server, or listed in manage.manage_vms.
    pub fn can_manage(&self, dom: &Domain) -> bool {
        let name = dom.get_name().unwrap_or_default();
        let config = self.config();
        config.manage.enabled() && (config.in_manage_vms(&name) || manage::is_owned(dom))
    }

    /// Looks up a VM the management tools may act on.
    pub fn manage_domain(&self, name: &str) -> Result<Domain> {
        let dom = self.lookup(name)?;
        if !self.can_manage(&dom) {
            bail!("VM '{name}' was not created by this server and is not in manage.manage_vms");
        }
        Ok(dom)
    }

    /// Requests a guest shutdown (ACPI or guest agent, whichever libvirt picks), or
    /// powers the VM off immediately with `force`. Waits up to `wait` for it to stop.
    /// Returns whether the VM is off.
    pub fn stop(&self, name: &str, force: bool, wait: Duration) -> Result<bool> {
        // The management lock covers the capture check and the shutdown or destroy call, and is let go before the wait,
        // so a guest slow to shut down does not hold up every other management call. `power_domain` also reaches
        // VMs in `power_vms` that the server does not manage; they carry no mark and take no lock. A journal of an
        // unfinished revert does not refuse a stop, which writes no state: a VM that was started outside the server
        // while a journal exists must be stoppable, because a revert, an abandon and `delete_vm` all ask for that.
        let manage::Changing { dom, guard } =
            manage::lock_for_change(self, manage::Target::Powered(name), manage::Checks::Mark)?;
        if !dom.is_active()? {
            return Ok(true);
        }
        if force {
            dom.destroy()
                .map_err(|e| anyhow!("cannot power off '{name}': {}", e.message()))?;
            return Ok(true);
        }
        dom.shutdown()
            .map_err(|e| anyhow!("cannot shut down '{name}': {}", e.message()))?;
        drop(guard);
        let start = Instant::now();
        while dom.is_active()? {
            if start.elapsed() >= wait {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(true)
    }
}

/// libvirt's state name for a VM, e.g. "running" or "shutoff".
pub fn state_name(dom: &Domain) -> &'static str {
    dom.get_state().map_or("unknown", |s| state_label(s.0))
}

/// libvirt's state name for a state number.
pub fn state_label(state: u32) -> &'static str {
    match state {
        sys::VIR_DOMAIN_RUNNING => "running",
        sys::VIR_DOMAIN_BLOCKED => "blocked",
        sys::VIR_DOMAIN_PAUSED => "paused",
        sys::VIR_DOMAIN_SHUTDOWN => "shutting down",
        sys::VIR_DOMAIN_SHUTOFF => "shutoff",
        sys::VIR_DOMAIN_CRASHED => "crashed",
        sys::VIR_DOMAIN_PMSUSPENDED => "suspended",
        _ => "unknown",
    }
}

fn open(uri: &str) -> Result<Connect> {
    Connect::open(Some(uri)).map_err(|e| {
        anyhow!(
            "cannot connect to {uri}: {} (for qemu:///system your user usually needs to be in the 'libvirt' group)",
            e.message()
        )
    })
}

/// `path` with its longest existing ancestor resolved, so a target that does not exist yet still compares by its
/// real location when a parent directory is a symlink.
pub(crate) fn resolve_existing(path: &std::path::Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = cur.canonicalize() {
            return rest.iter().rev().fold(real, |p, c| p.join(c));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// How often a rescan of a pool tries, and how long it waits between tries: up to about 10 s in all.
const REFRESH_TRIES: u32 = 50;
const REFRESH_PAUSE: Duration = Duration::from_millis(200);

/// Why a rescan of a pool failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefreshFailed {
    /// What the caller reports: libvirt's message, or the one that names the template copy that holds the pool.
    pub message: String,
    /// Whether the pool was busy with a volume copy, as opposed to any other failure. A caller that can do without
    /// the rescan may go on after a busy pool and must not after another failure.
    pub busy: bool,
}

impl std::fmt::Display for RefreshFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RefreshFailed {}

impl Hypervisor {
    /// Rescans `pool`, which the caller found on a connection it holds. libvirt refuses a rescan with "pool has
    /// asynchronous jobs running" while a volume is being copied into the pool, so that refusal alone is tried again
    /// after a short pause, up to about 10 s, unless an import or a capture of this server is copying a template: such
    /// a copy takes minutes, and the refusal names it at once.
    ///
    /// The pause is spent while the caller's connection stays in use. A caller that holds none of its own should
    /// call `refresh_disk_pool`.
    ///
    /// # Errors
    ///
    /// Fails with libvirt's message when the rescan fails for any other reason, and when the pool is still busy.
    pub(crate) fn refresh_pool(
        &self,
        pool: &StoragePool,
    ) -> std::result::Result<(), RefreshFailed> {
        retry_while_busy(
            REFRESH_TRIES,
            REFRESH_PAUSE,
            || self.image_reservations.template_in_flight(),
            || {
                pool.refresh(0)
                    .map(drop)
                    .map_err(|e| e.message().to_string())
            },
        )
    }

    /// Rescans `manage.disk_pool`, as `refresh_pool` does, but takes the shared connection for each try only, so that
    /// the pause between tries holds no connection.
    ///
    /// # Errors
    ///
    /// Fails when `manage.disk_pool` is not set or not found, and as `refresh_pool` does.
    pub(crate) fn refresh_disk_pool(&self) -> std::result::Result<(), RefreshFailed> {
        let config = self.config();
        let name = &config.manage.disk_pool;
        retry_while_busy(
            REFRESH_TRIES,
            REFRESH_PAUSE,
            || self.image_reservations.template_in_flight(),
            || {
                self.with_conn(|conn| {
                    let pool = StoragePool::lookup_by_name(conn, name)
                        .map_err(|e| anyhow!("storage pool '{name}': {}", e.message()))?;
                    Ok(pool
                        .refresh(0)
                        .map(drop)
                        .map_err(|e| e.message().to_string()))
                })
                .unwrap_or_else(|e| Err(format!("{e:#}")))
            },
        )
    }
}

/// Whether libvirt's message says the pool is busy with another job.
fn pool_is_busy(message: &str) -> bool {
    message.contains("has asynchronous jobs running")
}

/// The refusal for a rescan while the template `name` is being copied into the pool.
fn copy_message(name: &str) -> String {
    format!(
        "the pool is busy with the copy of template '{name}', which an import or a capture is making, and libvirt \
         refuses a rescan until it ends; try again when it finishes"
    )
}

/// Runs `op` up to `tries` times, `pause` apart, for as long as it fails because the pool is busy. When `copying` names
/// a template copy in flight, a busy pool ends the attempts at once with `copy_message`.
fn retry_while_busy(
    tries: u32,
    pause: Duration,
    copying: impl Fn() -> Option<String>,
    mut op: impl FnMut() -> std::result::Result<(), String>,
) -> std::result::Result<(), RefreshFailed> {
    let mut attempt = 1;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(message) if pool_is_busy(&message) => {
                let message = match copying() {
                    Some(name) => copy_message(&name),
                    None if attempt < tries => {
                        attempt += 1;
                        std::thread::sleep(pause);
                        continue;
                    }
                    None => message,
                };
                return Err(RefreshFailed {
                    message,
                    busy: true,
                });
            }
            Err(message) => {
                return Err(RefreshFailed {
                    message,
                    busy: false,
                });
            }
        }
    }
}

/// The `<target><path>` of a storage pool's XML, if it has one.
pub(crate) fn pool_target(xml: &str) -> Result<Option<PathBuf>> {
    let doc = roxmltree::Document::parse(xml).context("parsing storage pool XML")?;
    Ok(doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("target"))
        .and_then(|t| t.children().find(|n| n.has_tag_name("path")))
        .and_then(|p| p.text())
        .map(|p| PathBuf::from(p.trim()))
        .filter(|p| p.is_absolute()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_target_reads_the_target_path_only() {
        let dir = r#"<pool type="dir"><name>agent-vms</name><source/>
            <target><path>/var/lib/libvirt/images/agent-vms</path></target></pool>"#;
        assert_eq!(
            pool_target(dir).unwrap(),
            Some(PathBuf::from("/var/lib/libvirt/images/agent-vms"))
        );
        let no_target =
            r#"<pool type="rbd"><name>ceph</name><source><name>rbd</name></source></pool>"#;
        assert_eq!(pool_target(no_target).unwrap(), None);
        let source_path = r#"<pool type="logical"><name>vg</name>
            <source><device path="/dev/sdb"/></source><target><path>/dev/vg</path></target></pool>"#;
        assert_eq!(
            pool_target(source_path).unwrap(),
            Some(PathBuf::from("/dev/vg"))
        );
    }

    #[test]
    fn a_missing_pool_target_resolves_through_its_existing_ancestor() {
        let root =
            std::env::temp_dir().join(format!("virtmanager-mcp-pool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real")).unwrap();
        let root = root.canonicalize().unwrap();
        let real = root.join("real");
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            resolve_existing(&link.join("pool/sub")),
            real.join("pool/sub")
        );
        assert_eq!(resolve_existing(&link), real);
        std::fs::remove_dir_all(&root).unwrap();
    }

    const BUSY: &str = "internal error: pool 'agent-vms' has asynchronous jobs running";

    fn failed(message: &str, busy: bool) -> RefreshFailed {
        RefreshFailed {
            message: message.to_string(),
            busy,
        }
    }

    #[test]
    fn a_busy_pool_is_tried_again_and_any_other_error_is_not() {
        let mut calls = 0;
        let outcome = retry_while_busy(
            5,
            Duration::ZERO,
            || None,
            || {
                calls += 1;
                if calls < 3 {
                    Err(BUSY.to_string())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!((outcome, calls), (Ok(()), 3));
        // Another error ends the attempts at once, and its message is the result.
        let mut calls = 0;
        let outcome = retry_while_busy(
            5,
            Duration::ZERO,
            || None,
            || {
                calls += 1;
                Err("pool is not active".to_string())
            },
        );
        assert_eq!(
            (outcome, calls),
            (Err(failed("pool is not active", false)), 1)
        );
        // A pool that stays busy fails after the last try with libvirt's message.
        let mut calls = 0;
        let outcome = retry_while_busy(
            5,
            Duration::ZERO,
            || None,
            || {
                calls += 1;
                Err(BUSY.to_string())
            },
        );
        assert_eq!((outcome, calls), (Err(failed(BUSY, true)), 5));
        assert!(pool_is_busy(BUSY) && !pool_is_busy("no such pool"));
    }

    #[test]
    fn a_busy_pool_fails_at_once_and_names_the_template_copy_that_holds_it() {
        let mut calls = 0;
        let outcome = retry_while_busy(
            50,
            Duration::ZERO,
            || Some("t-big".to_string()),
            || {
                calls += 1;
                Err(BUSY.to_string())
            },
        );
        let failure = outcome.unwrap_err();
        assert_eq!(calls, 1);
        assert!(failure.busy);
        assert!(
            failure.message.contains("template 't-big'") && failure.message.contains("try again"),
            "{}",
            failure.message
        );
        // A copy in flight changes nothing for a rescan that works, or that fails for another reason.
        assert_eq!(
            retry_while_busy(50, Duration::ZERO, || Some("t-big".into()), || Ok(())),
            Ok(())
        );
        assert_eq!(
            retry_while_busy(
                50,
                Duration::ZERO,
                || Some("t-big".into()),
                || Err("pool is not active".into())
            ),
            Err(failed("pool is not active", false))
        );
    }
}
