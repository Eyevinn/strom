//! A test scenario with a deadline, for scenarios that make calls with no
//! timeout of their own (`set_state`, a block build). A scenario that passes
//! its deadline is reported with the stage it named and, on Unix, the stuck
//! thread's backtrace (#1339).

use std::cell::OnceCell;
use std::future::Future;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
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

/// How long a whole stinger test may take. Past the stinger rig's 150 s
/// `START_LIMIT` plus one 60 s `CALL_LIMIT`, so the deadline that names one call
/// fires first where it can, and far under the CI job's own limit (#1339).
pub const STINGER_TIMEOUT: Duration = Duration::from_secs(240);

/// The scenario thread's stack. The default 2 MiB is what libtest gives a test
/// thread, and a large async body of a debug build overflowed it there once it
/// was run through [`run_async_within`] (#1959).
const SCENARIO_STACK: usize = 8 * 1024 * 1024;

/// How long the report of [`Progress::on_timeout`] may take before the failure
/// goes on without it.
const REPORT_TIMEOUT: Duration = Duration::from_secs(10);

type Report = Box<dyn FnOnce() -> String + Send>;

thread_local! {
    /// Set on a scenario thread, for [`stage`].
    static SCENARIO: OnceCell<Arc<Progress>> = const { OnceCell::new() };
}

/// [`Progress::at`] for code that is not handed the [`Progress`]. Does nothing
/// on any thread but a scenario's own, so not from a spawned task either.
pub fn stage(stage: impl Into<String>) {
    SCENARIO.with(|scenario| {
        if let Some(progress) = scenario.get() {
            progress.at(stage);
        }
    });
}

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

/// A multi-thread runtime, as `#[tokio::test(flavor = "multi_thread",
/// worker_threads = 4)]` builds, and `body` driven on the calling thread.
pub fn block_on_runtime<F: Future>(body: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build the scenario's runtime")
        .block_on(body)
}

/// [`run_within`] for an async test body. The runtime is built on the scenario
/// thread, so that thread is the one that polls the body: a synchronous call
/// that blocks it, which no deadline inside the body can end, is what the
/// backtrace shows. An await that is never ready leaves the thread parked in
/// the runtime, and only the stage says which one it was.
pub fn run_async_within<F>(
    timeout: Duration,
    body: impl FnOnce() -> F + Send + 'static,
) -> F::Output
where
    F: Future,
    F::Output: Send + 'static,
{
    run_within(timeout, move |progress| {
        progress.at("the test body");
        // Called inside the runtime, as the code of a `#[tokio::test]` is.
        // Boxed, so that a large body is not moved by value into `block_on`:
        // in a debug build each such move can take its size in stack again.
        block_on_runtime(async move { Box::pin(body()).await })
    })
}

/// Run `scenario` on its own thread and wait for it for at most `timeout`. On
/// timeout, panic naming the test and the stage it is stuck in, followed by the
/// stuck thread's backtrace (Unix only) and the report of
/// [`Progress::on_timeout`] if the scenario set one, which also releases the
/// test's serial lock. The stuck thread is left behind: it cannot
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
            .stack_size(SCENARIO_STACK)
            .spawn(move || {
                SCENARIO.with(|this| {
                    let _ = this.set(progress.clone());
                });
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
            let headline = format!(
                "{test}: still in stage \"{stage}\" after {timeout:?}{buffers}; \
                 a call with no timeout of its own is stuck (#1653)"
            );
            // Also straight to stderr, past libtest's capture: it shows a
            // panic message only once the whole binary has ended, which a
            // stuck thread elsewhere can prevent. First, in case what follows
            // gets stuck on a lock the stuck thread holds.
            let _ = writeln!(std::io::stderr(), "{headline}");
            let _ = stuck_thread_backtrace(&worker);
            let backtrace = String::new();
            let _ = writeln!(std::io::stderr(), "{backtrace}");
            let report = progress.timeout_report();
            panic!("{headline}{backtrace}{report}")
        }
        // The scenario thread panicked before it sent: surface its own message.
        Err(RecvTimeoutError::Disconnected) => match worker.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("{test}: scenario thread ended without a result"),
        },
    }
}

