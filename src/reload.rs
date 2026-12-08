//! Reloading the config file under a running server, on SIGUSR1.
//!
//! A reload repeats the start-up steps (load, command-line overlay, validate) on the path the server started with, then
//! takes only the keys that are safe to change from the result and keeps every other key at its running value.
//! `docs/plans/config-reload-design.md` holds the table of live and restart-only keys. A reload that fails changes
//! nothing.

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use tokio::signal::unix::Signal;

use crate::config::{Config, DisplayOptions, Http, Limits, Manage};
use crate::server::State;
use crate::{manage, templates};

/// What the log shows in place of the bearer token.
const HIDDEN: &str = "(hidden)";

/// What the command line adds to the file. It is applied at start and again at every reload, so that a flag still wins
/// over the file.
#[derive(Debug, Default, Clone)]
pub struct Overlay {
    pub uri: Option<String>,
    pub bind: Option<String>,
    /// The bearer token from the environment, read once at start.
    pub token: Option<String>,
    pub read_only: bool,
    pub allow: Vec<String>,
    pub allow_power: Vec<String>,
    pub share: Vec<PathBuf>,
    pub share_project_dir: bool,
    /// The model directory that `VIRTMANAGER_OCR_DOWNLOAD=1` chose at start, when the file left it unset.
    pub ocr_models: Option<PathBuf>,
}

impl Overlay {
    /// Applies the flags that take part in validation.
    fn apply(&self, config: &mut Config) {
        if let Some(uri) = &self.uri {
            config.uri.clone_from(uri);
        }
        if let Some(bind) = &self.bind {
            config.http.bind.clone_from(bind);
        }
        if let Some(token) = &self.token {
            config.http.token = Some(token.clone());
        }
        config.read_only |= self.read_only;
        config.allowed_vms.extend(self.allow.iter().cloned());
        config.power_vms.extend(self.allow_power.iter().cloned());
        config.host_share_dirs.extend(self.share.iter().cloned());
        config.share_project_dir |= self.share_project_dir;
    }

    /// Applies what the start sets after validation, which a reload repeats so that it finds nothing to report.
    fn apply_after_validation(&self, config: &mut Config) {
        if config.display.ocr_models.is_none() {
            config.display.ocr_models.clone_from(&self.ocr_models);
        }
    }
}

/// Where the config comes from, so that a reload can build it again.
#[derive(Debug, Default, Clone)]
pub struct Source {
    /// The file the server started with: `--config`, or the default path. `None` when neither exists.
    pub path: Option<PathBuf>,
    pub overlay: Overlay,
}

impl Source {
    /// Loads the file, applies the overlay and validates, as the start does. `explicit` tells `Config::load` whether a
    /// missing file is an error, which it is for a reload.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be read or parsed, or the result does not pass `Config::validate`.
    pub fn build(&self, explicit: bool) -> Result<Config> {
        let mut config = match &self.path {
            Some(path) => Config::load(path, explicit)?,
            None => Config::default(),
        };
        self.overlay.apply(&mut config);
        config.validate()?;
        self.overlay.apply_after_validation(&mut config);
        Ok(config)
    }

    /// The path for the log.
    pub fn display_path(&self) -> String {
        self.path.as_deref().map_or_else(
            || "(no config file)".into(),
            |p: &Path| p.display().to_string(),
        )
    }
}

/// A restart-only key whose value in the file differs from the running one.
#[derive(Debug, PartialEq, Eq)]
pub struct Pending {
    pub key: &'static str,
    pub running: String,
    pub file: String,
}

/// What one reload did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The keys whose running value changed.
    pub applied: Vec<&'static str>,
    /// The restart-only keys whose file value differs from the running one.
    pub pending: Vec<Pending>,
    /// Whether the templates changed, so that the log should name the ones that do not pass their checks.
    pub templates_changed: bool,
}

impl Report {
    /// Records a key that takes its value from the file.
    fn live<T: PartialEq>(&mut self, key: &'static str, running: &mut T, file: T) {
        if *running != file {
            *running = file;
            self.applied.push(key);
        }
    }

    /// Records a key that keeps its running value, and notes the file's value when it differs.
    fn restart_only<T: PartialEq + Debug>(&mut self, key: &'static str, running: &T, file: &T) {
        if running != file {
            self.pending.push(Pending {
                key,
                running: format!("{running:?}"),
                file: format!("{file:?}"),
            });
        }
    }

