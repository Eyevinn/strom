//! The offline export of a stored TAMS flow (#1701): sound and picture keep
//! the offset they have in the store.
//!
//! The import flow of `tams_import_gap_test` stores a generated file, with a
//! flash and a beep every second, on a stand-in gateway. A second stand-in
//! gateway serves those segments to the export flow: Media Player
//! (`mode=timeline`, `pacing=offline`), Video Encoder, Audio Encoder and
//! Recorder in MP4. The beep's offset from the flash is measured in every
//! stored segment and in the MP4, from decoded audio counted from its start,
//! and compared at the same source time.
//!
//! Both Video Encoders make B-frames.

use crate::audioenc_delay_test::aac_encoder_available;
use crate::common;
use crate::common::bounded::{run_within, Progress};
use crate::common::media_player::run_glib_main_loop;
use crate::recorder;
use crate::tams_import_gap_test::{
    block, decode, decode_with, import_flow, ms, start_ns, write_source, Pair, AUDIO_PID, FPS,
    FRAMES, REQUIRED, TOLERANCE_NS, VIDEO_PID,
};
use crate::tams_output_offline_test::{runtime, start_gateway};
use crate::tams_output_test::ts_timeline::pes_per_pid;

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query};
use axum::routing::get;
use axum::{Json, Router};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{MediaPlayerKey, MEDIA_PLAYER_REGISTRY};
use strom::state::AppState;
use strom_types::events::TamsWriteResult;
use strom_types::{Flow, FlowId, Link, PropertyValue, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;

/// What the Recorder and the reading of its MP4 need beside the import.
const EXPORT_ELEMENTS: &[&str] = &["splitmuxsink", "mp4mux", "qtdemux"];
/// How many flashes must be measured at the same source time in the store and
/// in the MP4: 12 s have 11 after the first frame, and one that starts a
/// segment is not seen in it.
const MIN_FLASHES: usize = 8;
const DEADLINE: Duration = Duration::from_secs(30);

/// One stored segment, as it was registered.
struct Stored {
    timerange: String,
    ts_offset: Option<String>,
    bytes: Bytes,
}

fn report(line: String) {
    // Not `println!`: libtest captures that for a passing test (#1528).
    let _ = writeln!(std::io::stderr(), "replay_export_sync: {line}");
}

/// Video Encoder settings under which x264 makes B-frames; the block's
/// defaults (`ultrafast`, `zerolatency`) make none.
fn b_frames() -> [(&'static str, PropertyValue); 3] {
    [
        (
            "encoder_preference",
            PropertyValue::String("software".into()),
        ),
        ("quality_preset", PropertyValue::String("fast".into())),
        ("tune", PropertyValue::String("fastdecode".into())),
    ]
}

/// Whether the H.264 that `demux` reads from `path` has a frame whose DTS is
/// not its PTS.
fn has_b_frames(path: &Path, demux: &str) -> bool {
    let pipeline = gst::parse::launch(&format!(
        "filesrc name=src ! {demux} name=d \
         d. ! video/x-h264 ! h264parse ! appsink name=v sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    // `location` as a property, not in the launch string (#1434).
    pipeline
        .by_name("src")
        .unwrap()
        .set_property("location", path.to_str().unwrap());
    let video = pipeline
        .by_name("v")
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let bus = pipeline.bus().unwrap();
    let deadline = Instant::now() + DEADLINE;
    let mut reordered = false;
    while !video.is_eos() {
        assert!(Instant::now() < deadline, "no end of stream from {path:?}");
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            panic!("cannot read {path:?} back: {msg:?}");
        }
        if let Some(sample) = video.try_pull_sample(gst::ClockTime::from_mseconds(10)) {
            let buffer = sample.buffer().unwrap();
            reordered |= buffer.dts().is_some() && buffer.dts() != buffer.pts();
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    reordered
}

fn start(runtime: &tokio::runtime::Runtime, state: &AppState, flow: Flow) {
    let id = flow.id;
    runtime.block_on(async {
        tokio::time::timeout(DEADLINE, state.upsert_flow(flow))
            .await
            .expect("upsert_flow did not answer")
            .expect("upsert_flow failed");
        tokio::time::timeout(DEADLINE, state.start_flow(&id))
            .await
            .expect("start_flow did not answer")
            .expect("start_flow failed");
    });
}

fn stop(runtime: &tokio::runtime::Runtime, state: &AppState, id: FlowId) {
    runtime.block_on(async {
        tokio::time::timeout(DEADLINE, state.stop_flow(&id))
            .await
            .expect("stop_flow did not answer")
            .expect("stop_flow failed");
    });
}

/// Wait for the event `done` accepts. A pipeline error fails the test.
fn wait_for(
    events: &mut Receiver<StromEvent>,
    what: &str,
    mut done: impl FnMut(&StromEvent) -> bool,
) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        assert!(Instant::now() < deadline, "{what} did not end");
        match events.try_recv() {
            Ok(StromEvent::PipelineError { error, source, .. }) => {
                panic!("{what}: {error} (from {source:?})")
            }
            Ok(event) if done(&event) => return,
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(20)),
            Err(TryRecvError::Closed) => panic!("{what}: event channel closed"),
        }
    }
}

/// Import the file at `source` into a stand-in gateway in offline mode.
/// Returns the registration of the muxed flow and its segments in time order.
fn import(
    runtime: &tokio::runtime::Runtime,
    state: &AppState,
    source: &Path,
) -> (serde_json::Value, Vec<Stored>) {
    let (gateway, registered, segments, recorded) = start_gateway(runtime, Duration::ZERO);
    let mut flow = import_flow(&gateway, true);
    let venc = flow.blocks.iter_mut().find(|b| b.id == "venc").unwrap();
    venc.properties
        .extend(b_frames().map(|(k, v)| (k.to_string(), v)));
    let flow_id = flow.id;
    let mut events = state.events().subscribe();
    start(runtime, state, flow);
    // Until the flow plays, the player has no clock.
    std::thread::sleep(Duration::from_secs(1));
    let player = MEDIA_PLAYER_REGISTRY
        .get(&MediaPlayerKey {
            flow_id,
            block_id: "player".to_string(),
        })
        .expect("the Media Player registered");
    let uri = gst::glib::filename_to_uri(source, None)
        .unwrap()
        .to_string();
    player.set_playlist(vec![uri]);
    player.goto(0).expect("goto failed");
    // Sent once the last segment is registered.
    wait_for(&mut events, "the import", |event| match event {
        StromEvent::TamsWriteFinished {
            flow_id: f,
            result,
            reason,
            ..
        } if *f == flow_id => {
            assert_eq!(*result, TamsWriteResult::Complete, "{reason:?}");
            true
        }
        _ => false,
    });
    drop(player);
    stop(runtime, state, flow_id);

    let registered = registered.lock().unwrap().clone();
    let flow_id = registered.first().expect("a registered segment").0.clone();
    assert!(
        registered.iter().all(|(id, _)| *id == flow_id),
        "segments on more than one flow: {registered:?}"
    );
    let body = recorded.flow(&flow_id).expect("the flow was registered");
    let mut stored: Vec<Stored> = segments
        .lock()
        .unwrap()
        .iter()
        .map(|(timerange, bytes)| Stored {
            timerange: timerange.clone(),
            ts_offset: recorded.ts_offset(timerange),
            bytes: bytes.clone(),
        })
        .collect();
    stored.sort_by_key(|s| start_ns(&s.timerange));
    (body, stored)
}

/// A stand-in TAMS gateway with the flow `body` and its `segments`, in time
/// order. Returns the player's source URI for it.
fn serve(
    runtime: &tokio::runtime::Runtime,
    body: serde_json::Value,
    segments: &[Stored],
) -> String {
    let id = body["id"].as_str().expect("a flow id").to_string();
    let address = ("127.0.0.1", common::tcp_listener_port());
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind(address))
        .expect("bind the stand-in gateway");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let listing: Vec<serde_json::Value> = segments
        .iter()
        .enumerate()
        .map(|(n, s)| {
            let mut segment = serde_json::json!({
                "object_id": format!("obj-{n}"),
                "timerange": s.timerange,
                "get_urls": [{ "url": format!("{base}/object/{n}") }],
            });
            if let Some(offset) = &s.ts_offset {
                segment["ts_offset"] = offset.clone().into();
            }
            segment
        })
        .collect();
    let objects: Arc<Vec<Bytes>> = Arc::new(segments.iter().map(|s| s.bytes.clone()).collect());
    let served = id.clone();
    let app = Router::new()
        .route(
            "/flows/{id}",
            get(move |UrlPath(asked): UrlPath<String>| {
                let found = (asked == served).then(|| Json(body.clone()));
                async move { found.ok_or(axum::http::StatusCode::NOT_FOUND) }
            }),
        )
        .route(
            "/flows/{id}/segments",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let mut listed = listing.clone();
                // The player reads the live edge newest first.
                if query.get("reverse_order").is_some_and(|v| v == "true") {
                    listed.reverse();
                }
                if let Some(limit) = query.get("limit").and_then(|l| l.parse::<usize>().ok()) {
                    listed.truncate(limit);
                }
                async move { Json(listed) }
            }),
        )
        .route(
            "/object/{n}",
            get(move |UrlPath(n): UrlPath<usize>| {
                let object = objects.get(n).cloned();
                async move { object.ok_or(axum::http::StatusCode::NOT_FOUND) }
            }),
        );
    runtime.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("tams+{base}/flows/{id}")
}

