//! Recorder helpers shared by `recorder_test` and `recorder_stall_test`: a
//! recorder built through the real `RecorderBuilder`, the sources that feed it,
//! and the files it wrote.
//!
//! Include it as `#[path = "common/recorder.rs"] pub mod recorder;` next to
//! `pub mod common;`. The `pub` is what keeps the helpers a given test binary
//! does not call from being reported as dead code.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use strom::blocks::builtin::recorder::RecorderBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

/// Elements these tests need beyond core GStreamer. Missing on a bare CI image.
/// The per-container muxers and demuxers of `unfed_track` are checked there.
pub const REQUIRED: &[&str] = &[
    "splitmuxsink",
    "multifilesink",
    "mp4mux",
    "mpegtsmux",
    "tsdemux",
    "x264enc",
    "h264parse",
    "avenc_aac",
    "aacparse",
    "videotestsrc",
    "audiotestsrc",
    "audioconvert",
    "audioresample",
    "appsrc",
    "identity",
    "queue",
    "filesrc",
    "fakesink",
];

pub fn plugins_available() -> bool {
    crate::common::plugins_available(REQUIRED)
}

/// A recorder block built through the real builder and added to a pipeline.
pub struct Recorder {
    instance_id: String,
    /// Holds the element-setup hooks; see [`Recorder::run_setups`].
    ctx: BlockBuildContext,
    elements: HashMap<String, gst::Element>,
}

impl Recorder {
    /// The block element with the internal id `name`, e.g. `video_input_0`.
    pub fn input(&self, name: &str) -> gst::Element {
        self.elements
            .get(&format!("{}:{}", self.instance_id, name))
            .cloned()
            .unwrap_or_else(|| panic!("recorder {} exposes no {}", self.instance_id, name))
    }

    /// Run the element-setup hooks, as the pipeline manager does after linking
    /// and before PLAYING. They decide which tracks are connected and get a
    /// `splitmuxsink` pad, so they must run after the inputs are linked.
    pub fn run_setups(&self) {
        crate::common::block::run_setups(&self.ctx);
    }

    /// Run the block's stop drains, as a flow stop does while the pipeline is
    /// still PLAYING.
    pub fn run_stop_drains(&self) {
        for drain in self.ctx.take_stop_drains() {
            drain();
        }
    }
}

/// Build a recorder named `instance_id` that writes to `<media_root>/recordings`
/// with its instance id as filename prefix (unless `props` names one), add it
/// to `pipeline`, and make the
/// links it declares, as the pipeline manager would. `props` is the rest of
/// its configuration.
pub fn add_recorder(
    pipeline: &gst::Pipeline,
    instance_id: &str,
    media_root: &Path,
    props: &[(&str, PropertyValue)],
) -> Recorder {
    let mut properties: HashMap<String, PropertyValue> = props
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    properties.insert(
        "output_dir".to_string(),
        PropertyValue::String("recordings".into()),
    );
    properties
        .entry("filename_prefix".to_string())
        .or_insert_with(|| PropertyValue::String(instance_id.to_string()));
    properties.insert(
        "_media_path".to_string(),
        PropertyValue::String(media_root.to_string_lossy().to_string()),
    );

    let ctx = crate::common::block::context();
    let built = RecorderBuilder
        .build(instance_id, &properties, &ctx)
        .expect("recorder block builds");
    let elements = crate::common::block::install(pipeline, &built);

    Recorder {
        instance_id: instance_id.to_string(),
        ctx,
        elements,
    }
}

/// An mp4 recorder with `num_video` video and `num_audio` audio tracks.
pub fn add_mp4_recorder(
    pipeline: &gst::Pipeline,
    instance_id: &str,
    media_root: &Path,
    num_video: u64,
    num_audio: u64,
) -> Recorder {
    add_recorder(
        pipeline,
        instance_id,
        media_root,
        &[
            ("container", PropertyValue::String("mp4".into())),
            ("num_video_tracks", PropertyValue::UInt(num_video)),
            ("num_audio_tracks", PropertyValue::UInt(num_audio)),
        ],
    )
}

