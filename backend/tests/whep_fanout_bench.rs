//! What one more WHEP viewer costs the server, measured on the real block.
//!
//! Builds the WHEP Output block, feeds it `videotestsrc` in a chosen pixel
//! format (or H.264 encoded once in front of it), measures this process's CPU
//! with no consumers and again with `STROM_BENCH_CONSUMERS` of them, and
//! reports the difference per consumer, per thread group: threads are grouped
//! by OS thread name with the digits removed (`queue12:src` and `queue3:src`
//! are one group), and a group names the elements that own its threads where
//! Strom's thread registry knows them. The pipeline here installs the same
//! `StreamStatus` handler a flow does, and hands its settings to the session
//! pipelines as a flow start does, so streaming threads are mapped to elements;
//! threads outside GStreamer's pool (tokio, ICE and libnice, encoder workers)
//! have no element and show `-`. Per-thread numbers are Linux only
//! (`/proc/self/task`); elsewhere only the process total is reported.
//!
//! No installed gst-plugins-rs and no `gst-launch-1.0` are needed. Each consumer
//! is a child process of this test binary (so its decryption and depayloading
//! stay out of the measurement) that runs the `whep_consumer_child` test, which
//! registers the statically linked plugins and builds `whepclientsrc`.
//! A consumer reports whether it reached PLAYING and how many RTP buffers
//! arrived; a consumer that connected and received nothing fails the run.
//!
//! Two inputs. `raw` (the default) feeds raw video, so webrtcsink encodes once
//! per consumer and the figure is mostly the encoder. `encoded` feeds
//! `videotestsrc ! x264enc ! h264parse` into the block, with the Video Encoder
//! block's default bitrate, preset, tune and keyframe interval, so nothing is
//! encoded per viewer.
//!
//! Two switches, set in the bench only and never by the block:
//! `STROM_BENCH_CONGESTION_CONTROL=disabled` sets `congestion-control` on the
//! `whepserversink`, and `STROM_BENCH_WEBRTCBIN_CLOCKSYNC=off` sets
//! `sync=false` on the `clocksync` in front of each sink pad of every
//! session's `webrtcbin`. The report says what each switch found: a property or
//! element this GStreamer does not have is reported, not a failure.
//!
//! The thread registry holds the element that named a thread, not every element
//! the thread runs.
//!
//! The full bench is ignored. One command, for example N = 4 with H.264:
//!
//!   STROM_BENCH_CODEC=H264 STROM_BENCH_CONSUMERS=4 \
//!     cargo test --features efp --test whep_fanout_bench \
//!     fanout_cpu_per_consumer -- --ignored --nocapture
//!
//! Other knobs: `STROM_BENCH_INPUT` (`raw` or `encoded`), `STROM_BENCH_FORMAT`
//! (feed pixel format, default RGBA, or I420 for encoded input),
//! `STROM_BENCH_SETTLE` and `STROM_BENCH_WINDOW` (seconds, default 10 and 15).
//!
//! `whep_smoke` and `whep_smoke_encoded` are not ignored: one consumer, a small
//! feed, a few seconds. They keep the bench from rotting. On Linux, CI runs
//! this target nightly and on demand, not on every change (#1969).

pub mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use strom::blocks::builtin::whep::WHEPOutputBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom::process_threads::ProcessThreadSampler;
use strom::thread_registry::ThreadRegistry;
use strom_types::{FlowId, ProcessThreadCpu, ProcessThreadStats, PropertyValue, ThreadPriority};

/// Set in a consumer child: the port of the WHEP endpoint to pull from.
const CHILD_PORT: &str = "STROM_BENCH_CHILD_PORT";
/// Set in a consumer child: the one video codec it offers.
const CHILD_CODEC: &str = "STROM_BENCH_CHILD_CODEC";
/// Prefix of the status lines a consumer prints for its parent.
const CHILD_LINE: &str = "BENCH_CONSUMER ";

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// What a consumer child has reported so far.
#[derive(Default, Clone, Debug)]
struct ConsumerStatus {
    /// Reached PLAYING at some point.
    playing: bool,
    /// RTP buffers that arrived at its sink.
    buffers: u64,
    /// Bus errors it printed.
    errors: Vec<String>,
}

