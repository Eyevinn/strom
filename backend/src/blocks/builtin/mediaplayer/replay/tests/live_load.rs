//! PGM while something else makes video transitions too (#1865): a second
//! player in the same flow, or offline exports. System memory and the CPU
//! blend, at 320x240: it does not reach the GL or hardware decoder work of the
//! host the freeze was seen on.
//!
//! The two tests with a load guard no fix: they print how long the PGM picture
//! stood still, and the players' log lines. Those with pictures that are slow
//! to free guard that the output tick does not free them: a transition's
//! pictures, and an old lane's decoded ones at a clip change. One more has
//! two players whose slow frees share one lock, as a device's context would,
//! and guards that the tick does not wait for a lock in its `cursor` step.

use super::video_transitions::play;
use super::*;
use crate::blocks::builtin::mediaplayer::replay::player::slow_release;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};
use std::time::Instant;

const BASE: u64 = 1_800_000_000_000_000_000;
const MS: u64 = 1_000_000;
const FRAME: u64 = 40 * MS;
/// Clips of 1.5 s, "a" and "b" in turn, with a 1000 ms mix at every change.
const CLIPS: usize = 5;
/// The play window: it ends before the last clip does, at 7.5 s.
const WINDOW: u64 = 7400 * MS;
/// A standstill a viewer sees, as the issue counts it.
const SEEN: u64 = 200 * MS;
/// The longest PGM may stand still here. Over [`SEEN`] for a loaded runner.
/// The macOS runner wakes a player late (#1775): 18 jobs measured 400 to
/// 1240 ms, wall clock up to 1377 ms (#1905). Its bound is that worst wall
/// clock and 240 ms more, rounded up to a whole frame.
/// Windows measured 40 ms; the other bounds are not set from a measurement.
const LIMIT: u64 = if cfg!(target_os = "linux") {
    500 * MS
} else if cfg!(target_os = "macos") {
    1640 * MS
} else {
    1000 * MS
};

/// A log line with one of these is written out: what the players here log,
/// what a decoder logs without a block id, and the teardown line of the
/// export's block.
const KEPT: [&str; 9] = [
    "Replay slow_cut: ",
    "Replay slow_mix: ",
    "Replay pgm: ",
    "Replay prv: ",
    "Replay shared_pgm: ",
    "Replay shared_prv: ",
    "Replay slow: ",
    "Replay: ",
    "Replay video: tearing down",
];

/// The transition lines of `mix_test`, for [`take_mix_lines`].
static MIX_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The `held` lines of `idle_holds`, for [`take_held_lines`].
static HELD_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The slow-tick lines of the players that share a lock to free.
static SLOW_TICKS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Set when [`log_players`] could not set its subscriber.
static NO_PLAYER_LOG: AtomicBool = AtomicBool::new(false);

/// Writes the lines of [`KEPT`], and those of the running player of
/// `live_video` (`mix_test`, #1871), to stderr itself, which libtest does not
/// capture: the log of a passing test must show them (#1715).
struct PlayerLines;

impl std::io::Write for PlayerLines {
    /// The subscriber hands over one whole line a call.
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(line);
        let mix_test = text.contains("Replay mix_test: ");
        if mix_test && text.contains("transition") {
            let mut lines = MIX_LINES.lock().unwrap_or_else(|p| p.into_inner());
            lines.push(text.trim_end().to_string());
        }
        let held = text.contains("Replay held_rounds: ");
        if held {
            let mut lines = HELD_LINES.lock().unwrap_or_else(|p| p.into_inner());
            lines.push(text.trim_end().to_string());
        }
        if text.contains("Replay shared_") && text.contains("a slow output tick") {
            let mut lines = SLOW_TICKS.lock().unwrap_or_else(|p| p.into_inner());
            lines.push(text.trim_end().to_string());
        }
        if mix_test || held || KEPT.iter().any(|kept| text.contains(kept)) {
            std::io::stderr().write_all(line)?;
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

/// Log the replay module at `info`. The subscriber is global, because the tick,
/// reading and streaming threads log, so it stays for the rest of the test
/// process: [`PlayerLines`] keeps the other tests' lines out.
pub(super) fn log_players() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("strom::blocks::builtin::mediaplayer::replay=info")
            .with_ansi(false)
            .with_writer(|| PlayerLines)
            .finish();
        if tracing::subscriber::set_global_default(subscriber).is_err() {
            NO_PLAYER_LOG.store(true, Ordering::Relaxed);
            let note = "live_load: another global subscriber is set, no player log";
            writeln!(std::io::stderr(), "{note}").unwrap();
        }
    });
}

