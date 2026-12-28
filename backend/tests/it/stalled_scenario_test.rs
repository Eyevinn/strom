//! #1339: a scenario that passes its deadline fails naming the test, the stage
//! and, on Linux, the function its thread is stuck in. Each case leaves a stuck
//! thread behind, which ends with the test binary.

use crate::common::bounded::{block_on_runtime, run_async_within, run_within};
use crate::stinger::bounded;

use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(2);

#[test]
fn a_blocked_thread_in_a_tokio_body_is_reported_with_its_frame() {
    let message = failure_of(|| {
        run_async_within(LIMIT, || async {
            // The call's own deadline cannot fire: the thread that would poll
            // it is the one that is blocked.
            let blocking = async { block_in_a_named_frame_1339() };
            bounded("a call that blocks its thread", blocking).await
        });
    });
    assert_names(
        &message,
        "a_blocked_thread_in_a_tokio_body_is_reported_with_its_frame",
        "in `a call that blocks its thread`",
        "block_in_a_named_frame_1339",
    );
}

#[test]
fn a_pending_await_in_a_tokio_body_is_reported_with_its_stage() {
    let message = failure_of(|| {
        run_within(LIMIT, |progress| {
            progress.at("awaiting what is never ready");
            drive_a_pending_future_1339();
        });
    });
    assert_names(
        &message,
        "a_pending_await_in_a_tokio_body_is_reported_with_its_stage",
        "awaiting what is never ready",
        // The await itself is not on the stack, only what drives it.
        "drive_a_pending_future_1339",
    );
}

#[inline(never)]
fn block_in_a_named_frame_1339() {
    let (_held, never_sent) = std::sync::mpsc::channel::<()>();
    let _ = never_sent.recv();
}

#[inline(never)]
fn drive_a_pending_future_1339() {
    block_on_runtime(std::future::pending::<()>());
}

/// The message `scenario` panics with.
fn failure_of(scenario: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let failure = std::panic::catch_unwind(scenario)
        .expect_err("the scenario is stuck past its bound");
    failure
        .downcast_ref::<String>()
        .expect("a formatted panic message")
        .clone()
}

fn assert_names(message: &str, test: &str, stage: &str, frame: &str) {
    assert!(message.contains(test), "no test name: {message}");
    assert!(
        message.contains(&format!("still in stage \"{stage}\"")),
        "no stage: {message}"
    );
    // Symbols are asserted on Linux only; Windows has no backtrace at all.
    if cfg!(target_os = "linux") {
        assert!(message.contains(frame), "no `{frame}` frame: {message}");
    }
}