/// Parse one `BENCH_CONSUMER playing=<bool> buffers=<n>` or
/// `BENCH_CONSUMER error=<text>` line into `status`.
fn apply_child_line(status: &mut ConsumerStatus, line: &str) {
    let Some(rest) = line.strip_prefix(CHILD_LINE) else {
        return;
    };
    if let Some(error) = rest.strip_prefix("error=") {
        status.errors.push(error.to_string());
        return;
    }
    for field in rest.split_whitespace() {
        match field.split_once('=') {
            Some(("playing", v)) => status.playing |= v == "true",
            Some(("buffers", v)) => status.buffers = v.parse().unwrap_or(status.buffers),
            _ => {}
        }
    }
}

/// Consumer child processes. Dropping this kills them, so a failed assertion
/// does not leave them running.
struct Consumers {
    children: Vec<Child>,
    status: Vec<Arc<Mutex<ConsumerStatus>>>,
}

impl Consumers {
    /// Start `count` consumers, each in its own process: this test binary,
    /// running only `whep_consumer_child`, which builds `whepclientsrc` from the
    /// statically linked plugins. `--exact` keeps the child from running the
    /// smoke test or the bench again.
    fn spawn(count: usize, port: u16, codec: &str) -> Self {
        let exe = std::env::current_exe().expect("path of this test binary");
        let mut children = Vec::new();
        let mut status = Vec::new();
        for _ in 0..count {
            let mut child = Command::new(&exe)
                .args([
                    "whep_consumer_child",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD_PORT, port.to_string())
                .env(CHILD_CODEC, codec)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn consumer child");
            let shared = Arc::new(Mutex::new(ConsumerStatus::default()));
            let stdout = child.stdout.take().expect("child stdout");
            let reader_status = shared.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    apply_child_line(&mut reader_status.lock().unwrap(), &line);
                }
            });
            children.push(child);
            status.push(shared);
        }
        Self { children, status }
    }

    fn snapshot(&self) -> Vec<ConsumerStatus> {
        self.status
            .iter()
            .map(|s| s.lock().unwrap().clone())
            .collect()
    }

    /// Wait until every consumer has received data, or `timeout` passes.
    fn wait_for_data(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.snapshot().iter().all(|s| s.buffers > 0) {
                return true;
            }
            sleep(Duration::from_millis(250));
        }
        false
    }

    /// Stop the consumers and return what each last reported.
    fn finish(&mut self) -> Vec<ConsumerStatus> {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The reader threads end at EOF, which the kill brings; give them a
        // moment to deliver the last line.
        sleep(Duration::from_millis(200));
        self.snapshot()
    }
}

impl Drop for Consumers {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The consumer side. Not a test on its own: `Consumers::spawn` runs it in a
/// child process (it is ignored so a normal run skips it, and returns at once
/// when the environment is not set). It prints a status line twice a second
/// until its parent kills it.
#[test]
#[ignore]
fn whep_consumer_child() {
    let (Ok(port), Ok(codec)) = (std::env::var(CHILD_PORT), std::env::var(CHILD_CODEC)) else {
        return;
    };
    common::init_static_plugins();

    // `fakesink` counts what actually arrived: a session that connects and
    // then receives nothing looks identical from the server side.
    let description = format!(
        "whepclientsrc signaller::whep-endpoint=http://127.0.0.1:{}/whep/endpoint \
         video-codecs=<{}> audio-codecs=<> ! application/x-rtp ! fakesink name=sink sync=false",
        port, codec
    );
    let pipeline = gst::parse::launch(&description).expect("consumer pipeline");
    let pipeline = pipeline
        .downcast::<gst::Pipeline>()
        .expect("a pipeline of several elements");
    let sink = pipeline.by_name("sink").expect("sink");
    let buffers = Arc::new(AtomicU64::new(0));
    let counted = buffers.clone();
    // Probe reason: counting the RTP buffers that reach the sink is the
    // evidence that the viewer receives data; the bench fails without it.
    sink.static_pad("sink")
        .expect("sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counted.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    pipeline
        .set_state(gst::State::Playing)
        .expect("consumer to PLAYING");

    let bus = pipeline.bus().expect("bus");
    loop {
        while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(err) = msg.view() {
                println!("{}error={}", CHILD_LINE, err.error());
            }
        }
        let (_, current, _) = pipeline.state(gst::ClockTime::ZERO);
        println!(
            "{}playing={} buffers={}",
            CHILD_LINE,
            current == gst::State::Playing,
            buffers.load(Ordering::Relaxed)
        );
        sleep(Duration::from_millis(500));
    }
}

/// The Video Encoder block's defaults, used for the encoded input.
const ENCODED_BITRATE_KBPS: u32 = 4000;
const ENCODED_KEYFRAME_INTERVAL: u32 = 60;

/// What the block's video input is fed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Input {
    /// Raw video: webrtcsink encodes once per consumer.
    Raw,
    /// H.264 encoded once in front of the block.
    Encoded,
}

