//! The MPEG-TS/SRT Input's `encoded_audio_outputs` (#1877).
//!
//! With the option on, one SRT input with two AAC tracks is recorded through
//! TAMS Output with no audio encoder between them, from `audio_enc_out_k`. A
//! second TAMS Output gets `audio_out_k` through the Audio Encoder block, as
//! the baseline, and both get the same picture. The caller, the TAMS gateway
//! and the measuring are those of `mpegtssrt_input_aac_to_tams_test`.
//!
//! With the option off, the block's pads, elements and links are compared
//! with a list taken from `main` before the option existed (`a5d2168c`).

use crate::audioenc_delay_test::aac_encoder_available;
use crate::common;
use crate::mpegtssrt_input_aac_to_tams_test::{
    add_tams_output, assert_no_error, caller, median, queue, read_back, tee_after, FPS, PIDS, RATE,
    REQUIRED, SECONDS, TOLERANCE_NS,
};
use crate::tams_output_offline_test::{runtime, start_gateway, x264_with_bframes};

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::audioenc::AudioEncBuilder;
use strom::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom_types::PropertyValue;

fn factory_name(element: &gst::Element) -> String {
    element
        .factory()
        .map(|f| f.name().to_string())
        .unwrap_or_default()
}

/// The factories from `element` up its sink pads to the source.
fn upstream(element: &gst::Element) -> Vec<String> {
    let mut element = element.clone();
    let mut names = vec![factory_name(&element)];
    while let Some(parent) = element
        .static_pad("sink")
        .and_then(|pad| pad.peer())
        .and_then(|pad| pad.parent_element())
    {
        element = parent;
        names.push(factory_name(&element));
    }
    names
}

/// The last stream-id that left `element`. `tsdemux` ends it with the PID.
fn watch_stream_id(element: &gst::Element) -> Arc<Mutex<String>> {
    let seen = Arc::new(Mutex::new(String::new()));
    let writer = seen.clone();
    element.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            if let Some(gst::EventView::StreamStart(start)) = info.event().map(|e| e.view()) {
                *writer.lock().unwrap() = start.stream_id().to_string();
            }
            gst::PadProbeReturn::Ok
        },
    );
    seen
}

fn caps_name(element: &gst::Element) -> Option<String> {
    let caps = element.static_pad("src")?.current_caps()?;
    caps.structure(0).map(|s| s.name().to_string())
}

/// What the test watches in the receiving pipeline.
struct Receiver {
    pipeline: gst::Pipeline,
    /// Per track, the encoded output and the decoded one.
    outputs: [[gst::Element; 2]; 2],
    stream_ids: [[Arc<Mutex<String>>; 2]; 2],
    /// Per track, the audio input of the TAMS Output that records it as it
    /// arrived.
    original_inputs: [gst::Element; 2],
}

/// The SRT input in decode mode, its picture encoded again into both TAMS
/// Outputs, `audio_enc_out_k` straight into the first and `audio_out_k`
/// through the Audio Encoder into the second.
fn receiver(port: u16, ctx: &BlockBuildContext, gateways: [&str; 2]) -> Receiver {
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
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(2)),
        ("map_audio_by_pid".to_string(), PropertyValue::Bool(true)),
    ]);
    let built = MpegTsSrtInputBuilder
        .build("tsin", &properties, ctx)
        .expect("MPEG-TS/SRT Input block builds");
    let input = common::block::install(&pipeline, &built);

    let original = add_tams_output(&pipeline, ctx, "tams_original", gateways[0]);
    let encoded = add_tams_output(&pipeline, ctx, "tams_encoded", gateways[1]);

    let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
    let encoder = x264_with_bframes();
    pipeline.add_many([&convert, &encoder]).unwrap();
    gst::Element::link_many([&input["tsin:video_output"], &convert, &encoder]).unwrap();
    let video = tee_after(&pipeline, &encoder);
    for tams in [&original.0, &encoded.0] {
        let queue = queue(&pipeline);
        gst::Element::link_many([&video, &queue, tams]).unwrap();
    }

    let outputs = [0, 1].map(|k| {
        [
            input[&format!("tsin:audio_enc_output_{k}")].clone(),
            input[&format!("tsin:audio_output_{k}")].clone(),
        ]
    });
    let stream_ids = [0, 1].map(|k: usize| {
        let [as_arrived, decoded] = &outputs[k];
        [watch_stream_id(as_arrived), watch_stream_id(decoded)]
    });
    for (k, [as_arrived, decoded]) in outputs.iter().enumerate() {
        as_arrived.link(&original.1[k]).unwrap();

        let id = format!("aenc_{k}");
        let built = AudioEncBuilder
            .build(&id, &HashMap::new(), ctx)
            .expect("Audio Encoder block builds");
        let aenc = common::block::install(&pipeline, &built);
        decoded.link(&aenc[&format!("{id}:audioconvert")]).unwrap();
        aenc[&format!("{id}:capsfilter")]
            .link(&encoded.1[k])
            .unwrap();
    }
    Receiver {
        pipeline,
        outputs,
        stream_ids,
        original_inputs: original.1,
    }
}

