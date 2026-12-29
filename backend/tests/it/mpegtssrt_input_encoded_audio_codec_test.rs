//! The MPEG-TS/SRT Input's `encoded_audio_codec: "aac"` (#2033):
//! `audio_enc_out_k` is AAC-LC 48 kHz whatever the caller sends. A stream that
//! already is one passes byte for byte, any other is encoded.
//!
//! HE-AAC is stood in for by AAC-LC at 24 kHz, which is what the ADTS header of
//! implicit-SBR HE-AAC at 48 kHz says; CI is not known to have an HE-AAC
//! encoder. Where `fdkaacenc` exists, real HE-AAC is sent too. The delay
//! compensation is measured in `mpegtssrt_input_encoded_audio_test`.

use crate::common;
use crate::mpegtssrt_input_aac_to_tams_test::assert_no_error;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use strom::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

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

/// The bytes and count of the buffers at a pad, the caps it announced and its
/// last stream-id.
#[derive(Default)]
struct Seen {
    bytes: Mutex<Vec<u8>>,
    buffers: AtomicUsize,
    caps: Mutex<Vec<gst::Caps>>,
    stream_id: Mutex<String>,
}

impl Seen {
    fn buffers(&self) -> usize {
        self.buffers.load(Ordering::Relaxed)
    }
}