/// The transition lines `mix_test` has logged since the last call; `None`
/// when [`log_players`] could not set the log that collects them.
pub(super) fn take_mix_lines() -> Option<Vec<String>> {
    let lines = std::mem::take(&mut *MIX_LINES.lock().unwrap_or_else(|p| p.into_inner()));
    (!NO_PLAYER_LOG.load(Ordering::Relaxed)).then_some(lines)
}

/// What `held_rounds` has logged since the last call; `None` as for
/// [`take_mix_lines`].
pub(super) fn take_held_lines() -> Option<Vec<String>> {
    let lines = std::mem::take(&mut *HELD_LINES.lock().unwrap_or_else(|p| p.into_inner()));
    (!NO_PLAYER_LOG.load(Ordering::Relaxed)).then_some(lines)
}

fn at(ms: u64) -> String {
    (BASE + ms * MS).to_string()
}

fn sources() -> tempfile::TempDir {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_segments_with(root.path(), "a", "black", true, 2);
    write_segments_with(root.path(), "b", "white", true, 2);
    root
}

/// The source of clip `n`.
fn source_of(n: usize) -> &'static str {
    ["a", "b"][n % 2]
}

fn mix() -> serde_json::Value {
    serde_json::json!({"type": "mix", "duration_ms": 1000})
}

/// The luma of a picture that is neither clip alone.
fn is_mixed(data: &[u8]) -> bool {
    (40..=200).contains(&data[0])
}

/// One output picture as it reached the sink.
struct Sample {
    arrived: Instant,
    pts: u64,
    tai: u64,
    mixed: bool,
}

/// What a player put out in the play window.
struct Seen {
    ticks: u64,
    mixed: u64,
    /// The largest step between two PTS.
    tick_gap: u64,
    /// The longest one picture stayed, by PTS and by the wall clock.
    still: u64,
    still_wall: u64,
    /// Standstills over [`SEEN`], by PTS.
    freezes: u64,
    late_ticks: u64,
    misses: u64,
    /// The stretches of mixed pictures: the mixes that played.
    mixes: usize,
    /// The waits of its reads for room in the decoded budget.
    waits: usize,
}

impl Seen {
    fn line(&self, name: &str) -> String {
        format!(
            "{name}: {} of {} ticks, {} mixed; longest still picture {} ms (wall clock \
             {} ms), {} over {} ms; largest PTS step {} ms; late_ticks={}, misses={}; \
             {} mixes, {} waits for room",
            self.ticks,
            WINDOW / FRAME,
            self.mixed,
            self.still / MS,
            self.still_wall / MS,
            self.freezes,
            SEEN / MS,
            self.tick_gap / MS,
            self.late_ticks,
            self.misses,
            self.mixes,
            self.waits
        )
    }
}

/// Read `sink` to the end of the play window from `play_rt`.
fn watch(sink: &gst_app::AppSink, play_rt: u64) -> Vec<Sample> {
    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    let t0 = Instant::now();
    let mut samples = Vec::new();
    loop {
        assert!(t0.elapsed().as_secs() < 40, "the play window did not end");
        let s = sink
            .try_pull_sample(gst::ClockTime::from_seconds(10))
            .expect("no picture");
        let arrived = Instant::now();
        let b = s.buffer().unwrap();
        let pts = b.pts().unwrap().nseconds();
        if pts < play_rt {
            continue;
        }
        let tai = b
            .iter_meta::<gst::ReferenceTimestampMeta>()
            .find(|m| m.reference().can_intersect(&tai_caps))
            .map(|m| m.timestamp().nseconds())
            .unwrap();
        let mixed = is_mixed(&b.map_readable().unwrap());
        samples.push(Sample {
            arrived,
            pts,
            tai,
            mixed,
        });
        if pts >= play_rt + WINDOW {
            return samples;
        }
    }
}