/// The export flow: `source` from `clip_in` to `clip_out` into an MP4.
fn export_flow(source: &str, clip_in: &str, clip_out: &str) -> Flow {
    let string = |v: &str| PropertyValue::String(v.to_string());
    let mut flow = Flow::new("replay_export_sync");
    flow.blocks = vec![
        block(
            "player",
            "builtin.media_player",
            vec![
                ("mode", string("timeline")),
                ("source", string(source)),
                ("pacing", string("offline")),
                ("audio", PropertyValue::Bool(true)),
                ("clip_in", string(clip_in)),
                ("clip_out", string(clip_out)),
                ("sync", PropertyValue::Bool(false)),
            ],
        ),
        block("venc", "builtin.videoenc", b_frames().to_vec()),
        block("aenc", "builtin.audioenc", vec![]),
        block(
            "rec",
            "builtin.recorder",
            vec![
                ("container", string("mp4")),
                ("output_dir", string("recordings")),
                ("filename_prefix", string("export")),
            ],
        ),
    ];
    flow.links = [
        ("player:video_out", "venc:video_in"),
        ("venc:encoded_out", "rec:video_in_0"),
        ("player:audio_out", "aenc:audio_in"),
        ("aenc:encoded_out", "rec:audio_in_0"),
    ]
    .into_iter()
    .map(|(from, to)| Link {
        from: from.to_string(),
        to: to.to_string(),
    })
    .collect();
    flow
}

