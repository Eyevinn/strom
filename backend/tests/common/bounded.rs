//! A test scenario with a deadline, for scenarios that make calls with no
//! timeout of their own (`set_state`, a block build).

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

/// How long a scenario may take under [`run_bounded`]. The longest one that uses
/// it waits about 20 s in total by its own sleeps and deadlines, so a run that
/// passes this is stuck. Kept far under the 25 minute limit of the Linux CI job:
/// a green run leaves only a few minutes of it, and a stuck test that holds the
/// `serial(srt)` lock stalls every other SRT test until the job is cancelled,
/// with nothing in the log to say where it was (#1653).
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the report of [`Progress::on_timeout`] may take before the failure
/// goes on without it.
const REPORT_TIMEOUT: Duration = Duration::from_secs(10);

type Report = Box<dyn FnOnce() -> String + Send>;

/// What a scenario is doing, readable from the test thread while the scenario
/// thread is stuck. Written only between steps, never from a pad probe: a probe
/// keeps to the atomic counter of [`Progress::count_buffers`].
pub struct Progress {
    stage: Mutex<String>,
    buffers: Mutex<Option<Arc<AtomicU64>>>,
    report: Mutex<Option<Report>>,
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

    /// What to add to the failure if the scenario times out from here on. It
    /// runs while the scenario thread is stuck, so it must not wait for that
    /// thread, and it must not hold a strong reference to what the scenario
    /// owns.
    pub fn on_timeout(&self, report: impl FnOnce() -> String + Send + 'static) {
        *self.report.lock().unwrap() = Some(Box::new(report));
    }

    /// The report, on a thread of its own: one that blocks on a lock the stuck
    /// call holds must not take the bound away with it.
    fn timeout_report(&self) -> String {
        let Some(report) = self.report.lock().unwrap().take() else {
            return String::new();
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(report());
        });
        rx.recv_timeout(REPORT_TIMEOUT).unwrap_or_else(|_| {
            "\nthe timeout report did not finish; stderr has the lines it got to".to_string()
        })
    }
}

/// A report for [`Progress::on_timeout`]: every element of `pipeline`, into its
/// bins, with its current and pending state, and each pad whose streaming task
/// is not stopped. Nothing here waits for a state change or takes a stream
/// lock. Each line also goes to stderr as it is read, so a report that stops
/// halfway still shows how far it got.
pub fn pipeline_report(pipeline: &gst::Pipeline) -> impl FnOnce() -> String + Send + 'static {
    let pipeline = pipeline.downgrade();
    move || {
        let Some(pipeline) = pipeline.upgrade() else {
            return "\nthe pipeline is already finalized".to_string();
        };
        let mut report = String::new();
        report_element(&mut report, pipeline.upcast_ref());
        // Bounded: a bin that keeps changing makes the iterator start over.
        for item in pipeline.iterate_recurse().into_iter().take(500) {
            match item {
                Ok(element) => report_element(&mut report, &element),
                Err(error) => report_line(&mut report, format!("element iteration: {error:?}")),
            }
        }
        report
    }
}

fn report_element(report: &mut String, element: &gst::Element) {
    let factory = element
        .factory()
        .map(|f| f.name().to_string())
        .unwrap_or_else(|| "-".to_string());
    // A zero timeout: ask what the state is, do not wait for it.
    let (result, current, pending) = element.state(gst::ClockTime::ZERO);
    report_line(
        report,
        format!(
            "{} [{factory}]: current {current:?}, pending {pending:?}, last change {result:?}",
            element.path_string()
        ),
    );
    for pad in element.pads() {
        let task = pad.task_state();
        if task != gst::TaskState::Stopped {
            report_line(report, format!("    pad {}: task {task:?}", pad.name()));
        }
    }
}

fn report_line(report: &mut String, line: String) {
    let _ = writeln!(std::io::stderr(), "{line}");
    report.push('\n');
    report.push_str(&line);
}

/// Run `scenario` on its own thread and wait for it for at most
/// `SCENARIO_TIMEOUT`. See [`run_within`].
pub fn run_bounded<T: Send + 'static>(scenario: impl FnOnce(&Progress) -> T + Send + 'static) -> T {
    run_within(SCENARIO_TIMEOUT, scenario)
}

/// Run `scenario` on its own thread and wait for it for at most `timeout`. On
/// timeout, panic naming the test and the stage it is stuck in, followed by the
/// report of [`Progress::on_timeout`] if the scenario set one, which also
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
        report: Mutex::new(None),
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
            // Read before the report, which the stuck call may outlast.
            let stage = progress.stage.lock().unwrap().clone();
            let report = progress.timeout_report();
            panic!(
                "{test}: still in stage \"{stage}\" after {timeout:?}{buffers}; \
                 a call with no timeout of its own is stuck (#1653){report}"
            )
        }
        // The scenario thread panicked before it sent: surface its own message.
        Err(RecvTimeoutError::Disconnected) => match worker.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("{test}: scenario thread ended without a result"),
        },
    }
}