/// 320x240@30 H.264 with a keyframe every 10 frames, added to `pipeline`.
/// Returns the encoder, for the caller to link on. `num_buffers` of -1 runs
/// until the pipeline stops.
pub fn video_source(pipeline: &gst::Pipeline, num_buffers: i32, live: bool) -> gst::Element {
    let src = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", num_buffers)
        .property("is-live", live)
        .build()
        .expect("videotestsrc");
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", 320i32)
                .field("height", 240i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()
        .expect("capsfilter");
    let enc = gst::ElementFactory::make("x264enc")
        .property("key-int-max", 10u32)
        .property_from_str("tune", "zerolatency")
        .build()
        .expect("x264enc");

    pipeline.add_many([&src, &caps, &enc]).unwrap();
    gst::Element::link_many([&src, &caps, &enc]).unwrap();
    enc
}

/// AAC from `audiotestsrc`, added to `pipeline`. Returns the encoder, for the
/// caller to link on. `num_buffers` of -1 runs until the pipeline stops.
pub fn audio_source(pipeline: &gst::Pipeline, num_buffers: i32, live: bool) -> gst::Element {
    aac_source(pipeline, num_buffers, live, None)
}

/// [`audio_source`] at 48 kHz, for a test that bounds audio timing. Unpinned,
/// `audiotestsrc` fixates to 44.1 kHz, which the buffer counts that callers of
/// [`audio_source`] pass are written for.
pub fn audio_source_48k(pipeline: &gst::Pipeline, num_buffers: i32, live: bool) -> gst::Element {
    aac_source(pipeline, num_buffers, live, Some(48_000))
}

fn aac_source(
    pipeline: &gst::Pipeline,
    num_buffers: i32,
    live: bool,
    rate: Option<i32>,
) -> gst::Element {
    let src = gst::ElementFactory::make("audiotestsrc")
        .property("num-buffers", num_buffers)
        .property("is-live", live)
        .build()
        .expect("audiotestsrc");
    let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
    let resample = gst::ElementFactory::make("audioresample").build().unwrap();
    let enc = gst::ElementFactory::make("avenc_aac")
        .build()
        .expect("avenc_aac");

    pipeline.add_many([&src, &conv, &resample, &enc]).unwrap();
    match rate {
        Some(rate) => {
            let caps = gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("audio/x-raw")
                        .field("rate", rate)
                        .build(),
                )
                .build()
                .expect("capsfilter");
            pipeline.add(&caps).unwrap();
            gst::Element::link_many([&src, &caps, &conv]).unwrap();
        }
        None => src.link(&conv).unwrap(),
    }
    gst::Element::link_many([&conv, &resample, &enc]).unwrap();
    enc
}

