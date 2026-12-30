//! A recorded video track that changes codec is refused with a message, and
//! the source that feeds it keeps running (#931).
//!
//! The recorder links the parser for the codec the track was opened with, so a
//! track that comes back as another codec (H.264 to H.265, a passthrough WHIP
//! seat that rejoins) cannot go on into the same file. Before the fix the old
//! parser refused the new codec in the ACCEPT_CAPS query, before any caps event
//! reached the recorder, and the source behind a `tee` stopped with
//! `not-negotiated`. A refusal that follows `docs/BLOCK_GUIDELINES.md` is an
//! element error from the track's input that names the track, what arrived and
//! what the track was opened with, while the source and the other tracks go on.
//!
//! Each test builds the real block (Recorder or Live Recorder, mp4, one video
//! and one audio track) and feeds its video input from an `input-selector` that
//! switches from `x264enc` to another encoder while recording, through a `tee`
//! with a counting `appsink` on the other leg, as a source with several
//! consumers is wired. Audio goes through its own `tee` the same way.
//!
//! After a refusal the flow is stopped and the mp4 read back: buffers reaching
//! the track queues do not show that the muxer still writes them. The Recorder's
//! same-codec case reads its file back too, as a control on that read-back.
//!
//! A refusal must not end the flow either: a pipeline EOS from the block's only
//! sink is reported as `PipelineEos`. Both blocks posted one when they ended
//! their only track, and the two video-only cases guard that. The silent-audio
//! case covers the release of the silent track after the refusal (#2044). All
//! three record video only (or with an audio input that never carries
//! anything), and have no other sink: an `appsink` that never ends would hide a
//! pipeline EOS.
//!
//! The tests need `x264enc` (gst-plugins-ugly) and `x265enc` (gst-plugins-bad).
//! They fail when an element is missing instead of skipping, so a CI image that
//! lacks one cannot let them go quiet.

use crate::common::bounded::run_bounded;
use crate::recorder::{self, add_mp4_recorder, audio_source};

use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom::blocks::builtin::live_recorder::{LiveRecorderBuilder, NO_DATA_TIMEOUT};
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

/// Fewest buffers a leg must receive in `WINDOW`: a third of what a 30 fps
/// source delivers, so only a stopped leg falls short.
const MIN_IN_WINDOW: u64 = 20;

/// How long the legs are watched after the switch.
const WINDOW: Duration = Duration::from_secs(2);

/// Video buffers recorded before the switch: 4 s at 30 fps, several of the Live
/// Recorder's fragments and two of the Recorder's `moov` updates, so that the
/// file holds media from before the switch whatever happens after it.
const BEFORE_SWITCH: u64 = 120;

/// How long a refused recording goes on after the switch before the stop. Well
/// above `Block::stop_slack`, so audio that ended at the switch cannot pass.
const AFTER_SWITCH: Duration = Duration::from_secs(6);

/// How long a test waits for something that must happen.
const DEADLINE: Duration = Duration::from_secs(30);

/// How many times the video-only Recorder case runs, each on a new pipeline.
const LONE_TRACK_ROUNDS: u32 = 5;

/// What these tests need beyond `recorder::REQUIRED`.
const EXTRA_REQUIRED: &[&str] = &[
    "x265enc",
    "h265parse",
    "input-selector",
    "tee",
    "appsink",
    "capsfilter",
    "isofmp4mux",
    "qtdemux",
];

/// What feeds the block besides its video.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tracks {
    /// One video and one audio track, both carrying data.
    VideoAndAudio,
    /// One video track, the block's only one.
    VideoOnly,
    /// One video track, and a linked audio input that never carries anything.
    SilentAudio,
}

#[derive(Clone, Copy)]
enum Block {
    Recorder,
    LiveRecorder,
}

impl Block {
    /// How much audio before the stop may be missing from the file. The Live
    /// Recorder drains its muxer on a stop, so one fragment (1 s) is ample. The
    /// Recorder's mp4 is stopped without EOS and reads up to the last `moov`
    /// update, made every 2 s.
    fn stop_slack(self) -> Duration {
        match self {
            Block::Recorder => Duration::from_secs(3),
            Block::LiveRecorder => Duration::from_secs(1),
        }
    }
}