impl Input {
    fn name(self) -> &'static str {
        match self {
            Input::Raw => "raw",
            Input::Encoded => "encoded",
        }
    }
}

#[derive(Clone)]
struct Config {
    input: Input,
    format: String,
    codec: String,
    consumers: usize,
    width: i32,
    height: i32,
    /// `congestion-control` to set on `whepserversink`; `None` leaves the
    /// block's element as it is.
    congestion_control: Option<String>,
    /// Set `sync=false` on the `clocksync` elements inside each session's
    /// `webrtcbin`.
    webrtcbin_clocksync_off: bool,
    /// Seconds to let a phase settle before measuring it.
    settle: u64,
    /// Seconds each measurement lasts.
    window: u64,
}

impl Config {
    /// The bench's settings from `STROM_BENCH_*`. A value that is not
    /// recognised panics: a typo would measure something else than asked.
    fn from_env() -> Self {
        let input = match env_or("STROM_BENCH_INPUT", "raw").as_str() {
            "raw" => Input::Raw,
            "encoded" => Input::Encoded,
            other => panic!("STROM_BENCH_INPUT is raw or encoded, not {other}"),
        };
        let congestion_control = match env_or("STROM_BENCH_CONGESTION_CONTROL", "default").as_str()
        {
            "default" => None,
            value @ ("disabled" | "homegrown" | "gcc") => Some(value.to_string()),
            other => panic!(
                "STROM_BENCH_CONGESTION_CONTROL is default, disabled, homegrown or gcc, not {other}"
            ),
        };
        let webrtcbin_clocksync_off = match env_or("STROM_BENCH_WEBRTCBIN_CLOCKSYNC", "on").as_str()
        {
            "on" => false,
            "off" => true,
            other => panic!("STROM_BENCH_WEBRTCBIN_CLOCKSYNC is on or off, not {other}"),
        };
        let default_format = match input {
            Input::Raw => "RGBA",
            Input::Encoded => "I420",
        };
        Config {
            input,
            format: env_or("STROM_BENCH_FORMAT", default_format),
            codec: env_or("STROM_BENCH_CODEC", "H264"),
            consumers: env_or("STROM_BENCH_CONSUMERS", "2").parse().unwrap(),
            width: 1920,
            height: 1080,
            congestion_control,
            webrtcbin_clocksync_off,
            settle: env_or("STROM_BENCH_SETTLE", "10").parse().unwrap(),
            window: env_or("STROM_BENCH_WINDOW", "15").parse().unwrap(),
        }
    }
}

/// What the session pipelines were seen to contain.
#[derive(Default)]
struct SessionCounts {
    /// `rtpgccbwe` elements added to session pipelines.
    rtpgccbwe: AtomicUsize,
    /// `clocksync` elements added directly to a session's `webrtcbin`.
    clocksync_found: AtomicUsize,
    /// Of those, the ones set to `sync=false`.
    clocksync_disabled: AtomicUsize,
}

/// Watch every session pipeline `sink` creates, and switch off the clock wait
/// in its `webrtcbin` if asked to. Returns false if `sink` has no signal to
/// hook. The closures hold counters only, no GStreamer object.
fn watch_sessions(sink: &gst::Element, clocksync_off: bool, counts: Arc<SessionCounts>) -> bool {
    const SIGNAL: &str = "consumer-pipeline-created";
    if gst::glib::subclass::signal::SignalId::lookup(SIGNAL, sink.type_()).is_none() {
        return false;
    }
    sink.connect(SIGNAL, false, move |values| {
        let pipeline = values.get(2).and_then(|v| v.get::<gst::Pipeline>().ok())?;
        let counts = counts.clone();
        pipeline.connect("deep-element-added", false, move |args| {
            let parent = args.get(1).and_then(|v| v.get::<gst::Bin>().ok())?;
            let added = args.get(2).and_then(|v| v.get::<gst::Element>().ok())?;
            let factory = added.factory()?.name();
            if factory == "rtpgccbwe" {
                counts.rtpgccbwe.fetch_add(1, Ordering::Relaxed);
            }
            if factory == "clocksync" && parent.factory().is_some_and(|f| f.name() == "webrtcbin") {
                counts.clocksync_found.fetch_add(1, Ordering::Relaxed);
                // webrtcbin sets sync=TRUE before it adds the element, so
                // this is the last write.
                if clocksync_off && added.has_property("sync") {
                    added.set_property("sync", false);
                    counts.clocksync_disabled.fetch_add(1, Ordering::Relaxed);
                }
            }
            None
        });
        None
    });
    true
}

