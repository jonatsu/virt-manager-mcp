//! Ending the server without leaving a libvirt stream open.
//!
//! libvirt before 12.8.0 deadlocks its main loop when a client's connection closes while a volume-upload stream of that
//! client is still open (upstream commit `9eb741a439`), and every libvirt call on the host then hangs until libvirtd is
//! restarted. So at exit the server first cancels every copy that holds a stream, so that each copy aborts its
//! stream, and waits a bounded time for them to finish. `Shutdown` is the one flag they all watch, and it lists the
//! work that holds a libvirt stream.
//!
//! Two kinds of work register. A copy that can run for minutes registers with `track`, which refuses it once the exit
//! has begun, and it watches `check` between its writes. A short stream, such as a screenshot or a record, registers
//! with `hold`, which never refuses, because a cancelled import must still read and delete its own record.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

/// How long the server waits at exit for the work that holds a libvirt stream: copies that abort their streams and
/// delete what they made, and the closing of the console streams. An import cleans up in a few calls to libvirt, so work
/// that has not finished in this time is stuck inside a libvirt call, where waiting longer would only delay the exit;
/// the server leaves it and says so.
pub const COPY_WAIT: Duration = Duration::from_secs(10);

/// The message of every refusal and every cancelled copy, so a caller reads one cause.
const MESSAGE: &str = "the server is shutting down";

#[derive(Default)]
struct Inner {
    /// Set under the `active` lock, so that no copy registers after `wait_idle` saw none.
    triggered: AtomicBool,
    /// The running work by number, with a label for the log.
    active: Mutex<BTreeMap<u64, String>>,
    /// Signalled when work ends.
    idle: Condvar,
}

/// The server's shutdown flag, shared by every clone. Once triggered it stays.
#[derive(Clone, Default)]
pub struct Shutdown {
    inner: Arc<Inner>,
}

/// Proof that work holds a libvirt stream. The work ends, for `wait_idle`, when this drops.
pub struct Busy {
    shutdown: Shutdown,
    number: u64,
}

impl std::fmt::Debug for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Busy")
            .field("number", &self.number)
            .finish_non_exhaustive()
    }
}

/// Runs a body on a new thread. A test passes a function that fails instead.
type Spawn = fn(Box<dyn FnOnce() + Send>) -> std::io::Result<()>;

fn spawn_closing(body: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("shutdown-closing".into())
        .spawn(body)
        .map(drop)
}

/// The shutdown flag of this server process, which the code that opens a libvirt stream without a `Hypervisor` at hand
/// registers with. `Hypervisor::shutdown` is a clone of it.
pub fn process() -> &'static Shutdown {
    static PROCESS: OnceLock<Shutdown> = OnceLock::new();
    PROCESS.get_or_init(Shutdown::default)
}

impl Shutdown {
    /// Starts the shutdown: every later `check` and `track` fails.
    pub fn trigger(&self) {
        let _active = self.lock();
        self.inner.triggered.store(true, Ordering::SeqCst);
    }

    /// Whether the shutdown has started. A polling loop stops at its next turn when this is true.
    pub fn is_triggered(&self) -> bool {
        self.inner.triggered.load(Ordering::SeqCst)
    }

    /// Fails once the shutdown has started. A copy calls this between its writes.
    ///
    /// # Errors
    ///
    /// Fails after `trigger`, with the message "the server is shutting down".
    pub fn check(&self) -> Result<()> {
        if self.is_triggered() {
            bail!(MESSAGE);
        }
        Ok(())
    }

    /// Registers a copy called `label` that `wait_idle` waits for until the returned guard drops.
    ///
    /// # Errors
    ///
    /// Fails once the shutdown has started, so that no copy starts after the server stopped waiting for them.
    pub fn track(&self, label: impl Into<String>) -> Result<Busy> {
        let mut active = self.lock();
        self.check()?;
        Ok(self.register(&mut active, label.into()))
    }