/// What is wired and flowing while the caller still sends.
fn check_outputs(receiver: &Receiver) {
    for (k, [as_arrived, decoded]) in receiver.outputs.iter().enumerate() {
        assert_eq!(caps_name(as_arrived).as_deref(), Some("audio/mpeg"));
        assert_eq!(caps_name(decoded).as_deref(), Some("audio/x-raw"));
        // The caller's two tracks are on PIDs 0x42 and 0x43: output k of
        // both kinds carries the same one.
        let pid = format!("/{:08x}", 0x42 + k);
        for seen in &receiver.stream_ids[k] {
            let id = seen.lock().unwrap().clone();
            assert!(id.ends_with(&pid), "track {k}: stream-id {id}, not {pid}");
        }
        let chain = upstream(&receiver.original_inputs[k]);
        assert_eq!(
            chain.last().map(String::as_str),
            Some("srtsrc"),
            "{chain:?}"
        );
        assert!(
            !chain.iter().any(|f| f.contains("enc")),
            "an encoder feeds the recording of the sound as it arrived: {chain:?}"
        );
    }
    let count = |factory: &str| {
        receiver
            .pipeline
            .iterate_recurse()
            .into_iter()
            .flatten()
            .filter(|e| factory_name(e) == factory)
            .count()
    };
    assert_eq!(count("srtsrc"), 1, "the input is fetched once");
    assert_eq!(count("tsdemux"), 1, "the input is demuxed once");
}

#[test]
#[serial_test::serial(srt)]
fn encoded_audio_outputs_record_the_sound_as_it_arrived() {
    common::init_static_plugins();
    let decode = ["decodebin", "audioresample"];
    if !common::plugins_available(REQUIRED)
        || !common::plugins_available(&decode)
        || !aac_encoder_available()
    {
        return;
    }
    let runtime = runtime();
    let (original_gateway, _registered, original_segments, _recorded) =
        start_gateway(&runtime, Duration::ZERO);
    let (encoded_gateway, _registered, encoded_segments, _recorded) =
        start_gateway(&runtime, Duration::ZERO);

    let ctx = common::block::context();
    let port = common::listener_port();
    let receiver = receiver(port, &ctx, [&original_gateway, &encoded_gateway]);
    {
        let _guard = runtime.enter();
        common::block::run_setups(&ctx);
    }
    receiver.pipeline.set_state(gst::State::Playing).unwrap();
    let caller = caller(port);
    caller.pipeline.set_state(gst::State::Playing).unwrap();

    // Send in real time: the input stamps what arrives from when it arrives.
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
        assert_no_error(&receiver.pipeline, "receiving");
        assert_no_error(&caller.pipeline, "sending");
    }
    std::thread::sleep(Duration::from_millis(500));
    check_outputs(&receiver);

    for drain in ctx.take_stop_drains() {
        drain();
    }
    receiver.pipeline.set_state(gst::State::Null).unwrap();
    caller.pipeline.set_state(gst::State::Null).unwrap();
    // Dropping the pipeline lets each uploader flush its last segment.
    drop(receiver);
    std::thread::sleep(Duration::from_secs(2));

    let original = original_segments.lock().unwrap().clone();
    let encoded = encoded_segments.lock().unwrap().clone();
    runtime.shutdown_background();
    let original = read_back("audio_enc_out", &original);
    let encoded = read_back("audio_out encoded again", &encoded);

    for (what, stored) in [("audio_enc_out", &original), ("encoded again", &encoded)] {
        let count = stored.pes.len();
        assert!(count >= 4, "{what}: too few segments: {count}");
        // The first segment can open before the audio caps are known (#1596)
        // and the last is cut where the flow stops (#1884). Both are printed
        // by `read_back`.
        for (i, pes) in stored.pes.iter().enumerate().take(count - 1).skip(1) {
            for pid in PIDS {
                assert!(
                    pes.contains_key(&pid),
                    "{what}: segment {i} of {count} has nothing on PID {pid:#x}: {pes:?}"
                );
            }
        }
        for (track, offsets) in stored.offsets.iter().enumerate() {
            assert!(
                offsets.len() >= 4,
                "{what}, track {}: only {} beeps measured",
                track + 1,
                offsets.len()
            );
        }
    }
    let worst = |offsets: &[i64]| offsets.iter().map(|ns| ns.abs()).max().unwrap();
    for track in 0..2 {
        let (original, encoded) = (&original.offsets[track], &encoded.offsets[track]);
        for (what, original, encoded) in [
            ("at worst", worst(original), worst(encoded)),
            ("median", median(original).abs(), median(encoded).abs()),
        ] {
            let _ = writeln!(
                std::io::stderr(),
                "#1877 track {}, {what}: audio_enc_out {} ms from the picture, encoded again {} ms",
                track + 1,
                original as f64 / 1e6,
                encoded as f64 / 1e6
            );
            assert!(
                original <= encoded + TOLERANCE_NS,
                "track {}, {what}: the sound as it arrived is {:.1} ms from the picture, \
                 encoded again {:.1} ms",
                track + 1,
                original as f64 / 1e6,
                encoded as f64 / 1e6
            );
        }
    }
}

