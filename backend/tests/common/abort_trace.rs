//! Diagnostic for #1814 and #1691: when a test binary dies of SIGABRT, say
//! which tests were running and print the aborting thread's backtrace, then die
//! of SIGABRT as before. The list of running tests is shared with the Windows
//! report of an access violation, `crash_trace_windows` (#1918); the rest of
//! this file about signals is Unix-only.
//!
//! libtest prints a test's name only when it ends, so a GLib assertion that
//! aborts the shared `it` process does not say which test it was.
//!
//! The list holds the named threads that have called
//! [`init_static_plugins`](super::init_static_plugins) and have not ended.
//! libtest names a test's thread after the test, so most entries are tests, but
//! any other named thread that calls it is listed too, such as a runtime worker.
//! A test that never calls it is missing. The abort can come from a GStreamer
//! thread, so the list is printed as well as the thread's name.
//!
//! The handler is not async-signal-safe: it allocates, so after heap corruption
//! it may hang or crash. Acceptable only because the process is already dying,
//! in a test. [`ABORT_HEADER`] is written before the first allocation, so an
//! abort raised with the allocator's lock held still says that it happened.

#[cfg(unix)]
use std::backtrace::Backtrace;
use std::cell::OnceCell;
use std::fmt::Write as _;
use std::io::Read as _;
#[cfg(unix)]
use std::io::Write as _;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Mutex, Once, TryLockError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// First line of the report.
#[cfg(unix)]
pub const ABORT_HEADER: &str = "SIGABRT: a test binary is aborting";

/// How long the handler may take before SIGALRM ends the process: a handler
/// stuck on a lock must not turn an abort into a job that runs to its timeout.
#[cfg(unix)]
const HANDLER_SECONDS: libc::c_uint = 60;

/// How long [`run_until_abort`] waits for its child. Longer than the 60 s a
/// report handler may take on either platform, so a hung handler is reported
/// by how it ended the child.
const CHILD_DEADLINE: Duration = Duration::from_secs(120);

/// The listed threads that are running, by name.
static RUNNING: Mutex<Vec<(ThreadId, String)>> = Mutex::new(Vec::new());

/// Takes its thread off [`RUNNING`] when the thread ends.
struct Running(ThreadId);

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(mut running) = RUNNING.lock() {
            running.retain(|(id, _)| *id != self.0);
        }
    }
}

thread_local! {
    static THIS_THREAD: OnceCell<Running> = const { OnceCell::new() };
}

/// Install the handler, once, and list the calling thread as running until it
/// ends. libtest names each test's thread after the test.
pub(super) fn watch_this_thread() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        #[cfg(unix)]
        {
            let handler = on_abort as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t;
            // SAFETY: `handler` has the signature `signal` expects and lives
            // for the whole process.
            unsafe { libc::signal(libc::SIGABRT, handler) };
        }
        #[cfg(windows)]
        super::crash_trace_windows::install();
    });
    THIS_THREAD.with(|this| {
        this.get_or_init(|| {
            let current = thread::current();
            if let (Some(name), Ok(mut running)) = (current.name(), RUNNING.lock()) {
                running.push((current.id(), name.to_owned()));
            }
            Running(current.id())
        });
    });
}

/// Append the list of running threads to a report. Never waits for the list:
/// the crashing thread may be the one holding it.
pub(super) fn list_running(report: &mut String) {
    let running = match RUNNING.try_lock() {
        Ok(running) => Some(running),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    };
    match running {
        Some(running) => {
            report.push_str("Threads of `init_static_plugins` callers still running:\n");
            for (_, name) in running.iter() {
                let _ = writeln!(report, "  running: {name}");
            }
        }
        None => report.push_str("Threads still running: the list is locked\n"),
    }
}

#[cfg(unix)]
extern "C" fn on_abort(signal: libc::c_int) {
    // SAFETY: restores the default action, so a second abort from within this
    // handler ends the process instead of entering it again. The default action
    // of SIGALRM ends the process if the handler is still running by then. All
    // of these calls, and `write` from a constant, are async-signal-safe.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        libc::alarm(HANDLER_SECONDS);
        for part in ["\n", ABORT_HEADER, "\n"] {
            libc::write(libc::STDERR_FILENO, part.as_ptr().cast(), part.len());
        }
    }
    // Each further part is built first and written with one call: GLib and GStreamer
    // write to stderr without its Rust lock and would split a line written in
    // pieces. Written to the stream itself, as the test harness captures
    // `eprintln!` and loses the text when the process dies.
    let mut report = format!(
        "SIGABRT on thread: {}\n",
        thread::current().name().unwrap_or("<unnamed>")
    );
    list_running(&mut report);
    // Before the backtrace, which is the part most likely to crash or hang.
    let _ = std::io::stderr().write_all(report.as_bytes());
    let backtrace = format!(
        "Backtrace of the aborting thread:\n{}\n",
        Backtrace::force_capture()
    );
    let _ = std::io::stderr().write_all(backtrace.as_bytes());
    // SAFETY: raises the signal whose default action was just restored.
    unsafe { libc::raise(signal) };
}

/// Run this test binary again with only `test` and with `child_env` set, for
/// the test that guards a report (SIGABRT here, an access violation on
/// Windows): how the child ended and what it wrote to stderr. Panics if the
/// child does not end within [`CHILD_DEADLINE`].
pub fn run_until_abort(test: &str, child_env: &str) -> (ExitStatus, String) {
    let mut child = Command::new(std::env::current_exe().expect("path of this test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(child_env, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the test binary starts again");

    // Read while waiting, so a full pipe cannot block the child.
    let mut pipe = child.stderr.take().expect("stderr is piped");
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });

    let deadline = Instant::now() + CHILD_DEADLINE;
    loop {
        if let Some(status) = child.try_wait().expect("the child can be polled") {
            return (status, reader.join().expect("stderr reader"));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "{test} did not end within {CHILD_DEADLINE:?} and was killed; stderr:\n{}",
                reader.join().unwrap_or_default()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}
