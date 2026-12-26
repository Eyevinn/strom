//! #1814: a SIGABRT in a test binary names the running tests and prints the
//! aborting thread's backtrace. The abort happens in a child process: this same
//! binary, running only this test.
//!
//! This module calls `libc::abort()` although it lives in the shared `it`
//! binary. Only the child, which has [`CHILD`] in its environment, reaches the
//! call, so the run that holds the other tests is never aborted by it.

use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc;
use std::thread;

use crate::common;
use crate::common::abort_trace::{run_until_abort, ABORT_HEADER};

const CHILD: &str = "ABORT_TRACE_TEST_CHILD";
const TEST: &str = "abort_trace_test::an_abort_names_the_running_tests_and_prints_a_backtrace";

#[test]
fn an_abort_names_the_running_tests_and_prints_a_backtrace() {
    if std::env::var_os(CHILD).is_some() {
        abort_as_a_streaming_thread_would();
    }

    let (status, stderr) = run_until_abort(TEST, CHILD);

    assert_eq!(
        status.signal(),
        Some(libc::SIGABRT),
        "the child must still die of SIGABRT: {status}\n{stderr}"
    );
    for expected in [
        ABORT_HEADER,
        "SIGABRT on thread: abort-trace-streaming",
        &format!("  running: {TEST}"),
        "Backtrace of the aborting thread:",
        "abort_from_this_frame",
    ] {
        assert!(stderr.contains(expected), "no `{expected}` in:\n{stderr}");
    }
    assert!(
        !stderr.contains("running: abort-trace-ended"),
        "a thread that has ended is still listed:\n{stderr}"
    );
}

/// Abort from a thread that is not the test's own, as a GLib assertion on a
/// streaming thread does, while the test is still running.
fn abort_as_a_streaming_thread_would() -> ! {
    common::init_static_plugins();
    thread::Builder::new()
        .name("abort-trace-ended".into())
        .spawn(common::init_static_plugins)
        .expect("thread starts")
        .join()
        .expect("thread ends");
    let (_never_sent, wait) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("abort-trace-streaming".into())
        .spawn(abort_from_this_frame)
        .expect("thread starts");
    let _ = wait.recv();
    unreachable!("the channel's sender lives until the process dies");
}

#[inline(never)]
fn abort_from_this_frame() {
    // SAFETY: ends the process, which is what this child is for.
    unsafe { libc::abort() };
}
