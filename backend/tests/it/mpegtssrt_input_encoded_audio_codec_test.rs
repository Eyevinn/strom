//! The MPEG-TS/SRT Input's `encoded_audio_codec: "aac"` (#2033):
//! `audio_enc_out_k` is AAC-LC 48 kHz whatever the caller sends. A stream that
//! already is one passes byte for byte, any other is encoded.
//!
//! HE-AAC is stood in for by AAC-LC at 24 kHz, which is what the ADTS header of
//! implicit-SBR HE-AAC at 48 kHz says; CI is not known to have an HE-AAC
//! encoder. Where `fdkaacenc` exists, real HE-AAC is sent too.
//!
//! Also here: a caller that moves its stream to another PID, the sync of an
//! encoded AC-3 source, the block's shape with `as_arrived`, and the property
//! as `GET /api/blocks` lists it.
//!
//! Every pass runs under its own deadline and names its steps ([`Pass`]), so a
//! call that never returns fails the test and says where (#2182).

use crate::audioenc_delay_test::aac_encoder_available;
use crate::common;
use crate::common::bounded::{run_async_within, run_bounded, stage};
use crate::mpegtssrt_input_aac_to_tams_test::{
    add_tams_output, assert_no_error, caller_with_audio, median, queue, read_back, tee_after,
    Caller, FPS, RATE, REQUIRED, SECONDS, TOLERANCE_NS,
};
use crate::mpegtssrt_input_encoded_audio_test::Pass;
use crate::tams_output_offline_test::{runtime, start_gateway, x264_with_bframes};

use axum::{body::Body, http::Request};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::auth::AuthConfig;
use strom::blocks::builtin::audioenc::AudioEncBuilder;
use strom::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom::create_app_with_state_and_auth;
use strom::state::AppState;
use strom::storage::JsonFileStorage;
use strom_types::block::BlockListResponse;
use strom_types::block::PropertyType;
use strom_types::PropertyValue;
use tempfile::TempDir;
use tower::ServiceExt;

const AAC_ENCODERS: [&str; 4] = ["fdkaacenc", "avenc_aac", "voaacenc", "faac"];

/// What a caller sends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
    Aac(i32),
    /// HE-AAC at 48 kHz from `fdkaacenc`.
    HeAac,
    Ac3,
    Mp2,
}

/// The AAC encoder the caller uses: CI has `voaacenc` on Linux and `faac` on
/// macOS.
fn source_aac_encoder() -> Option<&'static str> {
    ["voaacenc", "faac"]
        .into_iter()
        .find(|e| gst::ElementFactory::find(e).is_some())
}

fn elements_missing() -> bool {
    common::init_static_plugins();
    let needed = [
        "srtsrc",
        "srtsink",
        "tsdemux",
        "mpegtsmux",
        "decodebin",
        "audiotestsrc",
        "audioresample",
        "aacparse",
        "ac3parse",
        "mpegaudioparse",
        "avenc_ac3",
        "avenc_mp2",
        "fakesink",
    ];
    let fallback = if cfg!(target_os = "macos") {
        "faac"
    } else {
        "voaacenc"
    };
    !common::plugins_available(&needed)
        || (source_aac_encoder().is_none() && !common::plugins_available(&[fallback]))
}

/// One buffer: its PTS and its bytes.
type Frame = (Option<gst::ClockTime>, Vec<u8>);

/// The buffers at a pad and their count, the caps it announced and its last
/// stream-id.
#[derive(Default)]
struct Seen {
    frames: Mutex<Vec<Frame>>,
    buffers: AtomicUsize,
    caps: Mutex<Vec<gst::Caps>>,
    stream_id: Mutex<String>,
    /// Each stream-id announced, with the number of buffers seen before it.
    starts: Mutex<Vec<(String, usize)>>,
}

impl Seen {
    fn buffers(&self) -> usize {
        self.buffers.load(Ordering::Relaxed)
    }

    fn frames(&self) -> Vec<Frame> {
        self.frames.lock().unwrap().clone()
    }

    /// The buffers seen before the stream of `pid` was first announced.
    fn buffers_before(&self, pid: usize) -> Option<usize> {
        let pid = format!("/{:08x}", pid);
        let starts = self.starts.lock().unwrap();
        starts
            .iter()
            .find(|(id, _)| id.contains(&pid))
            .map(|(_, before)| *before)
    }
}

fn bytes(frames: &[Frame]) -> Vec<u8> {
    frames.iter().flat_map(|(_, b)| b.iter().copied()).collect()
}