/// The figures of `samples`, the last of which is past the window.
fn measure(samples: &[Sample], play_rt: u64, (late_ticks, misses): (u64, u64)) -> Seen {
    let end = play_rt + WINDOW;
    let mut seen = Seen {
        ticks: 0,
        mixed: 0,
        tick_gap: 0,
        still: 0,
        still_wall: 0,
        freezes: 0,
        late_ticks,
        misses,
        mixes: 0,
        waits: 0,
    };
    let mut in_mix = false;
    let mut last_pts = play_rt;
    // The picture on air: its TAI, first PTS and arrival.
    let mut on_air: Option<(u64, u64, Instant)> = None;
    for s in samples {
        let pts = s.pts.min(end);
        seen.tick_gap = seen.tick_gap.max(pts - last_pts);
        last_pts = pts;
        let past = s.pts >= end;
        if !past {
            seen.ticks += 1;
            seen.mixed += u64::from(s.mixed);
            seen.mixes += usize::from(s.mixed && !in_mix);
            in_mix = s.mixed;
        }
        match on_air {
            Some((tai, since, arrived)) if tai != s.tai || past => {
                let still = pts - since;
                seen.still = seen.still.max(still);
                seen.freezes += u64::from(still > SEEN);
                let wall = s.arrived.duration_since(arrived).as_nanos() as u64;
                seen.still_wall = seen.still_wall.max(wall);
                on_air = Some((s.tai, pts, s.arrived));
            }
            Some(_) => {}
            // From the start of the window: ticks missing there count.
            None => on_air = Some((s.tai, play_rt, s.arrived)),
        }
    }
    seen
}

/// Cue the clips in one player for each of `ids`, all in one flow, and play
/// them together, with a 1000 ms mix at every clip change. `load` runs beside
/// the reading until the window is over.
fn play_live(root: &std::path::Path, ids: &[&str], load: Option<&(dyn Fn() + Sync)>) -> Vec<Seen> {
    play_queue(root, ids, Some(mix()), load, &|| {})
}

/// [`play_live`] with `transition` at every clip change (`None`: cuts).
/// `at_end` runs after the window, with the players still playing.
fn play_queue(
    root: &std::path::Path,
    ids: &[&str],
    transition: Option<serde_json::Value>,
    load: Option<&(dyn Fn() + Sync)>,
    at_end: &dyn Fn(),
) -> Vec<Seen> {
    log_players();
    let flow_id = Uuid::new_v4();
    let pipeline = gst::Pipeline::new();
    crate::gst::thread_priority::reset_streaming_threads(&pipeline);
    let bus = pipeline.bus().unwrap();
    let mut players = Vec::new();
    let mut handlers = Vec::new();
    for id in ids {
        let group = format!("g_{id}");
        let props = props(&[
            ("_media_path", st(root.to_str().unwrap())),
            ("_flow_id", st(&flow_id.to_string())),
            (SOURCE_PROPERTY, st("a")),
            (GROUP_PROPERTY, st(&group)),
        ]);
        let built = build(id, &props, SessionThreadConfig::new()).unwrap();
        let elements = install_block(&pipeline, &built);
        let sink = gst_app::AppSink::builder()
            .caps(&gst::Caps::builder("video/x-raw").build())
            .sync(false)
            .build();
        pipeline.add(&sink).unwrap();
        elements[&format!("{id}:video_out")].link(&sink).unwrap();
        handlers.push((built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        ));
        players.push((group, sink));
    }
    pipeline.set_state(gst::State::Playing).unwrap();
    let timelines: Vec<_> = players
        .iter()
        .map(|(group, sink)| {
            sink.try_pull_sample(gst::ClockTime::from_seconds(20))
                .expect("no first picture");
            timeline::get(flow_id, group).unwrap()
        })
        .collect();
    for tl in &timelines {
        let cmd = |v: serde_json::Value| {
            tl.apply(timeline::parse_command(v).unwrap()).unwrap();
        };
        cmd(serde_json::json!({"cmd": "cue", "in": {"t": at(1000)}, "out": {"t": at(2500)}}));
        for n in 1..CLIPS {
            let mut next = serde_json::json!({"cmd": "cue_next", "in": {"t": at(1000)},
                "out": {"t": at(2500)}, "source": source_of(n)});
            if let Some(transition) = &transition {
                next["video_transition"] = transition.clone();
            }
            cmd(next);
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    let play_rt = timeline::tick_rt(timelines[0].now_rt() / FRAME as i64 + 15, 25, 1);
    for tl in &timelines {
        let command = timeline::parse_command(serde_json::json!({"cmd": "play"}))
            .unwrap()
            .command;
        tl.apply_at(command, play_rt).unwrap();
    }
    assert!(timelines[0].now_rt() < play_rt, "play was applied late");
    let play_rt = play_rt as u64;
    let waited: Vec<_> = ids.iter().map(|id| slow_release::waits(id)).collect();
    let done = AtomicBool::new(false);
    let samples: Vec<Vec<Sample>> = std::thread::scope(|scope| {
        if let Some(load) = load {
            let done = &done;
            scope.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    load();
                }
            });
        }
        let watchers: Vec<_> = players
            .iter()
            .map(|(_, sink)| scope.spawn(move || watch(sink, play_rt)))
            .collect();
        let samples: Vec<_> = watchers.into_iter().map(|w| w.join()).collect();
        // Before a failed watcher is raised: the load would go on for ever.
        done.store(true, Ordering::Relaxed);
        samples.into_iter().map(|s| s.expect("watcher")).collect()
    });
    let seen = samples
        .iter()
        .zip(&timelines)
        .zip(ids.iter().zip(waited))
        .map(|((samples, tl), (id, waited))| {
            let behind = tl
                .diagnostics()
                .angles
                .iter()
                .fold((0, 0), |(l, m), a| (l + a.late_ticks, m + a.misses));
            let mut seen = measure(samples, play_rt, behind);
            seen.waits = slow_release::waits(id) - waited;
            seen
        })
        .collect();
    at_end();
    pipeline.set_state(gst::State::Null).unwrap();
    for handler in handlers {
        bus.disconnect(handler);
    }
    seen
}

