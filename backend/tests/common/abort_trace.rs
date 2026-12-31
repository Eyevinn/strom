//! Diagnostic for #1814 and #1691: when a test binary dies of SIGABRT, say
//! which tests were running and print the aborting thread's backtrace, then die
//! of SIGABRT as before. The list of running tests is shared with the Windows
//! report of an access violation, `crash_trace_windows` (#1918); the rest of
//! this file about signals is Unix-only.
//!
//! The report also gives the runtime GStreamer and GLib versions and, with
//! glibc and on macOS, every frame as object file and offset from
//! `backtrace_symbols_fd` (#1691): a distribution library without symbols shows
//! as `<unknown>` in Rust's backtrace, and its offset can be resolved later.
//!
//! libtest prints a test's name only when it ends, so a GLib assertion that
//! aborts the shared `it` process does not say which test it was.
//!
//! SIGSEGV and SIGBUS are reported the same way (#1973), in two steps, because
//! the Rust runtime has its own handler for them that reports a stack overflow.
//! [`on_fault`] runs first, on the alternate signal stack where the thread has
//! one, and only hands over to the handler that was there before. The runtime's
//! handler either aborts (a stack overflow) or restores the default action and
//! returns (any other fault). In the second case `on_fault` installs the report
//! and returns, the fault happens again, and the report runs on the thread's own
//! stack: an alternate stack is too small for a backtrace.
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
//! in a test. [`ABORT_HEADER`], the versions and the native frames are written
//! before the first allocation, so an abort raised with the allocator's lock
//! held still says that it happened.