/// Sets the pipeline to NULL when the test ends, also when an assertion fails.
struct Running(gst::Pipeline);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

/// The block under test: its two inputs, and what to run before PLAYING.
struct Under {
    video_input: gst::Element,
    audio_input: Option<gst::Element>,
    setups: Box<dyn Fn()>,
    /// The block's stop drains. The Live Recorder registers none: its sink
    /// drains on the way down.
    stop_drains: Box<dyn Fn()>,
}

fn build_block(
    block: Block,
    pipeline: &gst::Pipeline,
    id: &str,
    media_root: &Path,
    num_audio: u64,
) -> Under {
    match block {
        Block::Recorder => {
            let rec = Rc::new(add_mp4_recorder(pipeline, id, media_root, 1, num_audio));
            let drained = Rc::clone(&rec);
            Under {
                video_input: rec.input("video_input_0"),
                audio_input: (num_audio > 0).then(|| rec.input("audio_input_0")),
                setups: Box::new(move || rec.run_setups()),
                stop_drains: Box::new(move || drained.run_stop_drains()),
            }
        }
        Block::LiveRecorder => {
            let ctx = crate::common::block::context();
            let properties: HashMap<String, PropertyValue> = [
                ("num_video_tracks", PropertyValue::UInt(1)),
                ("num_audio_tracks", PropertyValue::UInt(num_audio)),
                ("output_dir", PropertyValue::String("recordings".into())),
                ("filename_prefix", PropertyValue::String(id.to_string())),
                (
                    "_media_path",
                    PropertyValue::String(media_root.to_string_lossy().to_string()),
                ),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
            let built = LiveRecorderBuilder
                .build(id, &properties, &ctx)
                .expect("Live Recorder builds");
            let elements = crate::common::block::install(pipeline, &built);
            let input = |name: &str| {
                elements
                    .get(&format!("{id}:{name}"))
                    .unwrap_or_else(|| panic!("Live Recorder has no {name}"))
                    .clone()
            };
            Under {
                video_input: input("video_input_0"),
                audio_input: (num_audio > 0).then(|| input("audio_input_0")),
                setups: Box::new(move || crate::common::block::run_setups(&ctx)),
                stop_drains: Box::new(|| {}),
            }
        }
    }
}

/// A live test source at `width` x `height`, 30 fps, into `encoder`. Returns
/// the encoder.
fn encoded_video(pipeline: &gst::Pipeline, encoder: &str, width: i32, height: i32) -> gst::Element {
    let src = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .expect("videotestsrc");
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", width)
                .field("height", height)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()
        .expect("capsfilter");
    // `key-int-max` is a guint on x264enc and a gint on x265enc, so it is set
    // from a string, which either type parses.
    let enc = gst::ElementFactory::make(encoder)
        .property_from_str("key-int-max", "10")
        .property_from_str("tune", "zerolatency")
        .build()
        .unwrap_or_else(|_| panic!("{encoder}"));
    if encoder == "x265enc" {
        enc.set_property_from_str("speed-preset", "ultrafast");
    }
    pipeline.add_many([&src, &caps, &enc]).unwrap();
    gst::Element::link_many([&src, &caps, &enc]).unwrap();
    enc
}

/// `upstream` into a `tee` (`allow-not-linked`, as the flow builds it), with a
/// counting `appsink` on one leg. Returns the tee and the count.
fn counting_leg(
    pipeline: &gst::Pipeline,
    upstream: &gst::Element,
) -> (gst::Element, Arc<AtomicU64>) {
    let tee = gst::ElementFactory::make("tee")
        .property("allow-not-linked", true)
        .build()
        .expect("tee");
    let counter = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&counter);
    let appsink = gst_app::AppSink::builder().build();
    appsink.set_property("sync", false);
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let _ = sink.pull_sample();
                count.fetch_add(1, Ordering::Relaxed);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipeline
        .add_many([&tee, appsink.upcast_ref::<gst::Element>()])
        .unwrap();
    upstream.link(&tee).expect("link upstream to tee");
    tee.link(&appsink).expect("link tee to counting appsink");
    (tee, counter)
}