    /// Registers a short stream called `label`, as `track` does, but also after the shutdown has started: the cleanup of
    /// a cancelled copy reads and deletes records, and must not be refused.
    pub fn hold(&self, label: impl Into<String>) -> Busy {
        let mut active = self.lock();
        self.register(&mut active, label.into())
    }

    fn register(&self, active: &mut BTreeMap<u64, String>, label: String) -> Busy {
        let number = active.keys().next_back().map_or(0, |last| last + 1);
        active.insert(number, label);
        Busy {
            shutdown: self.clone(),
            number,
        }
    }

    /// Waits up to `bound` for all registered work to end, and returns the labels of what is still running.
    pub fn wait_idle(&self, bound: Duration) -> Vec<String> {
        let started = Instant::now();
        let mut active = self.lock();
        while !active.is_empty() {
            let Some(left) = bound
                .checked_sub(started.elapsed())
                .filter(|d| !d.is_zero())
            else {
                break;
            };
            active = self
                .inner
                .idle
                .wait_timeout(active, left)
                .expect("no thread panics while holding this lock")
                .0;
        }
        active.values().cloned().collect()
    }

    /// Ends the server's work that holds libvirt streams within `bound`, in total. It triggers the shutdown, runs
    /// `closing` on a thread of its own, since closing the console streams joins threads and calls libvirt, and waits
    /// up to `bound` for `closing` and for every registered copy. It returns the labels of what is still running then,
    /// among them `label` when `closing` has not returned, and leaves those running. When no thread can be started,
    /// `closing` never runs, and the result names `label` as not closed.
    pub fn end(
        &self,
        bound: Duration,
        label: &str,
        closing: impl FnOnce() + Send + 'static,
    ) -> Vec<String> {
        self.end_via(spawn_closing, bound, label, closing)
    }