    /// Writes the result to the log: what applied at `info`, each key that needs a restart at `warn`.
    pub fn log(&self, path: &str) {
        if self.applied.is_empty() {
            tracing::info!("config reloaded from {path}: nothing changed that a reload applies");
        } else {
            tracing::info!(
                "config reloaded from {path}: applied {}",
                self.applied.join(", ")
            );
        }
        for Pending { key, running, file } in &self.pending {
            tracing::warn!(
                "needs a restart: {key} is {running} while running and {file} in the file"
            );
        }
    }
}

/// Builds the config from `source` and replaces the one in `cell` with the merge of the two. Nothing changes when the
/// build fails.
///
/// # Errors
///
/// Fails when the file cannot be read, parsed or validated, or the server started without a config file path.
pub fn reload(cell: &RwLock<Arc<Config>>, source: &Source) -> Result<Report> {
    if source.path.is_none() {
        anyhow::bail!("the server started with no config file path, so there is no file to reload");
    }
    let file = source.build(true)?;
    let mut running = cell
        .write()
        .expect("nothing panics while it holds the config lock");
    let (merged, report) = merge(&running, file);
    if !report.applied.is_empty() {
        *running = Arc::new(merged);
    }
    Ok(report)
}

/// Takes the live keys from `file` and every other key from `running`. Both structs and their sections are destructured
/// without a rest pattern, so a new key fails to compile until it is put in one of the two groups below.
fn merge(running: &Config, file: Config) -> (Config, Report) {
    let Config {
        uri,
        allowed_vms,
        power_vms,
        host_share_dirs,
        share_project_dir,
        host_pull_dirs,
        read_only,
        limits,
        http,
        manage,
        display,
    } = file;
    let mut merged = running.clone();
    let mut report = Report::default();

    // Restart-only: grants, switches, and what start-up builds once.
    report.restart_only("uri", &running.uri, &uri);
    report.restart_only("allowed_vms", &running.allowed_vms, &allowed_vms);
    report.restart_only("power_vms", &running.power_vms, &power_vms);
    report.restart_only(
        "host_share_dirs",
        &running.host_share_dirs,
        &host_share_dirs,
    );
    report.restart_only(
        "share_project_dir",
        &running.share_project_dir,
        &share_project_dir,
    );
    report.restart_only("host_pull_dirs", &running.host_pull_dirs, &host_pull_dirs);
    report.restart_only("read_only", &running.read_only, &read_only);

    let Http { bind, token } = http;
    report.restart_only("http.bind", &running.http.bind, &bind);
    if running.http.token != token {
        report.pending.push(Pending {
            key: "http.token",
            running: HIDDEN.into(),
            file: HIDDEN.into(),
        });
    }

    let DisplayOptions { ocr_models } = display;
    report.restart_only(
        "display.ocr_models",
        &running.display.ocr_models,
        &ocr_models,
    );

    // `limits.max_events` is taken once, when the event log is built. Every other limit is read when a call starts.
    let Limits {
        exec_timeout_secs,
        max_output_bytes,
        max_file_read_bytes,
        agent_timeout_secs,
        console_buffer_bytes,
        console_log_bytes,
        max_wait_secs,
        max_pull_bytes,
        max_pull_entries,
        max_transfers,
        max_events,
        max_disk_image_gib,
    } = limits;
    let live = &mut merged.limits;
    report.live(
        "limits.exec_timeout_secs",
        &mut live.exec_timeout_secs,
        exec_timeout_secs,
    );
    report.live(
        "limits.max_output_bytes",
        &mut live.max_output_bytes,
        max_output_bytes,
    );
    report.live(
        "limits.max_file_read_bytes",
        &mut live.max_file_read_bytes,
        max_file_read_bytes,
    );
    report.live(
        "limits.agent_timeout_secs",
        &mut live.agent_timeout_secs,
        agent_timeout_secs,
    );
    report.live(
        "limits.console_buffer_bytes",
        &mut live.console_buffer_bytes,
        console_buffer_bytes,
    );
    report.live(
        "limits.console_log_bytes",
        &mut live.console_log_bytes,
        console_log_bytes,
    );
    report.live(
        "limits.max_wait_secs",
        &mut live.max_wait_secs,
        max_wait_secs,
    );
    report.live(
        "limits.max_pull_bytes",
        &mut live.max_pull_bytes,
        max_pull_bytes,
    );
    report.live(
        "limits.max_pull_entries",
        &mut live.max_pull_entries,
        max_pull_entries,
    );
    report.live(
        "limits.max_transfers",
        &mut live.max_transfers,
        max_transfers,
    );
    report.live(
        "limits.max_disk_image_gib",
        &mut live.max_disk_image_gib,
        max_disk_image_gib,
    );
    report.restart_only("limits.max_events", &running.limits.max_events, &max_events);

    let Manage {
        create,
        delete,
        reconfigure,
        snapshots,
        manage_vms,
        disk_pool,
        iso_dirs,
        networks,
        max_vms,
        max_vcpus,
        max_memory_mib,
        max_total_memory_mib,
        max_disk_gib,
        max_lifetime_minutes,
        templates: file_templates,
        agent_templates,
        max_templates,
        max_template_gib,
        on_crash,
    } = manage;
    let running_manage = &running.manage;
    report.restart_only("manage.create", &running_manage.create, &create);
    report.restart_only("manage.delete", &running_manage.delete, &delete);
    report.restart_only(
        "manage.reconfigure",
        &running_manage.reconfigure,
        &reconfigure,
    );
    report.restart_only("manage.snapshots", &running_manage.snapshots, &snapshots);
    report.restart_only("manage.manage_vms", &running_manage.manage_vms, &manage_vms);
    report.restart_only("manage.disk_pool", &running_manage.disk_pool, &disk_pool);
    report.restart_only("manage.iso_dirs", &running_manage.iso_dirs, &iso_dirs);
    report.restart_only("manage.networks", &running_manage.networks, &networks);
    report.restart_only(
        "manage.agent_templates",
        &running_manage.agent_templates,
        &agent_templates,
    );

    let live = &mut merged.manage;
    report.live("manage.max_vms", &mut live.max_vms, max_vms);
    report.live("manage.max_vcpus", &mut live.max_vcpus, max_vcpus);
    report.live(
        "manage.max_memory_mib",
        &mut live.max_memory_mib,
        max_memory_mib,
    );
    report.live(
        "manage.max_total_memory_mib",
        &mut live.max_total_memory_mib,
        max_total_memory_mib,
    );
    report.live("manage.max_disk_gib", &mut live.max_disk_gib, max_disk_gib);
    report.live(
        "manage.max_lifetime_minutes",
        &mut live.max_lifetime_minutes,
        max_lifetime_minutes,
    );
    report.live(
        "manage.max_templates",
        &mut live.max_templates,
        max_templates,
    );
    report.live(
        "manage.max_template_gib",
        &mut live.max_template_gib,
        max_template_gib,
    );
    report.live("manage.on_crash", &mut live.on_crash, on_crash);

    // The templates reload unless that adds the first source or removes the last, which changes the tool list and
    // whether the sweep thread runs, both fixed at start.
    if file_templates != running_manage.templates {
        let before = std::mem::replace(&mut merged.manage.templates, file_templates);
        if templates::has_source(&merged.manage) == templates::has_source(running_manage) {
            report.applied.push("manage.templates");
            report.templates_changed = true;
        } else {
            let file = std::mem::replace(&mut merged.manage.templates, before);
            report.pending.push(Pending {
                key: "manage.templates (the first template added or the last removed)",
                running: format!("{:?}", running_manage.templates.keys().collect::<Vec<_>>()),
                file: format!("{:?}", file.keys().collect::<Vec<_>>()),
            });
        }
    }
    (merged, report)
}