/// Count the buffers that reach the sink pad of `queue_name`, the track's own
/// queue behind its parser. A BUFFER probe in a test only: one atomic add.
fn count_at_queue(pipeline: &gst::Pipeline, queue_name: &str) -> Arc<AtomicU64> {
    let queue = pipeline
        .by_name(queue_name)
        .unwrap_or_else(|| panic!("no element {queue_name}"));
    let counter = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&counter);
    queue.static_pad("sink").expect("queue sink pad").add_probe(
        gst::PadProbeType::BUFFER,
        move |_pad, _info| {
            seen.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        },
    );
    counter
}

/// `upstream` into a `tee` with no leg of its own, counting the buffers the
/// source delivers into it. No sink is added. A BUFFER probe in a test only:
/// one atomic add.
fn counting_tee(
    pipeline: &gst::Pipeline,
    upstream: &gst::Element,
) -> (gst::Element, Arc<AtomicU64>) {
    let tee = gst::ElementFactory::make("tee")
        .property("allow-not-linked", true)
        .build()
        .expect("tee");
    pipeline.add(&tee).unwrap();
    upstream.link(&tee).expect("link upstream to tee");
    let counter = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&counter);
    tee.static_pad("sink").expect("tee sink pad").add_probe(
        gst::PadProbeType::BUFFER,
        move |_pad, _info| {
            count.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        },
    );
    (tee, counter)
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An error or EOS on the bus: the element that posted it, and its text.
struct BusError {
    src: String,
    text: String,
    /// The pipeline's EOS, which a flow reports as `PipelineEos`.
    eos: bool,
}

/// Move what is on the bus now into `errors`, waiting up to `wait` for more.
fn collect_errors(bus: &gst::Bus, errors: &mut Vec<BusError>, wait: Duration) {
    while let Some(msg) = bus.timed_pop_filtered(
        gst::ClockTime::from_mseconds(wait.as_millis() as u64),
        &[gst::MessageType::Error, gst::MessageType::Eos],
    ) {
        let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
        match msg.view() {
            gst::MessageView::Error(err) => errors.push(BusError {
                src,
                text: format!("{} ({:?})", err.error(), err.debug()),
                eos: false,
            }),
            gst::MessageView::Eos(_) => errors.push(BusError {
                src,
                text: "EOS".to_string(),
                eos: true,
            }),
            _ => {}
        }
    }
}

fn assert_no_eos(errors: &[BusError]) {
    assert!(
        !errors.iter().any(|e| e.eos),
        "the pipeline posted EOS after the refusal, which ends the flow as PipelineEos; bus: {}",
        describe(errors)
    );
}

fn describe(errors: &[BusError]) -> String {
    errors
        .iter()
        .map(|e| format!("{}: {}", e.src, e.text))
        .collect::<Vec<_>>()
        .join("; ")
}

/// What an mp4's own index says, for a failed read-back: per track the handler
/// type, the sample count and the start of the header, edit list and sample
/// table boxes. It tells a track the muxer never wrote from one that the demuxer
/// does not give out.
fn describe_index(data: &[u8], out: &mut String) {
    let be32 = |b: &[u8], at: usize| {
        b.get(at..at + 4)
            .map(|v| u32::from_be_bytes([v[0], v[1], v[2], v[3]]))
    };
    let mut pos = 0;
    while let (Some(size), Some(kind)) = (be32(data, pos), data.get(pos + 4..pos + 8)) {
        // 0 runs to the end; 1 (64-bit size) is only used for a large `mdat`.
        let end = match size {
            0 => data.len(),
            n => pos.saturating_add(n as usize).min(data.len()),
        };
        let Some(body) = data.get(pos + 8..end) else {
            return;
        };
        match kind {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" => describe_index(body, out),
            b"hdlr" => {
                if let Some(handler) = body.get(8..12) {
                    out.push_str(&format!(" hdlr={}", String::from_utf8_lossy(handler)));
                }
            }
            b"mvhd" | b"mdhd" | b"elst" | b"stts" | b"stsc" | b"stco" | b"co64" => {
                let name = String::from_utf8_lossy(kind);
                let head = &body[..body.len().min(48)];
                out.push_str(&format!(" {name}={head:?}"));
            }
            b"stsz" => {
                let head = &body[..body.len().min(32)];
                out.push_str(&format!(" samples={:?} stsz={head:?}", be32(body, 8)));
            }
            _ => {}
        }
        pos = end;
    }
}

