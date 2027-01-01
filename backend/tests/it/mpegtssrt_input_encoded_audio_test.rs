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
//! Every pass runs under its own deadline and names its steps ([`Pass`]), so a
//! call that never returns fails the test and says where (#2182).
//!
//! With the option off, the block's pads, elements and links are compared
//! with a list taken from `main` before the option existed (`a5d2168c`).

use crate::audioenc_delay_test::aac_encoder_available;
use crate::common;
use crate::common::bounded::{pipeline_report, run_bounded, stage, Progress};
use crate::mpegtssrt_input_aac_to_tams_test::{
    add_tams_output, assert_no_error, caller, median, queue, read_back, tee_after, Caller, FPS,
    PIDS, RATE, REQUIRED, SECONDS, TOLERANCE_NS,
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

/// One pass of a test that runs under `run_bounded` (#2182): what a deadline
/// that fires names, and how long the pass took.
pub(crate) struct Pass<'a> {
    progress: &'a Progress,
    pub(crate) what: String,
    started: Instant,
}

impl<'a> Pass<'a> {
    pub(crate) fn begin(progress: &'a Progress, what: String) -> Self {
        Self {
            progress,
            what,
            started: Instant::now(),
        }
    }

    /// Name the step the pass takes next.
    pub(crate) fn at(&self, step: &str) {
        self.progress.at(format!("{}: {step}", self.what));
    }

    /// Add the state of `pipeline` to the failure if the pass times out.
    pub(crate) fn report_on_timeout(&self, pipeline: &gst::Pipeline) {
        self.progress.on_timeout(pipeline_report(pipeline));
    }

    /// Print how long the pass took, to hold against its bound.
    pub(crate) fn done(self) {
        let seconds = self.started.elapsed().as_secs_f64();
        common::skip_notice(&format!("#2182 {}: pass took {seconds:.1} s", self.what));
    }
}

/// The pipelines of a test, set to NULL in this order when dropped. The
/// receiver comes first, so it stops while its caller is still connected.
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