/// Set `congestion-control` if asked to, and return the value the element then
/// has.
fn apply_congestion_control(sink: &gst::Element, wanted: Option<&str>) -> String {
    if !sink.has_property("congestion-control") {
        return "no such property".to_string();
    }
    if let Some(value) = wanted {
        sink.set_property_from_str("congestion-control", value);
    }
    sink.property_value("congestion-control")
        .serialize()
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "unreadable".to_string())
}

/// `x264enc ! capsfilter ! h264parse`, set up as the Video Encoder block sets
/// up x264enc by default.
fn encoder_chain() -> [gst::Element; 3] {
    let encoder = gst::ElementFactory::make("x264enc")
        .property_from_str("tune", "zerolatency")
        .property_from_str("speed-preset", "ultrafast")
        .property("bitrate", ENCODED_BITRATE_KBPS)
        .property("key-int-max", ENCODED_KEYFRAME_INTERVAL)
        .build()
        .expect("x264enc");
    let profile = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-h264")
                .field("profile", "constrained-baseline")
                .build(),
        )
        .build()
        .expect("capsfilter");
    let parser = gst::ElementFactory::make("h264parse")
        .property("config-interval", 1i32)
        .build()
        .expect("h264parse");
    [encoder, profile, parser]
}

/// Wait until the WHEP server accepts connections. It starts only after codec
/// discovery, and a consumer that posts its offer before then does not retry.
fn wait_for_server(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "WHEP Output never started serving on port {port}"
        );
        sleep(Duration::from_millis(50));
    }
}

struct Outcome {
    idle: ProcessThreadStats,
    loaded: ProcessThreadStats,
    consumers: Vec<ConsumerStatus>,
    encoders: Vec<String>,
    /// RTP buffers per second each consumer received in the loaded window.
    rtp_rates: Vec<u64>,
    /// `congestion-control` as the element had it.
    congestion_control: String,
    /// The sink has the signal the session watcher needs.
    sessions_watched: bool,
    rtpgccbwe: usize,
    clocksync_found: usize,
    clocksync_disabled: usize,
    bus_errors: Vec<String>,
}

/// CPU of the process and each thread over `window` seconds. The first
/// `refresh` only sets the baseline.
fn measure(
    sampler: &mut ProcessThreadSampler,
    registry: &ThreadRegistry,
    window: u64,
) -> ProcessThreadStats {
    let _ = sampler.refresh(registry);
    sleep(Duration::from_secs(window));
    sampler
        .refresh(registry)
        .expect("a CPU report for the measurement window")
}

