//! What a running player holds once nothing plays, round after round of
//! different clips and two picture sizes with 1000 ms mixes (#1939). The
//! frames are in system memory: CI has no GPU, so the GL blender and fitter
//! are never made here, and no GL or CUDA release is shown.

use super::live_load::{log_players, take_held_lines};
use super::*;
use crate::blocks::builtin::mediaplayer::replay::player::lane_watch;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BASE: u64 = 1_800_000_000_000_000_000;
const MS: u64 = 1_000_000;
const FRAME: u64 = 40 * MS;
/// The block's id: the log and the lane watch find the player by it.
const BLOCK: &str = "held_rounds";
const ROUNDS: usize = 3;
/// A round: each clip's source and in point (ms), each [`CLIP_MS`] long.
/// "big" is 640x480, the rest 320x240.
const CLIPS: [(&str, u64); 6] = [
    ("a", 1000),
    ("b", 1000),
    ("c", 500),
    ("big", 1000),
    ("d", 1500),
    ("a", 2000),
];
const CLIP_MS: u64 = 1500;
/// The default decoded budget of a player.
const BUDGET: u64 = 768 << 20;
/// The decode workers of a player.
const DECODERS: u64 = 2;
/// One segment of the largest pictures.
const SEGMENT_PICTURES: u64 = 25;
const SEGMENT_BYTES: u64 = SEGMENT_PICTURES * 640 * 480 * 3 / 2;

fn at(ms: u64) -> String {
    (BASE + ms * MS).to_string()
}

fn sources() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for (dir, pattern) in [("a", "black"), ("b", "white"), ("c", "red"), ("d", "blue")] {
        write_segments_with(root.path(), dir, pattern, true, 2);
    }
    let base = BASE as i64;
    write_segments_sized(root.path(), "big", "green", true, 2, base, (640, 480));
    root
}

/// The number after `name=` in a `held` line.
fn field(line: &str, name: &str) -> u64 {
    let key = format!(" {name}=");
    let from = line
        .find(&key)
        .unwrap_or_else(|| panic!("no {name} in: {line}"))
        + key.len();
    let digits: String = line[from..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("no number for {name} in: {line}"))
}

fn held_lines() -> Vec<String> {
    take_held_lines().expect("no player log: the held lines cannot be read")
}

/// Cue the first clip, queue the rest with a mix each, and play them out.
/// Then the line the player logs once it is idle.
fn play_round(tl: &timeline::ReplayTimeline, sink: &gst_app::AppSink) -> String {
    let cmd = |v: serde_json::Value| {
        tl.apply(timeline::parse_command(v).unwrap()).unwrap();
    };
    for (n, (source, from)) in CLIPS.iter().enumerate() {
        let mut clip = serde_json::json!({"cmd": "cue", "source": source,
            "in": {"t": at(*from)}, "out": {"t": at(from + CLIP_MS)}});
        if n > 0 {
            clip["cmd"] = "cue_next".into();
            clip["video_transition"] = serde_json::json!({"type": "mix", "duration_ms": 1000});
        }
        cmd(clip);
    }
    std::thread::sleep(Duration::from_secs(1));
    // What was logged before this round played is not about it.
    held_lines();
    let play_rt = timeline::tick_rt(tl.now_rt() / FRAME as i64 + 15, 25, 1);
    let play = timeline::parse_command(serde_json::json!({"cmd": "play"}))
        .unwrap()
        .command;
    tl.apply_at(play, play_rt).unwrap();
    // The picture that stays: the last clip is left on the instant before its
    // out point, and pictures are every FRAME from BASE. CLIP_MS is not a
    // whole number of them.
    let out = (CLIPS[CLIPS.len() - 1].1 + CLIP_MS) * MS;
    let last = BASE + (out - 1) / FRAME * FRAME;
    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    let started = Instant::now();
    let mut frozen = 0;
    let mut tai = 0;
    // And on for 2 s: the line comes 1 s after the last transition.
    while frozen < 50 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the round did not play out: waiting for TAI {last}, last saw {tai}"
        );
        let s = sink
            .try_pull_sample(gst::ClockTime::from_seconds(10))
            .expect("no picture");
        let b = s.buffer().unwrap();
        tai = b
            .iter_meta::<gst::ReferenceTimestampMeta>()
            .find(|m| m.reference().can_intersect(&tai_caps))
            .map(|m| m.timestamp().nseconds())
            .unwrap();
        if b.pts().unwrap().nseconds() >= play_rt as u64 && tai == last {
            frozen += 1;
        }
    }
    let lines = held_lines();
    let planned = lines
        .iter()
        .filter(|l| l.contains("transition into queued clip") && l.contains(" planned "))
        .count();
    assert!(planned > 0, "no transition was made:\n{}", lines.join("\n"));
    lines
        .iter()
        .rev()
        .find(|l| l.contains("held (idle)"))
        .unwrap_or_else(|| panic!("no idle line:\n{}", lines.join("\n")))
        .clone()
}