/// Run `body`, and write a panic to stderr before the pipelines it put in
/// `Running` are stopped. libtest's capture does not see this write.
fn reporting(what: &str, body: impl FnOnce(&mut Running)) {
    let mut running = Running(Vec::new(), what.to_string());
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
    assert_eq!(
        audio_decoders(&receiver.pipeline),
        2,
        "each track is decoded once"
    );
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
    run_bounded(|progress| {
        let pass = Pass::begin(progress, "recording the sound as it arrived".to_string());
        reporting(&pass.what, |running| {
            pass.at("start gateways");
            let runtime = runtime();
            let (original_gateway, _registered, original_segments, _recorded) =
                start_gateway(&runtime, Duration::ZERO);
            let (encoded_gateway, _registered, encoded_segments, _recorded) =
                start_gateway(&runtime, Duration::ZERO);

            pass.at("build input");
            let ctx = common::block::context();
            let port = common::listener_port();
            let receiver = receiver(port, &ctx, [&original_gateway, &encoded_gateway]);
            {
                let _guard = runtime.enter();
                common::block::run_setups(&ctx);
            }
            running.0.push(receiver.pipeline.clone());
            pass.report_on_timeout(&receiver.pipeline);
            pass.at("input PLAYING");
            receiver.pipeline.set_state(gst::State::Playing).unwrap();
            pass.at("build caller");
            let caller = caller(port);
            running.0.push(caller.pipeline.clone());
            pass.at("caller PLAYING");
            caller.pipeline.set_state(gst::State::Playing).unwrap();

            pass.at("waiting for flow");
            send(&receiver.pipeline, &caller, SECONDS);
            std::thread::sleep(Duration::from_millis(500));
            pass.at("pass-through check");
            check_outputs(&receiver);

            pass.at("stop drains");
            for drain in ctx.take_stop_drains() {
                drain();
            }
            pass.at("stopping input");
            receiver.pipeline.set_state(gst::State::Null).unwrap();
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
        pass.done();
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
    pass: &Pass,
    port: u16,
    encoded: bool,
    tracks: u64,
    by_pid: bool,
    connect: &[String],
) -> (gst::Pipeline, Vec<Output>, Trace) {
    pass.at("build input");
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
    let trace = Trace {
        started: Instant::now(),
        links: Arc::default(),
        warnings: Arc::default(),
    };
    watch_links(&pipeline, &trace);
    watch_warnings(&pipeline, "receiver", &trace);
    pass.report_on_timeout(&pipeline);
    pass.at("input PLAYING");
    pipeline.set_state(gst::State::Playing).unwrap();
    (pipeline, outputs, trace)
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

/// What one pad saw since the window began.
#[derive(Default)]
struct Seen {
    buffers: AtomicUsize,
    discont: AtomicUsize,
    segments: AtomicUsize,
}

impl Seen {
    fn buffer(&self, buffer: &gst::BufferRef) {
        self.buffers.fetch_add(1, Ordering::Relaxed);
        if buffer.flags().contains(gst::BufferFlags::DISCONT) {
            self.discont.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn buffers(&self) -> usize {
        self.buffers.load(Ordering::Relaxed)
    }
}

/// One watched pad.
struct Watched {
    pad: gst::Pad,
    seen: Arc<Seen>,
    /// The pad's offset when the window began.
    offset: i64,
}

/// Count what passes `pad` (#2013). A buffer probe, in the test only: when an
/// output stops, it is the one way to tell which link stopped. The callback
/// only adds to atomics.
fn watch(pad: gst::Pad) -> Watched {
    let seen = Arc::new(Seen::default());
    let writer = seen.clone();
    let kinds = gst::PadProbeType::BUFFER
        | gst::PadProbeType::BUFFER_LIST
        | gst::PadProbeType::EVENT_DOWNSTREAM;
    pad.add_probe(kinds, move |_, info| {
        if let Some(buffer) = info.buffer() {
            writer.buffer(buffer);
        } else if let Some(list) = info.buffer_list() {
            for buffer in list.iter() {
                writer.buffer(buffer);
            }
        } else if let Some(gst::EventView::Segment(_)) = info.event().map(|e| e.view()) {
            writer.segments.fetch_add(1, Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });
    let offset = pad.offset();
    Watched { pad, seen, offset }
}

fn inside_decodebin(element: &gst::Element) -> bool {
    let mut parent = element.parent();
    while let Some(object) = parent {
        let Ok(element) = object.downcast::<gst::Element>() else {
            return false;
        };
        if factory_name(&element) == "decodebin" {
            return true;
        }
        parent = element.parent();
    }
    false
}

/// The elements of the audio path: those the block names for audio, the
/// demuxer, and every `decodebin` with what is inside it (which includes the
/// picture's chain).
fn audio_path(pipeline: &gst::Pipeline) -> Vec<gst::Element> {
    pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|e| {
            e.name().starts_with("tsin:audio")
                || ["tsdemux", "decodebin"].contains(&factory_name(e).as_str())
                || inside_decodebin(e)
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

/// What is recorded from before the pipeline plays.
struct Trace {
    started: Instant,
    /// Every link and unlink at the sink pads the block links a stream into.
    links: Arc<Mutex<Vec<String>>>,
    /// Bus warnings, the caller's too. `assert_no_error` drops them.
    warnings: Arc<Mutex<Vec<String>>>,
}

fn watch_links(pipeline: &gst::Pipeline, trace: &Trace) {
    let names = (0..4).flat_map(|k| {
        [
            format!("tsin:audioconvert_out_{k}"),
            format!("tsin:audio_enc_output_{k}"),
            format!("tsin:audio_output_{k}"),
        ]
    });
    for name in names {
        let Some(pad) = pipeline.by_name(&name).and_then(|e| e.static_pad("sink")) else {
            continue;
        };
        let (writer, started) = (trace.links.clone(), trace.started);
        pad.connect_linked(move |pad, peer| {
            writer.lock().unwrap().push(format!(
                "{:?}: linked {} -> {}",
                started.elapsed(),
                pad_path(peer),
                pad_path(pad)
            ));
        });
        let (writer, started) = (trace.links.clone(), trace.started);
        pad.connect_unlinked(move |pad, peer| {
            writer.lock().unwrap().push(format!(
                "{:?}: unlinked {} -> {}",
                started.elapsed(),
                pad_path(peer),
                pad_path(pad)
            ));
        });
    }
}

fn watch_warnings(pipeline: &gst::Pipeline, what: &'static str, trace: &Trace) {
    let bus = pipeline.bus().unwrap();
    let (writer, started) = (trace.warnings.clone(), trace.started);
    bus.enable_sync_message_emission();
    bus.connect_sync_message(Some("warning"), move |_, message| {
        if let gst::MessageView::Warning(warning) = message.view() {
            writer.lock().unwrap().push(format!(
                "{:?}: {what}, from {:?}: {} ({:?})",
                started.elapsed(),
                message.src().map(|s| s.name()),
                warning.error(),
                warning.debug()
            ));
        }
    });
}

/// `srtsrc`'s statistics, with those of each caller.
fn srt_stats(pipeline: &gst::Pipeline) -> String {
    let Some(src) = pipeline.by_name("tsin:srtsrc") else {
        return "no srtsrc".to_string();
    };
    let value = src.property_value("stats");
    let Ok(stats) = value.get::<gst::Structure>() else {
        return format!("not a structure: {value:?}");
    };
    let mut report = format!("{stats:?}");
    // The type of `callers` differs between GStreamer versions.
    let mut callers = Vec::new();
    if let Ok(array) = stats.get::<gst::glib::ValueArray>("callers") {
        callers.extend(array.iter().filter_map(|v| v.get::<gst::Structure>().ok()));
    } else if let Ok(array) = stats.get::<gst::Array>("callers") {
        let values = array.as_slice().iter();
        callers.extend(values.filter_map(|v| v.get::<gst::Structure>().ok()));
    } else if let Ok(list) = stats.get::<gst::List>("callers") {
        let values = list.as_slice().iter();
        callers.extend(values.filter_map(|v| v.get::<gst::Structure>().ok()));
    }
    for caller in callers {
        report += &format!("\n    caller: {caller:?}");
    }
    report
}

/// The window in which every output has to get more buffers.
struct Window {
    began: Duration,
    /// The audio path of the receiver.
    path: Vec<Watched>,
    /// What the caller feeds into its muxer, PIDs 0x42 and 0x43.
    sent: Vec<Watched>,
    srt_stats: String,
}

impl Window {
    fn start(pipeline: &gst::Pipeline, caller: &Caller, trace: &Trace) -> Self {
        watch_warnings(&caller.pipeline, "caller", trace);
        let sent = caller
            .pipeline
            .iterate_recurse()
            .into_iter()
            .flatten()
            .filter(|e| factory_name(e) == "mpegtsmux")
            .flat_map(|mux| ["sink_66", "sink_67"].map(|name| mux.static_pad(name)))
            .flatten()
            .map(watch)
            .collect();
        let path = audio_path(pipeline)
            .iter()
            .flat_map(|element| element.pads())
            .map(watch)
            .collect();
        Window {
            began: trace.started.elapsed(),
            path,
            sent,
            srt_stats: srt_stats(pipeline),
        }
    }

    /// One line, for a window that passed too.
    fn summary(&self) -> String {
        let sent: Vec<usize> = self.sent.iter().map(|w| w.seen.buffers()).collect();
        let demuxed: Vec<String> = self
            .path
            .iter()
            .filter(|w| is_demuxed_audio(&w.pad))
            .map(|w| format!("{} {}", w.pad.name(), w.seen.buffers()))
            .collect();
        format!(
            "{} pads watched, caller fed {sent:?}, tsdemux gave {demuxed:?}",
            self.path.len()
        )
    }

    fn report(&self, pipeline: &gst::Pipeline, trace: &Trace) -> String {
        let mut report = format!("window began at {:?}\ncaller:\n", self.began);
        for entry in &self.sent {
            report += &format!(
                "  {}: {} buffers in the window\n",
                pad_path(&entry.pad),
                entry.seen.buffers()
            );
        }
        report += &format!("srtsrc stats when the window began: {}\n", self.srt_stats);
        report += &format!("srtsrc stats now: {}\n", srt_stats(pipeline));
        report += "audio path:\n";
        for entry in &self.path {
            let pad = &entry.pad;
            let flags = pad.pad_flags();
            let factory = pad.parent_element().map(|e| factory_name(&e));
            report += &format!(
                "  {} {factory:?}: {} buffers in the window, peer {:?}, last flow {:?}, \
                 EOS {}, flushing {}, blocked {}\n",
                pad_path(pad),
                entry.seen.buffers(),
                pad.peer().map(|p| pad_path(&p)),
                pad.last_flow_result(),
                flags.contains(gst::PadFlags::EOS),
                flags.contains(gst::PadFlags::FLUSHING),
                pad.is_blocked()
            );
            if is_demuxed_audio(pad) {
                report += &format!(
                    "    DISCONT {}, segment events {}, offset {} then, {} now\n",
                    entry.seen.discont.load(Ordering::Relaxed),
                    entry.seen.segments.load(Ordering::Relaxed),
                    entry.offset,
                    pad.offset()
                );
            }
        }
        for pad in audio_path(pipeline).iter().flat_map(|e| e.pads()) {
            if !self.path.iter().any(|entry| entry.pad == pad) {
                report += &format!(
                    "  {}: added after the count began, peer {:?}\n",
                    pad_path(&pad),
                    pad.peer().map(|p| pad_path(&p))
                );
            }
        }
        report += "links:\n";
        for line in trace.links.lock().unwrap().iter() {
            report += &format!("  {line}\n");
        }
        report += "warnings:\n";
        for line in trace.warnings.lock().unwrap().iter() {
            report += &format!("  {line}\n");
        }
        report
    }
}

fn is_demuxed_audio(pad: &gst::Pad) -> bool {
    pad.name().starts_with("audio")
        && pad
            .parent_element()
            .is_some_and(|e| factory_name(&e) == "tsdemux")
}

/// Every output in `outputs` got more buffers from two seconds of `caller`.
/// `more` adds to the failure message, as does what `Window` saw.
fn assert_all_flow(
    pipeline: &gst::Pipeline,
    trace: &Trace,
    caller: &Caller,
    outputs: &[Output],
    more: &dyn Fn() -> String,
) {
    let window = Window::start(pipeline, caller, trace);
    let before: Vec<usize> = outputs.iter().map(Output::buffers).collect();
    send(pipeline, caller, 2);
    let stopped: Vec<&str> = outputs
        .iter()
        .zip(before)
        .filter(|(output, before)| output.buffers() <= *before)
        .map(|(output, _)| output.name.as_str())
        .collect();
    let _ = writeln!(std::io::stderr(), "#2013 window: {}", window.summary());
    assert!(
        stopped.is_empty(),
        "stopped: {stopped:?}\n{}\n{}\n{}",
        more(),
        state_report(pipeline, outputs),
        window.report(pipeline, trace)
    );
}

fn elements_missing() -> bool {
    common::init_static_plugins();
    let decode = ["decodebin", "audioresample", "fakesink"];
    !common::plugins_available(REQUIRED)
        || !common::plugins_available(&decode)
        || !aac_encoder_available()
}

fn start_caller(pass: &Pass, port: u16) -> Caller {
    pass.at("build caller");
    let caller = caller(port);
    pass.at("caller PLAYING");
    caller.pipeline.set_state(gst::State::Playing).unwrap();
    caller
}

#[test]
#[serial_test::serial(srt)]
fn in_arrival_order_both_outputs_of_a_track_carry_one_stream() {
    if elements_missing() {
        return;
    }
    run_bounded(|progress| {
        let pass = Pass::begin(progress, "arrival order".to_string());
        reporting(&pass.what, |running| {
            let port = common::listener_port();
            let (pipeline, outputs, trace) =
                playing_input(&pass, port, true, 2, false, &all_outputs(2));
            running.0.push(pipeline.clone());
            let caller = start_caller(&pass, port);
            running.0.push(caller.pipeline.clone());
            pass.at("waiting for flow");
            send(&pipeline, &caller, 2);
            assert_all_flow(&pipeline, &trace, &caller, &outputs, &String::new);
            pass.at("pass-through check");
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
        pass.done();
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
            run_bounded(move |progress| {
                let pass = Pass::begin(progress, what);
                reporting(&pass.what, |running| {
                    let port = common::listener_port();
                    // Track 0 has no decoded consumer, track 1 none for the sound
                    // as it arrived.
                    let connect = ["audio_enc_output_0", "audio_output_1"].map(String::from);
                    let (pipeline, outputs, trace) =
                        playing_input(&pass, port, true, 2, by_pid, &connect);
                    running.0.push(pipeline.clone());
                    let caller = start_caller(&pass, port);
                    running.0.push(caller.pipeline.clone());
                    pass.at("waiting for flow");
                    send(&pipeline, &caller, 2);
                    assert_all_flow(&pipeline, &trace, &caller, &outputs, &String::new);
                    pass.at("pass-through check");
                    assert_playing(&pipeline);
                });
                pass.done();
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
    run_bounded(|progress| {
        let pass = Pass::begin(progress, "shared streams".to_string());
        reporting(&pass.what, |running| {
            let port = common::listener_port();
            let (pipeline, outputs, trace) =
                playing_input(&pass, port, true, 4, true, &all_outputs(4));
            running.0.push(pipeline.clone());
            let caller = start_caller(&pass, port);
            running.0.push(caller.pipeline.clone());
            pass.at("waiting for flow");
            send(&pipeline, &caller, 2);
            assert_all_flow(&pipeline, &trace, &caller, &outputs, &String::new);
            pass.at("pass-through check");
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
        pass.done();
    });
}

#[test]
#[serial_test::serial(srt)]
fn outputs_the_feed_has_no_stream_for_do_not_hold_the_flow() {
    if elements_missing() {
        return;
    }
    run_bounded(|progress| {
        let pass = Pass::begin(progress, "fewer streams than outputs".to_string());
        reporting(&pass.what, |running| {
            let port = common::listener_port();
            let (pipeline, outputs, trace) =
                playing_input(&pass, port, true, 4, false, &all_outputs(4));
            running.0.push(pipeline.clone());
            let caller = start_caller(&pass, port);
            running.0.push(caller.pipeline.clone());
            pass.at("waiting for flow");
            send(&pipeline, &caller, 2);
            // Two streams, so the first two tracks are fed.
            assert_all_flow(&pipeline, &trace, &caller, &outputs[..4], &String::new);
            pass.at("pass-through check");
            assert_playing(&pipeline);
            for output in &outputs[4..] {
                assert_eq!(output.buffers(), 0, "{}", output.name);
            }
        });
        pass.done();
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
        run_bounded(move |progress| {
            let pass = Pass::begin(progress, what);
            reporting(&pass.what, |running| {
                let port = common::listener_port();
                let (pipeline, _outputs, _trace) =
                    playing_input(&pass, port, true, 2, by_pid, &all_outputs(2));
                running.0.push(pipeline.clone());
                pass.at("pass-through check");
                assert_playing(&pipeline);
                assert_no_error(&pipeline, "waiting");
            });
            pass.done();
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
fn reconnect(pass: &Pass, encoded: bool, by_pid: bool, running: &mut Running) {
    let port = common::listener_port();
    let connect = if encoded {
        all_outputs(2)
    } else {
        ["audio_output_0", "audio_output_1"]
            .map(String::from)
            .to_vec()
    };
    let (pipeline, outputs, trace) = playing_input(pass, port, encoded, 2, by_pid, &connect);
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
    let first = start_caller(pass, port);
    running.0.push(first.pipeline.clone());
    pass.at("waiting for flow from the first caller");
    send(&pipeline, &first, 2);
    assert_all_flow(&pipeline, &trace, &first, &outputs, &|| {
        format!("first caller: {}", counts())
    });
    pass.at("stopping the first caller");
    first.pipeline.set_state(gst::State::Null).unwrap();
    // Let the listener notice the caller is gone before the next dials.
    std::thread::sleep(Duration::from_millis(700));
    let left = counts();
    let second = start_caller(pass, port);
    running.0.push(second.pipeline.clone());
    pass.at("waiting for flow from the second caller");
    send(&pipeline, &second, 2);
    let settled = counts();
    assert_all_flow(&pipeline, &trace, &second, &outputs, &|| {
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
            let what = what.clone();
            run_bounded(move |progress| {
                let pass = Pass::begin(progress, what);
                reporting(&pass.what, |running| {
                    reconnect(&pass, encoded, by_pid, running)
                });
                pass.done();
            });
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
            run_bounded(move |progress| {
                let what = format!("as before, decode={decode} tracks={tracks}");
                let pass = Pass::begin(progress, what);
                pass.at("build input");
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
                pass.done();
            });
        }
    }
}