/// Demux the one recording and return the video and audio PTS. Panics with what
/// the file's index says when the video, or the audio it should hold, gives no
/// sample.
fn read_back(
    media_root: &Path,
    id: &str,
    video_buffers: u64,
    with_audio: bool,
) -> (Vec<gst::ClockTime>, Vec<gst::ClockTime>) {
    let files = recorder::recordings(media_root, id);
    assert_eq!(files.len(), 1, "expected one recording: {files:?}");
    let samples = crate::live_recorder_test::demux(&files[0]);
    let video = samples.get("video/x-h264").cloned().unwrap_or_default();
    let audio = samples.get("audio/mpeg").cloned().unwrap_or_default();
    if video.is_empty() || (with_audio && audio.is_empty()) {
        let data = std::fs::read(&files[0]).expect("read the recording");
        let mut index = String::new();
        describe_index(&data, &mut index);
        let demuxed: Vec<(&String, usize)> = samples.iter().map(|(k, v)| (k, v.len())).collect();
        panic!(
            "the file lacks a track: {} video and {} audio samples; demuxed: {demuxed:?}; \
             {video_buffers} video buffers reached the track; index of {} bytes:{index}",
            video.len(),
            audio.len(),
            data.len()
        );
    }
    (video, audio)
}

/// The file holds the video that reached the track before the switch.
fn assert_video_holds(video: &[gst::ClockTime], video_buffers: u64) {
    // The count at the queue starts a few frames into the recording, so the
    // file holds at least as many; a few may still be inside the parser.
    assert!(
        video.len() as u64 + 5 >= video_buffers,
        "the file holds {} video frames, but {video_buffers} reached the track before the switch",
        video.len()
    );
}

/// Read the recording back: audio must go on to the stop, `since_switch` after
/// the codec change, and video must hold what was recorded before the change.
fn check_file(
    block: Block,
    media_root: &Path,
    id: &str,
    since_switch: Duration,
    video_buffers: u64,
) {
    let (video, audio) = read_back(media_root, id, video_buffers, true);
    let video_end = video.last().expect("video samples");
    let audio_end = audio.last().expect("audio samples");
    // The audio comes first: a muxer that stopped writing at the switch may also
    // lack the last video frames, and lost audio is what this guards.
    let audio_past_video = Duration::from_nanos(audio_end.saturating_sub(*video_end).nseconds());
    let least = since_switch.saturating_sub(block.stop_slack());
    assert!(
        audio_past_video >= least,
        "audio ends at {audio_end} and video at {video_end}: {audio_past_video:?} of audio after \
         the switch, but the flow was stopped {since_switch:?} after it"
    );
    assert_video_holds(&video, video_buffers);
}