/// Runs one reload for `state` and logs the result. Call it on a blocking thread, because it reads a file and reads the
/// template records through libvirt.
pub fn run_reload(state: &State, source: &Source) {
    let path = source.display_path();
    match state.hv.reload_config(source) {
        Ok(report) => {
            report.log(&path);
            if report.templates_changed && !state.hv.shutdown.is_triggered() {
                manage::log_template_problems(&state.hv);
            }
        }
        Err(e) => {
            tracing::error!("config reload from {path} failed: {e:#}; keeping the running config");
        }
    }
}

/// Reloads on each SIGUSR1 until the task is aborted. A burst of signals may count as one, which is harmless because
/// a reload is idempotent. A reload that is running when the shutdown starts finishes without opening a stream.
pub async fn listen(state: Arc<State>, source: Arc<Source>, mut signal: Signal) {
    while signal.recv().await.is_some() {
        if state.hv.shutdown.is_triggered() {
            break;
        }
        tracing::info!("SIGUSR1 received");
        let (state, source) = (state.clone(), source.clone());
        let done = tokio::task::spawn_blocking(move || run_reload(&state, &source)).await;
        if let Err(e) = done {
            tracing::error!("config reload ended abnormally: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory in the temp directory that is removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("vmm-reload-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, text: &str) -> PathBuf {
            let path = self.0.join("config.toml");
            std::fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A started server's config cell and source, built from `text` and `overlay`.
    fn start(dir: &Dir, text: &str, overlay: Overlay) -> (RwLock<Arc<Config>>, Source) {
        let source = Source {
            path: Some(dir.write(text)),
            overlay,
        };
        let running = source.build(true).unwrap();
        (RwLock::new(Arc::new(running)), source)
    }

    fn running(cell: &RwLock<Arc<Config>>) -> Arc<Config> {
        cell.read().unwrap().clone()
    }

    fn pending_keys(report: &Report) -> Vec<&str> {
        report.pending.iter().map(|p| p.key).collect()
    }

    const BASE: &str = r#"
allowed_vms = ["vm1"]

[manage]
create = true
disk_pool = "pool1"

[manage.templates.deb]
volume = "deb.qcow2"
"#;

    #[test]
    fn a_reload_that_changes_a_grant_or_a_switch_keeps_the_running_value_and_names_the_key() {
        let dir = Dir::new("grants");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        let before = running(&cell);
        dir.write(
            r#"
allowed_vms = ["vm1", "vm2"]
read_only = true

[manage]
create = true
disk_pool = "pool2"

[manage.templates.deb]
volume = "deb.qcow2"
"#,
        );
        let report = reload(&cell, &source).unwrap();
        let after = running(&cell);
        assert_eq!(after.allowed_vms, ["vm1"]);
        assert_eq!(after.manage.disk_pool, "pool1");
        assert!(!after.read_only);
        let mut keys = pending_keys(&report);
        keys.sort_unstable();
        assert_eq!(keys, ["allowed_vms", "manage.disk_pool", "read_only"]);
        assert!(report.applied.is_empty());
        assert!(
            Arc::ptr_eq(&before, &after),
            "nothing applied, so nothing is replaced"
        );
    }

    /// A config file like `BASE` with extra top-level keys, extra sections before `[manage]`, and extra `[manage]` keys.
    fn file(top: &str, sections: &str, manage: &str) -> String {
        format!(
            "{top}\nallowed_vms = [\"vm1\"]\n{sections}\n[manage]\ncreate = true\ndisk_pool = \"pool1\"\n{manage}\n\
             [manage.templates.deb]\nvolume = \"deb.qcow2\"\n"
        )
    }

    #[test]
    fn every_restart_only_key_keeps_its_running_value() {
        let dir = Dir::new("restart-only");
        let (cell, source) = start(&dir, &file("", "", ""), Overlay::default());
        let before = format!("{:?}", running(&cell));
        let changes = [
            ("uri", file("uri = \"qemu:///session\"", "", "")),
            ("power_vms", file("power_vms = [\"vm1\"]", "", "")),
            ("host_pull_dirs", file("host_pull_dirs = [\"/\"]", "", "")),
            (
                "share_project_dir",
                file("share_project_dir = true", "", ""),
            ),
            ("http.bind", file("", "[http]\nbind = \"127.0.0.1:1\"", "")),
            ("http.token", file("", "[http]\ntoken = \"secret\"", "")),
            (
                "limits.max_events",
                file("", "[limits]\nmax_events = 7", ""),
            ),
            ("manage.delete", file("", "", "delete = true")),
            ("manage.reconfigure", file("", "", "reconfigure = true")),
            ("manage.snapshots", file("", "", "snapshots = true")),
            ("manage.manage_vms", file("", "", "manage_vms = [\"vm1\"]")),
            ("manage.networks", file("", "", "networks = [\"default\"]")),
            (
                "manage.agent_templates",
                file("", "", "agent_templates = true"),
            ),
        ];
        for (key, text) in changes {
            dir.write(&text);
            let report = reload(&cell, &source).unwrap_or_else(|e| panic!("{key}: {e:#}"));
            // `share_project_dir` adds the working directory to `host_share_dirs`, the other key it reports.
            let mut expected = vec![key];
            if key == "share_project_dir" {
                expected.insert(0, "host_share_dirs");
            }
            assert_eq!(pending_keys(&report), expected, "{key}");
            assert!(report.applied.is_empty(), "{key} applied");
            assert_eq!(
                format!("{:?}", running(&cell)),
                before,
                "{key} changed the config"
            );
        }
    }

    #[test]
    fn the_log_never_shows_the_bearer_token() {
        let dir = Dir::new("token");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        dir.write(&format!("{BASE}\n[http]\ntoken = \"hunter2\"\n"));
        let report = reload(&cell, &source).unwrap();
        assert_eq!(pending_keys(&report), ["http.token"]);
        assert!(!format!("{report:?}").contains("hunter2"));
    }

    #[test]
    fn a_file_with_an_unknown_key_or_one_that_fails_validation_keeps_the_old_config_whole() {
        let dir = Dir::new("fail-closed");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        let before = running(&cell);
        let bad = [
            // An unknown key, next to a change that would apply.
            "mystery = 1\n[manage]\nmax_vms = 9\n",
            "[manage]\nmax_vms = 9\nmystery = 1\n",
            // A value that `validate` refuses, next to one that would apply.
            "[manage]\nmax_vms = 9\n[limits]\nmax_wait_secs = 0\n",
            "[manage]\nmax_vms = 9\ncreate = true\n",
            "not toml at all [",
        ];
        for text in bad {
            dir.write(text);
            assert!(reload(&cell, &source).is_err(), "{text:?} reloaded");
            let after = running(&cell);
            assert!(Arc::ptr_eq(&before, &after), "{text:?} replaced the config");
            assert_eq!(after.manage.max_vms, 2);
        }
        std::fs::remove_file(source.path.as_ref().unwrap()).unwrap();
        assert!(reload(&cell, &source).is_err(), "a missing file reloaded");
        assert!(Arc::ptr_eq(&before, &running(&cell)));
    }

    #[test]
    fn a_server_started_with_no_config_path_has_nothing_to_reload() {
        let cell = RwLock::new(Arc::new(Config::default()));
        assert!(reload(&cell, &Source::default()).is_err());
    }

    #[test]
    fn a_flag_still_wins_after_a_reload_of_a_file_that_says_otherwise() {
        let dir = Dir::new("flags");
        let overlay = Overlay {
            read_only: true,
            allow: vec!["flagged".into()],
            ..Overlay::default()
        };
        let (cell, source) = start(&dir, "read_only = false\n", overlay);
        assert!(running(&cell).read_only);
        dir.write("read_only = false\nallowed_vms = []\n[manage]\nmax_vms = 3\n");
        let report = reload(&cell, &source).unwrap();
        let after = running(&cell);
        assert!(after.read_only, "--read-only was undone");
        assert_eq!(after.allowed_vms, ["flagged"]);
        assert_eq!(report.applied, ["manage.max_vms"]);
        assert!(
            report.pending.is_empty(),
            "a flag is not a difference: {:?}",
            report.pending
        );
    }

    #[test]
    fn a_template_added_to_a_config_that_has_one_is_found_by_the_next_call() {
        let dir = Dir::new("add-template");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        assert!(!running(&cell).manage.templates.contains_key("fed"));
        dir.write(&format!(
            "{BASE}\n[manage.templates.fed]\nvolume = \"fed.qcow2\"\n"
        ));
        let report = reload(&cell, &source).unwrap();
        assert_eq!(report.applied, ["manage.templates"]);
        assert!(report.templates_changed);
        let after = running(&cell);
        assert_eq!(
            templates::names(&after.manage).collect::<Vec<_>>(),
            ["deb", "fed"]
        );
        assert_eq!(after.manage.templates["fed"].volume, "fed.qcow2");
    }

    #[test]
    fn a_reload_that_adds_the_first_template_or_removes_the_last_keeps_the_running_templates() {
        let dir = Dir::new("flip");
        let none = "[manage]\ncreate = true\ndisk_pool = \"pool1\"\n";
        let (cell, source) = start(&dir, none, Overlay::default());
        let before = running(&cell);
        dir.write(&format!(
            "{none}\n[manage.templates.deb]\nvolume = \"deb.qcow2\"\n"
        ));
        let report = reload(&cell, &source).unwrap();
        assert!(report.applied.is_empty() && !report.templates_changed);
        assert_eq!(report.pending.len(), 1);
        assert!(report.pending[0].key.starts_with("manage.templates"));
        assert!(Arc::ptr_eq(&before, &running(&cell)));
        assert!(!templates::has_source(&running(&cell).manage));

        let dir = Dir::new("flip-last");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        dir.write(none);
        let report = reload(&cell, &source).unwrap();
        assert!(report.applied.is_empty() && !report.templates_changed);
        assert!(
            report
                .pending
                .iter()
                .any(|p| p.key.starts_with("manage.templates"))
        );
        assert!(running(&cell).manage.templates.contains_key("deb"));
    }

    #[test]
    fn the_flip_keeps_the_templates_but_still_applies_the_other_live_keys() {
        let dir = Dir::new("flip-and-caps");
        let none = "[manage]\ncreate = true\ndisk_pool = \"pool1\"\n";
        let (cell, source) = start(&dir, none, Overlay::default());
        dir.write(
            "[manage]\ncreate = true\ndisk_pool = \"pool1\"\nmax_vms = 5\n\
             [manage.templates.deb]\nvolume = \"deb.qcow2\"\n",
        );
        let report = reload(&cell, &source).unwrap();
        assert_eq!(report.applied, ["manage.max_vms"]);
        assert_eq!(running(&cell).manage.max_vms, 5);
        assert!(running(&cell).manage.templates.is_empty());
    }

    #[test]
    fn a_changed_cap_and_a_changed_limit_apply() {
        let dir = Dir::new("caps");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        dir.write(
            r#"
allowed_vms = ["vm1"]

[limits]
max_wait_secs = 30
max_transfers = 2
console_buffer_bytes = 4096

[manage]
create = true
disk_pool = "pool1"
max_vms = 6
max_vcpus = 8
max_memory_mib = 8192
max_total_memory_mib = 16384
max_disk_gib = 64
max_lifetime_minutes = 60
max_templates = 9
max_template_gib = 200
on_crash = "destroy"

[manage.templates.deb]
volume = "deb.qcow2"
"#,
        );
        let report = reload(&cell, &source).unwrap();
        let after = running(&cell);
        assert_eq!(after.manage.max_vms, 6);
        assert_eq!(after.manage.max_vcpus, 8);
        assert_eq!(after.manage.max_memory_mib, 8192);
        assert_eq!(after.manage.max_total_memory_mib, Some(16384));
        assert_eq!(after.manage.max_disk_gib, 64);
        assert_eq!(after.manage.max_lifetime_minutes, 60);
        assert_eq!(after.manage.max_templates, 9);
        assert_eq!(after.manage.max_template_gib, 200);
        assert_eq!(after.manage.on_crash, crate::config::OnCrash::Destroy);
        assert_eq!(after.limits.max_wait_secs, 30);
        assert_eq!(after.limits.max_transfers, 2);
        assert_eq!(after.limits.console_buffer_bytes, 4096);
        assert!(report.pending.is_empty());
        assert_eq!(report.applied.len(), 12);
        assert!(!report.templates_changed);
    }

    #[test]
    fn a_reload_of_an_unchanged_file_changes_nothing() {
        let dir = Dir::new("unchanged");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        let before = running(&cell);
        let report = reload(&cell, &source).unwrap();
        assert_eq!(report, Report::default());
        assert!(Arc::ptr_eq(&before, &running(&cell)));
    }

    #[test]
    fn a_snapshot_taken_before_a_reload_keeps_its_values() {
        let dir = Dir::new("snapshot");
        let (cell, source) = start(&dir, BASE, Overlay::default());
        let snapshot = running(&cell);
        dir.write(&format!("{BASE}\n[limits]\nmax_wait_secs = 5\n"));
        reload(&cell, &source).unwrap();
        assert_eq!(snapshot.limits.max_wait_secs, 50);
        assert_eq!(running(&cell).limits.max_wait_secs, 5);
    }
}