/// Run the server with no consumers, then with `cfg.consumers`.
fn run(cfg: &Config) -> Outcome {
    let ctx = BlockBuildContext::new(Vec::new(), "all".to_string());
    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(0));
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(1));
    let built = WHEPOutputBuilder
        .build("bench", &props, &ctx)
        .expect("build WHEP Output");
    let port = ctx
        .take_whep_endpoints()
        .first()
        .expect("endpoint registered")
        .internal_port;

    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let filter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", cfg.format.as_str())
                .field("width", cfg.width)
                .field("height", cfg.height)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()
        .unwrap();
    pipeline.add_many([&src, &filter]).unwrap();

    let by_id: HashMap<String, gst::Element> = built.elements.iter().cloned().collect();
    for (_, element) in &built.elements {
        pipeline.add(element).unwrap();
    }
    let video_queue = by_id.get("bench:video_queue").expect("video_queue");
    src.link(&filter).unwrap();
    match cfg.input {
        Input::Raw => filter.link(video_queue).unwrap(),
        Input::Encoded => {
            assert_eq!(cfg.codec, "H264", "the encoded input is H.264");
            let [encoder, profile, parser] = encoder_chain();
            pipeline.add_many([&encoder, &profile, &parser]).unwrap();
            gst::Element::link_many([&filter, &encoder, &profile, &parser, video_queue])
                .expect("link the encoded input");
        }
    }
    for (from, to) in &built.internal_links {
        let from_el = by_id.get(&from.element_id).expect("link source");
        let to_el = by_id.get(&to.element_id).expect("link sink");
        let src_pad = from_el
            .static_pad(from.pad_name.as_deref().unwrap_or("src"))
            .expect("src pad");
        let name = to.pad_name.as_deref().unwrap_or("sink");
        let sink_pad = to_el
            .static_pad(name)
            .or_else(|| to_el.request_pad_simple(name))
            .expect("sink pad");
        src_pad.link(&sink_pad).expect("link");
    }

    // What each consumer session ends up encoding, and what its own converter
    // had to produce to feed that encoder. Without this the CPU number cannot
    // be attributed.
    let sink = by_id.get("bench:whepserversink").expect("whepserversink");
    let encoders: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let encoders_for_signal = encoders.clone();
    sink.connect("encoder-setup", false, move |args| {
        let encoder: gst::Element = args[3].get().unwrap();
        let factory = encoder
            .factory()
            .map(|f| f.name().to_string())
            .unwrap_or_default();
        let encoders = encoders_for_signal.clone();
        // Nothing is negotiated yet at setup time, so read the caps later.
        if let Some(pad) = encoder.static_pad("sink") {
            pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
                let Some(gst::PadProbeData::Event(ref event)) = info.data else {
                    return gst::PadProbeReturn::Ok;
                };
                if event.type_() != gst::EventType::Caps {
                    return gst::PadProbeReturn::Ok;
                }
                let gst::EventView::Caps(caps_event) = event.view() else {
                    return gst::PadProbeReturn::Ok;
                };
                let caps = caps_event.caps().to_string();
                let _ = pad;
                encoders
                    .lock()
                    .unwrap()
                    .push(format!("{} <- {}", factory, caps));
                gst::PadProbeReturn::Remove
            });
        }
        Some(false.to_value())
    });

    let congestion_control = apply_congestion_control(sink, cfg.congestion_control.as_deref());
    let counts = Arc::new(SessionCounts::default());
    let sessions_watched = watch_sessions(sink, cfg.webrtcbin_clocksync_off, counts.clone());

    // Register streaming threads with a registry the same way a flow does, so
    // the report can name the element of every thread that is in it.
    let registry = ThreadRegistry::new();
    let priority_state = strom::gst::setup_thread_priority_handler(
        &pipeline,
        ThreadPriority::Normal,
        None,
        FlowId::nil(),
        Some(registry.clone()),
    );
    // As a flow start does: without it the threads of the session pipelines
    // are not registered and show no element.
    ctx.session_thread_config().populate(
        &priority_state,
        None,
        FlowId::nil(),
        Some(registry.clone()),
    );

    pipeline.set_state(gst::State::Playing).unwrap();
    wait_for_server(port);
    let mut sampler = ProcessThreadSampler::new();

    sleep(Duration::from_secs(cfg.settle));
    let idle = measure(&mut sampler, &registry, cfg.window);

    let mut consumers = Consumers::spawn(cfg.consumers, port, &cfg.codec);
    consumers.wait_for_data(Duration::from_secs(45));
    sleep(Duration::from_secs(cfg.settle));
    let before = consumers.snapshot();
    let started = Instant::now();
    let loaded = measure(&mut sampler, &registry, cfg.window);
    let elapsed = started.elapsed().as_secs_f64();
    let rtp_rates = consumers
        .snapshot()
        .iter()
        .zip(&before)
        .map(|(after, before)| {
            (after.buffers.saturating_sub(before.buffers) as f64 / elapsed).round() as u64
        })
        .collect();

    let received = consumers.finish();
    let mut bus_errors = Vec::new();
    if let Some(bus) = pipeline.bus() {
        while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(err) = msg.view() {
                bus_errors.push(err.error().to_string());
            }
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    let encoders = encoders.lock().unwrap().clone();
    Outcome {
        idle,
        loaded,
        consumers: received,
        encoders,
        rtp_rates,
        congestion_control,
        sessions_watched,
        rtpgccbwe: counts.rtpgccbwe.load(Ordering::Relaxed),
        clocksync_found: counts.clocksync_found.load(Ordering::Relaxed),
        clocksync_disabled: counts.clocksync_disabled.load(Ordering::Relaxed),
        bus_errors,
    }
}

