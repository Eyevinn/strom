//! What a running player holds once nothing plays, round after round of
//! different clips and two picture sizes with 1000 ms mixes, and what it
//! frees once playback has ended (#1939). The frames are in system memory: CI
//! has no GPU, so the GL blender and fitter are never made here, and no GL or
//! CUDA release is shown.

use super::live_load::{log_players, take_held_lines};
use super::*;
use crate::blocks::builtin::mediaplayer::replay::player::idle_close::{
    test_limits, Limits, SPARE_BOUND,
};
use crate::blocks::builtin::mediaplayer::replay::player::lane_watch;
use crate::blocks::builtin::mediaplayer::replay::source_offsets;
use std::cell::Cell;
use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BASE: u64 = 1_800_000_000_000_000_000;
const MS: u64 = 1_000_000;
const FRAME: u64 = 40 * MS;
/// The block's id: the log and the lane watch find the player by it.
const BLOCK: &str = "held_rounds";
const ROUNDS: usize = 3;
/// A round: each clip's source and in point (ms), each [`CLIP_MS`] long but
/// the last. "big" is 640x480, the rest 320x240.
const CLIPS: [(&str, u64); 6] = [
    ("a", 1000),
    ("b", 1000),
    ("c", 500),
    ("big", 1000),
    ("d", 1500),
    ("a", 500),
];
const CLIP_MS: u64 = 1500;
/// The last clip is longer, so that the idle line is said before it ends.
const LAST_CLIP_MS: u64 = 3000;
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

thread_local! {
    /// The `held (at output stop)` lines this test has read.
    static STOP_LINES: Cell<usize> = const { Cell::new(0) };
}

fn is_stop_line(line: &str) -> bool {
    line.contains("held (at output stop)")
}

fn held_lines() -> Vec<String> {
    let lines = take_held_lines().expect("no player log: the held lines cannot be read");
    let stops = lines.iter().filter(|l| is_stop_line(l)).count();
    STOP_LINES.with(|n| n.set(n.get() + stops));
    lines
}