/// A player of source "a" in `root` in a playing pipeline, past its first
/// picture, and what disconnects its bus handler.
fn start(
    block: &str,
    root: &std::path::Path,
) -> (
    gst::Pipeline,
    gst_app::AppSink,
    Arc<timeline::ReplayTimeline>,
    impl FnOnce(),
) {
    let flow_id = Uuid::new_v4();
    let props = props(&[
        ("_media_path", st(root.to_str().unwrap())),
        ("_flow_id", st(&flow_id.to_string())),
        (SOURCE_PROPERTY, st("a")),
        (GROUP_PROPERTY, st("g")),
        (LAYOUT_CHANGES_PROPERTY, PropertyValue::Bool(true)),
    ]);
    let built = build(block, &props, SessionThreadConfig::new()).unwrap();
    let pipeline = gst::Pipeline::new();
    crate::gst::thread_priority::reset_streaming_threads(&pipeline);
    let elements = install_block(&pipeline, &built);
    let sink = gst_app::AppSink::builder()
        .caps(&gst::Caps::builder("video/x-raw").build())
        .sync(false)
        .build();
    pipeline.add(&sink).unwrap();
    elements[&format!("{block}:video_out")].link(&sink).unwrap();
    let bus = pipeline.bus().unwrap();
    let handler = (built.bus_message_handler.unwrap())(
        &bus,
        flow_id,
        crate::events::EventBroadcaster::default(),
    );
    pipeline.set_state(gst::State::Playing).unwrap();
    sink.try_pull_sample(gst::ClockTime::from_seconds(20))
        .expect("no first picture");
    let tl = timeline::get(flow_id, "g").unwrap();
    (pipeline, sink, tl, move || bus.disconnect(handler))
}

/// The pictures, pool buffers and spare buffers of #2117 are read from the
/// diagnostics while a clip plays, after a seek and while paused, with no
/// transition and no stop before any of them. CI decodes into system memory,
/// which is copied: no pool buffer is counted.
#[test]
#[serial_test::serial(replay_real_time)]
fn a_players_picture_figures_are_read_while_it_runs() {
    gst::init().unwrap();
    let root = sources();
    let (pipeline, sink, tl, disconnect) = start("held_reads", root.path());
    let cmd = |v: serde_json::Value| {
        tl.apply(timeline::parse_command(v).unwrap()).unwrap();
    };
    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    let wait_for = |from_ms: u64| {
        let started = Instant::now();
        loop {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "no picture from {from_ms} ms on"
            );
            let s = sink
                .try_pull_sample(gst::ClockTime::from_seconds(10))
                .expect("no picture");
            let tai = s
                .buffer()
                .unwrap()
                .iter_meta::<gst::ReferenceTimestampMeta>()
                .find(|m| m.reference().can_intersect(&tai_caps))
                .map(|m| m.timestamp().nseconds());
            if tai.is_some_and(|t| t >= BASE + from_ms * MS) {
                return;
            }
        }
    };
    let read = |when: &str| {
        let d = tl.diagnostics();
        assert_eq!(d.angles.len(), 1, "{when}");
        let a = &d.angles[0];
        assert!(a.pictures.is_some_and(|n| n > 0), "{when}: {a:?}");
        assert_eq!(a.pool_buffers, Some(0), "{when}: {a:?}");
        assert_eq!(a.spare_buffers, Some(0), "{when}: {a:?}");
    };
    cmd(serde_json::json!({"cmd": "cue", "source": "a",
        "in": {"t": at(500)}, "out": {"t": at(3500)}}));
    cmd(serde_json::json!({"cmd": "play"}));
    wait_for(1000);
    read("playing");
    cmd(serde_json::json!({"cmd": "seek", "to": {"t": at(2500)}}));
    wait_for(2500);
    read("after a seek");
    cmd(serde_json::json!({"cmd": "pause"}));
    std::thread::sleep(Duration::from_millis(500));
    read("paused");
    pipeline.set_state(gst::State::Null).unwrap();
    disconnect();
}