/// Threads of one kind: the OS thread name without digits, so the threads of
/// every viewer's session fall in the same group.
fn group_key(name: &str) -> String {
    name.chars().filter(|c| !c.is_ascii_digit()).collect()
}

#[derive(Default)]
struct Group {
    idle_threads: usize,
    loaded_threads: usize,
    idle: f32,
    loaded: f32,
    /// The other half of what identifies the threads: their elements in a
    /// table by thread name, their thread names in a table by element.
    others: BTreeSet<String>,
}

/// Group the threads of both windows. `split` gives a thread's group and what
/// to list beside it.
fn group_by(
    outcome: &Outcome,
    split: impl Fn(&ProcessThreadCpu) -> (String, Option<String>),
) -> BTreeMap<String, Group> {
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    let mut add = |threads: &[ProcessThreadCpu], loaded: bool| {
        for t in threads {
            let (key, other) = split(t);
            let group = groups.entry(key).or_default();
            group.others.extend(other);
            if loaded {
                group.loaded_threads += 1;
                group.loaded += t.cpu_usage;
            } else {
                group.idle_threads += 1;
                group.idle += t.cpu_usage;
            }
        }
    };
    add(&outcome.idle.threads, false);
    add(&outcome.loaded.threads, true);
    groups
}

fn group_threads(outcome: &Outcome) -> BTreeMap<String, Group> {
    group_by(outcome, |t| {
        (group_key(&t.name), t.element_name.as_deref().map(group_key))
    })
}

fn group_elements(outcome: &Outcome) -> BTreeMap<String, Group> {
    group_by(outcome, |t| {
        let element = t.element_name.as_deref().map(group_key);
        (
            element.unwrap_or_else(|| "-".to_string()),
            Some(group_key(&t.name)),
        )
    })
}

/// The cost per viewer of the threads whose OS name or registry element
/// contains `needle`, and which name and element pairs those are.
fn matching_threads(outcome: &Outcome, needle: &str, consumers: usize) -> (f32, BTreeSet<String>) {
    let matches = |t: &&ProcessThreadCpu| {
        t.name.contains(needle)
            || t.element_name
                .as_deref()
                .is_some_and(|e| e.contains(needle))
    };
    let idle: f32 = outcome
        .idle
        .threads
        .iter()
        .filter(matches)
        .map(|t| t.cpu_usage)
        .sum();
    let mut loaded = 0.0;
    let mut pairs = BTreeSet::new();
    for t in outcome.loaded.threads.iter().filter(matches) {
        loaded += t.cpu_usage;
        pairs.insert(format!(
            "thread {} / element {}",
            group_key(&t.name),
            t.element_name
                .as_deref()
                .map(group_key)
                .unwrap_or_else(|| "-".to_string())
        ));
    }
    ((loaded - idle) / consumers as f32, pairs)
}

fn table(out: &mut Vec<String>, groups: BTreeMap<String, Group>, key: &str, other: &str, n: f32) {
    let per_consumer = |g: &Group| (g.loaded - g.idle) / n;
    let mut rows: Vec<(String, Group)> = groups.into_iter().collect();
    rows.sort_by(|a, b| per_consumer(&b.1).total_cmp(&per_consumer(&a.1)));
    out.push(format!(
        "{:<18} {:>9} {:>9} {:>10} {:>9}  {}",
        key, "idle", "loaded", "per viewer", "threads", other
    ));
    for (name, g) in &rows {
        let others = if g.others.is_empty() {
            "-".to_string()
        } else {
            g.others.iter().cloned().collect::<Vec<_>>().join(", ")
        };
        out.push(format!(
            "{:<18} {:>9.1} {:>9.1} {:>+10.1} {:>4}->{:<4}  {}",
            name,
            g.idle,
            g.loaded,
            per_consumer(g),
            g.idle_threads,
            g.loaded_threads,
            others
        ));
    }
}

/// The host's CPU model and core count.
fn host() -> String {
    let model = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|info| {
            info.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, model)| model.trim().to_string())
        })
        .unwrap_or_else(|| "unknown CPU".to_string());
    let cores = std::thread::available_parallelism()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    format!("{model}, {cores} cores")
}