/// How long the stuck thread may take to hand over its backtrace, and how long
/// resolving its symbols may take.
#[cfg(unix)]
const BACKTRACE_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(not(unix))]
fn stuck_thread_backtrace<T>(_thread: &JoinHandle<T>) -> String {
    "\nno backtrace of the stuck thread on this platform".to_string()
}

#[cfg(unix)]
fn stuck_thread_backtrace<T>(thread: &JoinHandle<T>) -> String {
    let Some(backtrace) = stuck::capture(thread) else {
        return "\nthe stuck thread did not hand over a backtrace".to_string();
    };
    // Symbols are resolved here, outside the signal handler, and on a thread of
    // their own: a stuck call that holds the loader lock would block it.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(format!("\nBacktrace of the stuck thread:\n{backtrace}"));
    });
    rx.recv_timeout(BACKTRACE_TIMEOUT)
        .unwrap_or_else(|_| "\nresolving its backtrace did not finish".to_string())
}

/// Ask another thread for its backtrace, by sending it a signal whose handler
/// captures one.
///
/// The signal is SIGURG: GLib and GStreamer install no handler for it
/// (`g_unix_signal_add` does not take it), nothing in a test sends it, and its
/// default action is to ignore it, so a handler that something else resets
/// costs the backtrace, not the process.
///
/// The handler is not async-signal-safe: it allocates and takes locks, so a
/// thread interrupted inside the allocator may never return from it. Acceptable
/// only because the test has already failed, in a test binary, and the waiting
/// side is bounded and has written the stage to stderr before it asks.
#[cfg(unix)]
mod stuck {
    use std::backtrace::Backtrace;
    use std::os::unix::thread::JoinHandleExt;
    use std::sync::{Mutex, PoisonError};
    use std::thread::{JoinHandle, ThreadId};
    use std::time::Instant;

    const SIGNAL: libc::c_int = libc::SIGURG;

    /// What the handler captured, and on which thread.
    static CAPTURED: Mutex<Option<(ThreadId, Backtrace)>> = Mutex::new(None);
    /// Two scenarios that time out together share [`CAPTURED`].
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// `errno` of the calling thread, or null where it is not known how to
    /// reach it.
    #[cfg(target_os = "linux")]
    fn errno_location() -> *mut libc::c_int {
        // SAFETY: returns the address of a thread-local, with no precondition.
        unsafe { libc::__errno_location() }
    }

    #[cfg(target_os = "macos")]
    fn errno_location() -> *mut libc::c_int {
        // SAFETY: returns the address of a thread-local, with no precondition.
        unsafe { libc::__error() }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn errno_location() -> *mut libc::c_int {
        std::ptr::null_mut()
    }

    extern "C" fn on_stall(_: libc::c_int) {
        let errno = errno_location();
        // SAFETY: null, or this thread's `errno`.
        let saved = unsafe { errno.as_ref().copied() };
        let backtrace = Backtrace::force_capture();
        // Only this handler and the waiting thread lock it, and the signal is
        // blocked while the handler runs, so this cannot wait on itself.
        *CAPTURED.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((std::thread::current().id(), backtrace));
        if let Some(saved) = saved {
            // SAFETY: not null, as it was read from.
            unsafe { *errno = saved };
        }
    }

    /// The backtrace of `thread` as it is now, or `None` if it has ended or
    /// does not answer in time.
    pub(super) fn capture<T>(thread: &JoinHandle<T>) -> Option<Backtrace> {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let handler = on_stall as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t;
        // SAFETY: a zeroed `sigaction` is a valid one, `handler` has the
        // signature a handler without SA_SIGINFO takes and lives for the whole
        // process. The thread has not been joined, so its id is still valid.
        let sent = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(SIGNAL, &action, std::ptr::null_mut()) != 0 {
                return None;
            }
            libc::pthread_kill(thread.as_pthread_t(), SIGNAL)
        };
        if sent != 0 {
            return None;
        }
        let deadline = Instant::now() + super::BACKTRACE_TIMEOUT;
        while Instant::now() < deadline {
            let captured = CAPTURED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            // One from an earlier request that answered late is dropped.
            if let Some((id, backtrace)) = captured {
                if id == thread.thread().id() {
                    return Some(backtrace);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        None
    }
}
