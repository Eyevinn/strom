//! `builtin.whep_input` rebuilds a lost session in place: `whepsrc` (#1356) and
//! `whepclientsrc` (#1358), each in its own test, through the same rig.
//!
//! Strom's own `builtin.whep_output` hosts the WHEP endpoint on localhost, fed
//! by live test sources. A WHEP Input built through its real builder pulls
//! from it. The test stops the server pipeline and starts a new one on the same
//! port, twice in a row, and requires that:
//! - the client pipeline stays PLAYING while the server is down, and neither
//!   output sees EOS;
//! - audio and video arrive at the block's outputs again, within
//!   [`RECOVERY_BOUND`], without the client pipeline being restarted;
//! - the session element of the lost session is NULL and out of the pipeline
//!   once it is replaced (not finalized: upstream keeps the element alive, see
//!   `docs/UPSTREAM_NOTES.md` and the last test here).
//!
//! The leak of failed attempts against a server that is down is measured in
//! `tests/whep_input_failed_attempts_test.rs`, its own test binary.
//!
//! The tests of a WHEP Input inside a flow (#1990) are here too: they read
//! what Strom logs on GStreamer's threads, which takes a process-wide
//! subscriber.

pub mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use common::bounded::{run_async_within, stage};
use common::whep_input_flow::WhepInputFlow;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_webrtc::{WebRTCICEConnectionState, WebRTCPeerConnectionState};
use strom::blocks::builtin::get_builder;
use strom::events::EventBroadcaster;
use strom_types::flow::{BlockHealthCause, BlockHealthStatus};
use strom_types::{PropertyValue, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;

/// Elements this test needs on top of the statically linked WebRTC plugins;
/// the same set `whep_input_video_test.rs` uses, all in the CI package list.
const REQUIRED: &[&str] = &[
    "nicesrc",
    "nicesink",
    "videotestsrc",
    "audiotestsrc",
    "x264enc",
    "avdec_h264",
    "opusenc",
    "opusdec",
    "decodebin",
    "liveadder",
    "tee",
    "appsink",
];

/// Longest time from the server going down to media at the outputs again.
/// The client has to notice (libnice takes about 40 s to report ICE failure
/// with a silent peer), wait one backoff step, and negotiate.
const RECOVERY_BOUND: Duration = Duration::from_secs(120);

/// How long the server stays down before the new one starts, so the client
/// pipeline is observed while it has no session.
const DOWN_TIME: Duration = Duration::from_secs(3);

/// Warnings and errors Strom has logged in this process, from every thread.
static STROM_LOG: Mutex<String> = Mutex::new(String::new());

/// A `tracing` writer that appends to [`STROM_LOG`] and to stderr.
struct StromLog;

impl std::io::Write for StromLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        STROM_LOG
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_str(&String::from_utf8_lossy(buf));
        std::io::stderr().write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Where [`STROM_LOG`] ends now.
fn log_mark() -> usize {
    STROM_LOG
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len()
}

/// What Strom has logged since `mark`.
fn log_since(mark: usize) -> String {
    let log = STROM_LOG.lock().unwrap_or_else(PoisonError::into_inner);
    log[mark..].to_string()
}

/// #1990: no line logged since `mark` reports a failed link or video relink.
/// The tests run one at a time, so the lines are the calling test's.
fn assert_no_link_errors(mark: usize, when: &str) {
    let log = log_since(mark);
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("WasLinked") || l.contains("failed to relink"))
        .collect();
    assert!(lines.is_empty(), "{when}: {lines:#?}");
}

/// The process-wide set-up of this binary. Every test calls it, directly or
/// through [`available`], before it builds any GStreamer object; the others wait
/// in the `Once` until it is done (#1691).
///
/// - The log capture swaps GStreamer's log functions, so it goes in while no
///   test has an element yet.
/// - The `tracing` subscriber is global, since Strom logs from GStreamer's
///   threads (#1990).
/// - The GPU probe creates an EGL context, so it runs once, as at server
///   start-up, and not in several tests side by side (#1646).
fn init_process() {
    static ONCE: Once = Once::new();
    // Outside the `Once`: each calling test is listed in the SIGABRT report.
    common::init_static_plugins();
    ONCE.call_once(|| {
        capture_gstreamer_debug();
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(|| StromLog)
                .finish(),
        )
        .expect("nothing else in this binary installs a subscriber");
        strom::gpu::detect_gpu_capabilities();
    });
}

fn available() -> bool {
    init_process();
    common::plugins_available(REQUIRED)
}

/// A WHEP Output fed by live test sources.
struct Server {
    pipeline: gst::Pipeline,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Server {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/whep/endpoint", self.port)
    }
}

/// Start a server for `endpoint`. With `port`, it listens there instead of on
/// the free port the block picked, so a client can find the restarted server.
fn start_server(endpoint: &str, port: Option<u16>) -> Server {
    let props: HashMap<String, PropertyValue> = [
        (
            "endpoint_id".to_string(),
            PropertyValue::String(endpoint.to_string()),
        ),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
    ]
    .into();
    let ctx = common::block::context();
    let built = get_builder("builtin.whep_output")
        .expect("whep_output builder")
        .build("srv", &props, &ctx)
        .expect("WHEP Output builds");
    let mut port_in_use = ctx
        .take_whep_endpoints()
        .first()
        .expect("WHEP Output registers an endpoint")
        .internal_port;

    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    if let Some(port) = port {
        let sink = &by_id["srv:whepserversink"];
        let signaller = sink.property::<gst::glib::Object>("signaller");
        signaller.set_property("host-addr", format!("http://127.0.0.1:{}", port));
        port_in_use = port;
    }

    let vsrc = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let vcaps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "I420")
                .field("width", 320i32)
                .field("height", 240i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()
        .unwrap();
    // H.264 encoded here, constrained baseline with frequent keyframes: what a
    // WebRTC receiver takes, and WHEP Output passes it through.
    let venc = gst::ElementFactory::make("x264enc")
        .property_from_str("tune", "zerolatency")
        .property("key-int-max", 30u32)
        .build()
        .unwrap();
    let hcaps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-h264")
                .field("profile", "constrained-baseline")
                .build(),
        )
        .build()
        .unwrap();
    let asrc = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    pipeline
        .add_many([&vsrc, &vcaps, &venc, &hcaps, &asrc])
        .unwrap();
    gst::Element::link_many([&vsrc, &vcaps, &venc, &hcaps]).unwrap();
    hcaps.link(&by_id["srv:video_queue"]).unwrap();
    asrc.link(&by_id["srv:audio_queue"]).unwrap();
    drop(by_id);

    pipeline
        .set_state(gst::State::Playing)
        .expect("WHEP Output pipeline starts");

    // whepserversink starts its HTTP server only after codec discovery; a
    // client that posts its offer before then is refused.
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::net::TcpStream::connect(("127.0.0.1", port_in_use)).is_err() {
        assert!(
            Instant::now() < deadline,
            "WHEP Output never started serving on port {}",
            port_in_use
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Server {
        pipeline,
        port: port_in_use,
    }
}

/// What one block output has delivered.
#[derive(Default)]
struct Counter {
    /// Buffers the appsink rendered (`new_sample`, only in PLAYING).
    buffers: AtomicU64,
    /// Buffers the appsink prerolled on (`new_preroll`, also in PAUSED).
    prerolled: AtomicU64,
    eos: AtomicBool,
}

/// An appsink that counts buffers and notes EOS, with no pad probe: the
/// callbacks are the appsink's own API.
fn counting_sink(counter: &Arc<Counter>) -> gst_app::AppSink {
    let on_sample = Arc::clone(counter);
    let on_preroll = Arc::clone(counter);
    let on_eos = Arc::clone(counter);
    gst_app::AppSink::builder()
        .sync(false)
        .callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_preroll(move |sink| {
                    let _ = sink.pull_preroll();
                    on_preroll.prerolled.fetch_add(1, Ordering::SeqCst);
                    Ok(gst::FlowSuccess::Ok)
                })
                .new_sample(move |sink| {
                    let _ = sink.pull_sample();
                    on_sample.buffers.fetch_add(1, Ordering::SeqCst);
                    Ok(gst::FlowSuccess::Ok)
                })
                .eos(move |_| {
                    on_eos.eos.store(true, Ordering::SeqCst);
                })
                .build(),
        )
        .build()
}