/// Record H.264 from `x264enc`, switch the video to `second` (an encoder, a
/// width and a height) and check what the block does about it.
///
/// With `refused` the second encoder is `x265enc`: the track must be refused
/// with one error from its input, nothing else may stop, and the pipeline may
/// not post EOS. Without it the second encoder is `x264enc` at another
/// resolution: the same parser serves, so nothing may be refused and the track
/// must keep recording.
fn run(block: Block, tracks: Tracks, id: &str, second: (&str, i32, i32), refused: bool) {
    crate::common::require_elements(&[recorder::REQUIRED, EXTRA_REQUIRED].concat());
    let tmp = tempfile::tempdir().expect("tempdir");
    let pipeline = gst::Pipeline::new();
    let num_audio = u64::from(tracks != Tracks::VideoOnly);
    let under = build_block(block, &pipeline, id, tmp.path(), num_audio);

    let first_enc = encoded_video(&pipeline, "x264enc", 320, 240);
    let second_enc = encoded_video(&pipeline, second.0, second.1, second.2);
    let selector = gst::ElementFactory::make("input-selector")
        .property("sync-streams", false)
        .build()
        .expect("input-selector");
    pipeline.add(&selector).unwrap();
    let first_pad = selector.request_pad_simple("sink_%u").expect("sink pad");
    let second_pad = selector.request_pad_simple("sink_%u").expect("sink pad");
    first_enc
        .static_pad("src")
        .expect("encoder src")
        .link(&first_pad)
        .expect("link first encoder");
    second_enc
        .static_pad("src")
        .expect("encoder src")
        .link(&second_pad)
        .expect("link second encoder");
    selector.set_property("active-pad", &first_pad);

    let (video_tee, video_leg) = if tracks == Tracks::VideoAndAudio {
        counting_leg(&pipeline, &selector)
    } else {
        counting_tee(&pipeline, &selector)
    };
    video_tee
        .link(&under.video_input)
        .expect("link video tee to the block");
    match tracks {
        Tracks::VideoAndAudio => {
            let audio_enc = audio_source(&pipeline, -1, true);
            let (audio_tee, _audio_leg) = counting_leg(&pipeline, &audio_enc);
            audio_tee
                .link(under.audio_input.as_ref().expect("audio input"))
                .expect("link audio tee to the block");
        }
        Tracks::SilentAudio => {
            // Nothing is ever pushed into it.
            let silent = gst_app::AppSrc::builder()
                .is_live(true)
                .format(gst::Format::Time)
                .build();
            pipeline.add(&silent).unwrap();
            silent
                .link(under.audio_input.as_ref().expect("audio input"))
                .expect("link the silent source to the block");
        }
        Tracks::VideoOnly => {}
    }
    (under.setups)();
    if matches!(block, Block::LiveRecorder) {
        let mux = pipeline
            .by_name(&format!("{id}:mux"))
            .expect("Live Recorder muxer");
        crate::live_recorder_test::log_mux_intake(&mux, id);
    }

    let running = Running(pipeline.clone());
    let bus = pipeline.bus().expect("pipeline bus");
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");

    // A track's queue exists once its caps have been seen (the Live
    // Recorder's from the start). Wait until every track that carries anything
    // has data, so the recording is running when the codec changes.
    let with_audio = tracks == Tracks::VideoAndAudio;
    let video_queue = format!("{id}:video_0_queue");
    let audio_queue = format!("{id}:audio_0_queue");
    wait_until("the block to build its track queues", || {
        pipeline.by_name(&video_queue).is_some()
            && (!with_audio || pipeline.by_name(&audio_queue).is_some())
    });
    let video_branch = count_at_queue(&pipeline, &video_queue);
    let audio_branch = with_audio.then(|| count_at_queue(&pipeline, &audio_queue));
    let audio_count = || {
        audio_branch
            .as_ref()
            .map_or(0, |c| c.load(Ordering::Relaxed))
    };
    wait_until("the tracks to be recorded", || {
        video_branch.load(Ordering::Relaxed) >= BEFORE_SWITCH && (!with_audio || audio_count() >= 5)
    });

    let mut errors = Vec::new();
    collect_errors(&bus, &mut errors, Duration::from_millis(0));
    assert!(
        errors.is_empty(),
        "an error before the switch: {}",
        describe(&errors)
    );

    let video_before_switch = video_branch.load(Ordering::Relaxed);
    selector.set_property("active-pad", &second_pad);
    let switched = Instant::now();

    let input_name = format!("{id}:video_input_0");
    if refused {
        let deadline = Instant::now() + DEADLINE;
        while !errors.iter().any(|e| e.src == input_name) {
            assert!(
                Instant::now() < deadline,
                "the video input posted no error after the codec change; bus: {}",
                describe(&errors)
            );
            collect_errors(&bus, &mut errors, Duration::from_millis(100));
        }
    }

    // Let anything in flight in the video branch settle, then watch.
    std::thread::sleep(Duration::from_millis(300));
    let video_branch_settled = video_branch.load(Ordering::Relaxed);
    let video_leg_before = video_leg.load(Ordering::Relaxed);
    let audio_branch_before = audio_count();
    std::thread::sleep(WINDOW);
    collect_errors(&bus, &mut errors, Duration::from_millis(0));

    let video_leg_in = video_leg.load(Ordering::Relaxed) - video_leg_before;
    let audio_branch_in = audio_count() - audio_branch_before;
    let video_branch_in = video_branch.load(Ordering::Relaxed) - video_branch_settled;
    let bus_text = describe(&errors);

    assert!(
        video_leg_in >= MIN_IN_WINDOW,
        "the source's other leg received {video_leg_in} buffers in {WINDOW:?} after the switch; \
         the source should have kept running; bus: {bus_text}"
    );
    assert!(
        !with_audio || audio_branch_in >= MIN_IN_WINDOW,
        "the audio branch received {audio_branch_in} buffers in {WINDOW:?} after the switch; \
         bus: {bus_text}"
    );

    if refused {
        assert_no_eos(&errors);
        let from_input: Vec<&BusError> = errors.iter().filter(|e| e.src == input_name).collect();
        assert_eq!(
            from_input.len(),
            1,
            "expected exactly one error from {input_name}; bus: {bus_text}"
        );
        let text = &from_input[0].text;
        let track = match block {
            Block::Recorder => "video track 0",
            Block::LiveRecorder => "video 0",
        };
        for needle in [track, "video/x-h265", "video/x-h264"] {
            assert!(
                text.contains(needle),
                "the error does not name {needle}: {text}"
            );
        }
        let elsewhere: Vec<&BusError> = errors.iter().filter(|e| e.src != input_name).collect();
        assert!(
            elsewhere.is_empty(),
            "an element other than the video input posted an error (not-negotiated or \
             Internal data stream error would show here); bus: {bus_text}"
        );
        assert_eq!(
            video_branch_in, 0,
            "the video branch received {video_branch_in} buffers after the refusal"
        );

        // A silent track is given up on after NO_DATA_TIMEOUT, counted from the
        // first data of another track: watch past that as well.
        let watch = if tracks == Tracks::SilentAudio {
            NO_DATA_TIMEOUT + Duration::from_secs(3)
        } else {
            AFTER_SWITCH
        };
        std::thread::sleep(watch.saturating_sub(switched.elapsed()));
        collect_errors(&bus, &mut errors, Duration::from_millis(0));
        assert_no_eos(&errors);
        assert_eq!(errors.len(), 1, "bus: {}", describe(&errors));
        assert_eq!(
            pipeline.current_state(),
            gst::State::Playing,
            "the flow should still be running"
        );
        let since_switch = switched.elapsed();
        // Stop as a flow stop does: the blocks' stop drains, then NULL, with no
        // EOS from the sources.
        (under.stop_drains)();
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline stops");
        if with_audio {
            check_file(block, tmp.path(), id, since_switch, video_branch_settled);
        } else {
            let (video, _audio) = read_back(tmp.path(), id, video_branch_settled, false);
            assert_video_holds(&video, video_branch_settled);
        }
    } else {
        assert!(
            errors.is_empty(),
            "a second caps event with the same codec posted an error: {bus_text}"
        );
        assert!(
            video_branch_in >= MIN_IN_WINDOW,
            "the video branch received {video_branch_in} buffers in {WINDOW:?} after the \
             resolution change; the track should have kept recording"
        );
        // A control on the read-back the refused case relies on: the Recorder's
        // file, stopped the same way, gives both tracks.
        if matches!(block, Block::Recorder) {
            std::thread::sleep(AFTER_SWITCH.saturating_sub(switched.elapsed()));
            (under.stop_drains)();
            pipeline
                .set_state(gst::State::Null)
                .expect("pipeline stops");
            let (video, _audio) = read_back(tmp.path(), id, video_before_switch, true);
            assert_video_holds(&video, video_before_switch);
        }
    }
    drop(running);
}