/// The files under `<media_root>/recordings` whose name starts with `prefix`,
/// sorted.
pub fn recordings(media_root: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(media_root.join("recordings"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(prefix))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

pub fn total_bytes(files: &[PathBuf]) -> u64 {
    files
        .iter()
        .filter_map(|p| p.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// MPEG-TS of 320x240@30 H.264 with B-frames, ending after `num_buffers`
/// frames, added to `pipeline`. Returns the muxer, for the caller to link on.
pub fn b_frame_ts_source(
    pipeline: &gst::Pipeline,
    num_buffers: i32,
    pattern: &str,
) -> gst::Element {
    let src = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", num_buffers)
        .property_from_str("pattern", pattern)
        .build()
        .expect("videotestsrc");
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", 320i32)
                .field("height", 240i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()
        .expect("capsfilter");
    let enc = gst::ElementFactory::make("x264enc")
        .property("bframes", 2u32)
        .property("b-adapt", false)
        .property("key-int-max", 30u32)
        .property("bitrate", 8000u32)
        .property_from_str("speed-preset", "veryfast")
        .build()
        .expect("x264enc");
    let parse = gst::ElementFactory::make("h264parse")
        .build()
        .expect("h264parse");
    let mux = gst::ElementFactory::make("mpegtsmux")
        .build()
        .expect("mpegtsmux");
    pipeline
        .add_many([&src, &caps, &enc, &parse, &mux])
        .unwrap();
    gst::Element::link_many([&src, &caps, &enc, &parse, &mux]).unwrap();
    mux
}

/// Run `pipeline`, whose sources end by themselves, to PLAYING and then EOS,
/// and set it to NULL.
pub fn play_to_eos(pipeline: &gst::Pipeline) {
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    let (result, current, _) = pipeline.state(gst::ClockTime::from_seconds(15));
    let bus = pipeline.bus().unwrap();
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(60),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    pipeline.set_state(gst::State::Null).unwrap();
    result.expect("pipeline state readable");
    assert_eq!(current, gst::State::Playing);
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => {}
        Some(gst::MessageView::Error(err)) => {
            panic!("pipeline error: {} ({:?})", err.error(), err.debug())
        }
        _ => panic!("pipeline never reached EOS"),
    }
}

/// Frames for a recording that `break_ts_midway` breaks: 3 s, a few MB of snow.
pub const BROKEN_TS_FRAMES: i32 = 90;

/// What `break_ts_midway` saw and let through.
#[derive(Default)]
pub struct Fed {
    /// Every byte passed on, in order.
    bytes: Vec<u8>,
    /// Bytes offered so far, the dropped ones included.
    offered: usize,
    dropped: usize,
    resumed: bool,
}

/// Link an `identity` behind `mux` that breaks the TS partway: it drops the
/// buffers that start in the 64 KiB after the first 512 KiB, and flags the next
/// one DISCONT. Returns the identity, for the caller to link on, and what it
/// passed.
pub fn break_ts_midway(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
) -> (gst::Element, Arc<Mutex<Fed>>) {
    const BREAK: std::ops::Range<usize> = 512 * 1024..576 * 1024;
    let identity = gst::ElementFactory::make("identity")
        .build()
        .expect("identity");
    pipeline.add(&identity).unwrap();
    mux.link(&identity).unwrap();
    let fed: Arc<Mutex<Fed>> = Arc::default();
    let probe_fed = Arc::clone(&fed);
    identity
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            let Some(buffer) = info.buffer_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            let mut fed = probe_fed.lock().unwrap();
            let at = fed.offered;
            fed.offered += buffer.size();
            if BREAK.contains(&at) {
                fed.dropped += 1;
                return gst::PadProbeReturn::Drop;
            }
            if fed.dropped > 0 && !fed.resumed {
                buffer.make_mut().set_flags(gst::BufferFlags::DISCONT);
                fed.resumed = true;
            }
            let map = buffer.map_readable().expect("readable TS buffer");
            fed.bytes.extend_from_slice(&map);
            gst::PadProbeReturn::Ok
        });
    (identity, fed)
}

/// `files` is one `.ts` file, numbered, holding exactly the bytes of a broken
/// recording of `BROKEN_TS_FRAMES` frames, and it demuxes from start to end.
pub fn assert_one_whole_ts_file(files: &[PathBuf], fed: &Mutex<Fed>) {
    let fed = fed.lock().unwrap();
    assert!(fed.dropped > 0 && fed.resumed, "the input was never broken");
    assert_eq!(
        files.len(),
        1,
        "expected one file, got {}, first: {:?}",
        files.len(),
        &files[..files.len().min(3)]
    );
    let name = files[0].file_name().unwrap().to_string_lossy();
    assert!(name.ends_with("_00000.ts"), "unnumbered file name {name}");
    let written = std::fs::read(&files[0]).expect("read the recording");
    assert_eq!(written.len(), fed.bytes.len());
    assert!(written == fed.bytes, "the file differs from the input");
    let pts = ts_video_pts(&files[0]);
    let (Some(first), Some(last)) = (pts.first(), pts.last()) else {
        panic!("{name} has no video");
    };
    assert!(
        *last - *first >= gst::ClockTime::from_mseconds(2500),
        "{name} covers only {}",
        *last - *first
    );
}

/// The PTS of every video sample in the MPEG-TS file at `path`, sorted.
fn ts_video_pts(path: &Path) -> Vec<gst::ClockTime> {
    let pipeline = gst::parse::launch(
        "filesrc name=src ! tsdemux ! video/x-h264 ! fakesink name=s sync=false async=false",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    // `location` as a property, not in the launch string: the parser reads a
    // Windows path's backslashes as escapes.
    pipeline
        .by_name("src")
        .unwrap()
        .set_property("location", path.to_str().unwrap());
    let pts: Arc<Mutex<Vec<gst::ClockTime>>> = Arc::default();
    let sink_pts = Arc::clone(&pts);
    pipeline
        .by_name("s")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            if let Some(gst::PadProbeData::Buffer(b)) = info.data.as_ref() {
                if let Some(t) = b.pts() {
                    sink_pts.lock().unwrap().push(t);
                }
            }
            gst::PadProbeReturn::Ok
        });
    pipeline.set_state(gst::State::Playing).unwrap();
    let bus = pipeline.bus().unwrap();
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(10),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    pipeline.set_state(gst::State::Null).unwrap();
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => {}
        Some(gst::MessageView::Error(err)) => {
            panic!("{} does not demux: {}", path.display(), err.error())
        }
        _ => panic!("{} was not demuxed to EOS", path.display()),
    }
    let mut pts = pts.lock().unwrap().clone();
    pts.sort();
    pts
}

/// `files` were split at `limit` bytes: several files, none above the limit, and
/// all but the last filled past half of it, so not one file per buffer.
pub fn assert_split_by_size(files: &[PathBuf], limit: u64) {
    let sizes: Vec<u64> = files
        .iter()
        .map(|f| f.metadata().expect("file metadata").len())
        .collect();
    assert!(sizes.len() >= 3, "expected several files, got {sizes:?}");
    assert!(
        sizes.iter().all(|&s| s > 0 && s <= limit),
        "a file is empty or above {limit} bytes: {sizes:?}"
    );
    assert!(
        sizes[..sizes.len() - 1].iter().all(|&s| s > limit / 2),
        "a file was closed well short of {limit} bytes: {sizes:?}"
    );
}

/// `files` hold 13 s of video split every 4 s: four files, each but the last
/// covering about 4 s of stream time.
pub fn assert_split_every_four_seconds(files: &[PathBuf]) {
    assert_eq!(files.len(), 4, "{files:?}");
    let frame = gst::ClockTime::SECOND / 30;
    for (i, file) in files.iter().enumerate() {
        let pts = ts_video_pts(file);
        let (Some(first), Some(last)) = (pts.first(), pts.last()) else {
            panic!("{} has no video", file.display());
        };
        let span = *last - *first + frame;
        if i + 1 < files.len() {
            assert!(
                span >= gst::ClockTime::from_mseconds(3500)
                    && span <= gst::ClockTime::from_mseconds(4500),
                "{} covers {span}",
                file.display()
            );
        }
    }
}