/// The most GStreamer debug lines a timeout report carries (the last ones).
const DEBUG_LINES: usize = 200;

/// The debug categories captured, and how far each is raised.
const DEBUG_CATEGORIES: [(&str, gst::DebugLevel); 4] = [
    ("GST_STATES", gst::DebugLevel::Info),
    ("GST_PADS", gst::DebugLevel::Info),
    ("GST_ELEMENT_PADS", gst::DebugLevel::Debug),
    ("decodebin", gst::DebugLevel::Info),
];

/// The last state and pad messages about decoders, from every test of this
/// binary, interleaved.
static DEBUG_LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Keep what GStreamer logs about a decodebin's state changes and pad
/// activation, and every warning and error of those categories, so a decoder that fails
/// to start says why (#1603): the bus shows only that it did not get to PAUSED.
///
/// Called from [`init_process`] only, so that no element exists yet.
///
/// The thresholds and log functions are process-wide, which this file's own
/// test target allows. The default log function is removed so the raised
/// thresholds do not fill the CI log; with `GST_DEBUG` set, nothing is changed.
fn capture_gstreamer_debug() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("GST_DEBUG").is_some() {
            return;
        }
        gst::log::remove_default_log_function();
        // Never removed: it lasts as long as the test process.
        let _ = gst::log::add_log_function(
            |category, level, _file, function, _line, object, message| {
                if !DEBUG_CATEGORIES.iter().any(|c| c.0 == category.name()) {
                    return;
                }
                let object = object.map(|o| o.to_string()).unwrap_or_default();
                let about_a_decoder = object.contains("decodebin") || object.contains("typefind");
                let severe = matches!(level, gst::DebugLevel::Error | gst::DebugLevel::Warning);
                if !about_a_decoder && !severe {
                    return;
                }
                let text = message.get().map(|m| m.to_string()).unwrap_or_default();
                let line = format!("{level:?} {} {function} {object}: {text}", category.name());
                if let Ok(mut lines) = DEBUG_LOG.lock() {
                    if lines.len() >= DEBUG_LINES {
                        lines.pop_front();
                    }
                    lines.push_back(line);
                }
            },
        );
        for (name, level) in DEBUG_CATEGORIES {
            gst::log::set_threshold_for_name(name, level);
        }
    });
}

