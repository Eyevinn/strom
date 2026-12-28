//! What a replay player starts, and what it costs, with nothing playing
//! (#1976): two sources with four AAC tracks each.
//!
//! The sources are on disk and do not grow, so this gives pipelines and CPU
//! per decoded segment, not the rate of a live source. The figures are
//! measured in a process of its own, where no other test's CPU time is
//! counted, and printed to stderr.

use super::*;
use crate::blocks::builtin::mediaplayer::replay::decode::started::{self, Counts};
use crate::blocks::builtin::mediaplayer::replay::decode::tests::av_tracks_on;
use std::io::Write;
use std::time::{Duration, Instant};

const BASE: i64 = 1_800_000_000_000_000_000;
const SEGMENTS: i64 = 4;
/// Set in the process that measures.
const CHILD: &str = "REPLAY_COST_CHILD";
/// Starts the lines the measuring process reports.
const REPORT: &str = "replay-cost:";

/// CPU time of this process, user and system; zero where it cannot be read.
fn process_cpu() -> Duration {
    #[cfg(unix)]
    {
        // SAFETY: getrusage fills the struct it is given; all zeros is a
        // valid rusage.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
                return Duration::ZERO;
            }
            usage
        };
        let of = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        of(usage.ru_utime) + of(usage.ru_stime)
    }
    #[cfg(not(unix))]
    Duration::ZERO
}

/// `dir` under `root` with [`SEGMENTS`] segments of a second, each `object`.
fn write_source(root: &std::path::Path, dir: &str, object: &[u8]) {
    let dir = root.join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut segs = Vec::new();
    for i in 0..SEGMENTS {
        let name = format!("seg_{i}.ts");
        std::fs::write(dir.join(&name), object).unwrap();
        segs.push(serde_json::json!({
            "object": name,
            "start_ns": BASE + i * 1_000_000_000,
            "end_ns": BASE + (i + 1) * 1_000_000_000,
        }));
    }
    let index = serde_json::json!({
        "container": "video/mp2t",
        "codec": "video/h264",
        "frame_rate": {"numerator": 25, "denominator": 1},
        "absolute_time": true,
        "segments": segs,
    });
    std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
}

/// A started player of `source`, its outputs into appsinks that keep one
/// buffer.
fn start_player(
    block: &str,
    root: &std::path::Path,
    source: &str,
) -> (gst::Pipeline, gst::Bus, gst::glib::SignalHandlerId) {
    let flow_id = Uuid::new_v4();
    let props = props(&[
        ("_media_path", st(root.to_str().unwrap())),
        ("_flow_id", st(&flow_id.to_string())),
        (SOURCE_PROPERTY, st(source)),
        (AUDIO_PROPERTY, PropertyValue::Bool(true)),
    ]);
    let built = build(block, &props, SessionThreadConfig::new()).unwrap();
    let pipeline = gst::Pipeline::new();
    crate::gst::thread_priority::reset_streaming_threads(&pipeline);
    let elements = install_block(&pipeline, &built);
    for output in ["video_out", "audio_out"] {
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(1)
            .drop(true)
            .build();
        pipeline.add(&sink).unwrap();
        elements[&format!("{block}:{output}")].link(&sink).unwrap();
    }
    let bus = pipeline.bus().unwrap();
    let handler = (built.bus_message_handler.unwrap())(
        &bus,
        flow_id,
        crate::events::EventBroadcaster::default(),
    );
    pipeline.set_state(gst::State::Playing).unwrap();
    (pipeline, bus, handler)
}

/// Run the two players until they start nothing more, and report.
fn measure() {
    gst::init().unwrap();
    let tracks = [(2, 440, 0.5), (2, 610, 0.5), (2, 780, 0.5), (2, 950, 0.5)];
    let Some(object) = av_tracks_on("mpegtsmux", &tracks, false) else {
        skip_for_missing_elements("the AAC elements");
        return;
    };
    let root = tempfile::tempdir().unwrap();
    write_source(root.path(), "a", &object);
    write_source(root.path(), "b", &object);
    let blocks = ["pipeline_cost_a", "pipeline_cost_b"];
    let counts = || -> Vec<Counts> { blocks.iter().map(|b| started::of(b)).collect() };

    let cpu_before = process_cpu();
    let began = Instant::now();
    let players = [
        start_player(blocks[0], root.path(), "a"),
        start_player(blocks[1], root.path(), "b"),
    ];
    // Until every player has decoded sound and nothing more has started for
    // 5 s.
    let mut last = counts();
    let mut changed = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let now = counts();
        if now != last {
            last = now;
            changed = Instant::now();
        }
        if last.iter().all(|c| c.audio_decode > 0) && changed.elapsed() >= Duration::from_secs(5) {
            break;
        }
        assert!(
            began.elapsed() < Duration::from_secs(60),
            "the players did not come to rest: {last:?}"
        );
    }
    let cpu = process_cpu().saturating_sub(cpu_before);
    // What the players cost at rest, without starting pipelines: the tick
    // pushing the frozen picture and silence.
    let rest_before = process_cpu();
    std::thread::sleep(Duration::from_secs(5));
    let rest = process_cpu().saturating_sub(rest_before);
    assert_eq!(counts(), last, "pipelines were started at rest");

    for (block, c) in blocks.iter().zip(&last) {
        // A static source: no segment is decoded a second time.
        assert!(
            c.video_demux > 0 && c.video_demux <= SEGMENTS as usize,
            "{block}: {c:?}"
        );
        assert!(c.audio_decode <= c.video_demux, "{block}: {c:?}");
        writeln!(std::io::stderr(), "{REPORT} {block}: {c:?}").unwrap();
    }
    for (pipeline, bus, handler) in players {
        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
    }
    let segments: usize = last.iter().map(|c| c.video_demux).sum();
    writeln!(
        std::io::stderr(),
        "{REPORT} {segments} segments decoded; process CPU {} ms from start to rest \
         (includes player start-up and {:.1} s of output), {} ms in the next 5 s with no \
         pipeline started",
        cpu.as_millis(),
        began.elapsed().as_secs_f64(),
        rest.as_millis()
    )
    .unwrap();
}

/// With nothing playing, a player decodes each segment of a static source
/// once and then starts no more pipelines; the counts and CPU are printed.
///
/// A measurement and a pin of what the player does, not a guard of a fix.
#[test]
#[serial_test::serial(replay_real_time)]
fn what_an_idle_player_starts_and_costs() {
    if std::env::var_os(CHILD).is_some() {
        measure();
        return;
    }
    // The module path without the crate's name, as the test harness names it.
    let module = module_path!().split_once("::").map_or("", |(_, m)| m);
    let name = format!("{module}::what_an_idle_player_starts_and_costs");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    let ran = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{ran}\n{said}");
    assert!(ran.contains("running 1 test"), "no test ran: {ran}");
    for line in said.lines().filter(|l| l.contains(REPORT)) {
        writeln!(std::io::stderr(), "{line}").unwrap();
    }
}