/// After each round the player logs what it holds, and it holds no transition
/// pictures, no batch to free, one lane at most and no more than after the
/// first round.
///
/// The line is the fix of #1939: without it this test fails. The bounds on
/// what is held are a pin of what the player does, not a guard of a fix.
#[test]
#[serial_test::serial(replay_real_time)]
fn what_a_player_holds_does_not_grow_from_round_to_round() {
    gst::init().unwrap();
    log_players();
    let root = sources();
    let lanes = lane_watch::watch(BLOCK);
    let (pipeline, sink, tl, disconnect) = start(BLOCK, root.path());

    let mut first: Option<(u64, u64)> = None;
    // CI decodes into system memory, which is always copied: these pin the
    // fields, and count no CUDA pool.
    let mut first_pool: Option<(u64, u64)> = None;
    for round in 1..=ROUNDS {
        let line = play_round(&tl, &sink);
        assert_eq!(field(&line, "transition_bytes"), 0, "{line}");
        assert_eq!(field(&line, "release_waiting"), 0, "{line}");
        assert_eq!(field(&line, "lanes"), 1, "{line}");
        assert_eq!(field(&line, "gl"), 0, "{line}");
        assert_eq!(field(&line, "read_decoders"), 0, "{line}");
        assert!(field(&line, "worker_decoders") <= DECODERS, "{line}");
        let pool = (field(&line, "pool_buffers"), field(&line, "pool_bytes"));
        let was = *first_pool.get_or_insert(pool);
        assert!(pool.0 <= was.0 && pool.1 <= was.1, "round {round}: {line}");
        assert_eq!(field(&line, "spare_buffers"), 0, "{line}");
        assert!(line.contains(" per_worker_pool=[0 "), "{line}");
        assert!(line.contains(" per_lane=[current "), "{line}");
        assert!(line.contains(" gl_list=["), "{line}");
        let held = (field(&line, "pictures"), field(&line, "picture_bytes"));
        assert!(held.0 > 0 && held.1 > 0 && held.1 <= BUDGET, "{line}");
        match first {
            None => first = Some(held),
            Some((pictures, bytes)) => {
                assert!(
                    held.0 <= pictures + SEGMENT_PICTURES && held.1 <= bytes + SEGMENT_BYTES,
                    "round {round} holds more than round 1 ({pictures} pictures, {bytes} \
                     bytes): {line}"
                );
            }
        }
        // Which lanes something still holds, whatever the player counts.
        let lanes = lanes.lock().unwrap_or_else(|p| p.into_inner());
        assert!(lanes.len() > round * (CLIPS.len() - 1), "{}", lanes.len());
        let alive = lanes.iter().filter(|l| l.upgrade().is_some()).count();
        assert!(alive <= 1, "{alive} of {} lanes are alive", lanes.len());
    }

    // It also says what it holds as it stops.
    held_lines();
    pipeline.set_state(gst::State::Null).unwrap();
    let started = Instant::now();
    while !held_lines()
        .iter()
        .any(|l| l.contains("held (at output stop)"))
    {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no line at output stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    disconnect();
}