#[cfg(unix)]
use std::backtrace::Backtrace;
use std::cell::OnceCell;
#[cfg(unix)]
use std::ffi::c_void;
use std::fmt::Write as _;
use std::io::Read as _;
#[cfg(unix)]
use std::io::Write as _;
use std::process::{Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::{Mutex, MutexGuard, Once, TryLockError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// First line of the report.
#[cfg(unix)]
pub const ABORT_HEADER: &str = "SIGABRT: a test binary is aborting";

/// First line of the report of a SIGSEGV.
#[cfg(unix)]
pub const SEGV_HEADER: &str = "SIGSEGV: a test binary is crashing";

/// First line of the report of a SIGBUS.
#[cfg(unix)]
pub const BUS_HEADER: &str = "SIGBUS: a test binary is crashing";

/// A handler installed without and with `SA_SIGINFO`.
#[cfg(unix)]
type PlainHandler = extern "C" fn(libc::c_int);
#[cfg(unix)]
type InfoHandler = extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut c_void);

/// The actions SIGSEGV and SIGBUS had before [`on_fault`] replaced them.
#[cfg(unix)]
static PREVIOUS_SEGV: OnceLock<libc::sigaction> = OnceLock::new();
#[cfg(unix)]
static PREVIOUS_BUS: OnceLock<libc::sigaction> = OnceLock::new();

/// The line of the report with the runtime versions, built when the handlers
/// are installed: the handler must not allocate to say it.
#[cfg(unix)]
static VERSIONS: OnceLock<String> = OnceLock::new();

// GLib's runtime version, as opposed to the one of the headers it was built
// against.
#[cfg(unix)]
extern "C" {
    static glib_major_version: libc::c_uint;
    static glib_minor_version: libc::c_uint;
    static glib_micro_version: libc::c_uint;
}

// `execinfo.h`, which glibc and macOS have.
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
extern "C" {
    fn backtrace(buffer: *mut *mut c_void, size: libc::c_int) -> libc::c_int;
    fn backtrace_symbols_fd(buffer: *const *mut c_void, size: libc::c_int, fd: libc::c_int);
}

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

/// Install the handlers, once, and list the calling thread as running until it
/// ends. libtest names each test's thread after the test.
pub(super) fn watch_this_thread() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        #[cfg(unix)]
        {
            // Both before the handlers that need them are installed.
            let _ = VERSIONS.set(versions_line());
            load_backtrace();
            let handler = report as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t;
            // SAFETY: `handler` has the signature `signal` expects and lives
            // for the whole process.
            unsafe { libc::signal(libc::SIGABRT, handler) };
            chain_fault_handler(libc::SIGSEGV, &PREVIOUS_SEGV);
            chain_fault_handler(libc::SIGBUS, &PREVIOUS_BUS);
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

/// The line that gives the runtime GStreamer and GLib versions.
#[cfg(unix)]
fn versions_line() -> String {
    let (major, minor, micro, _) = gstreamer::version();
    // SAFETY: constants that GLib exports and never writes.
    let (glib_major, glib_minor, glib_micro) =
        unsafe { (glib_major_version, glib_minor_version, glib_micro_version) };
    format!(
        "Runtime versions: GStreamer {major}.{minor}.{micro}, \
         GLib {glib_major}.{glib_minor}.{glib_micro}\n"
    )
}

/// glibc loads libgcc on the first `backtrace` call, which allocates. Make that
/// call now, so the one in the handler does not.
#[cfg(unix)]
fn load_backtrace() {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    {
        let mut frame = [std::ptr::null_mut::<c_void>(); 1];
        // SAFETY: `frame` has room for the one entry asked for.
        unsafe { backtrace(frame.as_mut_ptr(), 1) };
    }
}

/// Write every frame of this thread to stderr as object file and offset,
/// without allocating. Nothing where there is no `execinfo.h`.
#[cfg(unix)]
fn write_native_frames() {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    {
        const HEADER: &str = "Native frames (object and offset):\n";
        let mut frames = [std::ptr::null_mut::<c_void>(); 128];
        // SAFETY: `write` gets a constant and its length; `backtrace` fills at
        // most `frames.len()` entries and returns how many, which is what
        // `backtrace_symbols_fd` then reads.
        unsafe {
            libc::write(libc::STDERR_FILENO, HEADER.as_ptr().cast(), HEADER.len());
            let count = backtrace(frames.as_mut_ptr(), frames.len() as libc::c_int);
            backtrace_symbols_fd(frames.as_ptr(), count, libc::STDERR_FILENO);
        }
    }
}

/// [`RUNNING`], or `None` when it is locked: never waits.
fn try_running() -> Option<MutexGuard<'static, Vec<(ThreadId, String)>>> {
    match RUNNING.try_lock() {
        Ok(running) => Some(running),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The names of the listed threads that are running, or `None` when the list is
/// locked. For a test's own failure message (#2080).
pub fn running_names() -> Option<Vec<String>> {
    let running = try_running()?;
    Some(running.iter().map(|(_, name)| name.clone()).collect())
}

/// Append the list of running threads to a report. Never waits for the list:
/// the crashing thread may be the one holding it.
pub(super) fn list_running(report: &mut String) {
    match try_running() {
        Some(running) => {
            report.push_str("Threads of `init_static_plugins` callers still running:\n");
            for (_, name) in running.iter() {
                let _ = writeln!(report, "  running: {name}");
            }
        }
        None => report.push_str("Threads still running: the list is locked\n"),
    }
}

/// Put [`on_fault`] in front of the action `signal` has now.
#[cfg(unix)]
fn chain_fault_handler(signal: libc::c_int, previous: &OnceLock<libc::sigaction>) {
    let Some(action) = current_action(signal) else {
        return;
    };
    // Set before the handler that reads it is installed.
    let _ = previous.set(action);
    let handler = on_fault as InfoHandler as *const () as libc::sighandler_t;
    set_action(signal, handler, libc::SA_SIGINFO | libc::SA_ONSTACK);
}

/// The action `signal` has now. Async-signal-safe.
#[cfg(unix)]
fn current_action(signal: libc::c_int) -> Option<libc::sigaction> {
    // SAFETY: all zeroes is a valid `sigaction`, and with no new action the
    // call only writes the old one.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        (libc::sigaction(signal, std::ptr::null(), &mut action) == 0).then_some(action)
    }
}

/// Make `handler` the action of `signal`. Async-signal-safe.
#[cfg(unix)]
fn set_action(signal: libc::c_int, handler: libc::sighandler_t, flags: libc::c_int) {
    // SAFETY: all zeroes is a valid `sigaction`, and every caller passes a
    // handler that matches `flags` and lives for the whole process.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler;
        action.sa_flags = flags;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(signal, &action, std::ptr::null_mut());
    }
}

/// The first step for SIGSEGV and SIGBUS, see the module documentation. Kept
/// small: it shares the alternate stack with the handler it calls.
#[cfg(unix)]
extern "C" fn on_fault(signal: libc::c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    let previous = if signal == libc::SIGSEGV {
        PREVIOUS_SEGV.get()
    } else {
        PREVIOUS_BUS.get()
    };
    if let Some(previous) = previous {
        let handler = previous.sa_sigaction;
        if handler != libc::SIG_DFL && handler != libc::SIG_IGN {
            if previous.sa_flags & libc::SA_SIGINFO != 0 {
                // SAFETY: an action with SA_SIGINFO holds a function of this
                // type, and it gets the arguments the kernel gave this one.
                unsafe {
                    let chained = std::mem::transmute::<libc::sighandler_t, InfoHandler>(handler);
                    chained(signal, info, context);
                }
            } else {
                // SAFETY: an action without SA_SIGINFO holds a function of this
                // type.
                unsafe {
                    let chained = std::mem::transmute::<libc::sighandler_t, PlainHandler>(handler);
                    chained(signal);
                }
            }
            // A handler that left an action in place has dealt with the fault.
            if current_action(signal).is_some_and(|now| now.sa_sigaction != libc::SIG_DFL) {
                return;
            }
        }
    }
    // Without SA_ONSTACK, so the report runs on the faulting thread's stack.
    let handler = report as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t;
    set_action(signal, handler, 0);
}

/// Write the report, then die of `signal`.
#[cfg(unix)]
extern "C" fn report(signal: libc::c_int) {
    let (header, name, doing) = match signal {
        libc::SIGSEGV => (SEGV_HEADER, "SIGSEGV", "faulting"),
        libc::SIGBUS => (BUS_HEADER, "SIGBUS", "faulting"),
        _ => (ABORT_HEADER, "SIGABRT", "aborting"),
    };
    // SAFETY: restores the default action, so a second signal from within this
    // handler ends the process instead of entering it again. The default action
    // of SIGALRM ends the process if the handler is still running by then. All
    // of these calls, and `write` from a constant, are async-signal-safe.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        libc::alarm(HANDLER_SECONDS);
        for part in ["\n", header, "\n"] {
            libc::write(libc::STDERR_FILENO, part.as_ptr().cast(), part.len());
        }
        if let Some(versions) = VERSIONS.get() {
            libc::write(
                libc::STDERR_FILENO,
                versions.as_ptr().cast(),
                versions.len(),
            );
        }
    }
    // Before anything that allocates: the offsets are what survives a corrupt
    // heap.
    write_native_frames();
    // Each further part is built first and written with one call: GLib and GStreamer
    // write to stderr without its Rust lock and would split a line written in
    // pieces. Written to the stream itself, as the test harness captures
    // `eprintln!` and loses the text when the process dies.
    let mut text = format!(
        "{name} on thread: {}\n",
        thread::current().name().unwrap_or("<unnamed>")
    );
    list_running(&mut text);
    // Before the backtrace, which is the part most likely to crash or hang.
    let _ = std::io::stderr().write_all(text.as_bytes());
    let backtrace = format!(
        "Backtrace of the {doing} thread:\n{}\n",
        Backtrace::force_capture()
    );
    let _ = std::io::stderr().write_all(backtrace.as_bytes());
    // SAFETY: raises the signal whose default action was just restored.
    unsafe { libc::raise(signal) };
}

/// Run this test binary again with only `test` and with `child_env` set, for
/// the test that guards a report (SIGABRT, SIGSEGV and SIGBUS here, an access
/// violation on Windows): how the child ended and what it wrote to stderr.
/// Panics if the child does not end within [`CHILD_DEADLINE`].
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