fn received_all(outcome: &Outcome) -> bool {
    outcome.consumers.iter().all(|c| c.playing && c.buffers > 0)
}

fn report(cfg: &Config, outcome: &Outcome) -> String {
    let n = cfg.consumers as f32;
    let buffers: Vec<u64> = outcome.consumers.iter().map(|c| c.buffers).collect();
    let idle = outcome.idle.process_cpu_usage;
    let loaded = outcome.loaded.process_cpu_usage;
    let asked = cfg.congestion_control.as_deref().unwrap_or("default");
    let clock_wait = if cfg.webrtcbin_clocksync_off {
        "off"
    } else {
        "on"
    };
    let mut out = vec![
        format!("host          : {}", host()),
        format!(
            "input         : {} ({} {}x{} at 30 fps{})",
            cfg.input.name(),
            cfg.format,
            cfg.width,
            cfg.height,
            match cfg.input {
                Input::Raw => String::new(),
                Input::Encoded => format!(
                    ", x264enc {ENCODED_BITRATE_KBPS} kbit/s, keyframe every {ENCODED_KEYFRAME_INTERVAL} frames"
                ),
            }
        ),
        format!(
            "switch (a)    : congestion-control asked {}, element has {}; rtpgccbwe in sessions: {}",
            asked, outcome.congestion_control, outcome.rtpgccbwe
        ),
        format!(
            "switch (b)    : webrtcbin clocksync {}; found {}, set sync=false on {}",
            clock_wait, outcome.clocksync_found, outcome.clocksync_disabled
        ),
    ];
    if !outcome.sessions_watched {
        out.push(
            "switch (b)    : NOT AVAILABLE, whepserversink has no consumer-pipeline-created signal"
                .to_string(),
        );
    } else if outcome.clocksync_found == 0 {
        out.push("switch (b)    : NOT AVAILABLE, no clocksync seen inside webrtcbin".to_string());
    }
    out.push(format!("consumer codec: {}", cfg.codec));
    out.push(format!(
        "consumers     : {} (RTP buffers received: {:?}, per second in the window: {:?})",
        cfg.consumers, buffers, outcome.rtp_rates
    ));
    out.push(format!(
        "window        : {} s each, after {} s settle",
        cfg.window, cfg.settle
    ));
    out.push(format!("idle          : {:.1}% of a core", idle));
    out.push(format!("loaded        : {:.1}% of a core", loaded));
    out.push(format!(
        "per consumer  : {:.1}% of a core",
        (loaded - idle) / n
    ));
    for line in &outcome.encoders {
        out.push(format!("encoder       : {}", line));
    }
    for error in &outcome.bus_errors {
        out.push(format!("server error  : {}", error));
    }

    let mut groups_of_interest = Vec::new();
    if outcome.loaded.per_thread_available {
        out.push(String::new());
        out.push("CPU by thread group, % of a core (100 = one core)".to_string());
        table(
            &mut out,
            group_threads(outcome),
            "thread name",
            "elements",
            n,
        );
        out.push(String::new());
        out.push("CPU by element in the thread registry".to_string());
        table(
            &mut out,
            group_elements(outcome),
            "element",
            "thread names",
            n,
        );
        for needle in ["clocksync", "errorignore"] {
            let (cost, pairs) = matching_threads(outcome, needle, cfg.consumers);
            out.push(format!(
                "{needle} group: {cost:+.1}% per viewer; {}",
                if pairs.is_empty() {
                    "no thread or element by that name".to_string()
                } else {
                    pairs.into_iter().collect::<Vec<_>>().join(", ")
                }
            ));
            groups_of_interest.push(format!("{needle}={cost:+.1}"));
        }
        let unmapped = outcome
            .loaded
            .threads
            .iter()
            .filter(|t| t.element_name.is_none())
            .count();
        out.push(format!(
            "threads with no element in the registry: {} of {} (loaded)",
            unmapped,
            outcome.loaded.threads.len()
        ));
    } else {
        out.push("per thread    : not available on this platform".to_string());
    }
    // One line per run with everything a table of runs needs.
    out.push(format!(
        "BENCH_RESULT input={} cc={} clocksync={} consumers={} per_viewer={:.1} idle={:.1} loaded={:.1} {} rtp_per_s={:?} rtpgccbwe={} webrtcbin_clocksync_off={}/{} valid={}",
        cfg.input.name(),
        outcome.congestion_control,
        clock_wait,
        cfg.consumers,
        (loaded - idle) / n,
        idle,
        loaded,
        groups_of_interest.join(" "),
        outcome.rtp_rates,
        outcome.rtpgccbwe,
        outcome.clocksync_disabled,
        outcome.clocksync_found,
        received_all(outcome)
    ));
    out.join("\n")
}

