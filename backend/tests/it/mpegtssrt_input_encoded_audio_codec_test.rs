//! The MPEG-TS/SRT Input's `encoded_audio_codec: "aac"` (#2033):
//! `audio_enc_out_k` is AAC-LC 48 kHz whatever the caller sends. A stream that
//! already is one passes byte for byte, any other is encoded.
//!
//! HE-AAC is stood in for by AAC-LC at 24 kHz, which is what the ADTS header of
//! implicit-SBR HE-AAC at 48 kHz says; CI is not known to have an HE-AAC
//! encoder. The delay compensation is measured in
//! `mpegtssrt_input_encoded_audio_test`.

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

/// The bytes and count of the buffers at a pad, and the caps it announced.
#[derive(Default)]
struct Seen {
    bytes: Mutex<Vec<u8>>,
    buffers: AtomicUsize,
    caps: Mutex<Vec<gst::Caps>>,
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
            if let Some(gst::EventView::Caps(event)) = info.event().map(|e| e.view()) {
                writer.caps.lock().unwrap().push(event.caps_owned());
            }
            gst::PadProbeReturn::Ok
        },
    );
    seen
}

/// A running caller with one audio stream. Stopped when dropped.
struct Sender {
    pipeline: gst::Pipeline,
    /// The frames it gave the muxer.
    sent: Arc<Seen>,
}

impl Drop for Sender {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn make(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory).build().unwrap()
}

fn sender(port: u16, source: Source) -> Sender {
    let (rate, encoder, parser) = match source {
        Source::Aac(rate) => (rate, source_aac_encoder().unwrap(), "aacparse"),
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
    let parse = make(parser);
    let framed = make("capsfilter");
    if matches!(source, Source::Aac(_)) {
        framed.set_property(
            "caps",
            gst::Caps::builder("audio/mpeg")
                .field("stream-format", "adts")
                .build(),
        );
    }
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
    let chain = [&src, &raw, &convert, &encoder, &parse, &framed, &mux, &sink];
    pipeline.add_many(chain).unwrap();
    gst::Element::link_many(chain).unwrap();
    let sent = watch(&framed.static_pad("src").unwrap());
    pipeline.set_state(gst::State::Playing).unwrap();
    Sender { pipeline, sent }
}

/// The SRT input with `aac`, PLAYING.
struct Input {
    pipeline: gst::Pipeline,
    /// `audio_enc_out_0`, if connected.
    encoded: Option<Arc<Seen>>,
    decoded: Arc<Seen>,
}

impl Drop for Input {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Input {
    fn start(port: u16, by_pid: bool, connect_encoded: bool) -> Self {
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
        let decoded = sink_after("tsin:audio_output_0");
        let encoded = connect_encoded.then(|| sink_after("tsin:audio_enc_output_0"));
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
        let outputs: Vec<&Arc<Seen>> = self.encoded.iter().chain([&self.decoded]).collect();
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

    /// Every format `audio_enc_out_0` announced is AAC-LC 48 kHz.
    fn assert_aac_lc_48k(&self, what: &str) {
        let caps = self.encoded.as_ref().unwrap().caps.lock().unwrap().clone();
        assert!(!caps.is_empty(), "{what}: no caps");
        for caps in caps {
            let s = caps.structure(0).unwrap();
            assert_eq!(s.name(), "audio/mpeg", "{what}: {caps:?}");
            assert_eq!(s.get::<i32>("mpegversion").ok(), Some(4), "{what}: {caps:?}");
            assert_eq!(s.get::<i32>("rate").ok(), Some(48_000), "{what}: {caps:?}");
            assert_eq!(s.get::<&str>("profile").ok(), Some("lc"), "{what}: {caps:?}");
        }
    }
}

#[test]
#[serial_test::serial(srt)]
fn every_source_comes_out_as_aac_lc_48k() {
    if elements_missing() {
        return;
    }
    let sources = [
        Source::Aac(48_000),
        Source::Ac3,
        Source::Mp2,
        Source::Aac(44_100),
        Source::Aac(24_000),
    ];
    for by_pid in [false, true] {
        for source in sources {
            let what = format!("{source:?}, map_audio_by_pid={by_pid}");
            let port = common::listener_port();
            let input = Input::start(port, by_pid, true);
            let sender = sender(port, source);
            input.assert_flow(&sender, 50, &what);
            input.assert_aac_lc_48k(&what);
            if source == Source::Aac(48_000) {
                assert_eq!(input.encoders(), 0, "{what}: it was to pass through");
                let sent = sender.sent.bytes.lock().unwrap().clone();
                let out = input.encoded.as_ref().unwrap().bytes.lock().unwrap().clone();
                assert!(
                    !out.is_empty() && sent.windows(out.len()).any(|w| w == out),
                    "{what}: {} bytes out are not the frames sent",
                    out.len()
                );
            } else {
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
        let input = Input::start(port, by_pid, false);
        let sender = sender(port, Source::Ac3);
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
        let input = Input::start(port, by_pid, true);
        let sources = [Source::Aac(48_000), Source::Ac3, Source::Aac(48_000)];
        for (n, source) in sources.into_iter().enumerate() {
            let what = format!("caller {n} ({source:?}), map_audio_by_pid={by_pid}");
            let sender = sender(port, source);
            input.assert_flow(&sender, 50, &what);
            input.assert_aac_lc_48k(&what);
            drop(sender);
            // Let the listener notice the caller is gone before the next dials.
            std::thread::sleep(Duration::from_millis(700));
        }
    }
}