/// The WHEP Input pipeline under test.
struct Client {
    pipeline: gst::Pipeline,
    /// The element id of the block's bin, which holds the session element.
    session_bin: String,
    audio: Arc<Counter>,
    video: Arc<Counter>,
    /// State-change, error and warning messages the pipeline's bus saw, newest
    /// last, kept so a failed check can name the element that posted them.
    bus_log: Arc<Mutex<Vec<String>>>,
    /// The block's decoders and stream identities, for #1338.
    decoders: Decoders,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.decoders.unwatch(&self.pipeline);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Build the client through the real builder, with both outputs linked. The
/// setup hooks run after linking, as the pipeline manager runs them; they
/// start the reconnect supervisor.
fn build_client(url: &str, implementation: &str) -> Client {
    let props: HashMap<String, PropertyValue> = [
        (
            "whep_endpoint".to_string(),
            PropertyValue::String(url.to_string()),
        ),
        (
            "implementation".to_string(),
            PropertyValue::String(implementation.to_string()),
        ),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
    ]
    .into();
    let builder = get_builder("builtin.whep_input").expect("whep_input builder");
    let pads = builder
        .get_external_pads(&props)
        .expect("WHEP Input has dynamic pads");
    let video_pad = pads
        .outputs
        .iter()
        .find(|p| p.name == "video_out")
        .expect("video_out is exposed");
    let audio_pad = pads
        .outputs
        .iter()
        .find(|p| p.name == "audio_out")
        .expect("audio_out is exposed");

    let ctx = common::block::context();
    let built = builder
        .build("cli", &props, &ctx)
        .expect("WHEP Input builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    let audio = Arc::new(Counter::default());
    let video = Arc::new(Counter::default());
    for (pad, counter) in [(audio_pad, &audio), (video_pad, &video)] {
        let sink = counting_sink(counter);
        pipeline.add(&sink).unwrap();
        by_id[&format!("cli:{}", pad.internal_element_id)]
            .link_pads(
                Some(&pad.internal_pad_name),
                sink.upcast_ref::<gst::Element>(),
                None,
            )
            .expect("link block output");
    }

    let decoders = Decoders::default();
    decoders.watch(&pipeline);

    let bus_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let started = Instant::now();
    if let Some(bus) = pipeline.bus() {
        let log = Arc::clone(&bus_log);
        let decoders = decoders.clone();
        bus.set_sync_handler(move |_, msg| {
            use gst::MessageView;
            decoders.note_typefind_error(msg);
            let what = match msg.view() {
                MessageView::AsyncStart(_) => "async-start".to_string(),
                MessageView::AsyncDone(_) => "async-done".to_string(),
                MessageView::Latency(_) => "latency".to_string(),
                // An error from a child also marks every bin above it as
                // failed, which the element states alone do not explain.
                MessageView::Error(e) => format!("error: {} ({:?})", e.error(), e.debug()),
                MessageView::Warning(w) => format!("warning: {} ({:?})", w.error(), w.debug()),
                MessageView::Eos(_) => "eos".to_string(),
                MessageView::RequestState(r) => {
                    format!("request-state {:?}", r.requested_state())
                }
                MessageView::StateChanged(s) => {
                    format!(
                        "{:?}->{:?} (pending {:?})",
                        s.old(),
                        s.current(),
                        s.pending()
                    )
                }
                _ => return gst::BusSyncReply::Pass,
            };
            let src = msg
                .src()
                .map(|s| s.path_string().to_string())
                .unwrap_or_default();
            // Only the pipeline's and a block bin's own changes, to keep it short.
            let depth = src.matches('/').count();
            if matches!(msg.view(), MessageView::StateChanged(_)) && depth > 2 {
                return gst::BusSyncReply::Pass;
            }
            note(&log, started, format!("{} {}", src, what));
            gst::BusSyncReply::Pass
        });
    }

    // Name the pad a flush or EOS comes through: an appsink that sees a
    // flush-stop in PLAYING loses its state (PAUSED, pending PLAYING) until
    // the next buffer prerolls it, and with no media coming that is for good.
    // The probes sit on the outputs, on the liveadder's output and on each
    // liveadder input, so the first hop that carries the event shows where it
    // starts.
    for sink in pipeline.children() {
        if sink.is::<gst_app::AppSink>() {
            if let Some(pad) = sink.static_pad("sink") {
                trace_events(&pad, &bus_log, started);
            }
        }
    }
    if let Some(liveadder) = by_id.get("cli:liveadder") {
        if let Some(pad) = liveadder.static_pad("src") {
            trace_events(&pad, &bus_log, started);
        }
        let log = Arc::clone(&bus_log);
        liveadder.connect_pad_added(move |_, pad| trace_events(pad, &log, started));
    }

    common::block::run_setups(&ctx);
    pipeline
        .set_state(gst::State::Playing)
        .expect("WHEP Input pipeline starts");
    // `by_id` and `built` hold the elements strongly; the test must see the
    // old whepsrc go, so neither outlives this function.
    drop(by_id);
    drop(built);
    Client {
        pipeline,
        session_bin: format!("cli:{}", implementation),
        audio,
        video,
        bus_log,
        decoders,
    }
}

fn note(log: &Arc<Mutex<Vec<String>>>, started: Instant, text: String) {
    if let Ok(mut log) = log.lock() {
        if log.len() < 400 {
            log.push(format!("{:?} {}", started.elapsed(), text));
        }
    }
}

/// Log flush and EOS events that pass `pad`, downstream. The probe does not
/// hold a GStreamer object.
fn trace_events(pad: &gst::Pad, log: &Arc<Mutex<Vec<String>>>, started: Instant) {
    let log = Arc::clone(log);
    pad.add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH,
        move |pad, info| {
            if let Some(gst::PadProbeData::Event(ref event)) = info.data {
                if matches!(
                    event.type_(),
                    gst::EventType::FlushStart | gst::EventType::FlushStop | gst::EventType::Eos
                ) {
                    let path = pad
                        .parent()
                        .map(|p| p.path_string().to_string())
                        .unwrap_or_default();
                    note(
                        &log,
                        started,
                        format!("{}:{} event {:?}", path, pad.name(), event.type_()),
                    );
                }
            }
            gst::PadProbeReturn::Pass
        },
    );
}

/// What passed a decodebin's sink pad, counted by a probe on it.
#[derive(Default)]
struct SinkCounts {
    caps_seen: AtomicBool,
    buffers: AtomicU64,
    buffers_before_caps: AtomicU64,
}

/// A decoder or a stream identity of the block, held weakly.
struct Watched {
    element: gst::glib::WeakRef<gst::Element>,
    name: String,
    /// The probe on a decodebin's sink pad and what it counts; `None` for an
    /// identity.
    probe: Option<(
        gst::glib::WeakRef<gst::Pad>,
        gst::PadProbeId,
        Arc<SinkCounts>,
    )>,
}

/// The most typefind errors a report keeps the pad state of.
const TYPEFIND_REPORTS: usize = 4;

/// Diagnostic for #1338 ("Could not determine type of stream"): the sink pad
/// of every decodebin the block adds, and the src pad of every stream identity,
/// to tell data that arrived before any caps from caps that could not be typed.
#[derive(Clone, Default)]
struct Decoders {
    watched: Arc<Mutex<Vec<Watched>>>,
    /// The pad state at each typefind error, taken before the session is torn
    /// down.
    at_errors: Arc<Mutex<Vec<String>>>,
    handler: Arc<Mutex<Option<gst::glib::SignalHandlerId>>>,
}

impl Decoders {
    /// Watch the elements added to `pipeline` from now on. A decodebin gets its
    /// probe as it is added, before it is linked, so no buffer is missed.
    fn watch(&self, pipeline: &gst::Pipeline) {
        let watched = Arc::clone(&self.watched);
        let id = pipeline.connect_deep_element_added(move |_, _, element| {
            let Some(factory) = element.factory() else {
                return;
            };
            let name = element.name().to_string();
            // `cli:decodebin_N`, `cli:video_decodebin_N_M`.
            let factory = factory.name();
            let is_decodebin = factory == "decodebin" && name.contains("decodebin_");
            let is_identity = factory == "identity" && name.contains("stream_identity_");
            if !is_decodebin && !is_identity {
                return;
            }
            let probe = if is_decodebin {
                element.static_pad("sink").and_then(|pad| {
                    let counts = Arc::new(SinkCounts::default());
                    count_buffers_before_caps(&pad, &counts).map(|id| (pad.downgrade(), id, counts))
                })
            } else {
                None
            };
            if let Ok(mut watched) = watched.lock() {
                watched.push(Watched {
                    element: element.downgrade(),
                    name,
                    probe,
                });
            }
        });
        if let Ok(mut handler) = self.handler.lock() {
            *handler = Some(id);
        }
    }

    /// Disconnect the handler and remove the probes, before the pipeline stops.
    fn unwatch(&self, pipeline: &gst::Pipeline) {
        if let Some(id) = self.handler.lock().ok().and_then(|mut h| h.take()) {
            pipeline.disconnect(id);
        }
        if let Ok(mut watched) = self.watched.lock() {
            for (pad, id, _) in watched.drain(..).filter_map(|w| w.probe) {
                if let Some(pad) = pad.upgrade() {
                    pad.remove_probe(id);
                }
            }
        }
    }

    /// The pads of every watched element, one line each.
    fn report(&self) -> String {
        let Ok(watched) = self.watched.lock() else {
            return "decoder list is poisoned".to_string();
        };
        let mut lines = Vec::new();
        for entry in watched.iter() {
            let pad_name = if entry.probe.is_some() { "sink" } else { "src" };
            let pad = entry
                .element
                .upgrade()
                .and_then(|element| element.static_pad(pad_name));
            let mut line = format!(
                "{} {} pad: {}",
                entry.name,
                pad_name,
                pad.map(|pad| pad_report(&pad))
                    .unwrap_or_else(|| "element is gone".to_string())
            );
            if let Some((_, _, counts)) = &entry.probe {
                line.push_str(&format!(
                    ", {} of {} buffers before its first caps event (caps event seen: {})",
                    counts.buffers_before_caps.load(Ordering::SeqCst),
                    counts.buffers.load(Ordering::SeqCst),
                    counts.caps_seen.load(Ordering::SeqCst)
                ));
            }
            lines.push(line);
        }
        if lines.is_empty() {
            return "no decodebin or stream identity was added".to_string();
        }
        lines.join("\n")
    }

