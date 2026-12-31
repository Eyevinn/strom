//! What a replay player starts, and what it costs, with nothing playing
//! (#1976): two sources with four AAC tracks each.
//!
//! Three measurements, each in a process of its own, where no other test's CPU
//! time is counted, printed to stderr:
//!
//! - players of sources on disk, which do not grow: pipelines and CPU per
//!   decoded segment;
//! - the short-lived pipelines of one segment alone: CPU per segment;
//! - players following sources that grow: how often each segment is decoded.

use super::*;
use crate::blocks::builtin::mediaplayer::replay::decode::started::{self, Counts};
use crate::blocks::builtin::mediaplayer::replay::decode::tests::av_tracks_on;
use crate::blocks::builtin::mediaplayer::replay::decode::{
    decode_audio, demux_audio, demux_av, demux_bytes, pick_decoder, preroll_tail, PipelineThreads,
    SegmentDecoder,
};
use crate::blocks::builtin::mediaplayer::replay::source::{
    Location, Segment, SourceIndex, SourceInfo,
};
use std::io::Write;
use std::sync::Arc;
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

/// Run `measure` in a process of its own, which runs only the test `test` of
/// this module, and pass its report lines on.
fn in_own_process(test: &str, measure: fn()) {
    if std::env::var_os(CHILD).is_some() {
        measure();
        return;
    }
    // The module path without the crate's name, as the test harness names it.
    let module = module_path!().split_once("::").map_or("", |(_, m)| m);
    let name = format!("{module}::{test}");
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

/// With nothing playing, a player decodes each segment of a static source
/// once and then starts no more pipelines; the counts and CPU are printed.
///
/// A measurement and a pin of what the player does, not a guard of a fix.
#[test]
#[serial_test::serial(replay_real_time)]
fn what_an_idle_player_starts_and_costs() {
    in_own_process("what_an_idle_player_starts_and_costs", measure);
}

/// How often each short-lived pipeline is run for the figures per segment.
const RUNS: u32 = 100;
/// Segments with sound a second on the beta of #1976: 68 pipelines with four
/// streaming threads (one per segment) in 8.4 s.
const BETA_SEGMENTS_PER_S: f64 = 68.0 / 8.4;

/// CPU ms per call of `run`, over [`RUNS`] calls.
fn cpu_ms_per_run(mut run: impl FnMut()) -> f64 {
    let before = process_cpu();
    for _ in 0..RUNS {
        run();
    }
    // A teardown that finishes on another thread is counted too.
    std::thread::sleep(Duration::from_millis(500));
    process_cpu().saturating_sub(before).as_secs_f64() * 1000.0 / f64::from(RUNS)
}

/// Run the two short-lived pipelines of one segment with sound, as a player's
/// decode does, and report their CPU.
fn measure_segment() {
    gst::init().unwrap();
    let tracks = [(2, 440, 0.5), (2, 610, 0.5), (2, 780, 0.5), (2, 950, 0.5)];
    let Some(object) = av_tracks_on("mpegtsmux", &tracks, false) else {
        skip_for_missing_elements("the AAC elements");
        return;
    };
    let size = object.len();
    let bytes = Arc::new(object);
    let container = Some("video/mp2t");
    let timeout = Duration::from_secs(10);
    let block = "pipeline_cost_segment";
    let threads = PipelineThreads::block(SessionThreadConfig::new(), block);
    let caps = gst::Caps::builder("video/x-h264")
        .field("stream-format", "byte-stream")
        .field("alignment", "au")
        .build();
    let demuxed = demux_audio(bytes.clone(), container, timeout, &threads, None);
    let frames = demuxed.unwrap().tracks;
    assert_eq!(frames.len(), 4, "audio tracks");
    let preroll = preroll_tail(&frames);
    let session = SegmentDecoder::new(pick_decoder());
    let mut decoder = session.with_threads(threads.clone());
    // The session is made by the first decode and kept: not part of the figure.
    decoder.decode(bytes.clone(), container, timeout).unwrap();

    let started_before = started::of(block);
    let demux = cpu_ms_per_run(|| {
        let demuxed = demux_av(bytes.clone(), container, &caps, timeout, &threads, None);
        demuxed.unwrap();
    });
    let audio_decode = cpu_ms_per_run(|| {
        decode_audio(&preroll, &frames, timeout, &threads).unwrap();
    });
    let started_after = started::of(block);
    let runs = RUNS as usize;
    // The pipeline that demuxes both is counted with the video's.
    assert_eq!(started_after.video_demux - started_before.video_demux, runs);
    assert_eq!(started_after.audio_demux, started_before.audio_demux);
    assert_eq!(
        started_after.audio_decode - started_before.audio_decode,
        runs
    );
    // For the video decode alone: the demux of the video by itself.
    let video_demux = cpu_ms_per_run(|| {
        let demuxed = demux_bytes(bytes.clone(), container, &caps, timeout, &threads);
        demuxed.unwrap();
    });
    // Demux (a short-lived pipeline) and decode in the session.
    let video = cpu_ms_per_run(|| {
        decoder.decode(bytes.clone(), container, timeout).unwrap();
    });

    let both = demux + audio_decode;
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    writeln!(
        std::io::stderr(),
        "{REPORT} one segment of {size} bytes (320x240, 4 AAC tracks), {RUNS} runs, {build} \
         test build: video and audio demux {demux:.2} ms CPU, audio decode {audio_decode:.2} ms, \
         the two pipelines {both:.2} ms per segment (video demux alone {video_demux:.2} ms)"
    )
    .unwrap();
    writeln!(
        std::io::stderr(),
        "{REPORT} video decode alone (demux and session decode {video:.2} ms, less the video \
         demux alone): {:.2} ms per segment",
        video - video_demux
    )
    .unwrap();
    writeln!(
        std::io::stderr(),
        "{REPORT} at the beta's {BETA_SEGMENTS_PER_S:.1} segments a second the two pipelines \
         are {:.1} % of one core of this machine (segments of this size)",
        both * BETA_SEGMENTS_PER_S / 10.0
    )
    .unwrap();
}

/// The CPU of the short-lived pipelines of one segment, printed.
///
/// A measurement, not a guard of a fix.
#[test]
#[serial_test::serial(replay_real_time)]
fn what_the_short_pipelines_of_a_segment_cost() {
    in_own_process(
        "what_the_short_pipelines_of_a_segment_cost",
        measure_segment,
    );
}

/// Segments a growing source holds when its player starts.
const INITIAL: u64 = 5;
/// How long the followed sources are counted.
const FOLLOWED: Duration = Duration::from_secs(10);

/// A source in memory that gains a segment of a second every second.
struct Growing {
    began: Instant,
    object: Vec<u8>,
}

impl Growing {
    fn segment(i: u64) -> Segment {
        let start = BASE + i as i64 * 1_000_000_000;
        Segment {
            start_ns: start,
            end_ns: start + 1_000_000_000,
            ts_offset_ns: 0,
            object_start_ns: None,
            object_id: i.to_string(),
            location: Location::Urls(vec![]),
        }
    }

    fn all(&self) -> impl Iterator<Item = Segment> {
        let count = INITIAL + self.began.elapsed().as_secs();
        (0..count).map(Self::segment)
    }
}

#[async_trait::async_trait]
impl SourceIndex for Growing {
    fn describe(&self) -> String {
        "growing".into()
    }
    fn may_grow(&self) -> bool {
        true
    }
    async fn info(&self) -> anyhow::Result<SourceInfo> {
        Ok(SourceInfo {
            frame_rate: Some((25, 1)),
            container: Some("video/mp2t".into()),
            absolute_time: true,
            ..Default::default()
        })
    }
    async fn list(&self, start: i64, end: i64) -> anyhow::Result<Vec<Segment>> {
        Ok(self
            .all()
            .filter(|s| s.end_ns > start && s.start_ns < end)
            .collect())
    }
    async fn first(&self) -> anyhow::Result<Option<Segment>> {
        Ok(self.all().next())
    }
    async fn last(&self) -> anyhow::Result<Option<Segment>> {
        Ok(self.all().last())
    }
    /// The object with as many null packets after it as the segment's number,
    /// so that no two segments have the same size.
    async fn fetch(&self, segment: &Segment) -> anyhow::Result<Vec<u8>> {
        let i: usize = segment.object_id.parse()?;
        let mut null = [0xffu8; 188];
        null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        let mut bytes = self.object.clone();
        for _ in 0..i {
            bytes.extend_from_slice(&null);
        }
        Ok(bytes)
    }
}

/// A player of `source` that follows live, its outputs into appsinks that keep
/// one buffer. Dropping the guard shuts the player down.
fn follow(block: &str, source: Growing) -> (gst::Pipeline, player::PlayerGuard) {
    let flow_id = Uuid::new_v4();
    let pipeline = gst::Pipeline::new();
    let output = |max_bytes| {
        let appsrc = live_bridge_appsrc(max_bytes)
            .leaky_type(gst_app::AppLeakyType::Upstream)
            .build();
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(1)
            .drop(true)
            .build();
        pipeline.add(&appsrc).unwrap();
        pipeline.add(&sink).unwrap();
        appsrc.link(&sink).unwrap();
        appsrc
    };
    let video = output(APPSRC_MAX_BYTES_VIDEO);
    let audio = output(APPSRC_MAX_BYTES_AUDIO);
    let player = player::ReplayPlayer::new(
        block,
        Arc::new(source),
        timeline::get_or_create(flow_id, "g"),
        &video,
        DEFAULT_DECODED_AHEAD_S,
        NetworkBuffer::DEFAULT_READ_AHEAD_S,
        player::Output {
            config: timeline::PlayerConfig {
                start_mode: timeline::StartMode::Live,
                flow_id: Some(flow_id),
                ..Default::default()
            },
            ..Default::default()
        },
        PipelineThreads::block(SessionThreadConfig::new(), block),
    );
    player.attach_audio(&audio);
    pipeline.set_state(gst::State::Playing).unwrap();
    player.start();
    (pipeline, player::PlayerGuard(player))
}

/// Follow two growing sources with nothing played, and report how often their
/// segments are decoded.
fn measure_following() {
    gst::init().unwrap();
    let tracks = [(2, 440, 0.5), (2, 610, 0.5), (2, 780, 0.5), (2, 950, 0.5)];
    let Some(object) = av_tracks_on("mpegtsmux", &tracks, false) else {
        skip_for_missing_elements("the AAC elements");
        return;
    };
    let blocks = ["pipeline_cost_live_a", "pipeline_cost_live_b"];
    let began = Instant::now();
    let players: Vec<_> = blocks
        .iter()
        .map(|block| {
            let source = Growing {
                began,
                object: object.clone(),
            };
            follow(block, source)
        })
        .collect();
    while !blocks.iter().all(|b| started::of(b).audio_decode > 0) {
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "a player decoded nothing"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // Past the backlog the players started on.
    std::thread::sleep(Duration::from_secs(3));
    let before: Vec<Counts> = blocks.iter().map(|b| started::of(b)).collect();
    let demuxed_before: Vec<usize> = blocks
        .iter()
        .map(|b| started::objects_of(b).len())
        .collect();
    let cpu_before = process_cpu();
    let window = Instant::now();
    std::thread::sleep(FOLLOWED);
    let seconds = window.elapsed().as_secs_f64();
    let cpu = process_cpu().saturating_sub(cpu_before);
    let after: Vec<Counts> = blocks.iter().map(|b| started::of(b)).collect();

    for (i, (block, (b, a))) in blocks.iter().zip(before.iter().zip(&after)).enumerate() {
        let video = a.video_demux - b.video_demux;
        writeln!(
            std::io::stderr(),
            "{REPORT} {block} following live, 1 s segments, {seconds:.1} s: {video} video \
             demuxes ({:.2} a second), {} audio demuxes, {} audio decodes",
            video as f64 / seconds,
            a.audio_demux - b.audio_demux,
            a.audio_decode - b.audio_decode
        )
        .unwrap();
        // Or it did not follow, and the check below says nothing.
        assert!(
            video as u64 >= FOLLOWED.as_secs() / 2,
            "{block} did not follow live: {video} segments in {seconds:.1} s"
        );
        // At most two short-lived pipelines per segment with sound (#1976):
        // one demux of video and audio, one audio decode. One more for a
        // segment half done at an end of the window.
        let started = video + (a.audio_demux - b.audio_demux) + (a.audio_decode - b.audio_decode);
        assert!(
            started <= 2 * video + 1,
            "{block}: {started} short-lived pipelines for {video} segments"
        );
        // The sizes tell the segments apart: none demuxed while following may
        // have been demuxed before, then or earlier.
        let sizes = started::objects_of(block);
        for size in &sizes[demuxed_before[i]..] {
            let times = sizes.iter().filter(|s| *s == size).count();
            assert_eq!(
                times, 1,
                "{block}: the segment of {size} bytes was demuxed {times} times"
            );
        }
    }
    writeln!(
        std::io::stderr(),
        "{REPORT} process CPU {} ms for both players in those {seconds:.1} s",
        cpu.as_millis()
    )
    .unwrap();
    for (pipeline, guard) in players {
        drop(guard);
        pipeline.set_state(gst::State::Null).unwrap();
    }
}

/// A player that follows a growing source with nothing played demuxes each
/// segment once, and starts at most two short-lived pipelines for it (#1976).
#[test]
#[serial_test::serial(replay_real_time)]
fn a_following_player_decodes_each_new_segment_once() {
    in_own_process(
        "a_following_player_decodes_each_new_segment_once",
        measure_following,
    );
}
