//! Guard test: file switches in a Media Player must not leave a `GstStream`
//! alive after the flow stops (issue #1044).
//!
//! On GStreamer 1.24.2 under Linux the `leaks` tracer showed one `GstStream`
//! (with its caps, tag list and a small buffer) still alive per file switch
//! after the flow stopped, also for calm switches. GStreamer 1.28.6 on macOS
//! showed none. This test runs on the GStreamer CI runs on (1.28) and asserts
//! the clean case. See `docs/UPSTREAM_NOTES.md`.
//!
//! It lives in its own test binary because the tracer is chosen with
//! `GST_TRACERS`, which GStreamer reads once, in `gst::init()`, for the whole
//! process. Every other test in a shared binary would run under it.
//!
//! Live objects are counted from the tracer's activity checkpoint (objects
//! created and objects removed since tracking started), not from
//! `get-live-objects`: that signal hands the objects' references to the caller
//! and is meant for the end of a program.

#![cfg(target_os = "linux")]

pub mod common;

use common::media_player::{build_player_flow, run_glib_main_loop, write_h264_clip, BLOCK_ID};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{MediaPlayerKey, MEDIA_PLAYER_REGISTRY};

/// Switches between the two clips, a pause apart so each one reaches playing.
const SWITCHES: usize = 10;

/// The `leaks` tracer instance GStreamer made from `GST_TRACERS`.
fn leaks_tracer() -> gst::Tracer {
    gst::active_tracers()
        .iter()
        .find(|t| t.type_().name() == "GstLeaksTracer")
        .expect("the leaks tracer is active: GST_TRACERS=leaks was set before gst::init()")
        .clone()
}

/// How many objects of `type_name` are in the checkpoint's `field` list.
fn count_in(checkpoint: &gst::Structure, field: &str, type_name: &str) -> usize {
    let list = checkpoint
        .get::<gst::List>(field)
        .unwrap_or_else(|e| panic!("checkpoint has a list {}: {}", field, e));
    list.iter()
        .filter_map(|v| v.get::<gst::Structure>().ok())
        .filter(|s| s.get::<&str>("type-name").is_ok_and(|n| n == type_name))
        .count()
}

/// Objects of `type_name` created and not yet finalized since the last
/// checkpoint. Tracking must have started before the first one was created.
fn alive_since_checkpoint(tracer: &gst::Tracer, type_name: &str) -> (usize, usize) {
    let checkpoint: gst::Structure = tracer.emit_by_name("activity-get-checkpoint", &[]);
    let created = count_in(&checkpoint, "objects-created-list", type_name);
    let removed = count_in(&checkpoint, "objects-removed-list", type_name);
    (created, removed)
}

#[test]
fn file_switches_leave_no_gststream_alive_after_the_stop() {
    // Before the first gst::init() of the process; nothing else runs yet.
    std::env::set_var("GST_TRACERS", "leaks");
    gst::init().unwrap();
    common::init_static_plugins();
    run_glib_main_loop();

    // A deadlocked GStreamer thread can keep the process alive after the test
    // fails. Whatever happens, end the process.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(300));
        eprintln!("media player stream leak test still running after 300 s, aborting");
        std::process::exit(101);
    });

    // The clips are written before tracking starts, so their pipeline is not counted.
    let dir = tempfile::tempdir().unwrap();
    let playlist = vec![
        write_h264_clip(dir.path(), "a.mp4", 50),
        write_h264_clip(dir.path(), "b.mp4", 50),
    ];

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let state = common::state::new();
    let tracer = leaks_tracer();
    tracer.emit_by_name::<()>("activity-start-tracking", &[]);

    runtime.block_on(async {
        let flow = build_player_flow("media_player_stream_leak", &playlist);
        let flow_id = flow.id;
        state.upsert_flow(flow).await.expect("upsert_flow failed");
        state.start_flow(&flow_id).await.expect("start_flow failed");

        let player = MEDIA_PLAYER_REGISTRY
            .get(&MediaPlayerKey {
                flow_id,
                block_id: BLOCK_ID.to_string(),
            })
            .expect("the Media Player registered");
        let switching = std::thread::spawn(move || {
            for i in 0..SWITCHES {
                player
                    .goto(i % 2)
                    .unwrap_or_else(|e| panic!("switch {} failed: {}", i, e));
                std::thread::sleep(Duration::from_millis(400));
            }
            // `player` goes with the thread: no handle on the state outlives the stop.
        });
        switching.join().expect("the switching thread finished");

        let stopper = state.clone();
        let stop = tokio::spawn(async move { stopper.stop_flow(&flow_id).await });
        let stop = tokio::time::timeout(Duration::from_secs(30), stop).await;
        assert!(stop.is_ok(), "stop_flow did not return within 30 s");
        stop.unwrap().unwrap().expect("stop_flow failed");
    });

    // Finalization can trail the stop by a moment. Count again until nothing
    // is left, but not for ever. Each checkpoint resets the lists, so the
    // totals are summed here.
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut created, mut removed) = (0, 0);
    loop {
        let (c, r) = alive_since_checkpoint(&tracer, "GstStream");
        created += c;
        removed += r;
        if created <= removed || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    // The player must have made streams for this to mean anything.
    assert!(
        created >= SWITCHES,
        "only {} GstStream objects were created during {} file switches: the tracer did not \
         see the player's streams",
        created,
        SWITCHES
    );
    assert!(
        created <= removed,
        "{} GstStream objects were created and {} finalized: {} still alive after the flow \
         stopped (issue #1044)",
        created,
        removed,
        created.saturating_sub(removed)
    );

    tracer.emit_by_name::<()>("activity-stop-tracking", &[]);
}
