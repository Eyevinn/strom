//! Guard test: back-to-back Media Player file switches must not leak file
//! descriptors (issue #1044).
//!
//! Under the storm test of #963 the open FD count grew by two per switch (the
//! wakeup pipe of a GLib main context). The cause was found to be a macOS
//! artifact: `vtdec` makes a GL context and a Cocoa window per fast switch, and
//! the window is released through the main dispatch queue. A test process does
//! not service that queue, so the windows are never freed. Strom itself runs a
//! Cocoa run loop on the main thread, where they are released. Linux stays
//! flat (600 back-to-back switches: 28 FDs before, 24 after the stop), so this
//! test runs on Linux only, where `/proc/self/fd` also exists. A leak of even
//! one FD per switch would show here many times over.
//!
//! It lives in its own test binary because the open FD count is a property of
//! the whole process: in the shared `it` binary, other tests open and close
//! sockets, pipes and files while this one counts.

#![cfg(target_os = "linux")]

pub mod common;

use common::media_player::{build_player_flow, run_glib_main_loop, write_h264_clip, BLOCK_ID};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{MediaPlayerKey, MEDIA_PLAYER_REGISTRY};
use strom::state::AppState;

/// Switches in the measured cycle. A leak of one FD per switch adds 100,
/// ten times the margin.
const SWITCHES: usize = 100;

/// FDs the count may differ from the baseline after the stop: a late thread
/// or timer. Far below one per switch.
const MARGIN: usize = 10;

/// The number of FDs this process has open. Includes the one `read_dir` holds
/// itself, the same in every count.
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("/proc/self/fd is readable")
        .count()
}

/// Start the flow, switch files `switches` times back to back through the
/// player's normal switch path, and stop the flow.
async fn run_cycle(state: &AppState, name: &str, playlist: &[String], switches: usize) {
    let flow = build_player_flow(name, playlist);
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");

    let player = MEDIA_PLAYER_REGISTRY
        .get(&MediaPlayerKey {
            flow_id,
            block_id: BLOCK_ID.to_string(),
        })
        .expect("the Media Player registered");

    let count = playlist.len();
    let switcher = std::thread::spawn(move || {
        let mut errors = Vec::new();
        for i in 0..switches {
            if let Err(e) = player.goto(i % count) {
                errors.push(format!("switch {}: {}", i, e));
            }
            // MUTATION CHECK for #1405, do not merge: leak one FD per switch.
            std::mem::forget(std::fs::File::open("/proc/self/stat").unwrap());
        }
        // `player` goes with the thread: no handle on the state outlives the stop.
        errors
    });
    let errors = switcher.join().expect("the switching thread finished");
    assert!(
        errors.is_empty(),
        "file switches failed, so the test did not exercise the switch path: {:?}",
        errors
    );

    // On its own task: a stop that blocks in a state change would otherwise
    // block the timer that is meant to catch it.
    let stopper = state.clone();
    let stop = tokio::spawn(async move { stopper.stop_flow(&flow_id).await });
    let stop = tokio::time::timeout(Duration::from_secs(30), stop).await;
    assert!(stop.is_ok(), "stop_flow did not return within 30 s");
    stop.unwrap().unwrap().expect("stop_flow failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn back_to_back_file_switches_do_not_leak_file_descriptors() {
    gstreamer::init().unwrap();
    common::init_static_plugins();
    run_glib_main_loop();

    // A deadlocked GStreamer thread can keep the process alive after the test
    // fails. Whatever happens, end the process.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(300));
        eprintln!("media player FD test still running after 300 s, aborting");
        std::process::exit(101);
    });

    let dir = tempfile::tempdir().unwrap();
    let playlist = vec![
        write_h264_clip(dir.path(), "a.mp4", 25),
        write_h264_clip(dir.path(), "b.mp4", 25),
    ];
    let state = common::state::new();

    // Warm-up: the first flow starts thread pools, the registry and the
    // runtime's own pipes, which stay for the life of the process. They belong
    // to the baseline, not to a leak.
    run_cycle(&state, "media_player_fd_warm_up", &playlist, 5).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let baseline = open_fds();

    run_cycle(&state, "media_player_fd_switches", &playlist, SWITCHES).await;

    // Finalization of the last bins and the worker threads is not always done
    // when the stop returns. Wait for the count to settle, but not for ever.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut after = open_fds();
    while after > baseline + MARGIN && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        after = open_fds();
    }
    assert!(
        after <= baseline + MARGIN,
        "open FDs after {} file switches and a stop: {} (baseline {}, margin {}): \
         the per-file bins are not finalized (issue #1044)",
        SWITCHES,
        after,
        baseline,
        MARGIN
    );
}
