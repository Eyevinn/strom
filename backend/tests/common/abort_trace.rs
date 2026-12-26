//! Diagnostic for #1814: when a test binary dies of SIGABRT, say which tests
//! were running and print the aborting thread's backtrace, then die of SIGABRT
//! as before.
//!
//! libtest prints a test's name only when it ends, so a GLib assertion that
//! aborts the shared `it` process does not say which test it was.
//!
//! The list holds the tests that have called
//! [`init_static_plugins`](super::init_static_plugins): a test that never does
//! is missing from it. The abort can come from a GStreamer thread, so the list
//! is printed as well as the thread's name.
//!
//! The handler is not async-signal-safe: it allocates, so after heap corruption
//! it may hang or crash. Acceptable only because the process is already dying,
//! in a test.

use std::backtrace::Backtrace;
use std::cell::OnceCell;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::{Mutex, Once, TryLockError};
use std::thread::{self, ThreadId};

/// How long the handler may take before SIGALRM ends the process: a handler
/// stuck on a lock must not turn an abort into a job that runs to its timeout.
const HANDLER_SECONDS: libc::c_uint = 60;

/// The test threads that are running, by name.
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
        let handler = on_abort as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t;
        // SAFETY: `handler` has the signature `signal` expects and lives for
        // the whole process.
        unsafe { libc::signal(libc::SIGABRT, handler) };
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

extern "C" fn on_abort(signal: libc::c_int) {
    // SAFETY: restores the default action, so a second abort from within this
    // handler ends the process instead of entering it again. `alarm` only sets
    // a timer.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::alarm(HANDLER_SECONDS);
    }
    // Each part is built first and written with one call: GLib and GStreamer
    // write to stderr without its Rust lock and would split a line written in
    // pieces. Written to the stream itself, as the test harness captures
    // `eprintln!` and loses the text when the process dies.
    let mut report = format!(
        "\nSIGABRT on thread: {}\n",
        thread::current().name().unwrap_or("<unnamed>")
    );
    // Never wait here: the aborting thread may be the one holding the list.
    let running = match RUNNING.try_lock() {
        Ok(running) => Some(running),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    };
    match running {
        Some(running) => {
            report.push_str("Tests running at the abort:\n");
            for (_, name) in running.iter() {
                let _ = writeln!(report, "  running: {name}");
            }
        }
        None => report.push_str("Tests running at the abort: list is locked\n"),
    }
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