    /// `end` with the thread made by `spawn`, which a test replaces to make the thread fail.
    fn end_via(
        &self,
        spawn: Spawn,
        bound: Duration,
        label: &str,
        closing: impl FnOnce() + Send + 'static,
    ) -> Vec<String> {
        self.trigger();
        let busy = self.hold(label);
        let spawned = spawn(Box::new(move || {
            closing();
            drop(busy);
        }));
        let mut left = self.wait_idle(bound);
        if let Err(e) = spawned {
            tracing::error!("could not start the thread that closes {label}: {e}");
            left.push(format!("{label} (not closed, no thread could be started)"));
        }
        left
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, String>> {
        self.inner
            .active
            .lock()
            .expect("no thread panics while holding this lock")
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        // The work may have panicked, so its guard can drop while the thread unwinds.
        let mut active = self
            .shutdown
            .inner
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&self.number);
        self.shutdown.inner.idle.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// Long enough that a test waiting for a thread never gives up first on a loaded machine.
    const PATIENT: Duration = Duration::from_secs(30);

    #[test]
    fn a_copy_that_finishes_inside_the_bound_is_waited_for() {
        let shutdown = Shutdown::default();
        let busy = shutdown.track("import a").unwrap();
        shutdown.trigger();
        let ender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(busy);
        });
        let started = Instant::now();
        let left = shutdown.wait_idle(PATIENT);
        ender.join().unwrap();
        assert!(left.is_empty(), "{left:?}");
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < PATIENT);
    }

    #[test]
    fn a_copy_that_outlasts_the_bound_is_named_and_left_after_the_bound() {
        let shutdown = Shutdown::default();
        let _stuck = shutdown.track("import b").unwrap();
        let _also = shutdown.track("upload c").unwrap();
        shutdown.trigger();
        let bound = Duration::from_millis(200);
        let started = Instant::now();
        let left = shutdown.wait_idle(bound);
        let waited = started.elapsed();
        assert_eq!(left, ["import b", "upload c"]);
        assert!(waited >= bound, "{waited:?}");
        assert!(waited < PATIENT, "{waited:?}");
    }

    #[test]
    fn waiting_with_no_copy_running_returns_at_once() {
        let shutdown = Shutdown::default();
        shutdown.trigger();
        let started = Instant::now();
        assert!(shutdown.wait_idle(PATIENT).is_empty());
        assert!(started.elapsed() < PATIENT);
    }

    #[test]
    fn a_copy_started_after_the_trigger_is_refused_and_a_check_fails() {
        let shutdown = Shutdown::default();
        shutdown.check().unwrap();
        drop(shutdown.track("before").unwrap());
        shutdown.trigger();
        let refusal = shutdown.track("after").expect_err("refused");
        assert!(
            format!("{refusal:#}").contains("the server is shutting down"),
            "{refusal:#}"
        );
        assert!(shutdown.check().is_err());
        // A refused copy leaves nothing for the exit to wait for.
        assert!(shutdown.wait_idle(Duration::ZERO).is_empty());
    }

    #[test]
    fn a_short_stream_is_held_before_and_after_the_trigger_and_the_exit_waits_for_it() {
        let shutdown = Shutdown::default();
        let (opened, hear) = mpsc::channel();
        let (finish, gate) = mpsc::channel::<()>();
        let held = shutdown.clone();
        let screenshot = std::thread::spawn(move || {
            let _busy = held.hold("screenshot");
            opened.send(()).unwrap();
            gate.recv().unwrap();
        });
        hear.recv_timeout(PATIENT).unwrap();
        shutdown.trigger();
        // A record read by a cancelled import still registers, and is not refused.
        let record = shutdown.hold("record");
        drop(record);

        let left = shutdown.wait_idle(Duration::from_millis(100));
        assert_eq!(left, ["screenshot"]);
        finish.send(()).unwrap();
        assert!(shutdown.wait_idle(PATIENT).is_empty());
        screenshot.join().unwrap();
    }

    #[test]
    fn every_clone_sees_the_trigger() {
        let shutdown = Shutdown::default();
        let clone = shutdown.clone();
        let (seen, hear) = mpsc::channel();
        let watcher = std::thread::spawn(move || {
            while !clone.is_triggered() {
                std::thread::sleep(Duration::from_millis(5));
            }
            seen.send(()).unwrap();
        });
        shutdown.trigger();
        hear.recv_timeout(PATIENT).unwrap();
        watcher.join().unwrap();
    }

    #[test]
    fn ending_returns_within_the_bound_and_names_a_closing_that_has_not_returned() {
        let shutdown = Shutdown::default();
        let _copy = shutdown.track("import d").unwrap();
        let (release, gate) = mpsc::channel::<()>();
        let bound = Duration::from_millis(200);
        let started = Instant::now();
        let left = shutdown.end(bound, "console streams", move || {
            let _ = gate.recv();
        });
        let waited = started.elapsed();
        assert_eq!(left, ["import d", "console streams"]);
        assert!(waited >= bound && waited < PATIENT, "{waited:?}");
        assert!(shutdown.is_triggered());
        // Letting the closing go ends what was left of it.
        release.send(()).unwrap();
    }

    fn no_thread(_body: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
        Err(std::io::Error::other("no threads left"))
    }

    #[test]
    fn ending_without_a_thread_to_close_the_consoles_says_they_were_left() {
        let shutdown = Shutdown::default();
        let left = shutdown.end_via(no_thread, PATIENT, "console streams", || {
            panic!("a closing without a thread runs nothing")
        });
        assert_eq!(
            left,
            ["console streams (not closed, no thread could be started)"]
        );
        assert!(shutdown.is_triggered());
    }

    #[test]
    fn ending_with_a_closing_that_returns_leaves_nothing() {
        let shutdown = Shutdown::default();
        let (done, hear) = mpsc::channel();
        let left = shutdown.end(PATIENT, "console streams", move || done.send(()).unwrap());
        assert!(left.is_empty(), "{left:?}");
        hear.recv_timeout(PATIENT).unwrap();
    }
}
