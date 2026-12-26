//! #1814: a SIGABRT in a test binary names the running tests and prints the
//! aborting thread's backtrace. The abort happens in a child process: this same
//! binary, running only this test.

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::mpsc;
use std::thread;

use crate::common;

const CHILD: &str = "ABORT_TRACE_TEST_CHILD";
const TEST: &str = "abort_trace_test::an_abort_names_the_running_tests_and_prints_a_backtrace";

#[test]
fn an_abort_names_the_running_tests_and_prints_a_backtrace() {
    if std::env::var_os(CHILD).is_some() {
        abort_as_a_streaming_thread_would();
    }

    let child = Command::new(std::env::current_exe().expect("path of this test binary"))
        .args([TEST, "--exact", "--nocapture", "--test-threads=2"])
        .env(CHILD, "1")
        .output()
        .expect("the test binary runs");
    let stderr = String::from_utf8_lossy(&child.stderr);

    assert_eq!(
        child.status.signal(),
        Some(libc::SIGABRT),
        "the child must still die of SIGABRT: {}\n{stderr}",
        child.status
    );
    for expected in [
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