    /// From the bus sync handler: when a typefind posts an error, keep the pad
    /// state as it is now and print it, so it reaches the log even if the test
    /// passes. The error tears the session down, and the pads lose their sticky
    /// events with it.
    fn note_typefind_error(&self, msg: &gst::Message) {
        use std::io::Write as _;

        if !matches!(msg.view(), gst::MessageView::Error(_)) {
            return;
        }
        let Some(source) = msg.src() else {
            return;
        };
        let from_typefind = source
            .downcast_ref::<gst::Element>()
            .and_then(|element| element.factory())
            .is_some_and(|factory| factory.name().as_str() == "typefind");
        if !from_typefind {
            return;
        }
        let report = format!(
            "at the typefind error of {}:\n{}",
            source.path_string(),
            self.report()
        );
        let _ = writeln!(std::io::stderr(), "#1338 {report}");
        if let Ok(mut reports) = self.at_errors.lock() {
            if reports.len() < TYPEFIND_REPORTS {
                reports.push(report);
            }
        }
    }

    /// The pads now, and as they were at each typefind error.
    fn full_report(&self) -> String {
        let mut out = format!("decoder pads now:\n{}", self.report());
        if let Ok(reports) = self.at_errors.lock() {
            for report in reports.iter() {
                out.push('\n');
                out.push_str(report);
            }
        }
        out
    }
}

/// Count the buffers on `pad`, and those that came before its first caps
/// event. A per-buffer probe, so atomics only; it holds no GStreamer object.
fn count_buffers_before_caps(pad: &gst::Pad, counts: &Arc<SinkCounts>) -> Option<gst::PadProbeId> {
    let counts = Arc::clone(counts);
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::BUFFER_LIST
            | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            let buffers = match &info.data {
                Some(gst::PadProbeData::Buffer(_)) => 1,
                Some(gst::PadProbeData::BufferList(list)) => list.len() as u64,
                Some(gst::PadProbeData::Event(event)) => {
                    if event.type_() == gst::EventType::Caps {
                        counts.caps_seen.store(true, Ordering::SeqCst);
                    }
                    0
                }
                _ => 0,
            };
            if buffers > 0 {
                counts.buffers.fetch_add(buffers, Ordering::SeqCst);
                if !counts.caps_seen.load(Ordering::SeqCst) {
                    counts
                        .buffers_before_caps
                        .fetch_add(buffers, Ordering::SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        },
    )
}

/// The sticky stream-start, caps and segment of `pad`, and its peer.
fn pad_report(pad: &gst::Pad) -> String {
    let stream_start = pad
        .sticky_event::<gst::event::StreamStart>(0)
        .map(|e| e.stream_id().to_string())
        .unwrap_or_else(|| "none".to_string());
    let caps = pad
        .sticky_event::<gst::event::Caps>(0)
        .map(|e| e.caps().to_string())
        .unwrap_or_else(|| "none".to_string());
    let segment = pad
        .sticky_event::<gst::event::Segment>(0)
        .map(|e| format!("{:?}", e.segment()))
        .unwrap_or_else(|| "none".to_string());
    let peer = pad
        .peer()
        .map(|peer| {
            let parent = peer
                .parent()
                .map(|p| p.name().to_string())
                .unwrap_or_else(|| "(no parent)".to_string());
            format!("{}:{}", parent, peer.name())
        })
        .unwrap_or_else(|| "unlinked".to_string());
    format!("stream-start {stream_start}, caps {caps}, segment {segment}, peer {peer}")
}

/// The state and pending state of every element, to name the one still
/// changing state.
fn element_states(pipeline: &gst::Pipeline) -> String {
    let mut lines = Vec::new();
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        let (result, current, pending) = element.state(gst::ClockTime::ZERO);
        if current != gst::State::Playing || pending != gst::State::VoidPending {
            lines.push(format!(
                "{}: {:?}, pending {:?}, {:?}",
                element.path_string(),
                current,
                pending,
                result
            ));
        }
    }
    lines.join("\n")
}

impl Client {
    /// Panic if the pipeline left PLAYING or an output saw EOS.
    fn assert_alive(&self, when: &str) {
        let state = self.pipeline.current_state();
        assert!(
            state == gst::State::Playing,
            "client pipeline left PLAYING {}: now {:?}; elements not PLAYING or still changing:\n{}\nbus messages:\n{}",
            when,
            state,
            element_states(&self.pipeline),
            self.bus_log
                .lock()
                .map(|l| l.join("\n"))
                .unwrap_or_default()
        );
        assert!(
            !self.audio.eos.load(Ordering::SeqCst),
            "audio_out saw EOS {}",
            when
        );
        assert!(
            !self.video.eos.load(Ordering::SeqCst),
            "video_out saw EOS {}",
            when
        );
    }

    fn session_element(&self) -> gst::glib::WeakRef<gst::Element> {
        // The block exposes a stable bin under the implementation's id; the
        // element of the current session is its only child.
        let wrapper = self
            .pipeline
            .by_name(&self.session_bin)
            .expect("the block has a session bin")
            .downcast::<gst::Bin>()
            .expect("the block's session element is a bin");
        let children = wrapper.children();
        assert_eq!(children.len(), 1, "the bin holds one session element");
        children[0].downgrade()
    }

    /// Wait for the first session's media, without the PLAYING check (the
    /// pipeline is still completing its state change until media flows).
    fn wait_for_first_media(&self, more: (u64, u64), bound: Duration) {
        if let Err(report) = self.try_wait_for_first_media(more, bound) {
            panic!("{}", report);
        }
    }