/// Keep what passes `pad`. In the test only.
fn watch(pad: &gst::Pad) -> Arc<Seen> {
    let seen = Arc::new(Seen::default());
    let writer = seen.clone();
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            if let Some(buffer) = info.buffer() {
                let map = buffer.map_readable().unwrap();
                writer.bytes.lock().unwrap().extend_from_slice(&map);
                writer.buffers.fetch_add(1, Ordering::Relaxed);
            }
            match info.event().map(|e| e.view()) {
                Some(gst::EventView::Caps(event)) => {
                    writer.caps.lock().unwrap().push(event.caps_owned());
                }
                Some(gst::EventView::StreamStart(start)) => {
                    *writer.stream_id.lock().unwrap() = start.stream_id().to_string();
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
}

impl Drop for Sender {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn make(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory).build().unwrap()
}

/// A caller with one audio stream per source, on PIDs 0x41 upwards.
fn sender(port: u16, sources: &[Source]) -> Sender {
    let mux = make("mpegtsmux");
    mux.set_property("alignment", 7i32);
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
        .map(|(k, source)| add_stream(&pipeline, &mux, 0x41 + k, *source))
        .collect();
    pipeline.set_state(gst::State::Playing).unwrap();
    Sender { pipeline, sent }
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
}

impl Drop for Input {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Input {
    fn start(port: u16, by_pid: bool, tracks: usize, connect_encoded: bool) -> Self {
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
        common::block::run_setups(&ctx);
        pipeline.set_state(gst::State::Playing).unwrap();
        Self {
            pipeline,
            encoded,
            decoded,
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
    /// byte for byte.
    fn assert_passed_through(&self, sender: &Sender, k: usize, what: &str) {
        // What came out is read before what was sent: the caller keeps sending,
        // and read the other way round `out` can hold frames `sent` does not.
        let out = self.encoded[k].bytes.lock().unwrap().clone();
        let sent = sender.sent[k].bytes.lock().unwrap().clone();
        assert!(
            !out.is_empty() && sent.windows(out.len()).any(|w| w == out),
            "{what}: {} bytes out are not the frames sent: {}; {} encoder(s); srtsrc {:?}",
            out.len(),
            divergence(&sent, &out),
            self.encoders(),
            self.pipeline
                .by_name("tsin:srtsrc")
                .map(|e| e.property::<gst::Structure>("stats"))
        );
    }
}

/// Where `out` stops being a copy of `sent`, ADTS frame by frame: for the
/// message of a failed comparison, to tell lost frames from foreign ones.
fn divergence(sent: &[u8], out: &[u8]) -> String {
    let mut rest = out;
    let mut expected = None;
    let mut n = 0;
    loop {
        if rest.len() < 7 {
            return format!("{} bytes left after {n} frames", rest.len());
        }
        let len = (usize::from(rest[3] & 3) << 11)
            | (usize::from(rest[4]) << 3)
            | usize::from(rest[5] >> 5);
        if len < 7 || len > rest.len() {
            return format!("frame {n} says it is {len} bytes long");
        }
        let frame = &rest[..len];
        let at = match expected {
            Some(at) if sent[at..].starts_with(frame) => at,
            _ => match sent.windows(len).position(|w| w == frame) {
                Some(at) if expected.is_none() => at,
                Some(at) => return format!("frame {n} is at sent byte {at}, not {expected:?}"),
                None => return format!("frame {n} is not in what was sent"),
            },
        };
        expected = Some(at + len);
        rest = &rest[len..];
        n += 1;
    }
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
            let port = common::listener_port();
            let input = Input::start(port, by_pid, 1, true);
            let sender = sender(port, &[source]);
            input.assert_flow(&sender, 50, &what);
            input.assert_aac_lc_48k(&what);
            if source == Source::Aac(48_000) {
                assert_eq!(input.encoders(), 0, "{what}: it was to pass through");
                input.assert_passed_through(&sender, 0, &what);
            } else {
                assert_eq!(input.encoders(), 1, "{what}");
            }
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
    // Several rounds: a failure here has been intermittent.
    for round in 0..3 {
        for by_pid in [false, true] {
            for sources in [
                [Source::Aac(48_000), Source::Ac3],
                [Source::Ac3, Source::Aac(48_000)],
            ] {
                let what = format!("{sources:?}, map_audio_by_pid={by_pid}, round {round}");
                let port = common::listener_port();
                let input = Input::start(port, by_pid, 2, true);
                let sender = sender(port, &sources);
                input.assert_flow(&sender, 50, &what);
                input.assert_aac_lc_48k(&what);
                for (k, source) in sources.into_iter().enumerate() {
                    let pid = format!("/{:08x}", 0x41 + k);
                    for output in [&input.encoded[k], &input.decoded[k]] {
                        let id = output.stream_id.lock().unwrap().clone();
                        assert!(id.contains(&pid), "{what}, track {k}: stream-id {id}");
                    }
                    if source == Source::Aac(48_000) {
                        input.assert_passed_through(&sender, k, &what);
                    }
                }
                assert_eq!(input.encoders(), 1, "{what}");
            }
        }
    }
}

#[test]
#[serial_test::serial(srt)]
fn a_stream_nobody_takes_is_not_encoded() {
    if elements_missing() {
        return;
    }
    for by_pid in [false, true] {
        let port = common::listener_port();
        let input = Input::start(port, by_pid, 1, false);
        let sender = sender(port, &[Source::Ac3]);
        input.assert_flow(&sender, 50, "decoded only");
        assert_eq!(input.encoders(), 0, "map_audio_by_pid={by_pid}");
    }
}

#[test]
#[serial_test::serial(srt)]
fn both_outputs_survive_a_reconnect_with_another_codec() {
    if elements_missing() {
        return;
    }
    for by_pid in [false, true] {
        let port = common::listener_port();
        let input = Input::start(port, by_pid, 1, true);
        let sources = [Source::Aac(48_000), Source::Ac3, Source::Aac(48_000)];
        for (n, source) in sources.into_iter().enumerate() {
            let what = format!("caller {n} ({source:?}), map_audio_by_pid={by_pid}");
            let sender = sender(port, &[source]);
            input.assert_flow(&sender, 50, &what);
            input.assert_aac_lc_48k(&what);
            drop(sender);
            // Let the listener notice the caller is gone before the next dials.
            std::thread::sleep(Duration::from_millis(700));
        }
    }
}