#[test]
fn a_recorder_video_track_that_changes_codec_is_refused_and_the_source_runs() {
    run(
        Block::Recorder,
        Tracks::VideoAndAudio,
        "rec_codec",
        ("x265enc", 320, 240),
        true,
    );
}

/// The video track is the Recorder's only one, so ending it at the refusal would
/// end `splitmuxsink` and the pipeline. It is left open and the stop drain ends
/// it, which writes the video up to the switch into the file. Repeated, because
/// the Recorder without the fix did not post the EOS on every run.
#[test]
fn a_video_only_recorder_that_refuses_a_codec_change_does_not_end_the_flow() {
    for round in 0..LONE_TRACK_ROUNDS {
        run_bounded(move |progress| {
            progress.at(format!("video-only Recorder, round {round}"));
            run(
                Block::Recorder,
                Tracks::VideoOnly,
                &format!("rec_lone_{round}"),
                ("x265enc", 320, 240),
                true,
            );
        });
    }
}

#[test]
fn a_live_recorder_video_track_that_changes_codec_is_refused_and_the_source_runs() {
    // isofmp4mux panics in add_elst_info on the macOS runner (docs/UPSTREAM_NOTES.md,
    // Muxing; #1571, same family as #1334), so the Live Recorder cases are skipped
    // there. They still run on Linux; the Recorder cases (splitmuxsink) run on every
    // platform.
    if crate::common::skip_known_ci_failure(
        &["macos"],
        "isofmp4mux panics in add_elst_info with avenc_aac audio on the macOS runner, #1571",
    ) {
        return;
    }
    run(
        Block::LiveRecorder,
        Tracks::VideoAndAudio,
        "lrec_codec",
        ("x265enc", 320, 240),
        true,
    );
}

