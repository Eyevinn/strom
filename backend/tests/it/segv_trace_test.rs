//! #1973: a SIGSEGV in a test binary names the running tests and prints the
//! faulting thread's backtrace, and a stack overflow is still reported by the
//! Rust runtime. The faults happen in a child process: this same binary,
//! running only one of these tests.
//!
//! This module lives in the shared `it` binary. Only the child, which has the
//! test's variable in its environment, faults, so the run that holds the other
//! tests is never ended by it.

use std::io::Write as _;
use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc;
use std::thread;

use crate::abort_trace_test::assert_versions_and_native_frames;
use crate::common;
use crate::common::abort_trace::{run_until_abort, BUS_HEADER, SEGV_HEADER};

const FAULT_CHILD: &str = "SEGV_TRACE_TEST_CHILD";
const FAULT_TEST: &str =
    "segv_trace_test::a_segfault_names_the_running_tests_and_prints_a_backtrace";

const OVERFLOW_CHILD: &str = "SEGV_TRACE_TEST_OVERFLOW_CHILD";
const OVERFLOW_TEST: &str = "segv_trace_test::a_stack_overflow_is_still_reported";

#[test]
fn a_segfault_names_the_running_tests_and_prints_a_backtrace() {
    if std::env::var_os(FAULT_CHILD).is_some() {
        fault_as_a_streaming_thread_would();
    }

    let (status, stderr) = run_until_abort(FAULT_TEST, FAULT_CHILD);

    // macOS reports some bad addresses as SIGBUS, Linux this one as SIGSEGV.
    let (header, name) = match status.signal() {
        Some(libc::SIGSEGV) => (SEGV_HEADER, "SIGSEGV"),
        Some(libc::SIGBUS) if cfg!(target_os = "macos") => (BUS_HEADER, "SIGBUS"),
        _ => panic!("the child must still die of its fault: {status}\n{stderr}"),
    };
    // Written to the stream itself, so the CI log of a passing test says which
    // signal the platform gave.
    let _ = writeln!(std::io::stderr(), "the fault raised {name}");
    for expected in [
        header,
        &format!("{name} on thread: segv-trace-streaming"),
        &format!("  running: {FAULT_TEST}"),
        "Backtrace of the faulting thread:",
        "fault_from_this_frame",
    ] {
        assert!(stderr.contains(expected), "no `{expected}` in:\n{stderr}");
    }
    assert_versions_and_native_frames(&stderr);
}

#[test]
fn a_stack_overflow_is_still_reported() {
    if std::env::var_os(OVERFLOW_CHILD).is_some() {
        common::init_static_plugins();
        let overflow = thread::Builder::new()
            .name("segv-trace-overflow".into())
            .spawn(|| recurse(0))
            .expect("thread starts");
        let _ = overflow.join();
        unreachable!("the overflow ends the process");
    }

    let (status, stderr) = run_until_abort(OVERFLOW_TEST, OVERFLOW_CHILD);

    // The runtime aborts after its message. The SIGABRT report then runs on the
    // alternate stack, and where that is too small for it the process dies of
    // the fault instead. SIGALRM would mean a handler hung.
    assert!(
        matches!(
            status.signal(),
            Some(libc::SIGABRT | libc::SIGSEGV | libc::SIGBUS)
        ),
        "the child must die of a signal: {status}\n{stderr}"
    );
    assert!(
        stderr.contains("has overflowed its stack"),
        "the runtime's stack overflow message is gone: {status}\n{stderr}"
    );
}

/// Recurse until the thread's stack is used up.
#[inline(never)]
fn recurse(depth: u64) -> u64 {
    let frame = std::hint::black_box([depth; 64]);
    if std::hint::black_box(depth) == u64::MAX {
        return 0;
    }
    recurse(depth + 1) + frame[0]
}

/// Fault on a thread that is not the test's own, as a streaming thread does,
/// while the test is still running.
fn fault_as_a_streaming_thread_would() -> ! {
    common::init_static_plugins();
    let (_never_sent, wait) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("segv-trace-streaming".into())
        .spawn(fault_from_this_frame)
        .expect("thread starts");
    let _ = wait.recv();
    unreachable!("the channel's sender lives until the process dies");
}

#[inline(never)]
fn fault_from_this_frame() {
    // Not the null pointer: a debug build checks for that and aborts instead
    // of faulting.
    let unmapped = std::ptr::without_provenance::<u32>(0x10);
    // SAFETY: not sound, on purpose: the fault is what this child is for.
    let value = unsafe { std::ptr::read_volatile(unmapped) };
    std::hint::black_box(value);
}