    /// As [`Self::wait_for_first_media`], but returns the report instead of
    /// panicking, so a test can check what it names.
    fn try_wait_for_first_media(&self, more: (u64, u64), bound: Duration) -> Result<(), String> {
        let start = Instant::now();
        loop {
            let audio = self.audio.buffers.load(Ordering::SeqCst);
            let video = self.video.buffers.load(Ordering::SeqCst);
            if audio >= more.0 && video >= more.1 {
                return Ok(());
            }
            if start.elapsed() >= bound {
                return Err(format!(
                    "no first media after {:?}: audio {}, video {}\n{}",
                    bound,
                    audio,
                    video,
                    self.stage_report()
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Where a session that gave no media stands, from the test thread, with
    /// no closure holding a GStreamer object. "0 rendered" alone cannot tell
    /// a session that never connected (case a) from one whose media arrived
    /// but whose pipeline never reached PLAYING (case b): prerolled counts and
    /// the states tell them apart (#1603).
    fn stage_report(&self) -> String {
        let (result, current, pending) = self.pipeline.state(gst::ClockTime::ZERO);
        let mut out = format!(
            "pipeline state {:?}, pending {:?}, {:?}\n",
            current, pending, result
        );
        for (name, counter) in [("audio", &self.audio), ("video", &self.video)] {
            out.push_str(&format!(
                "{}: prerolled {}, rendered {}\n",
                name,
                counter.prerolled.load(Ordering::SeqCst),
                counter.buffers.load(Ordering::SeqCst)
            ));
        }
        let mut found = false;
        for element in self.pipeline.iterate_recurse().into_iter().flatten() {
            let is_webrtcbin = element
                .factory()
                .is_some_and(|f| f.name().as_str() == "webrtcbin");
            if !is_webrtcbin {
                continue;
            }
            found = true;
            let connection = element
                .has_property("connection-state")
                .then(|| element.property_value("connection-state"))
                .and_then(|v| v.get::<WebRTCPeerConnectionState>().ok());
            let ice = element
                .has_property("ice-connection-state")
                .then(|| element.property_value("ice-connection-state"))
                .and_then(|v| v.get::<WebRTCICEConnectionState>().ok());
            out.push_str(&format!(
                "session webrtcbin {}: connection-state {:?}, ice-connection-state {:?}\n",
                element.path_string(),
                connection,
                ice
            ));
        }
        if !found {
            out.push_str("session webrtcbin: none in the pipeline\n");
        }
        out.push_str(&self.decoders.full_report());
        out.push('\n');
        out.push_str(&format!(
            "elements not PLAYING or still changing:\n{}\nbus messages:\n{}",
            element_states(&self.pipeline),
            self.bus_log
                .lock()
                .map(|l| l.join("\n"))
                .unwrap_or_default()
        ));
        out.push_str("\nGStreamer state and pad log (all tests in this binary):\n");
        if let Ok(lines) = DEBUG_LOG.lock() {
            for line in lines.iter() {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    /// Wait until both outputs have delivered `audio_more` and `video_more`
    /// buffers beyond `(audio_from, video_from)`, checking the client is alive
    /// all the while. Returns how long it took, or panics at `bound`.
    fn wait_for_media(&self, from: (u64, u64), more: (u64, u64), bound: Duration) -> Duration {
        let start = Instant::now();
        loop {
            self.assert_alive("while waiting for media");
            let audio = self.audio.buffers.load(Ordering::SeqCst);
            let video = self.video.buffers.load(Ordering::SeqCst);
            if audio >= from.0 + more.0 && video >= from.1 + more.1 {
                return start.elapsed();
            }
            assert!(
                start.elapsed() < bound,
                "no media after {:?}: audio {} (from {}), video {} (from {})\n{}",
                bound,
                audio,
                from.0,
                video,
                from.1,
                self.stage_report()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Set by [`abort_prints_the_backtrace_of_the_aborting_thread`] in the process
/// it starts, to make [`abort_child`] abort.
#[cfg(unix)]
const ABORT_CHILD_ENV: &str = "STROM_TEST_ABORT_CHILD";

/// Not a test of its own: the process that
/// [`abort_prints_the_backtrace_of_the_aborting_thread`] starts. Returns at once
/// in a normal run.
#[cfg(unix)]
#[test]
#[serial_test::serial(whep_reconnect)]
fn abort_child() {
    if std::env::var_os(ABORT_CHILD_ENV).is_none() {
        return;
    }
    init_process();
    // SAFETY: ends this process, which was started to be ended this way.
    unsafe { libc::abort() };
}

/// The guard of the #1691 diagnostic: an abort in a process set up by
/// [`init_process`] writes a backtrace to stderr and still dies of SIGABRT.
/// `abort_trace_test` in `it` guards the report itself; this one guards that
/// this binary's set-up installs it. It does not cover an abort raised while
/// glibc holds a lock.
#[cfg(unix)]
#[test]
#[serial_test::serial(whep_reconnect)]
fn abort_prints_the_backtrace_of_the_aborting_thread() {
    use common::abort_trace::{run_until_abort, ABORT_HEADER};
    use std::os::unix::process::ExitStatusExt;

    let (status, stderr) = run_until_abort("abort_child", ABORT_CHILD_ENV);

    assert_eq!(
        status.signal(),
        Some(libc::SIGABRT),
        "abort_child ended with {status}; stderr:\n{stderr}"
    );
    let Some((_, report)) = stderr.split_once(ABORT_HEADER) else {
        panic!("no report header in the stderr of abort_child:\n{stderr}");
    };
    assert!(
        report.contains("  running: abort_child"),
        "the aborting test is not listed:\n{stderr}"
    );
    assert!(
        report
            .split_once("Backtrace of the aborting thread:")
            .is_some_and(|(_, backtrace)| backtrace
                .lines()
                .any(|line| line.trim_start().starts_with("0: "))),
        "no backtrace in the report:\n{stderr}"
    );
}

#[test]
#[serial_test::serial(whep_reconnect)]
fn whep_input_reconnects_after_the_server_restarts_twice() {
    reconnects_after_the_server_restarts_twice("whepsrc");
}

/// #1358: the same, for the signaller-based `whepclientsrc`. With the
/// reconnect removed the block keeps the session webrtcsrc ended and no media
/// returns, so this fails at "no media after".
#[test]
#[serial_test::serial(whep_reconnect)]
fn whep_input_whepclientsrc_reconnects_after_the_server_restarts_twice() {
    reconnects_after_the_server_restarts_twice("whepclientsrc");
}

fn reconnects_after_the_server_restarts_twice(implementation: &str) {
    if !available() || !common::plugins_available(&[implementation]) {
        return;
    }
    let endpoint = format!("whep-in-reconnect-{}", implementation);
    let mut server = start_server(&endpoint, None);
    let port = server.port;
    let client = build_client(&server.url(), implementation);

    // Until the first session connects, the live appsinks keep the pipeline
    // in PAUSED (async state change), so PLAYING is asserted only once media
    // has arrived, and from then on for every wait.
    client.wait_for_first_media((25, 5), Duration::from_secs(30));
    client.assert_alive("after the first media");

    for restart in 1..=2 {
        let old_session = client.session_element();

        // The server goes away: the client has no session until it notices.
        let lost_at = Instant::now();
        drop(server);
        let down_until = Instant::now() + DOWN_TIME;
        while Instant::now() < down_until {
            client.assert_alive("while the server is down");
            std::thread::sleep(Duration::from_millis(100));
        }
        server = start_server(&endpoint, Some(port));

        let from = (
            client.audio.buffers.load(Ordering::SeqCst),
            client.video.buffers.load(Ordering::SeqCst),
        );
        // Buffers still in flight when the server stopped were counted above;
        // media after the restart adds well over this much.
        let waited = client.wait_for_media(from, (50, 10), RECOVERY_BOUND);
        eprintln!(
            "restart {}: media back {:?} after the server stopped ({:?} of it waiting here)",
            restart,
            lost_at.elapsed(),
            waited
        );

        // The lost session's element is NULL and out of the pipeline once
        // replaced. Whether it is also finalized is up to upstream (see the
        // last test here), so a live element is fine if nothing uses it.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match old_session.upgrade() {
                None => break,
                Some(old) => {
                    let state = old.current_state();
                    let pending = old.pending_state();
                    let parent = old.parent().map(|p| p.name().to_string());
                    if state == gst::State::Null
                        && pending == gst::State::VoidPending
                        && parent.is_none()
                    {
                        break;
                    }
                    if Instant::now() >= deadline {
                        panic!(
                            "the old {} of restart {} is still in use 10 s after the \
                             rebuild (state {:?}/{:?}, parent {:?})",
                            implementation, restart, state, pending, parent
                        );
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    client.assert_alive("after two restarts");
    drop(client);
    drop(server);
}

/// #1990: the same restart, once, with the client built as a flow, so the
/// flow's pad handler sees the new session's pads. No auto-tee may take one,
/// before or after the rebuild.
fn flow_reconnects_without_an_auto_tee(implementation: &'static str) {
    if !available() || !common::plugins_available(&[implementation]) {
        return;
    }
    run_async_within(Duration::from_secs(240), move || async move {
        let endpoint = format!("whep-in-flow-reconnect-{}", implementation);
        stage("first connection");
        let server = start_server(&endpoint, None);
        let port = server.port;
        let mark = log_mark();
        let flow = WhepInputFlow::start(&server.url(), implementation);
        flow.wait_for_media((0, 0), (25, 25), Duration::from_secs(30))
            .expect("media on the first connection");
        assert_eq!(flow.auto_tees(), Vec::<String>::new());

        stage("server restart");
        drop(server);
        std::thread::sleep(DOWN_TIME);
        let server = start_server(&endpoint, Some(port));
        // Well over what was still in flight when the server stopped.
        flow.wait_for_media(flow.received(), (50, 50), RECOVERY_BOUND)
            .expect("media after the server restarted");
        assert_eq!(flow.auto_tees(), Vec::<String>::new());
        drop(flow);
        assert_no_link_errors(mark, implementation);
        drop(server);
    });
}

/// Wait for a `BlockHealthChanged` of the WHEP Input block that `wanted`
/// accepts.
fn wait_for_health_event(
    events: &mut Receiver<StromEvent>,
    bound: Duration,
    wanted: fn(BlockHealthStatus, &[BlockHealthCause]) -> bool,
) -> Result<(), String> {
    let start = Instant::now();
    let mut seen = Vec::new();
    while start.elapsed() < bound {
        match events.try_recv() {
            Ok(StromEvent::BlockHealthChanged {
                block_id,
                status,
                causes,
                detail,
                ..
            }) if block_id == "cli" => {
                if wanted(status, &causes) {
                    return Ok(());
                }
                seen.push(format!("{status:?} {causes:?} {detail:?}"));
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(50)),
            Err(TryRecvError::Closed) => return Err("the event channel closed".to_string()),
        }
    }
    Err(format!(
        "no such block health event after {bound:?}; seen: {seen:#?}"
    ))
}

fn is_reconnecting(status: BlockHealthStatus, causes: &[BlockHealthCause]) -> bool {
    status == BlockHealthStatus::Failed && causes.contains(&BlockHealthCause::Reconnecting)
}

fn is_ok(status: BlockHealthStatus, _causes: &[BlockHealthCause]) -> bool {
    status == BlockHealthStatus::Ok
}

/// #1181: a flow whose server goes away reports the block as reconnecting, and
/// as ok once the rebuilt session has connected, while the flow keeps running.
///
/// The server stays down until the block has reported, so the result does not
/// depend on how the health poll falls against the reconnect schedule. One
/// cycle only: each waits for libnice to report ICE failure (about 40 s).
fn flow_reports_reconnecting_in_block_health(implementation: &'static str) {
    if !available() || !common::plugins_available(&[implementation]) {
        return;
    }
    // The flow's cached state follows the bus, which is dispatched here as in
    // production.
    static MAIN_LOOP: Once = Once::new();
    MAIN_LOOP.call_once(common::media_player::run_glib_main_loop);

    run_async_within(Duration::from_secs(300), move || async move {
        let endpoint = format!("whep-in-flow-health-{}", implementation);
        stage("first connection");
        let server = start_server(&endpoint, None);
        let port = server.port;
        let events = EventBroadcaster::with_capacity(1024);
        let mut received = events.subscribe();
        let flow = WhepInputFlow::start_with_events(&server.url(), implementation, events);
        flow.wait_for_media((0, 0), (25, 25), Duration::from_secs(30))
            .expect("media on the first connection");

        stage("server down");
        drop(server);
        wait_for_health_event(&mut received, RECOVERY_BOUND, is_reconnecting)
            .expect("the block reports reconnecting");
        assert!(flow.is_playing(), "the flow keeps running");
        // Several health polls with no server: the block must not turn ok.
        let early = wait_for_health_event(&mut received, Duration::from_secs(6), is_ok);
        assert!(early.is_err(), "ok with no server to connect to");

        stage("server back");
        let server = start_server(&endpoint, Some(port));
        wait_for_health_event(&mut received, RECOVERY_BOUND, is_ok)
            .expect("the block reports ok once reconnected");
        assert!(flow.is_playing(), "the flow keeps running");
        flow.wait_for_media(flow.received(), (50, 50), RECOVERY_BOUND)
            .expect("media after the server restarted");
        drop(flow);
        drop(server);
    });
}

#[test]
#[serial_test::serial(whep_reconnect)]
fn whepsrc_in_a_flow_reports_reconnecting_in_block_health() {
    flow_reports_reconnecting_in_block_health("whepsrc");
}

#[test]
#[serial_test::serial(whep_reconnect)]
fn whepclientsrc_in_a_flow_reports_reconnecting_in_block_health() {
    flow_reports_reconnecting_in_block_health("whepclientsrc");
}

/// How many fresh flows each implementation connects (the repeat rule for
/// WHEP tests in `CLAUDE.md`).
const FIRST_CONNECTIONS: usize = 30;

/// #1990: in a flow built as `start_flow` builds one, picture and sound arrive
/// on the first connection, no auto-tee takes a pad from the block, and no
/// link or relink fails. The tests in `it/whep_input_video_test.rs` install the
/// block into a bare pipeline, which has no flow pad handler to race with.
fn flow_first_connection_delivers_media(implementation: &'static str) {
    if !available() || !common::plugins_available(&[implementation]) {
        return;
    }
    run_async_within(Duration::from_secs(300), move || async move {
        // The capture sees a line from a thread other than the test's.
        let mark = log_mark();
        std::thread::spawn(|| tracing::error!("log capture check"))
            .join()
            .expect("log from a thread");
        assert!(
            log_since(mark).contains("log capture check"),
            "the log is not captured"
        );

        let server = start_server(&format!("whep-in-flow-{implementation}"), None);
        for cycle in 1..=FIRST_CONNECTIONS {
            stage(format!("first connection of fresh flow {cycle}"));
            let when = format!("{implementation}, fresh flow {cycle}");
            let mark = log_mark();
            let flow = WhepInputFlow::start(&server.url(), implementation);
            if let Err(report) = flow.wait_for_media((0, 0), (5, 5), Duration::from_secs(20)) {
                panic!("{when}: {report}");
            }
            assert_eq!(flow.auto_tees(), Vec::<String>::new(), "{when}");
            drop(flow);
            assert_no_link_errors(mark, &when);
        }
        drop(server);
    });
}

#[test]
#[serial_test::serial(whep_reconnect)]
fn whepsrc_in_a_flow_delivers_media_on_the_first_connection() {
    flow_first_connection_delivers_media("whepsrc");
}

#[test]
#[serial_test::serial(whep_reconnect)]
fn whepclientsrc_in_a_flow_delivers_media_on_the_first_connection() {
    flow_first_connection_delivers_media("whepclientsrc");
}

#[test]
#[serial_test::serial(whep_reconnect)]
fn whepsrc_in_a_flow_reconnects_without_an_auto_tee() {
    flow_reconnects_without_an_auto_tee("whepsrc");
}

#[test]
#[serial_test::serial(whep_reconnect)]
fn whepclientsrc_in_a_flow_reconnects_without_an_auto_tee() {
    flow_reconnects_without_an_auto_tee("whepclientsrc");
}

/// An endpoint on a port that was free a moment ago and has no listener now.
fn closed_port_url() -> String {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind a free port");
    let port = listener.local_addr().expect("local address").port();
    format!("http://127.0.0.1:{}/whep/endpoint", port)
}

/// #1603: a first-media timeout names the stage. Nothing listens on the
/// endpoint, so no media comes; the report must carry the pipeline state, the
/// prerolled and rendered counts per output and the session's states. Bound of
/// a few seconds, not the 30 s of the reconnect tests.
#[test]
#[serial_test::serial(whep_reconnect)]
fn first_media_timeout_names_the_stage() {
    if !available() || !common::plugins_available(&["whepsrc"]) {
        return;
    }
    let client = build_client(&closed_port_url(), "whepsrc");

    let report = client
        .try_wait_for_first_media((1, 1), Duration::from_secs(4))
        .expect_err("nothing listens, so no media can arrive");
    for field in [
        "no first media after",
        "pipeline state",
        "pending",
        "audio: prerolled ",
        "video: prerolled ",
        ", rendered ",
        "session webrtcbin",
        "elements not PLAYING or still changing",
        "bus messages",
        "GStreamer state and pad log",
    ] {
        assert!(
            report.contains(field),
            "report lacks {:?}:\n{}",
            field,
            report
        );
    }
}

/// #1603: a later media timeout names the stage too. `wait_for_media` first
/// requires PLAYING, which a closed port never reaches, so the client here is an
/// empty pipeline: PLAYING, and no media can come.
#[test]
#[serial_test::serial(whep_reconnect)]
fn media_timeout_names_the_stage() {
    init_process();
    let pipeline = gst::Pipeline::new();
    pipeline
        .set_state(gst::State::Playing)
        .expect("an empty pipeline plays");
    let client = Client {
        pipeline,
        session_bin: String::new(),
        audio: Arc::default(),
        video: Arc::default(),
        bus_log: Arc::default(),
        decoders: Decoders::default(),
    };

    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.wait_for_media((0, 0), (1, 1), Duration::from_millis(200))
    }))
    .expect_err("no media can arrive");
    let report = payload
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    for field in [
        "no media after",
        "pipeline state",
        "pending",
        "audio: prerolled ",
        "video: prerolled ",
        ", rendered ",
        "session webrtcbin",
        "elements not PLAYING or still changing",
        "bus messages",
        "GStreamer state and pad log",
    ] {
        assert!(
            report.contains(field),
            "report lacks {:?}:\n{}",
            field,
            report
        );
    }
}

/// #1603: the report carries what GStreamer logs about a decodebin. Fails if
/// `capture_gstreamer_debug` captures nothing or the report does not print it.
#[test]
#[serial_test::serial(whep_reconnect)]
fn the_report_carries_decodebin_state_changes() {
    init_process();
    common::require_elements(&["decodebin"]);
    if std::env::var_os("GST_DEBUG").is_some() {
        common::skip_notice(
            "SKIP the_report_carries_decodebin_state_changes: GST_DEBUG is set, so the capture is off",
        );
        return;
    }
    // A name no other test uses: the log is shared by the whole binary.
    let name = "capture_guard_decodebin";
    let decodebin = gst::ElementFactory::make("decodebin")
        .name(name)
        .build()
        .expect("decodebin");
    let client = Client {
        pipeline: gst::Pipeline::new(),
        session_bin: String::new(),
        audio: Arc::default(),
        video: Arc::default(),
        bus_log: Arc::default(),
        decoders: Decoders::default(),
    };

    // Repeated, because the tests beside this one can push these lines out of
    // the log before the report is read.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        decodebin
            .set_state(gst::State::Ready)
            .expect("decodebin goes to READY");
        decodebin
            .set_state(gst::State::Null)
            .expect("decodebin goes to NULL");
        let report = client.stage_report();
        if report
            .lines()
            .any(|line| line.contains(" GST_STATES ") && line.contains(name))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "report has no GST_STATES line about {}:\n{}",
            name,
            report
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// #1603: the report carries the errors and warnings the client's bus saw, with
/// their debug text. Fails if the bus handler of `build_client` drops them.
#[test]
#[serial_test::serial(whep_reconnect)]
fn the_report_carries_bus_errors_and_warnings() {
    if !available() || !common::plugins_available(&["whepsrc"]) {
        return;
    }
    let client = build_client(&closed_port_url(), "whepsrc");
    let bus = client.pipeline.bus().expect("a pipeline has a bus");
    // The sync handler runs inside `post`, so the log is complete on return.
    bus.post(
        gst::message::Error::builder(gst::CoreError::Failed, "bus guard error text")
            .debug("bus guard error debug")
            .src(&client.pipeline)
            .build(),
    )
    .expect("post the error");
    bus.post(
        gst::message::Warning::builder(gst::CoreError::Failed, "bus guard warning text")
            .debug("bus guard warning debug")
            .src(&client.pipeline)
            .build(),
    )
    .expect("post the warning");

    let report = client.stage_report();
    for field in [
        "error: bus guard error text",
        "bus guard error debug",
        "warning: bus guard warning text",
        "bus guard warning debug",
    ] {
        assert!(
            report.contains(field),
            "report lacks {:?}:\n{}",
            field,
            report
        );
    }
}

/// #1338: the report names what a decodebin's sink pad holds and how many
/// buffers came before its caps, and a typefind error is reported with it.
/// The decodebins are driven by hand, since the flake does not come on demand.
/// Fails if `build_client` stops watching them or the report drops a field.
#[test]
#[serial_test::serial(whep_reconnect)]
fn the_report_carries_decodebin_sink_pads_and_typefind_errors() {
    if !available() || !common::plugins_available(&["whepsrc"]) {
        return;
    }
    let client = build_client(&closed_port_url(), "whepsrc");

    // A decodebin added as the block adds one, fed by a pad of the test.
    let feed = |name: &str, caps: Option<gst::Caps>, buffers: usize| {
        let decodebin = gst::ElementFactory::make("decodebin")
            .name(name)
            .property("async-handling", true)
            .build()
            .expect("decodebin");
        client.pipeline.add(&decodebin).expect("add decodebin");
        decodebin
            .set_state(gst::State::Paused)
            .expect("decodebin goes to PAUSED");
        let src = gst::Pad::builder(gst::PadDirection::Src).build();
        src.set_active(true).expect("activate the test pad");
        src.link(&decodebin.static_pad("sink").expect("decodebin sink pad"))
            .expect("link the test pad");
        assert!(src.push_event(gst::event::StreamStart::new("guard-stream")));
        if let Some(caps) = caps {
            // Not asserted: nothing decodes these caps.
            let _ = src.push_event(gst::event::Caps::new(&caps));
        }
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        let _ = src.push_event(gst::event::Segment::new(&segment));
        for _ in 0..buffers {
            // No type can be told from these bytes.
            let _ = src.push(gst::Buffer::from_mut_slice(vec![0x01u8; 4096]));
        }
        src
    };

    let _untyped = feed("cli:video_decodebin_0_1", None, 2);
    let caps = gst::Caps::builder("application/x-strom-test").build();
    let _typed = feed("cli:decodebin_1", Some(caps), 1);
    // The error #1338 sees, posted from the decodebin's own typefind. What
    // typefind makes of the test bytes is GStreamer's choice (CI typed them
    // as text, an error from decodebin, not typefind), so it is not relied on.
    let typefind = client
        .pipeline
        .by_name("cli:video_decodebin_0_1")
        .and_then(|decodebin| decodebin.downcast::<gst::Bin>().ok())
        .and_then(|decodebin| decodebin.by_name("typefind"))
        .expect("the decodebin's typefind");
    client
        .pipeline
        .bus()
        .expect("pipeline bus")
        .post(
            gst::message::Error::builder(
                gst::StreamError::TypeNotFound,
                "Could not determine type of stream.",
            )
            .src(&typefind)
            .build(),
        )
        .expect("post the typefind error");

    let report = client.stage_report();
    let untyped_lines: Vec<&str> = report
        .lines()
        .filter(|line| line.starts_with("cli:video_decodebin_0_1 sink pad:"))
        .collect();
    let typed_lines: Vec<&str> = report
        .lines()
        .filter(|line| line.starts_with("cli:decodebin_1 sink pad:"))
        .collect();
    for (lines, field) in [
        (&untyped_lines, "stream-start guard-stream"),
        (&untyped_lines, "caps none"),
        (&untyped_lines, "segment "),
        (&untyped_lines, "peer (no parent):"),
        (&untyped_lines, "2 of 2 buffers before its first caps event"),
        (&typed_lines, "caps application/x-strom-test"),
        (&typed_lines, "0 of 1 buffers before its first caps event"),
    ] {
        assert!(
            lines.iter().any(|line| line.contains(field)),
            "report lacks {:?}:\n{}",
            field,
            report
        );
    }
    assert!(
        report.contains("at the typefind error of"),
        "the typefind error was not reported:\n{}",
        report
    );
}

/// What is left of an element that should have been finalized, to name what
/// still holds it.
fn describe_holder(weak: &gst::glib::WeakRef<gst::Element>) -> String {
    let Some(element) = weak.upgrade() else {
        return "the element is gone".to_string();
    };
    // The upgrade above holds one reference of its own.
    let ref_count = ref_count_of(&element);
    let mut out = format!(
        "ref_count {} (one is this report), parent {:?}, state {:?}/{:?}",
        ref_count,
        element.parent().map(|p| p.name().to_string()),
        element.current_state(),
        element.pending_state(),
    );
    for pad in element.pads() {
        out.push_str(&format!(
            "\n  pad {} peer {:?}",
            pad.name(),
            pad.peer().map(|p| {
                format!(
                    "{}:{}",
                    p.parent().map(|o| o.name().to_string()).unwrap_or_default(),
                    p.name()
                )
            })
        ));
    }
    if let Ok(bin) = element.clone().downcast::<gst::Bin>() {
        for child in bin.iterate_recurse().into_iter().flatten() {
            if child.name().starts_with("webrtcbin") {
                let count = ref_count_of(&child);
                out.push_str(&format!(
                    "\n  {} ref_count {} (one is the iterator), state {:?}",
                    child.name(),
                    count,
                    child.current_state()
                ));
            }
        }
    }
    out
}

fn ref_count_of(element: &gst::Element) -> u32 {
    use gstreamer::glib::translate::ToGlibPtr;
    let raw: *mut gst::ffi::GstElement = element.to_glib_none().0;
    // A GstElement starts with its GObject.
    unsafe { (*(raw as *mut gstreamer::glib::gobject_ffi::GObject)).ref_count }
}

/// The known-upstream check, with none of Strom's block code: a `whepsrc` set to
/// NULL and removed from its pipeline is not finalized (`docs/UPSTREAM_NOTES.md`,
/// "`whepsrc` ... not finalized after NULL and removal"). This test PASSES while
/// upstream leaks the element and FAILS once upstream finalizes it, so we notice
/// the fix: then the note and the block's handling of the old session can be
/// revisited.
#[test]
#[serial_test::serial(whep_reconnect)]
fn upstream_a_bare_whepsrc_is_not_finalized_after_null_and_removal() {
    if !available() {
        return;
    }
    let server = start_server("whep-bare-finalize", None);

    let pipeline = gst::Pipeline::new();
    let whepsrc = gst::ElementFactory::make("whepsrc")
        .name("bare_whepsrc")
        .property("whep-endpoint", server.url())
        .build()
        .expect("whepsrc");
    whepsrc.set_property("stun-server", None::<&str>);
    pipeline.add(&whepsrc).unwrap();

    // Every pad the whepsrc adds ends in a fakesink, so the data flows.
    let pipeline_weak = pipeline.downgrade();
    whepsrc.connect_pad_added(move |_src, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        sink.sync_state_with_parent().unwrap();
        pad.link(&sink.static_pad("sink").unwrap()).unwrap();
    });

    pipeline
        .set_state(gst::State::Playing)
        .expect("bare pipeline starts");

    // Wait for the session to connect.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !session_connected(&whepsrc) {
        assert!(
            Instant::now() < deadline,
            "the bare whepsrc never connected to the WHEP server"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // A little media, so the session is the working one it is in a flow.
    std::thread::sleep(Duration::from_secs(2));

    let weak = whepsrc.downgrade();
    whepsrc
        .set_state(gst::State::Null)
        .expect("whepsrc to NULL");
    pipeline.remove(&whepsrc).expect("remove the whepsrc");
    drop(whepsrc);

    // Give a finalize 10 s to happen. Upstream not finalizing is the expected
    // result.
    let deadline = Instant::now() + Duration::from_secs(10);
    while weak.upgrade().is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        weak.upgrade().is_some(),
        "a bare whepsrc is now finalized after NULL and removal: upstream fixed the leak. \
         Update the entry in docs/UPSTREAM_NOTES.md and revisit this test and the block's \
         handling of the old session"
    );
    eprintln!(
        "bare whepsrc still alive 10 s after NULL and removal (known upstream):\n{}",
        describe_holder(&weak)
    );

    let _ = pipeline.set_state(gst::State::Null);
    drop(server);
}

/// The webrtcbin inside `element` reports a connected peer connection.
fn session_connected(element: &gst::Element) -> bool {
    let Some(bin) = element.downcast_ref::<gst::Bin>() else {
        return false;
    };
    for child in bin.iterate_recurse().into_iter().flatten() {
        if child.name().starts_with("webrtcbin") && child.has_property("connection-state") {
            let state = child.property::<WebRTCPeerConnectionState>("connection-state");
            return state == WebRTCPeerConnectionState::Connected;
        }
    }
    false
}
