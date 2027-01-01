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

use gstreamer as gst;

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
    assert_versions_and_native_frames(&stderr);
}

/// What a report needs so that a crash can be resolved afterwards (#1691): the
/// runtime versions, and the native frames where there is `execinfo.h`.
pub(crate) fn assert_versions_and_native_frames(stderr: &str) {
    let (major, minor, micro, _) = gst::version();
    let versions = format!("Runtime versions: GStreamer {major}.{minor}.{micro}, GLib 2.");
    assert!(stderr.contains(&versions), "no `{versions}` in:\n{stderr}");

    // glibc: `object(+0x1a2b) [0x7f...]`, or `object(symbol+0x1a) [0x7f...]`,
    // with or without the space before `[`.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    assert!(
        stderr.lines().any(|line| {
            line.split_once('(').is_some_and(|(object, frame)| {
                !object.is_empty()
                    && frame.contains("+0x")
                    && (frame.contains(")[0x") || frame.contains(") [0x"))
            })
        }),
        "no native frame with an object and an offset in:\n{stderr}"
    );
    // macOS: `0   object   0x000000010... symbol + 123`.
    #[cfg(target_os = "macos")]
    assert!(
        stderr.lines().any(|line| {
            line.starts_with(|c: char| c.is_ascii_digit())
                && line.contains(" 0x")
                && line.contains(" + ")
        }),
        "no native frame with an object and an offset in:\n{stderr}"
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