/// Each flash of the stored segments with its source time: from the start of
/// the first segment's timerange.
fn stored_pairs(dir: &Path, stored: &[Stored]) -> Vec<(i64, Pair)> {
    let first_start = start_ns(&stored[0].timerange);
    let mut pairs = Vec::new();
    let mut reordered = false;
    for (i, segment) in stored.iter().enumerate() {
        let per_pid = pes_per_pid(&segment.bytes);
        if !per_pid.contains_key(&VIDEO_PID) || !per_pid.contains_key(&AUDIO_PID) {
            report(format!(
                "segment {} has only {per_pid:?}",
                segment.timerange
            ));
            continue;
        }
        let path = dir.join(format!("segment{i}.ts"));
        std::fs::write(&path, &segment.bytes).unwrap();
        reordered |= has_b_frames(&path, "tsdemux");
        let mut heard = decode(&path);
        let found = heard.pairs();
        let start = heard.frames.first().expect("video in the segment").0;
        for pair in found {
            let at = start_ns(&segment.timerange) - first_start + pair.at - start;
            report(format!(
                "stored, source {:.0} ms: beep {:.1} ms after the flash (by timestamp {:.1})",
                ms(at),
                ms(pair.counted),
                ms(pair.stamped)
            ));
            pairs.push((at, pair));
        }
    }
    assert!(reordered, "the stored video has no B-frames");
    pairs
}

