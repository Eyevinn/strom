//! #1918: an access violation in a test binary on Windows names the running
//! tests and prints the faulting thread's backtrace. The fault happens in a
//! child process: this same binary, running only this test.

use std::sync::mpsc;
use std::thread;

use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;

use crate::common;
use crate::common::abort_trace::run_until_abort;
use crate::common::crash_trace_windows::ACCESS_VIOLATION_HEADER;

const CHILD: &str = "CRASH_TRACE_TEST_CHILD";
const TEST: &str = "crash_trace_windows_test::an_access_violation_names_the_running_tests";

#[test]
fn an_access_violation_names_the_running_tests() {
    if std::env::var_os(CHILD).is_some() {
        fault_as_a_streaming_thread_would();
    }

    let (status, stderr) = run_until_abort(TEST, CHILD);

    assert_eq!(
        status.code(),
        Some(EXCEPTION_ACCESS_VIOLATION.0),
        "the child must still die of the access violation: {status}\n{stderr}"
    );
    for expected in [
        ACCESS_VIOLATION_HEADER,
        "Faulted reading address 0x10",
        "Access violation on thread: crash-trace-streaming",
        &format!("  running: {TEST}"),
        "Backtrace of the faulting thread:",
        "fault_from_this_frame",
    ] {
        assert!(stderr.contains(expected), "no `{expected}` in:\n{stderr}");
    }
    assert!(
        !stderr.contains("running: crash-trace-ended"),
        "a thread that has ended is still listed:\n{stderr}"
    );
}

/// Fault on a thread that is not the test's own, as a streaming thread does,
/// while the test is still running.
fn fault_as_a_streaming_thread_would() -> ! {
    common::init_static_plugins();
    thread::Builder::new()
        .name("crash-trace-ended".into())
        .spawn(common::init_static_plugins)
        .expect("thread starts")
        .join()
        .expect("thread ends");
    let (_never_sent, wait) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("crash-trace-streaming".into())
        .spawn(fault_from_this_frame)
        .expect("thread starts");
    let _ = wait.recv();
    unreachable!("the channel's sender lives until the process dies");
}

#[inline(never)]
fn fault_from_this_frame() {
    // Not the null pointer: a debug build checks for that and aborts instead
    // of faulting. Windows never maps the first 64 KiB.
    let unmapped = std::ptr::without_provenance::<u32>(0x10);
    // SAFETY: not sound, on purpose: the access violation is what this child is
    // for.
    let value = unsafe { std::ptr::read_volatile(unmapped) };
    std::hint::black_box(value);
}
