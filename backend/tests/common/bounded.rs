//! A test scenario with a deadline, for scenarios that make calls with no
//! timeout of their own (`set_state`, a block build).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a scenario may take under [`run_bounded`]. The longest one that uses
/// it waits about 20 s in total by its own sleeps and deadlines, so a run that
/// passes this is stuck. Kept far under the 25 minute limit of the Linux CI job:
/// a green run leaves only a few minutes of it, and a stuck test that holds the
/// `serial(srt)` lock stalls every other SRT test until the job is cancelled,
/// with nothing in the log to say where it was (#1653).
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);

/// What a scenario is doing, readable from the test thread while the scenario
/// thread is stuck. Written only between steps, never from a pad probe: a probe
/// keeps to the atomic counter of [`Progress::count_buffers`].
pub struct Progress {
    stage: Mutex<String>,
    buffers: Mutex<Option<Arc<AtomicU64>>>,
}

impl Progress {
    /// Name what the scenario does next.
    pub fn at(&self, stage: impl Into<String>) {
        *self.stage.lock().unwrap() = stage.into();
    }

    /// A buffer counter for the scenario to add to, shown in the failure.
    pub fn count_buffers(&self) -> Arc<AtomicU64> {
        let counter = Arc::new(AtomicU64::new(0));
        *self.buffers.lock().unwrap() = Some(counter.clone());
        counter
    }
}

/// Run `scenario` on its own thread and wait for it for at most
/// `SCENARIO_TIMEOUT`. See [`run_within`].
pub fn run_bounded<T: Send + 'static>(scenario: impl FnOnce(&Progress) -> T + Send + 'static) -> T {
    run_within(SCENARIO_TIMEOUT, scenario)
}

/// Run `scenario` on its own thread and wait for it for at most `timeout`. On
/// timeout, panic naming the test and the stage it is stuck in, which also
/// releases the test's serial lock. The stuck thread is left behind: it cannot
/// be cancelled, and it ends with the test binary. A panic in the scenario is
/// passed on as it is.
pub fn run_within<T: Send + 'static>(
    timeout: Duration,
    scenario: impl FnOnce(&Progress) -> T + Send + 'static,
) -> T {
    // libtest names the test thread after the test; the scenario thread takes
    // the same name, so its own panics still say which test they are from.
    let test = std::thread::current()
        .name()
        .unwrap_or("scenario")
        .to_string();
    let progress = Arc::new(Progress {
        stage: Mutex::new("not started".to_string()),
        buffers: Mutex::new(None),
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = {
        let progress = progress.clone();
        std::thread::Builder::new()
            .name(test.clone())
            .spawn(move || {
                let _ = tx.send(scenario(&progress));
            })
            .expect("spawn the scenario thread")
    };

    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            let buffers = match progress.buffers.lock().unwrap().as_ref() {
                Some(count) => format!(" ({} buffer(s) counted)", count.load(Ordering::Relaxed)),
                None => String::new(),
            };
            panic!(
                "{test}: still in stage \"{}\" after {timeout:?}{buffers}; \
                 a call with no timeout of its own is stuck (#1653)",
                progress.stage.lock().unwrap()
            )
        }
        // The scenario thread panicked before it sent: surface its own message.
        Err(RecvTimeoutError::Disconnected) => match worker.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("{test}: scenario thread ended without a result"),
        },
    }
}
