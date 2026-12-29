//! The MPEG-TS/SRT Input's `encoded_audio_outputs` (#1877).
//!
//! With the option on, one SRT input with two AAC tracks is recorded through
//! TAMS Output with no audio encoder between them, from `audio_enc_out_k`. A
//! second TAMS Output gets `audio_out_k` through the Audio Encoder block, as
//! the baseline, and both get the same picture. The caller, the TAMS gateway
//! and the measuring are those of `mpegtssrt_input_aac_to_tams_test`.
//!
//! Shorter runs with counting sinks check both audio orders, unconnected
//! outputs, spare outputs, an absent caller and a caller that reconnects.
//!
//! A failing test writes its failure to stderr itself, then sets its pipelines
//! to NULL. A panic message that libtest holds back, and pipelines disposed
//! while PLAYING, lost the text of a failure on macOS when the binary crashed
//! later (#1942).
//!
//! With the option off, the block's pads, elements and links are compared
//! with a list taken from `main` before the option existed (`a5d2168c`).

use crate::audioenc_delay_test::aac_encoder_available;
use crate::common;
use crate::mpegtssrt_input_aac_to_tams_test::{
    add_tams_output, assert_no_error, caller, caller_with_audio, median, queue, read_back,
    tee_after, Caller, FPS, PIDS, RATE, REQUIRED, SECONDS, TOLERANCE_NS,
};
use crate::tams_output_offline_test::{runtime, start_gateway, x264_with_bframes};

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::audioenc::AudioEncBuilder;
use strom::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom_types::PropertyValue;

/// The pipelines of a test, set to NULL in this order when dropped. The
/// receiver comes first, so it stops while its caller is still connected.
struct Running(Vec<gst::Pipeline>);

impl Drop for Running {
    fn drop(&mut self) {
        for pipeline in &self.0 {
            let _ = pipeline.set_state(gst::State::Null);
        }
    }
}

/// Run `body`, and write a panic to stderr before the pipelines it put in
/// `Running` are stopped. libtest's capture does not see this write.
fn reporting(what: &str, body: impl FnOnce(&mut Running)) {
    let mut running = Running(Vec::new());
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| body(&mut running))) {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("a panic with no message");
        let _ = writeln!(std::io::stderr(), "#1877 FAILED {what}: {message}");
        resume_unwind(panic);
    }
}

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