/// Print what was seen, then hold PGM to the limit.
fn check_pgm(case: &str, pgm: &Seen, rest: &str) {
    check_still(case, pgm, rest);
    // A mix that falls on skipped ticks is not counted, and the macOS runner
    // skips many (#1775). 29 macOS jobs measured 7 to 46 mixed frames (#2081):
    // 7 in job 162630938428, 10 in 162640804371 and 162749543475, and 22, 30
    // and 20 for the case that got 7, in jobs 162575819357, 162635125532 and
    // 162640804371. Off Linux, any mixed frame counts.
    let floor = if cfg!(target_os = "linux") { 10 } else { 1 };
    assert!(pgm.mixed >= floor, "no transitions: {case}{rest}");
}

/// With a normal load no mix is lost to the wait for room (#2096): no read of
/// a player waited, and on Linux it played each of its mixes as one. `seen` is
/// PGM, then PRV if there is one.
fn check_every_mix(seen: &[Seen], rest: &str) {
    for (name, player) in ["PGM", "PRV"].iter().zip(seen) {
        let report = format!("{}{rest}", player.line(name));
        // A mix that falls on skipped ticks is not counted (#1775). Off Linux
        // the floor is the lowest count the macOS runner measured, 3 of 4,
        // each with 0 waits (#2152): jobs 163796270347, 163871073779,
        // 163931801441 and 164009951872.
        if cfg!(target_os = "linux") {
            assert_eq!(player.mixes, CLIPS - 1, "mixes lost: {report}");
        } else {
            assert!(player.mixes >= 3, "mixes lost: {report}");
        }
        assert_eq!(player.waits, 0, "waited for room: {report}");
    }
}

/// [`check_pgm`] without asking for transitions.
fn check_still(case: &str, pgm: &Seen, rest: &str) {
    let report = format!("{case}: {}{rest}", pgm.line("PGM"));
    // Not `eprintln!`: the log of a passing test must show it (#1715).
    writeln!(std::io::stderr(), "{report}").unwrap();
    // The macOS runner skips ticks on a late wake-up (#1775).
    let floor = if cfg!(target_os = "linux") { 150 } else { 20 };
    assert!(pgm.ticks >= floor, "{report}");
    assert!(pgm.still <= LIMIT, "PGM stood still: {report}");
    assert!(pgm.still_wall <= LIMIT, "PGM stood still: {report}");
}

#[test]
#[serial_test::serial(replay_real_time)]
fn pgm_keeps_playing_while_a_second_player_mixes() {
    let root = sources();
    let seen = play_live(root.path(), &["pgm", "prv"], None);
    let rest = format!("; {}", seen[1].line("PRV"));
    check_pgm("two players", &seen[0], &rest);
    check_every_mix(&seen, "");
}