/// A consumer that connected and then received nothing costs the server almost
/// nothing, which would read as a cheap viewer rather than a failed run.
fn assert_consumers_received(outcome: &Outcome) {
    let consumers = &outcome.consumers;
    assert!(
        received_all(outcome),
        "a consumer did not reach PLAYING and receive RTP buffers ({:?}), so the per-consumer figure is not a measurement",
        consumers
    );
}

#[test]
#[ignore]
#[serial_test::serial]
fn fanout_cpu_per_consumer() {
    common::init_static_plugins();
    strom::gpu::detect_gpu_capabilities();
    let cfg = Config::from_env();
    let mut required = vec!["whepserversink", "whepclientsrc", "videotestsrc"];
    if cfg.input == Input::Encoded {
        required.extend(["x264enc", "h264parse"]);
    }
    for element in required {
        assert!(
            gst::ElementFactory::find(element).is_some(),
            "{} is required for this benchmark",
            element
        );
    }

    let outcome = run(&cfg);
    println!("{}", report(&cfg, &outcome));
    assert_consumers_received(&outcome);
}

/// One consumer for a few seconds on a small feed. Asserts that the consumer
/// reached PLAYING and received data, and that the report has a thread with CPU
/// use above zero, so a session that never connects cannot pass. `None` if it
/// skipped.
fn smoke(input: Input) -> Option<Outcome> {
    // Per-thread numbers, and the CI image that has the encoder, are Linux.
    if !cfg!(target_os = "linux") {
        common::skip_notice("SKIP: the WHEP bench smoke test runs on Linux only");
        return None;
    }
    let required = [
        "whepserversink",
        "whepclientsrc",
        "videotestsrc",
        "x264enc",
        "h264parse",
        "nicesrc",
        "nicesink",
    ];
    common::init_static_plugins();
    strom::gpu::detect_gpu_capabilities();
    if !common::plugins_available(&required) {
        return None;
    }

    let cfg = Config {
        input,
        format: "I420".to_string(),
        codec: "H264".to_string(),
        consumers: 1,
        width: 640,
        height: 360,
        congestion_control: None,
        webrtcbin_clocksync_off: false,
        settle: 2,
        window: 3,
    };
    let outcome = run(&cfg);
    println!("{}", report(&cfg, &outcome));

    assert_consumers_received(&outcome);
    assert!(
        outcome.loaded.per_thread_available,
        "per-thread CPU is expected on Linux"
    );
    assert!(
        outcome.loaded.threads.iter().any(|t| t.cpu_usage > 0.0),
        "no thread used CPU in the loaded window: {:?}",
        outcome.loaded.threads
    );

    let groups = group_threads(&outcome);
    assert!(
        !groups.is_empty(),
        "the thread grouping is empty: {:?}",
        outcome.loaded.threads
    );
    let group_names: Vec<&String> = groups.keys().collect();
    let with_element = outcome
        .loaded
        .threads
        .iter()
        .any(|t| t.element_name.is_some());
    assert!(
        with_element,
        "no thread sampled under load has an element from the thread registry; groups: {:?}, threads: {:?}",
        group_names, outcome.loaded.threads
    );
    Some(outcome)
}

#[test]
#[serial_test::serial]
fn whep_smoke() {
    smoke(Input::Raw);
}

/// The encoded input reaches a consumer, and nothing encodes it again.
#[test]
#[serial_test::serial]
fn whep_smoke_encoded() {
    let Some(outcome) = smoke(Input::Encoded) else {
        return;
    };
    assert!(
        outcome.encoders.is_empty(),
        "webrtcsink set up an encoder for H.264 input: {:?}",
        outcome.encoders
    );
    // Written past libtest's capture, so the CI log shows that it ran.
    let _ = writeln!(
        std::io::stderr(),
        "whep_smoke_encoded ran: RTP buffers received {:?}",
        outcome
            .consumers
            .iter()
            .map(|c| c.buffers)
            .collect::<Vec<_>>()
    );
}