fn export_keeps_the_stored_offset(progress: &Progress) {
    progress.at("writing the source file");
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.ts");
    write_source(&source, &[], false);

    run_glib_main_loop();
    let runtime = runtime();
    let guard = runtime.enter();
    let state = common::state::with_media(dir.path());

    progress.at("importing the file");
    let (body, stored) = import(&runtime, &state, &source);
    let frames: usize = stored
        .iter()
        .map(|s| pes_per_pid(&s.bytes).get(&VIDEO_PID).copied().unwrap_or(0))
        .sum();
    assert!(
        frames + 5 >= FRAMES as usize,
        "{frames} of {FRAMES} frames stored"
    );

    progress.at("reading the stored segments");
    let in_store = stored_pairs(dir.path(), &stored);
    assert!(
        in_store.len() >= MIN_FLASHES,
        "flashes in the store: {in_store:?}"
    );

    progress.at("exporting");
    // `[<start>_<end>)`
    let bounds = |timerange: &str| {
        let inner = timerange.trim_start_matches('[').trim_end_matches(')');
        let (start, end) = inner.split_once('_').expect("a bounded timerange");
        (start.to_string(), end.to_string())
    };
    let (clip_in, _) = bounds(&stored[0].timerange);
    let (_, clip_out) = bounds(&stored.last().unwrap().timerange);
    let uri = serve(&runtime, body, &stored);
    let flow = export_flow(&uri, &clip_in, &clip_out);
    let flow_id = flow.id;
    let mut events = state.events().subscribe();
    start(&runtime, &state, flow);
    // The Recorder has finished its file when the pipeline reports the end.
    wait_for(
        &mut events,
        "the export",
        |event| matches!(event, StromEvent::PipelineEos { flow_id: f } if *f == flow_id),
    );
    stop(&runtime, &state, flow_id);
    drop(guard);

    progress.at("reading the MP4");
    let files = recorder::recordings(dir.path(), "export");
    assert_eq!(files.len(), 1, "one MP4 expected: {files:?}");
    assert!(
        has_b_frames(&files[0], "qtdemux"),
        "the exported video has no B-frames"
    );
    let mut heard = decode_with(&files[0], "qtdemux");
    let exported = heard.pairs();
    let first_frame = heard.frames.first().expect("video in the MP4").0;

    let mut matched = 0;
    let mut off = Vec::new();
    for pair in exported {
        let at = pair.at - first_frame;
        // The stored offset at the same source time; for a flash that starts
        // a stored segment, the nearest one's.
        let (stored_at, stored_pair) = *in_store
            .iter()
            .min_by_key(|(t, _)| (t - at).abs())
            .expect("flashes in the store");
        if (stored_at - at).abs() <= TOLERANCE_NS {
            matched += 1;
        }
        let line = format!(
            "source {:.0} ms: beep {:.1} ms after the flash in the MP4 (by timestamp {:.1}), \
             {:.1} ms in the store at {:.0} ms",
            ms(at),
            ms(pair.counted),
            ms(pair.stamped),
            ms(stored_pair.counted),
            ms(stored_at)
        );
        report(line.clone());
        if (pair.counted - stored_pair.counted).abs() > TOLERANCE_NS {
            off.push(line);
        }
    }
    // A flash at another source time than in the store is no match.
    assert!(
        matched >= MIN_FLASHES,
        "{matched} flashes of the MP4 are where the store has them, {MIN_FLASHES} expected \
         at {FPS} fps; see the lines above"
    );
    assert!(
        off.is_empty(),
        "the export moved the sound against the picture:\n  {}",
        off.join("\n  ")
    );
    runtime.shutdown_background();
}

#[test]
fn an_offline_export_keeps_the_offset_the_store_has() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED)
        || !common::plugins_available(EXPORT_ELEMENTS)
        || !aac_encoder_available()
    {
        return;
    }
    run_within(Duration::from_secs(150), export_keeps_the_stored_offset);
}