#[test]
#[serial_test::serial(replay_real_time)]
fn pgm_keeps_playing_while_an_export_mixes() {
    let root = sources();
    let root = root.path();
    let clips: Vec<String> = (0..CLIPS)
        .map(|n| {
            let transition = if n == 0 {
                String::new()
            } else {
                format!(r#", "video_transition": {}"#, mix())
            };
            format!(
                r#"{{"in": "{}", "out": "{}", "source": "{}"{transition}}}"#,
                at(1000),
                at(2500),
                source_of(n)
            )
        })
        .collect();
    let clips = format!("[{}]", clips.join(", "));
    // Exports one after another for as long as PGM plays: one alone is over
    // before the first transition. `play` fails one that does not finish.
    let exports = std::sync::Mutex::new(Vec::new());
    let export = || {
        let run = play(root, &clips, None, false);
        let mixed = run.frames.iter().filter(|f| is_mixed(&f.data)).count();
        exports.lock().unwrap().push((run.frames.len(), mixed));
    };
    let seen = play_live(root, &["pgm"], Some(&export));
    let exports = exports.into_inner().unwrap();
    let rest = format!("; exports (frames, mixed): {exports:?}");
    check_pgm("player and export", &seen[0], &rest);
    check_every_mix(&seen, &rest);
    assert!(
        !exports.is_empty() && exports.iter().all(|(_, mixed)| *mixed > 0),
        "{rest}"
    );
}

/// Wait until `at_least` pictures are freed and no more are, and give the
/// counts. The release thread may still be freeing when the play window ends:
/// a batch took 4.6 to 6.0 s on the macOS runner against about 1.3 s on Linux
/// and Windows (job 161272394590, PR #1893).
fn wait_freed(freed: &slow_release::Freed, at_least: usize, name: &str) -> (usize, usize) {
    let started = Instant::now();
    let mut changed = started;
    let (mut all, mut on_tick) = freed.counts();
    while all < at_least || changed.elapsed() < std::time::Duration::from_secs(1) {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "{name}: timed out waiting for the pictures to be freed \
             ({all} freed, {on_tick} on the tick)"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
        let now = freed.counts();
        if now.0 != all {
            changed = Instant::now();
        }
        (all, on_tick) = now;
    }
    (all, on_tick)
}

/// The longest of the lock waits of a slow-tick line, in ms.
fn longest_lock_wait(line: &str) -> u64 {
    let (_, waits) = line.split_once("lock waits: ").expect("no lock waits");
    let (waits, _) = waits.split_once(';').expect("no end of the lock waits");
    waits
        .split(", ")
        .map(|wait| {
            let ms = wait.split_whitespace().nth(1).expect("no figure");
            ms.parse::<u64>().expect("not a figure")
        })
        .max()
        .expect("no lock")
}

/// Two players as in [`pgm_keeps_playing_while_a_second_player_mixes`], whose
/// pictures are slow to free through one lock of the process (#1865): what
/// one player's release thread frees can then hold back any other free.
#[test]
#[serial_test::serial(replay_real_time)]
fn pgm_keeps_playing_while_both_players_free_through_one_lock() {
    let root = sources();
    let ids = ["shared_pgm", "shared_prv"];
    let delay = std::time::Duration::from_millis(10);
    let decoded_delay = std::time::Duration::from_millis(2);
    let freed = ids.map(|id| slow_release::slow_shared(id, delay, decoded_delay));
    // Read while the players run: ending them frees the lanes shown.
    let counted = std::cell::Cell::new([(0, 0); 2]);
    let seen = play_queue(root.path(), &ids, Some(mix()), None, &|| {
        let name = "pgm_keeps_playing_while_both_players_free_through_one_lock";
        counted.set([0, 1].map(|n| {
            let (mixes, mixes_on_tick) = wait_freed(&freed[n].0, 100, name);
            let (lanes, lanes_on_tick) = wait_freed(&freed[n].1, 300, name);
            (mixes + lanes, mixes_on_tick + lanes_on_tick)
        }));
    });
    let rest = format!(
        "; {}; (freed, on the tick): {:?}",
        seen[1].line("PRV"),
        counted.get()
    );
    check_pgm("two players, one lock to free", &seen[0], &rest);
    let lines = SLOW_TICKS.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let period_ms = FRAME / MS;
    for line in &lines {
        assert!(longest_lock_wait(line) <= period_ms, "{line}{rest}");
        for field in [
            " ms (fit ",
            " ms, GL setup ",
            "first tick of a transition: ",
            " handed over), caps ",
        ] {
            assert!(line.contains(field), "{field}: {line}{rest}");
        }
    }
}

/// A stand-in for GPU pictures, which take long to free in numbers: each
/// picture read for a transition takes 25 ms. One 1000 ms mix holds 40 or
/// more: 1000 ms or more on the output tick, if it frees them. That is over
/// [`LIMIT`] on Linux but not on macOS, where `on_tick` is what catches it.
#[test]
#[serial_test::serial(replay_real_time)]
fn pictures_slow_to_free_do_not_hold_back_the_output() {
    let root = sources();
    let freed = slow_release::slow("slow", std::time::Duration::from_millis(25));
    let seen = play_live(root.path(), &["slow"], None);
    let name = "pictures_slow_to_free_do_not_hold_back_the_output";
    let (all, on_tick) = wait_freed(&freed, 100, name);
    let case = format!("slow to free ({all} freed, {on_tick} on the tick)");
    check_pgm(&case, &seen[0], "");
    assert!(seen[0].tick_gap <= LIMIT, "ticks missing: {case}");
    // Three of the four mixes, at the least: the stand-in was in use.
    assert!(all >= 100, "{case}");
    assert_eq!(on_tick, 0, "{case}");
}

/// The same stand-in for the pictures the lanes decode. At a clip change the
/// old lane is let go with all it decoded, here about 100 pictures of 8 ms
/// each: 800 ms or more on the output tick, if it frees them. That is over
/// [`LIMIT`] on Linux only; elsewhere `on_tick` is what catches it.
fn clip_change(id: &'static str, transition: Option<serde_json::Value>) {
    let root = sources();
    let freed = slow_release::slow_decoded(id, std::time::Duration::from_millis(8));
    let mixes = transition.is_some();
    // Read while the player runs: ending it frees the lane shown.
    let counted = std::cell::Cell::new((0, 0));
    // Three of the four clip changes, at the least.
    let seen = play_queue(root.path(), &[id], transition, None, &|| {
        counted.set(wait_freed(&freed, 300, id));
    });
    let (all, on_tick) = counted.get();
    let case = format!("{id}, slow to free ({all} freed, {on_tick} on the tick)");
    if mixes {
        check_pgm(&case, &seen[0], "");
    } else {
        check_still(&case, &seen[0], "");
    }
    assert!(seen[0].tick_gap <= LIMIT, "ticks missing: {case}");
    assert_eq!(on_tick, 0, "{case}");
}

#[test]
#[serial_test::serial(replay_real_time)]
fn an_old_lane_slow_to_free_does_not_hold_back_a_cut() {
    clip_change("slow_cut", None);
}

#[test]
#[serial_test::serial(replay_real_time)]
fn an_old_lane_slow_to_free_does_not_hold_back_a_mix() {
    clip_change("slow_mix", Some(mix()));
}

/// Figures that pass every check of [`check_pgm`] but the one on `mixed`.
fn steady(mixed: u64) -> Seen {
    Seen {
        ticks: WINDOW / FRAME,
        mixed,
        tick_gap: FRAME,
        still: FRAME,
        still_wall: FRAME,
        freezes: 0,
        late_ticks: 0,
        misses: 0,
        mixes: CLIPS - 1,
        waits: 0,
    }
}

#[test]
#[should_panic(expected = "no transitions")]
fn a_run_with_no_mixed_frame_fails() {
    check_pgm("no mixed frame", &steady(0), "");
}

/// The lowest count measured on macOS (#2081).
#[test]
#[cfg(not(target_os = "linux"))]
fn seven_mixed_frames_pass_off_linux() {
    check_pgm("seven mixed frames", &steady(7), "");
}

#[test]
#[should_panic(expected = "waited for room")]
fn a_wait_for_room_fails() {
    let pgm = Seen {
        waits: 1,
        ..steady(7)
    };
    check_every_mix(&[pgm], "");
}

#[test]
#[should_panic(expected = "mixes lost: PRV:")]
fn a_lost_mix_names_its_player() {
    let prv = Seen {
        mixes: 0,
        ..steady(7)
    };
    check_every_mix(&[steady(7), prv], "");
}

/// The lowest count of mixes measured on macOS (#2152).
#[test]
#[cfg(not(target_os = "linux"))]
fn three_mixes_pass_off_linux() {
    let pgm = Seen {
        mixes: 3,
        ..steady(7)
    };
    check_every_mix(&[pgm], "");
}

#[test]
#[cfg(target_os = "linux")]
#[should_panic(expected = "mixes lost")]
fn three_mixes_fail_on_linux() {
    let pgm = Seen {
        mixes: 3,
        ..steady(7)
    };
    check_every_mix(&[pgm], "");
}