/// Cue the first clip, queue the rest with a mix each, and play them out.
/// Then the line the player logged once it was idle, while the last clip still
/// played: once it has ended the window is freed.
fn play_round(tl: &timeline::ReplayTimeline, sink: &gst_app::AppSink) -> String {
    let cmd = |v: serde_json::Value| {
        tl.apply(timeline::parse_command(v).unwrap()).unwrap();
    };
    for (n, (source, from)) in CLIPS.iter().enumerate() {
        let length = if n + 1 == CLIPS.len() {
            LAST_CLIP_MS
        } else {
            CLIP_MS
        };
        let mut clip = serde_json::json!({"cmd": "cue", "source": source,
            "in": {"t": at(*from)}, "out": {"t": at(from + length)}});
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
    // out point, and pictures are every FRAME from BASE.
    let out = (CLIPS[CLIPS.len() - 1].1 + LAST_CLIP_MS) * MS;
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
        .take_while(|l| !l.contains("held (ended)"))
        .filter(|l| l.contains("held (idle)"))
        .last()
        .unwrap_or_else(|| panic!("no idle line:\n{}", lines.join("\n")))
        .clone()
}

/// A started player's pipeline and bus handler. Dropping it stops the player,
/// also when the test panics: a player left running writes into the log the
/// next test reads (#2187).
struct RunningPlayer {
    pipeline: gst::Pipeline,
    handler: Option<(gst::Bus, gst::glib::SignalHandlerId)>,
    /// Its lines are kept: only those of [`BLOCK`] are.
    logged: bool,
    /// [`STOP_LINES`] when it was started.
    stops_before: usize,
}

impl Drop for RunningPlayer {
    /// Must not panic: it also runs while a test's panic unwinds.
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some((bus, handler)) = self.handler.take() {
            bus.disconnect(handler);
        }
        // No line to wait for, or the test has read it already.
        if !self.logged || STOP_LINES.with(Cell::get) > self.stops_before {
            return;
        }
        let started = Instant::now();
        while let Some(lines) = take_held_lines() {
            if lines.iter().any(|l| is_stop_line(l)) {
                return;
            }
            if started.elapsed() >= Duration::from_secs(10) {
                let note = "idle_holds: no line at output stop from a dropped player";
                let _ = writeln!(std::io::stderr(), "{note}");
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A player of source "a" in `root` in a playing pipeline, past its first
/// picture.
fn start(
    block: &str,
    root: &std::path::Path,
) -> (
    RunningPlayer,
    gst_app::AppSink,
    Arc<timeline::ReplayTimeline>,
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
    let player = RunningPlayer {
        pipeline,
        handler: Some((bus, handler)),
        logged: block == BLOCK,
        stops_before: STOP_LINES.with(Cell::get),
    };
    player.pipeline.set_state(gst::State::Playing).unwrap();
    sink.try_pull_sample(gst::ClockTime::from_seconds(20))
        .expect("no first picture");
    let tl = timeline::get(flow_id, "g").unwrap();
    (player, sink, tl)
}

/// A test that panics leaves its player stopped.
#[test]
#[serial_test::serial(replay_real_time)]
fn a_test_that_fails_leaves_no_running_player() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    gst::init().unwrap();
    log_players();
    let root = sources();
    let mut kept = None;
    let failed = catch_unwind(AssertUnwindSafe(|| {
        let (player, _sink, _tl) = start(BLOCK, root.path());
        kept = Some(player.pipeline.clone());
        panic!("a failing assertion");
    }));
    assert!(failed.is_err());
    let pipeline = kept.expect("no player was started");
    let (_, state, _) = pipeline.state(gst::ClockTime::from_seconds(10));
    assert_eq!(state, gst::State::Null, "the player still runs");
}

/// The pictures, pool buffers and spare buffers of #2117, of open and closed
/// pools, are read from the diagnostics while a clip plays, after a seek and
/// while paused, with no transition and no stop before any of them. CI decodes
/// into system memory, which is copied: no pool buffer is counted.
#[test]
#[serial_test::serial(replay_real_time)]
fn a_players_picture_figures_are_read_while_it_runs() {
    gst::init().unwrap();
    let root = sources();
    let (player, sink, tl) = start("held_reads", root.path());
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
        assert_eq!(a.closed_pool_buffers, Some(0), "{when}: {a:?}");
        assert_eq!(a.closed_spare_buffers, Some(0), "{when}: {a:?}");
        assert_eq!(a.closed_pool_bytes, Some(0), "{when}: {a:?}");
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
    player.pipeline.set_state(gst::State::Null).unwrap();
}

/// `decoded_budget` (#2205) takes effect in a running player: it stores fewer
/// pictures, never fewer than two segments, and goes back to its default.
#[test]
#[serial_test::serial(replay_real_time)]
fn a_running_players_decoded_budget_is_set_and_taken_back() {
    gst::init().unwrap();
    let root = sources();
    let (player, sink, tl) = start("held_budget", root.path());
    // Waits until the player stores a number of pictures that `done` takes.
    let wait = |what: &str, budget_mb: u64, done: &dyn Fn(u64) -> bool| {
        let started = Instant::now();
        loop {
            let d = tl.diagnostics();
            let a = &d.angles[0];
            assert_eq!(a.decoded_budget_mb, Some(budget_mb), "{what}");
            let n = a.pictures.expect("no picture count");
            if done(n) {
                return n;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{what}: {n} pictures"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    send(
        &tl,
        serde_json::json!({"cmd": "seek", "to": {"t": at(1500)}}),
    );
    let full = wait("default", 768, &|n| n > 2 * SEGMENT_PICTURES);
    send(&tl, serde_json::json!({"cmd": "decoded_budget", "mb": 0}));
    wait("lowered", 0, &|n| n < full && n <= 2 * SEGMENT_PICTURES);
    // The floor stays, and pictures keep coming.
    std::thread::sleep(Duration::from_millis(200));
    wait("at the floor", 0, &|n| n >= 2 * SEGMENT_PICTURES);
    send(&tl, serde_json::json!({"cmd": "play"}));
    pull_until(&sink, "playing at the floor", |ms| ms >= 2500);
    send(&tl, serde_json::json!({"cmd": "pause"}));
    send(
        &tl,
        serde_json::json!({"cmd": "seek", "to": {"t": at(1500)}}),
    );
    send(&tl, serde_json::json!({"cmd": "decoded_budget"}));
    wait("taken back", 768, &|n| n >= full);
    player.pipeline.set_state(gst::State::Null).unwrap();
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
    let (player, sink, tl) = start(BLOCK, root.path());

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
        assert!(held.0 > 1 && held.1 > 0 && held.1 <= BUDGET, "{line}");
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
    player.pipeline.set_state(gst::State::Null).unwrap();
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
}

/// The clip of the tests of the end: source "a", in and out (ms). Its last
/// picture is the one at [`LAST_MS`].
const IN_MS: u64 = 600;
const OUT_MS: u64 = 2600;
const LAST_MS: u64 = 2560;

fn send(tl: &timeline::ReplayTimeline, command: serde_json::Value) {
    tl.apply(timeline::parse_command(command).unwrap()).unwrap();
}

fn cue_the_clip(tl: &timeline::ReplayTimeline) {
    send(
        tl,
        serde_json::json!({"cmd": "cue", "source": "a",
            "in": {"t": at(IN_MS)}, "out": {"t": at(OUT_MS)}}),
    );
}

/// The source time of the next picture, ms from [`BASE`].
fn pull_ms(sink: &gst_app::AppSink) -> u64 {
    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    let s = sink
        .try_pull_sample(gst::ClockTime::from_seconds(10))
        .expect("no picture");
    let tai = s
        .buffer()
        .unwrap()
        .iter_meta::<gst::ReferenceTimestampMeta>()
        .find(|m| m.reference().can_intersect(&tai_caps))
        .map(|m| m.timestamp().nseconds())
        .unwrap();
    (tai - BASE) / MS
}

/// Read pictures until `done` says so.
fn pull_until(sink: &gst_app::AppSink, what: &str, mut done: impl FnMut(u64) -> bool) {
    let started = Instant::now();
    loop {
        let ms = pull_ms(sink);
        if done(ms) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{what}: last picture at {ms} ms"
        );
    }
}

/// The first picture that is not the clip's last one, and how long it took.
fn next_picture(sink: &gst_app::AppSink) -> (u64, Duration) {
    let asked = Instant::now();
    loop {
        let ms = pull_ms(sink);
        if ms != LAST_MS {
            return (ms, asked.elapsed());
        }
        assert!(
            asked.elapsed() < Duration::from_secs(10),
            "no picture but the clip's last"
        );
    }
}

/// Wait for the clip to stop on its last picture and for the line after the
/// frees. Every picture meanwhile is that one.
fn wait_freed(sink: &gst_app::AppSink) -> String {
    wait_freed_on(sink, LAST_MS)
}

/// Wait for the picture at `shown` and for the line after the frees. Every
/// picture from then on is that one.
fn wait_freed_on(sink: &gst_app::AppSink, shown: u64) -> String {
    let what = format!("no picture at {shown} ms");
    pull_until(sink, &what, |ms| ms == shown);
    let started = Instant::now();
    loop {
        assert_eq!(pull_ms(sink), shown, "the picture left the screen");
        let line = held_lines()
            .into_iter()
            .find(|l| l.contains("held (ended)"));
        if let Some(line) = line {
            return line;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no held (ended) line: the window was not freed"
        );
    }
}

fn stored_pictures(tl: &timeline::ReplayTimeline) -> u64 {
    tl.diagnostics().angles[0].pictures.expect("no figures")
}

/// Once a clip has stopped at its out with nothing queued, the player keeps
/// the picture shown and nothing else: no window, no decoder, no refill. A
/// play or a seek then decodes again and shows the right pictures.
#[test]
#[serial_test::serial(replay_real_time)]
fn an_ended_player_frees_its_window_and_decodes_again() {
    gst::init().unwrap();
    log_players();
    let root = sources();
    let (player, sink, tl) = start(BLOCK, root.path());
    held_lines();
    cue_the_clip(&tl);
    send(&tl, serde_json::json!({"cmd": "play"}));
    let line = wait_freed(&sink);
    assert!(field(&line, "pictures") <= 1, "{line}");
    assert_eq!(field(&line, "worker_decoders"), 0, "{line}");
    assert_eq!(field(&line, "pool_buffers"), 0, "{line}");
    assert_eq!(field(&line, "release_waiting"), 0, "{line}");
    assert_eq!(field(&line, "transition_bytes"), 0, "{line}");

    // Not filled again, and the picture stays.
    let freed = Instant::now();
    while freed.elapsed() < Duration::from_secs(3) {
        assert_eq!(pull_ms(&sink), LAST_MS);
    }
    assert!(stored_pictures(&tl) <= 1, "the window was filled again");

    // A play starts from the in point. Slow, so that its picture is still the
    // one to show when the decode is done.
    send(&tl, serde_json::json!({"cmd": "play", "speed": 0.01}));
    let (ms, took) = next_picture(&sink);
    assert_eq!(ms, IN_MS, "play after the end");
    let line = format!("idle_holds: play after the end: first picture after {took:?}");
    writeln!(std::io::stderr(), "{line}").unwrap();

    // It plays on to the end, also through the segment of the picture that was
    // kept, and frees again.
    let played = Instant::now();
    send(&tl, serde_json::json!({"cmd": "play"}));
    let mut in_kept_segment = 0;
    // For #2159: the pictures pulled, as runs of one picture: its source time,
    // how many, and when the first of them was pulled.
    let mut runs: Vec<(u64, u32, Duration)> = Vec::new();
    // At the first picture from 2000 ms on: when, and what was stored then.
    let mut past_2000 = None;
    pull_until(&sink, "the clip did not play again", |ms| {
        let since = played.elapsed();
        match runs.last_mut() {
            Some((last, n, _)) if *last == ms => *n += 1,
            _ => runs.push((ms, 1, since)),
        }
        if ms >= 2000 && past_2000.is_none() {
            past_2000 = Some((since, stored_pictures(&tl)));
        }
        in_kept_segment += u32::from((2000..2500).contains(&ms));
        ms == LAST_MS
    });
    let to_last = played.elapsed().as_millis();
    let (to_2000, stored) = past_2000.expect("the last picture is past 2000 ms");
    let to_2000 = to_2000.as_millis();
    let runs: Vec<String> = runs
        .iter()
        .map(|(ms, n, since)| format!("{ms} x{n} @{}", since.as_millis()))
        .collect();
    let line = format!(
        "idle_holds decode-again diag: first picture from 2000 ms after {to_2000} ms with \
         {stored} pictures stored, first {LAST_MS} ms after {to_last} ms; runs (picture ms xN \
         @ms since the play): {}",
        runs.join(", ")
    );
    writeln!(std::io::stderr(), "{line}").unwrap();
    assert!(
        in_kept_segment > 0,
        "the segment of the kept picture was not decoded again"
    );
    held_lines();
    let line = wait_freed(&sink);
    assert!(field(&line, "pictures") <= 1, "{line}");

    // A seek into the freed range shows the frame sought.
    send(
        &tl,
        serde_json::json!({"cmd": "seek", "to": {"t": at(1000)}}),
    );
    let (ms, took) = next_picture(&sink);
    assert_eq!(ms, 1000, "seek after the end");
    let line = format!("idle_holds: seek after the end: first picture after {took:?}");
    writeln!(std::io::stderr(), "{line}").unwrap();

    player.pipeline.set_state(gst::State::Null).unwrap();
}

/// A trim of the source's time while the player has ended moves the cursor to
/// another picture of the segment whose picture was kept: it is decoded again
/// and that picture goes out, and the window is freed again.
#[test]
#[serial_test::serial(replay_real_time)]
fn a_trim_while_ended_shows_the_trimmed_picture() {
    gst::init().unwrap();
    log_players();
    let root = sources();
    let (player, sink, tl) = start(BLOCK, root.path());
    let flow_id = timeline::running(None)
        .into_iter()
        .find(|(_, _, t)| Arc::ptr_eq(t, &tl))
        .expect("the player's timeline does not run")
        .0;
    held_lines();
    cue_the_clip(&tl);
    send(&tl, serde_json::json!({"cmd": "play"}));
    wait_freed(&sink);

    // The source's media later on the group's axis: the cursor shows an
    // earlier picture than the one kept. Then sooner: a later one.
    for (offset_ms, shown) in [(200, LAST_MS - 200), (-200, LAST_MS + 200)] {
        held_lines();
        source_offsets::set_flow(flow_id, &[("a".to_string(), offset_ms)].into());
        let line = wait_freed_on(&sink, shown);
        assert!(tl.ended(), "offset {offset_ms} ms");
        assert!(field(&line, "pictures") <= 1, "{line}");
    }

    player.pipeline.set_state(gst::State::Null).unwrap();
    source_offsets::remove_flow(flow_id);
}

/// Run `act` on a fresh player, wait past the settle time, and check that it
/// still has its window and its decoders.
fn keeps_its_window(
    case: &str,
    root: &std::path::Path,
    act: impl FnOnce(&timeline::ReplayTimeline, &gst_app::AppSink),
) {
    let (player, sink, tl) = start(BLOCK, root);
    held_lines();
    act(&tl, &sink);
    // The settle time of 1 s, and 2 s more.
    let waited = Instant::now();
    while waited.elapsed() < Duration::from_secs(3) {
        pull_ms(&sink);
    }
    assert!(!tl.ended(), "{case}");
    assert!(stored_pictures(&tl) > 1, "{case}: the window is gone");
    player.pipeline.set_state(gst::State::Null).unwrap();
    let mut lines = Vec::new();
    let started = Instant::now();
    let line = loop {
        lines.extend(held_lines());
        if let Some(l) = lines.iter().find(|l| l.contains("held (at output stop)")) {
            break l.clone();
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{case}: no line at output stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        !lines.iter().any(|l| l.contains("held (ended)")),
        "{case}: {}",
        lines.join("\n")
    );
    assert!(field(&line, "pictures") > 1, "{case}: {line}");
    assert!(field(&line, "worker_decoders") > 0, "{case}: {line}");
    assert_eq!(field(&line, "idle_closes"), 0, "{case}: {line}");
}

/// A cued or paused player, and one sent to the end, has not ended: its window
/// and decoders stay. Its workers are idle past the delay, shortened here, and
/// their pools have no spare buffer (CI copies every picture), so no idle
/// decoder is closed either (#2117).
#[test]
#[serial_test::serial(replay_real_time)]
fn a_cued_or_paused_player_keeps_its_window() {
    gst::init().unwrap();
    log_players();
    let root = sources();
    let short = Limits {
        delay: Duration::from_secs(1),
        bound: Some(SPARE_BOUND),
    };
    let _limits = test_limits::set(BLOCK, short);
    let play = serde_json::json!({"cmd": "play"});
    let play_to_the_middle = |tl: &timeline::ReplayTimeline, sink: &gst_app::AppSink| {
        cue_the_clip(tl);
        send(tl, play.clone());
        pull_until(sink, "the clip did not play", |ms| {
            (1200..LAST_MS).contains(&ms)
        });
    };
    keeps_its_window("cued on its in point", root.path(), |tl, _| {
        cue_the_clip(tl);
    });
    keeps_its_window("paused mid-way", root.path(), |tl, sink| {
        play_to_the_middle(tl, sink);
        send(tl, serde_json::json!({"cmd": "pause"}));
    });
    keeps_its_window("paused on the last frame", root.path(), |tl, sink| {
        cue_the_clip(tl);
        let command = |v: serde_json::Value| timeline::parse_command(v).unwrap().command;
        let play_rt = timeline::tick_rt(tl.now_rt() / FRAME as i64 + 15, 25, 1);
        tl.apply_at(command(play.clone()), play_rt).unwrap();
        pull_until(sink, "the clip did not play", |ms| {
            (1200..LAST_MS).contains(&ms)
        });
        // Given ahead of time, for the running time of the last frame.
        let last_rt = play_rt + ((LAST_MS - IN_MS) * MS) as i64;
        tl.apply_at(command(serde_json::json!({"cmd": "pause"})), last_rt)
            .unwrap();
        pull_until(sink, "no last frame", |ms| ms == LAST_MS);
    });
    keeps_its_window("sent to the end", root.path(), |tl, sink| {
        play_to_the_middle(tl, sink);
        send(tl, serde_json::json!({"cmd": "end"}));
    });
}

/// The idle decode workers of a paused player close their decoders when over
/// the bound (#2117). The stored pictures stay, play goes on with the next
/// picture, and a decode opens a new decoder. CI counts no pool buffer, so the
/// test's limits put every idle worker over the bound.
#[test]
#[serial_test::serial(replay_real_time)]
fn an_idle_decoder_over_the_bound_is_closed_and_opened_again() {
    gst::init().unwrap();
    log_players();
    let root = sources();
    let (player, sink, tl) = start(BLOCK, root.path());
    cue_the_clip(&tl);
    send(&tl, serde_json::json!({"cmd": "play"}));
    pull_until(&sink, "the clip did not play", |ms| {
        (1200..2000).contains(&ms)
    });
    send(&tl, serde_json::json!({"cmd": "pause"}));
    // Read up to the picture that stays: a second of the same one.
    let (mut paused, mut same) = (0, 0);
    pull_until(&sink, "the pause did not hold a picture", |ms| {
        same = if ms == paused { same + 1 } else { 0 };
        paused = ms;
        same >= 25
    });
    let stored = stored_pictures(&tl);
    assert!(stored > 1, "{stored} pictures stored");

    held_lines();
    let any_idle = Limits {
        delay: Duration::from_secs(2),
        bound: None,
    };
    let limits = test_limits::set(BLOCK, any_idle);
    let started = Instant::now();
    let mut lines = Vec::new();
    let line = loop {
        assert_eq!(pull_ms(&sink), paused, "the picture left the screen");
        lines.extend(held_lines());
        let closed = lines
            .iter()
            .find(|l| l.contains("held (idle close)") && field(l, "worker_decoders") == 0);
        if let Some(l) = closed {
            break l.clone();
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the idle decoders were not closed:\n{}",
            lines.join("\n")
        );
    };
    assert!(field(&line, "idle_closes") > 0, "{line}");
    assert_eq!(field(&line, "pool_buffers"), 0, "{line}");
    for name in [
        "closed_pools",
        "closed_pool_buffers",
        "closed_spare_buffers",
        "closed_pool_bytes",
    ] {
        assert_eq!(field(&line, name), 0, "{line}");
    }
    let d = tl.diagnostics();
    let a = &d.angles[0];
    assert_eq!(
        (
            a.closed_pool_buffers,
            a.closed_spare_buffers,
            a.closed_pool_bytes
        ),
        (Some(0), Some(0), Some(0)),
        "after the idle close: {a:?}"
    );
    assert!(stored_pictures(&tl) >= stored, "stored pictures are gone");
    drop(limits);

    // Slow, so that the next picture is not passed over.
    let stored_at_play = stored_pictures(&tl);
    let played = Instant::now();
    send(&tl, serde_json::json!({"cmd": "play", "speed": 0.1}));
    let mut next = paused;
    // For #2187: every picture pulled up to the first new one.
    let mut pulled = Vec::new();
    pull_until(&sink, "play did not go on", |ms| {
        pulled.push(format!("{ms} @{}", played.elapsed().as_millis()));
        next = ms;
        ms != paused
    });
    let line = format!(
        "idle_holds idle-close diag: paused on {paused} ms with {stored_at_play} pictures \
         stored at the play; pulled (picture ms @ms since the play): {}",
        pulled.join(", ")
    );
    writeln!(std::io::stderr(), "{line}").unwrap();
    assert_eq!(next, paused + FRAME / MS, "play after the close");

    // Another source needs a decode.
    send(
        &tl,
        serde_json::json!({"cmd": "cue", "source": "b",
            "in": {"t": at(3000)}, "out": {"t": at(3800)}}),
    );
    pull_until(&sink, "the other source was not shown", |ms| ms == 3000);
    held_lines();
    player.pipeline.set_state(gst::State::Null).unwrap();
    let started = Instant::now();
    let line = loop {
        let stop = held_lines()
            .into_iter()
            .find(|l| l.contains("held (at output stop)"));
        if let Some(l) = stop {
            break l;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no line at output stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(field(&line, "worker_decoders") > 0, "{line}");
}