/// Where `needle` first is in `haystack`.
fn position(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Points inside the input on the way of a stream to `audio_enc_out_k`, by the
/// element whose sink pad is watched: what the demuxer gave the stream's tee
/// and what the encoded outputs were fed.
type Stages = Arc<Mutex<Vec<(String, Arc<Seen>)>>>;

const STAGES: [&str; 2] = ["tsin:audio_tee_", "tsin:audio_aac_tee_"];

/// Keep what passes `pad`. In the test only.
fn watch(pad: &gst::Pad) -> Arc<Seen> {
    let seen = Arc::new(Seen::default());
    let writer = seen.clone();
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            if let Some(buffer) = info.buffer() {
                let map = buffer.map_readable().unwrap();
                let frame = (buffer.pts(), map.to_vec());
                writer.frames.lock().unwrap().push(frame);
                writer.buffers.fetch_add(1, Ordering::Relaxed);
            }
            match info.event().map(|e| e.view()) {
                Some(gst::EventView::Caps(event)) => {
                    writer.caps.lock().unwrap().push(event.caps_owned());
                }
                Some(gst::EventView::StreamStart(start)) => {
                    let id = start.stream_id().to_string();
                    let before = writer.frames.lock().unwrap().len();
                    writer.starts.lock().unwrap().push((id.clone(), before));
                    *writer.stream_id.lock().unwrap() = id;
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
    seen
}

/// A running caller. Stopped when dropped.
struct Sender {
    pipeline: gst::Pipeline,
    /// Per audio stream, the frames it gave the muxer.
    sent: Vec<Arc<Seen>>,
    /// The pass it belongs to, for the stage of its stop.
    what: String,
}

impl Drop for Sender {
    fn drop(&mut self) {
        stage(format!("{}: stopping caller", self.what));
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn make(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory).build().unwrap()
}

/// A caller with one audio stream per source, on PIDs 0x41 upwards.
fn sender(pass: &Pass, port: u16, sources: &[Source]) -> Sender {
    sender_on(pass, port, 0x41, sources)
}

/// [`sender`] with its first stream on PID `first_pid`.
fn sender_on(pass: &Pass, port: u16, first_pid: usize, sources: &[Source]) -> Sender {
    pass.at("build caller");
    let mux = make("mpegtsmux");
    mux.set_property("alignment", 7i32);
    // Wait for every stream before the first stream list. A live muxer goes on
    // without a stream that is late and adds it in a second list, which
    // `faac` did on macOS: with `map_audio_by_pid` the output of that stream
    // then carries the first stream until the list arrives (#2033).
    mux.set_property("latency", 2 * gst::ClockTime::SECOND.nseconds());
    let sink = make("srtsink");
    sink.set_property(
        "uri",
        format!("srt://127.0.0.1:{port}?mode=caller&latency=20"),
    );
    sink.set_property("wait-for-connection", true);
    sink.set_property("sync", false);

    let pipeline = gst::Pipeline::new();
    pipeline.add_many([&mux, &sink]).unwrap();
    mux.link(&sink).unwrap();
    let sent = sources
        .iter()
        .enumerate()
        .map(|(k, source)| add_stream(&pipeline, &mux, first_pid + k, *source))
        .collect();
    pass.at("caller PLAYING");
    pipeline.set_state(gst::State::Playing).unwrap();
    let what = pass.what.clone();
    Sender {
        pipeline,
        sent,
        what,
    }
}

/// Encode `source` into `mux` on PID `pid`.
fn add_stream(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    pid: usize,
    source: Source,
) -> Arc<Seen> {
    let (rate, encoder, parser) = match source {
        Source::Aac(rate) => (rate, source_aac_encoder().unwrap(), "aacparse"),
        Source::HeAac => (48_000, "fdkaacenc", "aacparse"),
        Source::Ac3 => (48_000, "avenc_ac3", "ac3parse"),
        Source::Mp2 => (48_000, "avenc_mp2", "mpegaudioparse"),
    };
    let src = make("audiotestsrc");
    src.set_property("is-live", true);
    let raw = make("capsfilter");
    raw.set_property(
        "caps",
        gst::Caps::builder("audio/x-raw")
            .field("rate", rate)
            .field("channels", 2i32)
            .build(),
    );
    let convert = make("audioconvert");
    let encoder = make(encoder);
    // Any caps, unless the encoder has to be told what to make.
    let coded = make("capsfilter");
    if source == Source::HeAac {
        coded.set_property(
            "caps",
            gst::Caps::builder("audio/mpeg")
                .field("profile", "he-aac-v1")
                .field("stream-format", "adts")
                .build(),
        );
    }
    let parse = make(parser);
    let framed = make("capsfilter");
    if matches!(source, Source::Aac(_) | Source::HeAac) {
        framed.set_property(
            "caps",
            gst::Caps::builder("audio/mpeg")
                .field("stream-format", "adts")
                .build(),
        );
    }

    let chain = [&src, &raw, &convert, &encoder, &coded, &parse, &framed];
    pipeline.add_many(chain).unwrap();
    gst::Element::link_many(chain).unwrap();
    let mux_pad = format!("sink_{pid}");
    framed
        .link_pads(Some("src"), mux, Some(mux_pad.as_str()))
        .unwrap();
    watch(&framed.static_pad("src").unwrap())
}

/// The SRT input with `aac`, PLAYING.
struct Input {
    pipeline: gst::Pipeline,
    /// Per track, `audio_enc_out_k`. Empty if not connected.
    encoded: Vec<Arc<Seen>>,
    /// Per track, `audio_out_k`.
    decoded: Vec<Arc<Seen>>,
    stages: Stages,
    /// Pads the demuxer added. The callers send no video.
    pads_added: Arc<AtomicUsize>,
    /// The pass it belongs to, for the stage of its stop.
    what: String,
}

impl Drop for Input {
    fn drop(&mut self) {
        stage(format!("{}: stopping input", self.what));
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Input {
    fn start(pass: &Pass, port: u16, by_pid: bool, tracks: usize, connect_encoded: bool) -> Self {
        pass.at("build input");
        let properties = HashMap::from([
            (
                "srt_uri".to_string(),
                PropertyValue::String(format!("srt://127.0.0.1:{port}?mode=listener")),
            ),
            (
                "encoded_audio_outputs".to_string(),
                PropertyValue::Bool(true),
            ),
            (
                "encoded_audio_codec".to_string(),
                PropertyValue::String("aac".to_string()),
            ),
            ("keep_listening".to_string(), PropertyValue::Bool(true)),
            (
                "num_audio_tracks".to_string(),
                PropertyValue::UInt(tracks as u64),
            ),
            ("map_audio_by_pid".to_string(), PropertyValue::Bool(by_pid)),
        ]);
        let ctx = common::block::context();
        let built = MpegTsSrtInputBuilder
            .build("tsin", &properties, &ctx)
            .expect("MPEG-TS/SRT Input block builds");
        let pipeline = gst::Pipeline::new();
        let elements = common::block::install(&pipeline, &built);
        let sink_after = |name: &str| {
            let sink = make("fakesink");
            sink.set_property("sync", false);
            sink.set_property("async", false);
            pipeline.add(&sink).unwrap();
            elements[name].link(&sink).unwrap();
            watch(&sink.static_pad("sink").unwrap())
        };
        let decoded = (0..tracks)
            .map(|k| sink_after(&format!("tsin:audio_output_{k}")))
            .collect();
        let encoded = (0..tracks)
            .filter(|_| connect_encoded)
            .map(|k| sink_after(&format!("tsin:audio_enc_output_{k}")))
            .collect();
        // The stream elements are added with the demuxer's pads, and are
        // watched before anything is linked to them.
        let stages = Stages::default();
        let found = stages.clone();
        pipeline.connect_deep_element_added(move |_, _, element| {
            let name = element.name();
            if STAGES.iter().any(|prefix| name.starts_with(prefix)) {
                if let Some(sink) = element.static_pad("sink") {
                    found.lock().unwrap().push((name.to_string(), watch(&sink)));
                }
            }
        });
        let pads_added = Arc::new(AtomicUsize::new(0));
        let added = pads_added.clone();
        elements["tsin:decodebin"].connect_pad_added(move |_, _| {
            added.fetch_add(1, Ordering::Relaxed);
        });
        common::block::run_setups(&ctx);
        pass.report_on_timeout(&pipeline);
        pass.at("input PLAYING");
        pipeline.set_state(gst::State::Playing).unwrap();
        let what = pass.what.clone();
        Self {
            pipeline,
            encoded,
            decoded,
            stages,
            pads_added,
            what,
        }
    }

    fn encoders(&self) -> usize {
        self.pipeline
            .iterate_recurse()
            .into_iter()
            .flatten()
            .filter(|e| {
                e.factory()
                    .is_some_and(|f| AAC_ENCODERS.contains(&f.name().as_str()))
            })
            .count()
    }

    /// Wait until every connected output got `more` further buffers.
    fn assert_flow(&self, sender: &Sender, more: usize, what: &str) {
        let outputs: Vec<&Arc<Seen>> = self.encoded.iter().chain(&self.decoded).collect();
        let before: Vec<usize> = outputs.iter().map(|o| o.buffers()).collect();
        let flowing = || {
            outputs
                .iter()
                .zip(&before)
                .all(|(o, before)| o.buffers() >= before + more)
        };
        for _ in 0..100 {
            if flowing() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_no_error(&self.pipeline, "receiving");
        assert_no_error(&sender.pipeline, "sending");
        let counts: Vec<usize> = outputs.iter().map(|o| o.buffers()).collect();
        assert!(flowing(), "{what}: stopped at {counts:?}, from {before:?}");
    }

    /// Every format each `audio_enc_out_k` announced is AAC-LC 48 kHz.
    fn assert_aac_lc_48k(&self, what: &str) {
        assert!(!self.encoded.is_empty(), "{what}: nothing connected");
        for (k, output) in self.encoded.iter().enumerate() {
            let caps = output.caps.lock().unwrap().clone();
            assert!(!caps.is_empty(), "{what}, track {k}: no caps");
            for caps in caps {
                let s = caps.structure(0).unwrap();
                assert_eq!(s.name(), "audio/mpeg", "{what}: {caps:?}");
                assert_eq!(
                    s.get::<i32>("mpegversion").ok(),
                    Some(4),
                    "{what}: {caps:?}"
                );
                assert_eq!(s.get::<i32>("rate").ok(), Some(48_000), "{what}: {caps:?}");
                assert_eq!(
                    s.get::<&str>("profile").ok(),
                    Some("lc"),
                    "{what}: {caps:?}"
                );
            }
        }
    }

    /// `audio_enc_out_k` gave out the frames of the caller's stream `k`,
    /// byte for byte. If not, the error says at which point inside the input
    /// the stream stopped being a copy.
    ///
    /// The copy starts with the first frame the block received on that PID.
    /// In arrival order the demuxer may first announce a stream list without
    /// all the streams, and the stream then takes another output until the
    /// full list arrives. The frames from before that must be on that output.
    fn passed_through(
        &self,
        sender: &Sender,
        k: usize,
        by_pid: bool,
        what: &str,
    ) -> Result<(), String> {
        self.copy_of(sender, k, 0x41 + k, 0, !by_pid, what)
    }

    /// [`Self::passed_through`] for the caller's stream `k` on PID `pid`,
    /// looking at what came out after the first `skip` buffers. With
    /// `may_move`, the first frames received may be on another encoded output.
    /// No parser or encoder is on the way to the output.
    fn copy_of(
        &self,
        sender: &Sender,
        k: usize,
        pid: usize,
        skip: usize,
        may_move: bool,
        what: &str,
    ) -> Result<(), String> {
        let chain = self.upstream_of_encoded(k);
        assert!(
            chain.last().is_some_and(|f| f == "decodebin")
                && chain
                    .iter()
                    .all(|f| ["queue", "tee", "decodebin"].contains(&f.as_str())),
            "{what}: what feeds audio_enc_output_{k}: {chain:?}"
        );
        // What came out is read before what was sent: the caller keeps sending,
        // and read the other way round `out` can hold frames `sent` does not.
        // The stages are read downstream first for the same reason.
        let out_frames = self.encoded[k].frames().split_off(skip);
        let stages: Vec<(String, Vec<Frame>)> = {
            let pid = format!("/{:08x}", pid);
            let mut stages: Vec<(String, Arc<Seen>)> = self.stages.lock().unwrap().clone();
            stages.retain(|(_, seen)| seen.stream_id.lock().unwrap().contains(&pid));
            stages.sort_by_key(|(name, _)| STAGES.iter().rposition(|p| name.starts_with(p)));
            stages.reverse();
            stages
                .into_iter()
                .map(|(name, seen)| (name, seen.frames()))
                .collect()
        };
        let sent_frames = sender.sent[k].frames();
        let out = bytes(&out_frames);
        let sent = bytes(&sent_frames);
        // The oldest stream tee of the PID that was given anything.
        let first = stages
            .iter()
            .rev()
            .filter(|(name, _)| name.starts_with(STAGES[0]))
            .find_map(|(_, frames)| frames.first());
        let from_the_start = first.is_some_and(|(_, frame)| out.starts_with(frame));
        let at = position(&sent, &out);
        if from_the_start && at.is_some() {
            return Ok(());
        }
        // The frames received before the output's first, on another output.
        let moved = may_move
            && first
                .and_then(|(_, frame)| position(&sent, frame))
                .zip(at)
                .is_some_and(|(from, at)| {
                    from < at
                        && self.encoded.iter().enumerate().any(|(j, other)| {
                            j != k && position(&bytes(&other.frames()), &sent[from..at]).is_some()
                        })
                });
        if moved {
            return Ok(());
        }
        let mut report = format!(
            "{what}: {} bytes out are not the frames sent (from the first one received: \
             {from_the_start}); {} encoder(s); srtsrc {:?}",
            out.len(),
            self.encoders(),
            self.pipeline
                .by_name("tsin:srtsrc")
                .map(|e| e.property::<gst::Structure>("stats"))
        );
        report.push_str(&format!("\n  sent: {}", pts_jumps(&sent_frames)));
        // Upstream first: the first stage that differs is where it happened.
        for (name, frames) in stages.iter().rev() {
            report.push_str(&format!(
                "\n  into {name}: {}",
                difference(&sent_frames, frames)
            ));
        }
        report.push_str(&format!(
            "\n  out: {}",
            difference(&sent_frames, &out_frames)
        ));
        // Which stream the output carried, from which buffer on.
        report.push_str(&format!(
            "\n  out stream-ids, with the buffers before each: {:?}",
            self.encoded[k].starts.lock().unwrap()
        ));
        Err(report)
    }

    /// The factories from `audio_enc_output_k` up to the demuxer.
    fn upstream_of_encoded(&self, k: usize) -> Vec<String> {
        let mut element = self
            .pipeline
            .by_name(&format!("tsin:audio_enc_output_{k}"))
            .unwrap();
        let mut names = Vec::new();
        while let Some(parent) = element
            .static_pad("sink")
            .and_then(|pad| pad.peer())
            .and_then(|pad| pad.parent_element())
        {
            element = parent;
            let factory = element.factory().map(|f| f.name().to_string());
            let factory = factory.unwrap_or_default();
            let demuxer = factory == "decodebin";
            names.push(factory);
            if demuxer {
                break;
            }
        }
        names
    }
}

/// The buffers of `frames` and where their PTS step by other than about one
/// AAC frame at 48 kHz (21.3 ms). A dropped frame shows here however alike the
/// frames are.
fn pts_jumps(frames: &[Frame]) -> String {
    let jumps: Vec<String> = frames
        .windows(2)
        .enumerate()
        .filter_map(|(i, pair)| {
            let step = pair[1].0?.nseconds() as i64 - pair[0].0?.nseconds() as i64;
            (!(10_000_000..32_000_000).contains(&step))
                .then(|| format!("{} ms before buffer {}", step / 1_000_000, i + 1))
        })
        .take(8)
        .collect();
    format!("{} buffers, PTS jumps {jumps:?}", frames.len())
}

/// Where `got` stops being consecutive frames of `sent`. Of several equal sent
/// frames, the one that the most following frames agree with is meant.
fn difference(sent: &[Frame], got: &[Frame]) -> String {
    let agreeing = |i: usize, j: usize| {
        got[i..]
            .iter()
            .zip(&sent[j..])
            .take_while(|(a, b)| a.1 == b.1)
            .count()
    };
    let mut notes = Vec::new();
    let mut expected: Option<usize> = None;
    for (i, (_, frame)) in got.iter().enumerate() {
        if let Some(j) = expected.filter(|&j| sent.get(j).is_some_and(|s| &s.1 == frame)) {
            expected = Some(j + 1);
            continue;
        }
        let found = (0..sent.len())
            .filter(|&j| &sent[j].1 == frame)
            .max_by_key(|&j| (agreeing(i, j), std::cmp::Reverse(j)));
        match found {
            Some(j) => notes.push(format!(
                "buffer {i} is sent frame {j}, expected {expected:?}"
            )),
            None => notes.push(format!(
                "buffer {i} ({} bytes) is not a sent frame",
                frame.len()
            )),
        }
        expected = found.map(|j| j + 1);
        if notes.len() >= 8 {
            break;
        }
    }
    format!("{}; {notes:?}", pts_jumps(got))
}

#[test]
#[serial_test::serial(srt)]
fn every_source_comes_out_as_aac_lc_48k() {
    if elements_missing() {
        return;
    }
    let mut sources = vec![
        Source::Aac(48_000),
        Source::Ac3,
        Source::Mp2,
        Source::Aac(44_100),
        Source::Aac(24_000),
    ];
    if gst::ElementFactory::find("fdkaacenc").is_some() {
        sources.push(Source::HeAac);
        common::skip_notice(
            "#2033 HE-AAC: ran real HE-AAC (fdkaacenc) and the AAC-LC 24 kHz stand-in",
        );
    } else {
        common::skip_notice("#2033 HE-AAC: no fdkaacenc, so only the AAC-LC 24 kHz stand-in ran");
    }
    for by_pid in [false, true] {
        for &source in &sources {
            let what = format!("{source:?}, map_audio_by_pid={by_pid}");
            run_bounded(move |progress| {
                let pass = Pass::begin(progress, what.clone());
                let port = common::listener_port();
                let input = Input::start(&pass, port, by_pid, 1, true);
                let sender = sender(&pass, port, &[source]);
                pass.at("waiting for flow");
                input.assert_flow(&sender, 50, &what);
                pass.at("pass-through check");
                input.assert_aac_lc_48k(&what);
                if source == Source::Aac(48_000) {
                    assert_eq!(input.encoders(), 0, "{what}: it was to pass through");
                    if let Err(e) = input.passed_through(&sender, 0, by_pid, &what) {
                        panic!("{e}");
                    }
                } else {
                    assert_eq!(input.encoders(), 1, "{what}");
                }
                drop(sender);
                drop(input);
                pass.done();
            });
        }
    }
}

/// Two streams of different codecs on two outputs: output k carries stream k,
/// the AAC-LC 48 kHz one as it arrived, and only the other is encoded.
#[test]
#[serial_test::serial(srt)]
fn each_output_carries_its_own_stream() {
    if elements_missing() {
        return;
    }
    // A stream that did not pass through is reported after every case has run.
    let mut failures = Vec::new();
    // Several rounds: a failure here has been intermittent.
    for round in 0..3 {
        for by_pid in [false, true] {
            for sources in [
                [Source::Aac(48_000), Source::Ac3],
                [Source::Ac3, Source::Aac(48_000)],
            ] {
                let what = format!("{sources:?}, map_audio_by_pid={by_pid}, round {round}");
                failures.extend(run_bounded(move |progress| {
                    let pass = Pass::begin(progress, what.clone());
                    let mut failures = Vec::new();
                    let port = common::listener_port();
                    let input = Input::start(&pass, port, by_pid, 2, true);
                    let sender = sender(&pass, port, &sources);
                    pass.at("waiting for flow");
                    input.assert_flow(&sender, 50, &what);
                    pass.at("pass-through check");
                    input.assert_aac_lc_48k(&what);
                    for (k, source) in sources.into_iter().enumerate() {
                        let pid = format!("/{:08x}", 0x41 + k);
                        for output in [&input.encoded[k], &input.decoded[k]] {
                            let id = output.stream_id.lock().unwrap().clone();
                            assert!(id.contains(&pid), "{what}, track {k}: stream-id {id}");
                        }
                        if source == Source::Aac(48_000) {
                            if let Err(e) = input.passed_through(&sender, k, by_pid, &what) {
                                // At once too: a later assertion may panic first.
                                let _ = writeln!(std::io::stderr(), "{e}");
                                failures.push(e);
                            }
                        }
                    }
                    assert_eq!(input.encoders(), 1, "{what}");
                    drop(sender);
                    drop(input);
                    pass.done();
                    failures
                }));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[serial_test::serial(srt)]
fn a_stream_nobody_takes_is_not_encoded() {
    if elements_missing() {
        return;
    }
    for by_pid in [false, true] {
        run_bounded(move |progress| {
            let what = format!("decoded only, map_audio_by_pid={by_pid}");
            let pass = Pass::begin(progress, what);
            let port = common::listener_port();
            let input = Input::start(&pass, port, by_pid, 1, false);
            let sender = sender(&pass, port, &[Source::Ac3]);
            pass.at("waiting for flow");
            input.assert_flow(&sender, 50, "decoded only");
            pass.at("pass-through check");
            assert_eq!(input.encoders(), 0, "map_audio_by_pid={by_pid}");
            drop(sender);
            drop(input);
            pass.done();
        });
    }
}

#[test]
#[serial_test::serial(srt)]
fn both_outputs_survive_a_reconnect_with_another_codec() {
    if elements_missing() {
        return;
    }
    for by_pid in [false, true] {
        run_bounded(move |progress| {
            let pass = Pass::begin(progress, format!("reconnect, map_audio_by_pid={by_pid}"));
            let port = common::listener_port();
            let input = Input::start(&pass, port, by_pid, 1, true);
            let sources = [Source::Aac(48_000), Source::Ac3, Source::Aac(48_000)];
            for (n, source) in sources.into_iter().enumerate() {
                let what = format!("caller {n} ({source:?}), map_audio_by_pid={by_pid}");
                let caller_pass = Pass::begin(progress, what.clone());
                let sender = sender(&caller_pass, port, &[source]);
                caller_pass.at("waiting for flow");
                input.assert_flow(&sender, 50, &what);
                caller_pass.at("pass-through check");
                input.assert_aac_lc_48k(&what);
                drop(sender);
                // Let the listener notice the caller is gone before the next dials.
                std::thread::sleep(Duration::from_millis(700));
            }
            drop(input);
            pass.done();
        });
    }
}

/// A second caller moves the stream to another PID, so the demuxer replaces its
/// pad. Its sound passes through from the first frame the block receives.
#[test]
#[serial_test::serial(srt)]
fn a_program_change_keeps_the_pass_through_whole() {
    if elements_missing() {
        return;
    }
    for by_pid in [false, true] {
        let what = format!("program change, map_audio_by_pid={by_pid}");
        run_bounded(move |progress| {
            let pass = Pass::begin(progress, what.clone());
            let port = common::listener_port();
            let input = Input::start(&pass, port, by_pid, 1, true);
            let first = sender_on(&pass, port, 0x41, &[Source::Aac(48_000)]);
            pass.at("waiting for flow");
            input.assert_flow(&first, 50, &what);
            let first_sent = first.sent[0].clone();
            drop(first);
            // Let the listener notice the caller is gone before the next dials.
            std::thread::sleep(Duration::from_millis(700));
            let pads = input.pads_added.load(Ordering::Relaxed);
            let skip = input.encoded[0].buffers();

            let second = sender_on(&pass, port, 0x42, &[Source::Aac(48_000)]);
            pass.at("waiting for flow on the new PID");
            input.assert_flow(&second, 50, &what);
            pass.at("pass-through check");
            assert!(
                input.pads_added.load(Ordering::Relaxed) > pads,
                "{what}: the demuxer did not replace its pad, so nothing is shown"
            );
            input.assert_aac_lc_48k(&what);
            // The demuxer holds the first caller's last frame until the second's
            // data arrives, so it comes out ahead of the second's stream.
            let start = input.encoded[0]
                .buffers_before(0x42)
                .unwrap_or_else(|| panic!("{what}: the second stream was not announced"));
            assert!(start >= skip, "{what}: announced at {start} of {skip}");
            let held = bytes(&input.encoded[0].frames()[skip..start]);
            assert!(
                position(&bytes(&first_sent.frames()), &held).is_some(),
                "{what}: {} bytes ahead of the second stream are not the first caller's",
                held.len()
            );
            if let Err(e) = input.copy_of(&second, 0, 0x42, start, false, &what) {
                panic!("{e}");
            }
            drop(second);
            drop(input);
            pass.done();
        });
    }
}

/// An AC-3 caller recorded through TAMS Output: `audio_enc_out_k`, encoded by
/// the input, is no further from the picture than the decoded sound encoded by
/// the Audio Encoder block, so the input cancels its encoder's delay (#1701).
#[test]
#[serial_test::serial(srt)]
fn an_ac3_source_is_recorded_as_aac_in_sync() {
    common::init_static_plugins();
    let needed = ["decodebin", "audioresample", "avenc_ac3", "ac3parse"];
    if !common::plugins_available(REQUIRED)
        || !common::plugins_available(&needed)
        || !aac_encoder_available()
    {
        return;
    }
    for by_pid in [false, true] {
        run_bounded(move |progress| {
            let what = format!("AC-3 recording, map_audio_by_pid={by_pid}");
            let pass = Pass::begin(progress, what);
            record_ac3(&pass, by_pid);
            pass.done();
        });
    }
}

/// The pipelines of a recording, set to NULL when dropped, the receiver first.
struct Running(Vec<gst::Pipeline>, String);

impl Drop for Running {
    fn drop(&mut self) {
        for (i, pipeline) in self.0.iter().enumerate() {
            let step = if i == 0 { "input" } else { "caller" };
            stage(format!("{}: stopping {step}", self.1));
            let _ = pipeline.set_state(gst::State::Null);
        }
    }
}

/// The input's picture and both kinds of sound output, into two TAMS Outputs.
fn recording_receiver(
    port: u16,
    by_pid: bool,
    ctx: &BlockBuildContext,
    gateways: [&str; 2],
) -> gst::Pipeline {
    let pipeline = gst::Pipeline::new();
    let properties = HashMap::from([
        (
            "srt_uri".to_string(),
            PropertyValue::String(format!("srt://127.0.0.1:{port}?mode=listener")),
        ),
        (
            "encoded_audio_outputs".to_string(),
            PropertyValue::Bool(true),
        ),
        (
            "encoded_audio_codec".to_string(),
            PropertyValue::String("aac".to_string()),
        ),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(2)),
        ("map_audio_by_pid".to_string(), PropertyValue::Bool(by_pid)),
    ]);
    let built = MpegTsSrtInputBuilder
        .build("tsin", &properties, ctx)
        .expect("MPEG-TS/SRT Input block builds");
    let input = common::block::install(&pipeline, &built);

    let original = add_tams_output(&pipeline, ctx, "tams_original", gateways[0]);
    let encoded = add_tams_output(&pipeline, ctx, "tams_encoded", gateways[1]);

    let convert = make("videoconvert");
    let encoder = x264_with_bframes();
    pipeline.add_many([&convert, &encoder]).unwrap();
    gst::Element::link_many([&input["tsin:video_output"], &convert, &encoder]).unwrap();
    let video = tee_after(&pipeline, &encoder);
    for tams in [&original.0, &encoded.0] {
        let queue = queue(&pipeline);
        gst::Element::link_many([&video, &queue, tams]).unwrap();
    }

    for k in 0..2 {
        input[&format!("tsin:audio_enc_output_{k}")]
            .link(&original.1[k])
            .unwrap();
        let id = format!("aenc_{k}");
        let built = AudioEncBuilder
            .build(&id, &HashMap::new(), ctx)
            .expect("Audio Encoder block builds");
        let aenc = common::block::install(&pipeline, &built);
        input[&format!("tsin:audio_output_{k}")]
            .link(&aenc[&format!("{id}:audioconvert")])
            .unwrap();
        aenc[&format!("{id}:capsfilter")]
            .link(&encoded.1[k])
            .unwrap();
    }
    pipeline
}

/// Send for [`SECONDS`], in real time.
fn send(receiver: &gst::Pipeline, caller: &Caller) {
    let started = Instant::now();
    let mut sample = 0;
    for frame in 0..SECONDS * FPS {
        let due = Duration::from_nanos(frame * 1_000_000_000 / FPS);
        std::thread::sleep(due.saturating_sub(started.elapsed()));
        caller.push_frame(frame);
        while sample * FPS <= frame * RATE {
            caller.push_audio(sample);
            sample += 1024;
        }
        assert_no_error(receiver, "receiving");
        assert_no_error(&caller.pipeline, "sending");
    }
}

fn record_ac3(pass: &Pass, by_pid: bool) {
    let mut running = Running(Vec::new(), pass.what.clone());
    pass.at("start gateways");
    let runtime = runtime();
    let (original_gateway, _registered, original_segments, _recorded) =
        start_gateway(&runtime, Duration::ZERO);
    let (encoded_gateway, _registered, encoded_segments, _recorded) =
        start_gateway(&runtime, Duration::ZERO);

    pass.at("build input");
    let ctx = common::block::context();
    let port = common::listener_port();
    let gateways = [original_gateway.as_str(), encoded_gateway.as_str()];
    let receiver = recording_receiver(port, by_pid, &ctx, gateways);
    {
        let _guard = runtime.enter();
        common::block::run_setups(&ctx);
    }
    running.0.push(receiver.clone());
    pass.report_on_timeout(&receiver);
    pass.at("input PLAYING");
    receiver.set_state(gst::State::Playing).unwrap();
    // libavcodec's AC-3 encoder puts 256 samples in front.
    let delay_ns = 256 * 1_000_000_000 / RATE as i64;
    pass.at("build caller");
    let caller = caller_with_audio(port, "avenc_ac3", "ac3parse", delay_ns);
    running.0.push(caller.pipeline.clone());
    pass.at("caller PLAYING");
    caller.pipeline.set_state(gst::State::Playing).unwrap();

    pass.at("waiting for flow");
    send(&receiver, &caller);
    std::thread::sleep(Duration::from_millis(500));

    pass.at("stop drains");
    for drain in ctx.take_stop_drains() {
        drain();
    }
    pass.at("stopping input");
    receiver.set_state(gst::State::Null).unwrap();
    pass.at("stopping caller");
    caller.pipeline.set_state(gst::State::Null).unwrap();
    pass.at("disposing of the pipelines");
    // Dropping the pipeline lets each uploader flush its last segment.
    running.0.clear();
    drop(receiver);
    std::thread::sleep(Duration::from_secs(2));

    let original = original_segments.lock().unwrap().clone();
    let encoded = encoded_segments.lock().unwrap().clone();
    runtime.shutdown_background();
    pass.at("reading the segments back");
    let original = read_back("audio_enc_out", &original);
    let encoded = read_back("audio_out encoded again", &encoded);

    for track in 0..2 {
        let (original_offsets, encoded_offsets) =
            (&original.offsets[track], &encoded.offsets[track]);
        assert!(
            original_offsets.len() >= 4 && encoded_offsets.len() >= 4,
            "track {}: too few beeps measured",
            track + 1
        );
        let original = median(original_offsets).abs();
        let encoded = median(encoded_offsets).abs();
        let _ = writeln!(
            std::io::stderr(),
            "#2033 track {}, map_audio_by_pid={by_pid}: audio_enc_out {} ms from the picture, \
             encoded again {} ms",
            track + 1,
            original as f64 / 1e6,
            encoded as f64 / 1e6
        );
        assert!(
            original <= encoded + TOLERANCE_NS,
            "track {}: {original} ns from the picture, encoded again {encoded} ns",
            track + 1
        );
    }
}

/// The block's pads, elements (with factory) and links.
fn shape(properties: &HashMap<String, PropertyValue>) -> [Vec<String>; 3] {
    let ctx = common::block::context();
    let pads = MpegTsSrtInputBuilder
        .get_external_pads(properties)
        .expect("the block computes its pads");
    let pads = pads
        .outputs
        .iter()
        .map(|p| {
            format!(
                "{} {:?} {}:{}",
                p.name, p.media_type, p.internal_element_id, p.internal_pad_name
            )
        })
        .collect();
    let built = MpegTsSrtInputBuilder
        .build("tsin", properties, &ctx)
        .expect("MPEG-TS/SRT Input block builds");
    let elements = built
        .elements
        .iter()
        .map(|(id, element)| {
            let factory = element.factory().map(|f| f.name().to_string());
            format!("{id} {}", factory.unwrap_or_default())
        })
        .collect();
    let links = built
        .internal_links
        .iter()
        .map(|(from, to)| format!("{} {}", from.to_string_format(), to.to_string_format()))
        .collect();
    [pads, elements, links]
}

/// The shape `main` at 04d7a15a builds for these settings.
fn shape_on_main(decode: bool, tracks: usize, encoded: bool, by_pid: bool) -> [Vec<String>; 3] {
    let demux = if decode { "decodebin" } else { "tsdemux" };
    let encoded = encoded && decode;
    let mut pads = vec!["video_out Video video_output:src".to_string()];
    let mut elements = vec![
        "tsin:srtsrc srtsrc".to_string(),
        format!("tsin:{demux} {demux}"),
        "tsin:video_output identity".to_string(),
    ];
    let mut links = Vec::new();
    for k in 0..tracks {
        pads.push(format!("audio_out_{k} Audio audio_output_{k}:src"));
        let convert = [
            format!("tsin:audioconvert_out_{k} audioconvert"),
            format!("tsin:audioresample_out_{k} audioresample"),
        ];
        let convert_link = format!("tsin:audioconvert_out_{k}:src tsin:audioresample_out_{k}:sink");
        let output_link = format!("tsin:audioresample_out_{k}:src tsin:audio_output_{k}:sink");
        if !encoded {
            if by_pid && decode {
                elements.extend(convert);
                links.push(output_link);
                links.push(convert_link);
            }
            elements.push(format!("tsin:audio_output_{k} identity"));
            continue;
        }
        if by_pid {
            elements.push(format!("tsin:audio_enc_output_{k} queue"));
        } else {
            elements.extend([
                format!("tsin:audio_enc_tee_{k} tee"),
                format!("tsin:audio_enc_output_{k} queue"),
                format!("tsin:audio_decodebin_{k} decodebin"),
            ]);
            links.push(format!(
                "tsin:audio_enc_tee_{k}:src_0 tsin:audio_enc_output_{k}:sink"
            ));
            links.push(format!(
                "tsin:audio_enc_tee_{k}:src_1 tsin:audio_decodebin_{k}:sink"
            ));
        }
        elements.extend(convert);
        elements.push(format!("tsin:audio_output_{k} queue"));
        links.push(convert_link);
        links.push(output_link);
    }
    if encoded {
        for k in 0..tracks {
            pads.push(format!("audio_enc_out_{k} Audio audio_enc_output_{k}:src"));
        }
    }
    links.push(format!("tsin:srtsrc:src tsin:{demux}:sink"));
    [pads, elements, links]
}

#[test]
#[serial_test::serial(srt)]
fn as_arrived_or_no_codec_builds_as_before() {
    common::init_static_plugins();
    if !common::plugins_available(&["srtsrc", "tsdemux", "decodebin", "identity"]) {
        return;
    }
    let flags = [false, true];
    for (decode, tracks) in flags.into_iter().flat_map(|d| [(d, 1usize), (d, 2)]) {
        for (encoded, by_pid) in flags.into_iter().flat_map(|e| flags.map(|p| (e, p))) {
            let what = format!("decode={decode} tracks={tracks} {encoded} by_pid={by_pid}");
            run_bounded(move |progress| {
                let pass = Pass::begin(progress, what.clone());
                pass.at("build input");
                let expected = shape_on_main(decode, tracks, encoded, by_pid);
                let mut properties = HashMap::from([
                    ("decode".to_string(), PropertyValue::Bool(decode)),
                    (
                        "encoded_audio_outputs".to_string(),
                        PropertyValue::Bool(encoded),
                    ),
                    (
                        "num_audio_tracks".to_string(),
                        PropertyValue::UInt(tracks as u64),
                    ),
                    ("map_audio_by_pid".to_string(), PropertyValue::Bool(by_pid)),
                ]);
                assert_eq!(shape(&properties), expected, "{what}, codec absent");
                properties.insert(
                    "encoded_audio_codec".to_string(),
                    PropertyValue::String("as_arrived".to_string()),
                );
                assert_eq!(shape(&properties), expected, "{what}, as_arrived");
                pass.done();
            });
        }
    }
}

/// Open Live turns the option on when `GET /api/blocks` lists it.
#[test]
#[serial_test::serial(srt)]
fn the_blocks_api_lists_the_codec_property() {
    run_async_within(Duration::from_secs(60), || async {
        common::init_static_plugins();
        let dir = TempDir::new().unwrap();
        let state = AppState::new(
            JsonFileStorage::new(dir.path().join("flows.json")),
            dir.path().join("blocks.json"),
            dir.path(),
            vec![],
            "all".to_string(),
            vec![],
            false,
            false,
        );
        // Explicitly unauthenticated, whatever the developer's shell sets.
        let auth = AuthConfig {
            admin_user: None,
            admin_password_hash: None,
            api_key: None,
            native_gui_token: None,
            enabled: false,
            session_key: strom::auth::SessionKey::random(),
            session_cookie_secure: false,
        };
        stage("build the app");
        let app = create_app_with_state_and_auth(state, auth).await;
        stage("GET /api/blocks");
        let request = Request::builder()
            .uri("/api/blocks")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let listed: BlockListResponse = serde_json::from_slice(&body).unwrap();
        let block = listed
            .blocks
            .iter()
            .find(|b| b.id == "builtin.mpegtssrt_input")
            .expect("the block is listed");
        let property = block
            .exposed_properties
            .iter()
            .find(|p| p.name == "encoded_audio_codec")
            .expect("the property is listed");
        let PropertyType::Enum { values } = &property.property_type else {
            panic!("not an enum");
        };
        let values: Vec<&str> = values.iter().map(|v| v.value.as_str()).collect();
        assert_eq!(values, ["as_arrived", "aac"]);
        assert!(
            matches!(&property.default_value, Some(PropertyValue::String(s)) if s == "as_arrived"),
            "{:?}",
            property.default_value
        );
        let condition = property.visible_when.as_ref().expect("a condition");
        // Conditions are flat, so it is the one `encoded_audio_outputs` itself has.
        assert_eq!(condition.property, "decode");
        assert!(matches!(
            condition.one_of.as_slice(),
            [PropertyValue::Bool(true)]
        ));
        assert!(
            property.description.contains("HE-AAC with a 48 kHz core"),
            "{}",
            property.description
        );
    });
}