#[test]
fn a_recorder_video_track_that_keeps_its_codec_is_not_refused() {
    run(
        Block::Recorder,
        Tracks::VideoAndAudio,
        "rec_same",
        ("x264enc", 640, 480),
        false,
    );
}

#[test]
fn a_live_recorder_video_track_that_keeps_its_codec_is_not_refused() {
    // isofmp4mux panics in add_elst_info on the macOS runner (docs/UPSTREAM_NOTES.md,
    // Muxing; #1571, same family as #1334), so the Live Recorder cases are skipped
    // there. They still run on Linux; the Recorder cases (splitmuxsink) run on every
    // platform.
    if crate::common::skip_known_ci_failure(
        &["macos"],
        "isofmp4mux panics in add_elst_info with avenc_aac audio on the macOS runner, #1571",
    ) {
        return;
    }
    run(
        Block::LiveRecorder,
        Tracks::VideoAndAudio,
        "lrec_same",
        ("x264enc", 640, 480),
        false,
    );
}

#[test]
fn a_video_only_live_recorder_that_refuses_a_codec_change_does_not_end_the_flow() {
    // As above: isofmp4mux on the macOS runner, #1571.
    if crate::common::skip_known_ci_failure(
        &["macos"],
        "isofmp4mux panics in add_elst_info on the macOS runner, #1571",
    ) {
        return;
    }
    run(
        Block::LiveRecorder,
        Tracks::VideoOnly,
        "lrec_lone",
        ("x265enc", 320, 240),
        true,
    );
}

/// The audio track has a muxer pad but never carries anything. After the video
/// was refused, releasing it at `NO_DATA_TIMEOUT` would leave the muxer with only
/// the ended video, so it is kept and the flow runs on (#2044). Without the guard
/// the flow posted EOS on Windows while this passed on Linux; the unit test
/// `a_silent_track_is_kept_when_its_release_would_end_the_muxer` in the block's
/// `keepalive` module fails without it on every platform.
#[test]
fn a_live_recorder_that_refuses_video_while_audio_is_silent_does_not_end_the_flow() {
    // As above: isofmp4mux on the macOS runner, #1571.
    if crate::common::skip_known_ci_failure(
        &["macos"],
        "isofmp4mux panics in add_elst_info on the macOS runner, #1571",
    ) {
        return;
    }
    run(
        Block::LiveRecorder,
        Tracks::SilentAudio,
        "lrec_silent",
        ("x265enc", 320, 240),
        true,
    );
}