fn audio_decoders(pipeline: &gst::Pipeline) -> usize {
    pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|e| {
            e.factory().is_some_and(|f| {
                f.metadata("klass")
                    .is_some_and(|k| k.contains("Decoder") && k.contains("Audio"))
            })
        })
        .count()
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
fn receiver(port: u16, ctx: &BlockBuildContext, gateways: [&str; 2], codec: &str) -> Receiver {
    let pipeline = gst::Pipeline::new();
    let properties = HashMap::from([
        (
            "encoded_audio_codec".to_string(),
            PropertyValue::String(codec.to_string()),
        ),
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
/// `encodes` says whether the input encodes `audio_enc_out_k` itself.
fn check_outputs(receiver: &Receiver, encodes: bool) {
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
        // faac, the encoder on macOS, has no "enc" in its name.
        assert_eq!(
            chain
                .iter()
                .any(|f| f.contains("enc") || f.contains("faac")),
            encodes,
            "what feeds the recording of audio_enc_out_k: {chain:?}"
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
    assert_eq!(
        audio_decoders(&receiver.pipeline),
        2,
        "each track is decoded once"
    );
}

#[test]
#[serial_test::serial(srt)]
fn encoded_audio_outputs_record_the_sound_as_it_arrived() {
    record("as_arrived", false);
}

/// The same measurement with a source the input has to encode (#2033), which
/// shows that it cancels its encoder's delay (#1701).
#[test]
#[serial_test::serial(srt)]
fn an_ac3_source_is_recorded_as_aac_in_sync() {
    common::init_static_plugins();
    if !common::plugins_available(&["avenc_ac3", "ac3parse"]) {
        return;
    }
    record("aac", true);
}

/// Record through TAMS Output, with an AC-3 caller if `ac3`, else an AAC one.
fn record(codec: &str, ac3: bool) {
    common::init_static_plugins();
    let decode = ["decodebin", "audioresample"];
    if !common::plugins_available(REQUIRED)
        || !common::plugins_available(&decode)
        || !aac_encoder_available()
    {
        return;
    }
    reporting("recording the sound as it arrived", |running| {
        let runtime = runtime();
        let (original_gateway, _registered, original_segments, _recorded) =
            start_gateway(&runtime, Duration::ZERO);
        let (encoded_gateway, _registered, encoded_segments, _recorded) =
            start_gateway(&runtime, Duration::ZERO);

        let ctx = common::block::context();
        let port = common::listener_port();
        let receiver = receiver(port, &ctx, [&original_gateway, &encoded_gateway], codec);
        {
            let _guard = runtime.enter();
            common::block::run_setups(&ctx);
        }
        running.0.push(receiver.pipeline.clone());
        receiver.pipeline.set_state(gst::State::Playing).unwrap();
        let caller = if ac3 {
            // libavcodec's AC-3 encoder puts 256 samples in front.
            let delay_ns = 256 * 1_000_000_000 / RATE as i64;
            caller_with_audio(port, "avenc_ac3", "ac3parse", delay_ns)
        } else {
            caller(port)
        };
        running.0.push(caller.pipeline.clone());
        caller.pipeline.set_state(gst::State::Playing).unwrap();

        send(&receiver.pipeline, &caller, SECONDS);
        std::thread::sleep(Duration::from_millis(500));
        check_outputs(&receiver, ac3);

        for drain in ctx.take_stop_drains() {
            drain();
        }
        receiver.pipeline.set_state(gst::State::Null).unwrap();
        caller.pipeline.set_state(gst::State::Null).unwrap();
        // Dropping the pipeline lets each uploader flush its last segment.
        running.0.clear();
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
                    "#1877 track {}, {what}: audio_enc_out {} ms from the picture, \
                     encoded again {} ms",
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
    });
}

/// Send for `seconds`, in real time: the input stamps what arrives from when
/// it arrives.
fn send(receiver: &gst::Pipeline, caller: &Caller, seconds: u64) {
    let started = Instant::now();
    let mut sample = 0;
    for frame in 0..seconds * FPS {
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

/// One connected audio output: the buffers that left it and its stream-id.
struct Output {
    name: String,
    buffers: Arc<AtomicUsize>,
    stream_id: Arc<Mutex<String>>,
}

impl Output {
    fn buffers(&self) -> usize {
        self.buffers.load(Ordering::Relaxed)
    }
}

/// End `from` in a sink that does not wait for preroll.
fn sink_after(pipeline: &gst::Pipeline, from: &gst::Element) -> Arc<AtomicUsize> {
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    pipeline.add(&sink).unwrap();
    from.link(&sink).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let writer = count.clone();
    let pad = sink.static_pad("sink").unwrap();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        writer.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    count
}

/// The SRT input with `tracks` audio tracks, the option as `encoded` says,
/// PLAYING, with a sink on each element in `connect` (`audio_output_k` or
/// `audio_enc_output_k`). The other audio outputs are left unconnected.
fn playing_input(
    port: u16,
    encoded: bool,
    tracks: u64,
    by_pid: bool,
    connect: &[String],
) -> (gst::Pipeline, Vec<Output>) {
    let properties = HashMap::from([
        (
            "srt_uri".to_string(),
            PropertyValue::String(format!("srt://127.0.0.1:{port}?mode=listener")),
        ),
        (
            "encoded_audio_outputs".to_string(),
            PropertyValue::Bool(encoded),
        ),
        ("keep_listening".to_string(), PropertyValue::Bool(true)),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(tracks)),
        ("map_audio_by_pid".to_string(), PropertyValue::Bool(by_pid)),
    ]);
    let ctx = common::block::context();
    let built = MpegTsSrtInputBuilder
        .build("tsin", &properties, &ctx)
        .expect("MPEG-TS/SRT Input block builds");
    let pipeline = gst::Pipeline::new();
    let input = common::block::install(&pipeline, &built);
    sink_after(&pipeline, &input["tsin:video_output"]);
    let outputs = connect
        .iter()
        .map(|name| {
            let element = &input[&format!("tsin:{name}")];
            Output {
                name: name.clone(),
                buffers: sink_after(&pipeline, element),
                stream_id: watch_stream_id(element),
            }
        })
        .collect();
    common::block::run_setups(&ctx);
    pipeline.set_state(gst::State::Playing).unwrap();
    (pipeline, outputs)
}

/// Both outputs of each track, decoded first.
fn all_outputs(tracks: u64) -> Vec<String> {
    (0..tracks)
        .flat_map(|k| [format!("audio_output_{k}"), format!("audio_enc_output_{k}")])
        .collect()
}

fn assert_playing(pipeline: &gst::Pipeline) {
    let (result, current, pending) = pipeline.state(gst::ClockTime::from_seconds(5));
    assert!(
        result.is_ok() && current == gst::State::Playing,
        "not PLAYING: {result:?}, current {current:?}, pending {pending:?}"
    );
}

/// Where the input stands, for a failure message.
fn state_report(pipeline: &gst::Pipeline, outputs: &[Output]) -> String {
    let mut report = String::new();
    for output in outputs {
        let element = pipeline.by_name(&format!("tsin:{}", output.name));
        let eos = element
            .as_ref()
            .and_then(|e| e.static_pad("src"))
            .map(|pad| pad.pad_flags().contains(gst::PadFlags::EOS));
        let feeder = element
            .as_ref()
            .and_then(|e| e.static_pad("sink"))
            .and_then(|pad| pad.peer())
            .and_then(|pad| pad.parent_element())
            .map(|e| e.name());
        report += &format!(
            "  {}: {} buffers, EOS {eos:?}, fed by {feeder:?}, stream-id {}\n",
            output.name,
            output.buffers(),
            output.stream_id.lock().unwrap()
        );
    }
    let not_playing: Vec<String> = pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|e| e.current_state() != gst::State::Playing)
        .map(|e| format!("{} {:?}", e.name(), e.current_state()))
        .collect();
    report + &format!("  not PLAYING: {not_playing:?}")
}

/// One pad on the audio path and the buffers it saw.
struct Watched {
    pad: gst::Pad,
    buffers: Arc<AtomicUsize>,
}

impl Watched {
    fn buffers(&self) -> usize {
        self.buffers.load(Ordering::Relaxed)
    }
}

/// The elements of the audio path: those the block adds for each demuxer pad
/// (`audio_tee_`, `audio_decodebin_`, `audio_raw_tee_`) and the decoded end
/// of track 1.
fn audio_path(pipeline: &gst::Pipeline) -> Vec<gst::Element> {
    const PREFIXES: [&str; 3] = [
        "tsin:audio_tee_",
        "tsin:audio_decodebin_",
        "tsin:audio_raw_tee_",
    ];
    const NAMES: [&str; 3] = [
        "tsin:audioconvert_out_1",
        "tsin:audioresample_out_1",
        "tsin:audio_output_1",
    ];
    pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|e| {
            let name = e.name();
            PREFIXES.iter().any(|p| name.starts_with(p)) || NAMES.contains(&name.as_str())
        })
        .collect()
}

/// Count the buffers at every pad of the audio path (#2013). A buffer probe,
/// in the test only: when a decoded output stops, it is the one way to tell
/// which link stopped. The callback only adds to an atomic.
fn watch_audio_path(pipeline: &gst::Pipeline) -> Vec<Watched> {
    let kinds = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
    audio_path(pipeline)
        .iter()
        .flat_map(|element| element.pads())
        .map(|pad| {
            let buffers = Arc::new(AtomicUsize::new(0));
            let writer = buffers.clone();
            pad.add_probe(kinds, move |_, _| {
                writer.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
            Watched { pad, buffers }
        })
        .collect()
}

fn pad_path(pad: &gst::Pad) -> String {
    let element = pad.parent_element().map(|e| e.name().to_string());
    format!(
        "{}.{}",
        element.as_deref().unwrap_or("(removed)"),
        pad.name()
    )
}

/// Record every link and unlink, with its time, at the sink pads the block
/// links a stream into: the re-links of `audio_by_pid`'s `feed`.
fn watch_links(pipeline: &gst::Pipeline) -> Arc<Mutex<Vec<String>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let started = Instant::now();
    for name in [
        "tsin:audioconvert_out_0",
        "tsin:audioconvert_out_1",
        "tsin:audio_enc_output_0",
        "tsin:audio_enc_output_1",
    ] {
        let pad = pipeline.by_name(name).unwrap().static_pad("sink").unwrap();
        let writer = log.clone();
        pad.connect_linked(move |pad, peer| {
            writer.lock().unwrap().push(format!(
                "{:?}: linked {} -> {}",
                started.elapsed(),
                pad_path(peer),
                pad_path(pad)
            ));
        });
        let writer = log.clone();
        pad.connect_unlinked(move |pad, peer| {
            writer.lock().unwrap().push(format!(
                "{:?}: unlinked {} -> {}",
                started.elapsed(),
                pad_path(peer),
                pad_path(pad)
            ));
        });
    }
    log
}

/// The buffers at each pad of the audio path, in all and since `before`, and
/// the links made and broken.
fn path_report(
    pipeline: &gst::Pipeline,
    watched: &[Watched],
    before: &[usize],
    links: &Mutex<Vec<String>>,
) -> String {
    let mut report = String::from("audio path:\n");
    for (entry, before) in watched.iter().zip(before) {
        let pad = &entry.pad;
        let flags = pad.pad_flags();
        report += &format!(
            "  {}: {} buffers, {} in the window, peer {:?}, last flow {:?}, \
             EOS {}, flushing {}, blocked {}\n",
            pad_path(pad),
            entry.buffers(),
            entry.buffers() - before,
            pad.peer().map(|p| pad_path(&p)),
            pad.last_flow_result(),
            flags.contains(gst::PadFlags::EOS),
            flags.contains(gst::PadFlags::FLUSHING),
            pad.is_blocked()
        );
    }
    for pad in audio_path(pipeline).iter().flat_map(|e| e.pads()) {
        if !watched.iter().any(|entry| entry.pad == pad) {
            report += &format!(
                "  {}: added after the count began, peer {:?}\n",
                pad_path(&pad),
                pad.peer().map(|p| pad_path(&p))
            );
        }
    }
    report += "links:\n";
    for line in links.lock().unwrap().iter() {
        report += &format!("  {line}\n");
    }
    report
}

/// Every output in `outputs` got more buffers from two seconds of `caller`.
/// `more` adds to the failure message.
fn assert_all_flow(
    pipeline: &gst::Pipeline,
    caller: &Caller,
    outputs: &[Output],
    more: &dyn Fn() -> String,
) {
    let before: Vec<usize> = outputs.iter().map(Output::buffers).collect();
    send(pipeline, caller, 2);
    let stopped: Vec<&str> = outputs
        .iter()
        .zip(before)
        .filter(|(output, before)| output.buffers() <= *before)
        .map(|(output, _)| output.name.as_str())
        .collect();
    assert!(
        stopped.is_empty(),
        "stopped: {stopped:?}\n{}\n{}",
        more(),
        state_report(pipeline, outputs)
    );
}

fn elements_missing() -> bool {
    common::init_static_plugins();
    let decode = ["decodebin", "audioresample", "fakesink"];
    !common::plugins_available(REQUIRED)
        || !common::plugins_available(&decode)
        || !aac_encoder_available()
}

fn start_caller(port: u16) -> Caller {
    let caller = caller(port);
    caller.pipeline.set_state(gst::State::Playing).unwrap();
    caller
}

#[test]
#[serial_test::serial(srt)]
fn in_arrival_order_both_outputs_of_a_track_carry_one_stream() {
    if elements_missing() {
        return;
    }
    reporting("arrival order", |running| {
        let port = common::listener_port();
        let (pipeline, outputs) = playing_input(port, true, 2, false, &all_outputs(2));
        running.0.push(pipeline.clone());
        let caller = start_caller(port);
        running.0.push(caller.pipeline.clone());
        send(&pipeline, &caller, 2);
        assert_all_flow(&pipeline, &caller, &outputs, &String::new);
        let ids: Vec<String> = outputs
            .iter()
            .map(|o| o.stream_id.lock().unwrap().clone())
            .collect();
        assert_eq!(ids[0], ids[1], "track 0: {ids:?}");
        assert_eq!(ids[2], ids[3], "track 1: {ids:?}");
        assert_ne!(
            ids[0], ids[2],
            "the tracks carry different streams: {ids:?}"
        );
    });
}

#[test]
#[serial_test::serial(srt)]
fn an_unconnected_output_does_not_stop_the_flow() {
    if elements_missing() {
        return;
    }
    for by_pid in [false, true] {
        // In PID order the decoded output has stopped on macOS in one run of
        // seven (#2013), so that case repeats on fresh pipelines. A cycle is
        // about 4 s of sending; 15 take about as long as the other tests in
        // this file together.
        let cycles = if by_pid { 15 } else { 1 };
        for cycle in 1..=cycles {
            let what = format!(
                "unconnected outputs, map_audio_by_pid={by_pid}, cycle {cycle} of {cycles}"
            );
            reporting(&what, |running| {
                let port = common::listener_port();
                // Track 0 has no decoded consumer, track 1 none for the sound
                // as it arrived.
                let connect = ["audio_enc_output_0", "audio_output_1"].map(String::from);
                let (pipeline, outputs) = playing_input(port, true, 2, by_pid, &connect);
                running.0.push(pipeline.clone());
                let links = watch_links(&pipeline);
                let caller = start_caller(port);
                running.0.push(caller.pipeline.clone());
                send(&pipeline, &caller, 2);
                // The demuxer's elements exist by now.
                let watched = watch_audio_path(&pipeline);
                let before: Vec<usize> = watched.iter().map(Watched::buffers).collect();
                assert_all_flow(&pipeline, &caller, &outputs, &|| {
                    path_report(&pipeline, &watched, &before, &links)
                });
                assert_playing(&pipeline);
            });
        }
        let _ = writeln!(
            std::io::stderr(),
            "#2013 unconnected outputs, map_audio_by_pid={by_pid}: {cycles} of {cycles} cycles passed"
        );
    }
}

#[test]
#[serial_test::serial(srt)]
fn outputs_that_share_a_stream_share_its_decoder() {
    if elements_missing() {
        return;
    }
    reporting("shared streams", |running| {
        let port = common::listener_port();
        let (pipeline, outputs) = playing_input(port, true, 4, true, &all_outputs(4));
        running.0.push(pipeline.clone());
        let caller = start_caller(port);
        running.0.push(caller.pipeline.clone());
        send(&pipeline, &caller, 2);
        assert_all_flow(&pipeline, &caller, &outputs, &String::new);
        assert_playing(&pipeline);
        // Two streams on 0x42 and 0x43: outputs 2 and 3 carry the first.
        let pids = [0x42, 0x42, 0x43, 0x43, 0x42, 0x42, 0x42, 0x42];
        for (output, pid) in outputs.iter().zip(pids) {
            let id = output.stream_id.lock().unwrap().clone();
            // A decoded output's stream-id passes through its decoder.
            assert!(
                id.contains(&format!("/{pid:08x}")),
                "{}: stream-id {id}, not PID {pid:#x}",
                output.name
            );
        }
        assert_eq!(
            audio_decoders(&pipeline),
            2,
            "two streams feed four outputs, so two decoders"
        );
    });
}

#[test]
#[serial_test::serial(srt)]
fn outputs_the_feed_has_no_stream_for_do_not_hold_the_flow() {
    if elements_missing() {
        return;
    }
    reporting("fewer streams than outputs", |running| {
        let port = common::listener_port();
        let (pipeline, outputs) = playing_input(port, true, 4, false, &all_outputs(4));
        running.0.push(pipeline.clone());
        let caller = start_caller(port);
        running.0.push(caller.pipeline.clone());
        send(&pipeline, &caller, 2);
        // Two streams, so the first two tracks are fed.
        assert_all_flow(&pipeline, &caller, &outputs[..4], &String::new);
        assert_playing(&pipeline);
        for output in &outputs[4..] {
            assert_eq!(output.buffers(), 0, "{}", output.name);
        }
    });
}

#[test]
#[serial_test::serial(srt)]
fn an_absent_caller_does_not_hold_the_flow() {
    if elements_missing() {
        return;
    }
    for by_pid in [false, true] {
        let what = format!("absent caller, map_audio_by_pid={by_pid}");
        reporting(&what, |running| {
            let port = common::listener_port();
            let (pipeline, _outputs) = playing_input(port, true, 2, by_pid, &all_outputs(2));
            running.0.push(pipeline.clone());
            assert_playing(&pipeline);
            assert_no_error(&pipeline, "waiting");
        });
    }
}

/// Count the buffers that leave the input's element `name`.
fn count_buffers(pipeline: &gst::Pipeline, name: &str) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let writer = count.clone();
    let element = pipeline.by_name(name).unwrap();
    let pad = element.static_pad("src").unwrap();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        writer.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    count
}

/// A caller sends, leaves, and another one dials the same listener.
fn reconnect(encoded: bool, by_pid: bool, running: &mut Running) {
    let port = common::listener_port();
    let connect = if encoded {
        all_outputs(2)
    } else {
        ["audio_output_0", "audio_output_1"]
            .map(String::from)
            .to_vec()
    };
    let (pipeline, outputs) = playing_input(port, encoded, 2, by_pid, &connect);
    running.0.push(pipeline.clone());
    // Tell a failure at the SRT source from one in the video or audio path.
    let received = count_buffers(&pipeline, "tsin:srtsrc");
    let video = count_buffers(&pipeline, "tsin:video_output");
    let counts = || {
        format!(
            "srtsrc {} buffers, video {} buffers",
            received.load(Ordering::Relaxed),
            video.load(Ordering::Relaxed)
        )
    };
    let first = start_caller(port);
    running.0.push(first.pipeline.clone());
    send(&pipeline, &first, 2);
    assert_all_flow(&pipeline, &first, &outputs, &|| {
        format!("first caller: {}", counts())
    });
    first.pipeline.set_state(gst::State::Null).unwrap();
    // Let the listener notice the caller is gone before the next dials.
    std::thread::sleep(Duration::from_millis(700));
    let left = counts();
    let second = start_caller(port);
    running.0.push(second.pipeline.clone());
    send(&pipeline, &second, 2);
    let settled = counts();
    assert_all_flow(&pipeline, &second, &outputs, &|| {
        format!(
            "second caller: when the first left: {left}; 2 s into the second: {settled}; \
             now: {}",
            counts()
        )
    });
}

#[test]
#[serial_test::serial(srt)]
fn both_outputs_resume_when_the_caller_reconnects() {
    if elements_missing() {
        return;
    }
    let mut failed = Vec::new();
    // With the option off as the control: the same reconnect without the new
    // elements.
    for (encoded, by_pid) in [(true, false), (false, false), (true, true)] {
        let what = format!("reconnect, encoded_audio_outputs={encoded}, map_audio_by_pid={by_pid}");
        let result = catch_unwind(AssertUnwindSafe(|| {
            reporting(&what, |running| reconnect(encoded, by_pid, running))
        }));
        let passed = result.is_ok();
        let _ = writeln!(std::io::stderr(), "#1877 {what}: passed {passed}");
        if !passed {
            failed.push(what);
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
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
            for codec in ["as_arrived", "aac"] {
                // Without the encoded outputs the codec does nothing.
                properties.insert(
                    "encoded_audio_codec".to_string(),
                    PropertyValue::String(codec.to_string()),
                );
                assert_eq!(shape(&properties), expected, "option false, {codec}");
            }
            properties.remove("encoded_audio_codec");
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

/// With the encoded outputs and `as_arrived`, or no codec, the block is as it
/// was before the codec property. Lists from `main` at f794543b.
#[test]
#[serial_test::serial(srt)]
fn as_arrived_builds_the_encoded_outputs_as_before() {
    common::init_static_plugins();
    if !common::plugins_available(&["srtsrc", "decodebin", "identity"]) {
        return;
    }
    for tracks in [1usize, 2] {
        for by_pid in [false, true] {
            let mut pads = vec!["video_out Video video_output:src".to_string()];
            let mut elements = vec![
                "tsin:srtsrc srtsrc".to_string(),
                "tsin:decodebin decodebin".to_string(),
                "tsin:video_output identity".to_string(),
            ];
            let mut links = Vec::new();
            for k in 0..tracks {
                pads.push(format!("audio_out_{k} Audio audio_output_{k}:src"));
                let chain = [
                    format!("tsin:audioconvert_out_{k} audioconvert"),
                    format!("tsin:audioresample_out_{k} audioresample"),
                    format!("tsin:audio_output_{k} queue"),
                ];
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
                elements.extend(chain);
                links.push(format!(
                    "tsin:audioconvert_out_{k}:src tsin:audioresample_out_{k}:sink"
                ));
                links.push(format!(
                    "tsin:audioresample_out_{k}:src tsin:audio_output_{k}:sink"
                ));
            }
            for k in 0..tracks {
                pads.push(format!("audio_enc_out_{k} Audio audio_enc_output_{k}:src"));
            }
            links.push("tsin:srtsrc:src tsin:decodebin:sink".to_string());
            let expected = [pads, elements, links];

            let mut properties = HashMap::from([
                (
                    "encoded_audio_outputs".to_string(),
                    PropertyValue::Bool(true),
                ),
                (
                    "num_audio_tracks".to_string(),
                    PropertyValue::UInt(tracks as u64),
                ),
                ("map_audio_by_pid".to_string(), PropertyValue::Bool(by_pid)),
            ]);
            assert_eq!(
                shape(&properties),
                expected,
                "codec absent, by_pid={by_pid}"
            );
            properties.insert(
                "encoded_audio_codec".to_string(),
                PropertyValue::String("as_arrived".to_string()),
            );
            assert_eq!(shape(&properties), expected, "as_arrived, by_pid={by_pid}");
        }
    }
}
