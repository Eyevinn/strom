//! Diagnostic for #1918: when a test binary dies of an access violation on
//! Windows, say which tests were running and print the faulting thread's
//! backtrace, then die with `0xc0000005` as before. The list of running tests
//! is the one of [`abort_trace`](super::abort_trace).
//!
//! It is an unhandled-exception filter, not a vectored handler: a vectored
//! handler also sees exceptions that GStreamer or a driver handles itself.
//! Code loaded later that sets its own filter replaces this one.
//!
//! The handler allocates and takes the locks of stderr and of the backtrace, so
//! after heap corruption, or a fault under one of those locks, it may hang or
//! fault again. It never waits for the list of running tests, which it writes
//! before the backtrace. A watchdog ends a handler that hangs after that.

use std::backtrace::Backtrace;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows::Win32::System::Diagnostics::Debug::{
    SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    LPTOP_LEVEL_EXCEPTION_FILTER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId, TerminateProcess};

/// First line of the report.
pub const ACCESS_VIOLATION_HEADER: &str = "ACCESS VIOLATION: a test binary is crashing";

/// How long the handler may take before the watchdog ends the process.
const HANDLER_DEADLINE: Duration = Duration::from_secs(60);

/// The filter that was installed before this one, the C runtime's as a rule.
static PREVIOUS: OnceLock<LPTOP_LEVEL_EXCEPTION_FILTER> = OnceLock::new();

/// The OS id of the thread writing the report, 0 before there is one.
static REPORTER: AtomicU32 = AtomicU32::new(0);

/// Install the filter. Called once, by
/// [`abort_trace`](super::abort_trace)'s `watch_this_thread`.
pub(super) fn install() {
    // SAFETY: `on_unhandled_exception` has the signature of a filter and lives
    // for the whole process.
    let previous = unsafe { SetUnhandledExceptionFilter(Some(on_unhandled_exception)) };
    let _ = PREVIOUS.set(previous);
}

unsafe extern "system" fn on_unhandled_exception(info: *const EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows passes a valid `EXCEPTION_POINTERS` with a valid record,
    // both alive until this filter returns.
    let record = unsafe { info.as_ref().and_then(|info| info.ExceptionRecord.as_ref()) };
    let Some(record) = record.filter(|r| r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION) else {
        // Not ours: an uncaught C++ exception, say, goes where it went before.
        return match PREVIOUS.get().copied().flatten() {
            // SAFETY: the filter Windows had installed, given what Windows gave.
            Some(previous) => unsafe { previous(info) },
            None => EXCEPTION_CONTINUE_SEARCH,
        };
    };

    // SAFETY: has no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    if let Err(reporter) =
        REPORTER.compare_exchange(0, thread_id, Ordering::SeqCst, Ordering::SeqCst)
    {
        // A second thread must not end the process in the middle of the first
        // one's report. A fault inside the report itself goes straight on.
        if reporter != thread_id {
            thread::sleep(HANDLER_DEADLINE);
        }
        return EXCEPTION_CONTINUE_SEARCH;
    }

    // Written to the stream itself, as the test harness captures `eprintln!` and
    // loses the text when the process dies. The header goes first, before
    // anything allocates.
    for part in ["\n", ACCESS_VIOLATION_HEADER, "\n"] {
        let _ = std::io::stderr().write_all(part.as_bytes());
    }
    // Each further part is built first and written with one call: GLib and
    // GStreamer write to stderr without its Rust lock and would split a line
    // written in pieces.
    let mut report = format!(
        "Exception at {:p} on OS thread {thread_id}\n",
        record.ExceptionAddress
    );
    if record.NumberParameters >= 2 {
        let access = match record.ExceptionInformation[0] {
            0 => "reading",
            1 => "writing",
            _ => "executing",
        };
        let _ = writeln!(
            report,
            "Faulted {access} address {:#x}",
            record.ExceptionInformation[1]
        );
    }
    super::abort_trace::list_running(&mut report);
    let _ = std::io::stderr().write_all(report.as_bytes());

    // Started here, not in `install`, so that no test process carries an extra
    // thread: some tests count them.
    let _ = thread::Builder::new().spawn(|| {
        thread::sleep(HANDLER_DEADLINE);
        // SAFETY: ends this process, which is crashing, with the code it was
        // crashing with.
        let _ =
            unsafe { TerminateProcess(GetCurrentProcess(), EXCEPTION_ACCESS_VIOLATION.0 as u32) };
    });

    // After the list, which must not be lost if naming the thread fails.
    let name = format!(
        "Access violation on thread: {}\n",
        thread::current().name().unwrap_or("<unnamed>")
    );
    let _ = std::io::stderr().write_all(name.as_bytes());
    let backtrace = format!(
        "Backtrace of the faulting thread:\n{}\n",
        Backtrace::force_capture()
    );
    let _ = std::io::stderr().write_all(backtrace.as_bytes());
    // The default handling goes on and ends the process with `0xc0000005`.
    EXCEPTION_CONTINUE_SEARCH
}