/// The block's pads, elements (with factory) and links.
fn shape(properties: &HashMap<String, PropertyValue>) -> [Vec<String>; 3] {
    let ctx = common::block::context();
    let pads = MpegTsSrtInputBuilder
        .get_external_pads(properties)
        .expect("the block computes its pads");
    assert!(pads.inputs.is_empty());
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
        .map(|(id, element)| format!("{id} {}", factory_name(element)))
        .collect();
    let links = built
        .internal_links
        .iter()
        .map(|(from, to)| format!("{} {}", from.to_string_format(), to.to_string_format()))
        .collect();
    [pads, elements, links]
}

#[test]
#[serial_test::serial(srt)]
fn without_encoded_audio_outputs_the_block_is_as_before() {
    common::init_static_plugins();
    if !common::plugins_available(&["srtsrc", "tsdemux", "decodebin", "identity"]) {
        return;
    }
    for decode in [true, false] {
        for tracks in [1usize, 2] {
            // From `main` at a5d2168c.
            let demux = if decode { "decodebin" } else { "tsdemux" };
            let mut pads = vec!["video_out Video video_output:src".to_string()];
            let mut elements = vec![
                "tsin:srtsrc srtsrc".to_string(),
                format!("tsin:{demux} {demux}"),
                "tsin:video_output identity".to_string(),
            ];
            for k in 0..tracks {
                pads.push(format!("audio_out_{k} Audio audio_output_{k}:src"));
                elements.push(format!("tsin:audio_output_{k} identity"));
            }
            let links = vec![format!("tsin:srtsrc:src tsin:{demux}:sink")];
            let expected = [pads, elements, links];

            let mut properties = HashMap::from([
                ("decode".to_string(), PropertyValue::Bool(decode)),
                (
                    "num_audio_tracks".to_string(),
                    PropertyValue::UInt(tracks as u64),
                ),
            ]);
            assert_eq!(shape(&properties), expected, "option absent");
            properties.insert(
                "encoded_audio_outputs".to_string(),
                PropertyValue::Bool(false),
            );
            assert_eq!(shape(&properties), expected, "option false");
            // With decode off the option does nothing.
            if !decode {
                properties.insert(
                    "encoded_audio_outputs".to_string(),
                    PropertyValue::Bool(true),
                );
                assert_eq!(shape(&properties), expected, "option on, decode off");
            }
        }
    }
}
