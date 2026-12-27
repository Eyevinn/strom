//! What sending one 10 Mbit/s MPEG-TS/SRT Output costs, measured on the real
//! block (#1876).
//!
//! Builds the MPEG-TS/SRT Output in caller mode, feeds it pre-encoded 10 Mbit/s
//! CBR H.264 (so no encoder runs while measuring) and sends to an `srtsrc`
//! listener. The receiver is a child process of this test binary, so neither its
//! threads nor its libsrt `SRT:SndQ` thread are counted. CPU is read as
//! `GET /api/system/threads` reads it, with `ProcessThreadSampler` and the
//! thread registry. The figure for the output is the block's threads plus
//! `SRT:SndQ`.
//!
//! No profiler is in the CI image, so the cost is split by variants, each set up
//! in this test only and none by the block:
//!
//! - `block`: the block as it is. Run first and again last, to show how much the
//!   figures move by themselves.
//! - `sync-off`: the block's `sync` property off, so `srtsink` waits on no clock.
//! - `single-buffers`: an `identity` in front of `srtsink` splits the muxer's
//!   buffer lists into single buffers.
//! - `alignment-70`: ten times larger buffers into `srtsink`
//!   (`mpegtsmux alignment=70`). The receiver reports the message sizes, so it
//!   shows whether the SRT payloads stayed 1316 bytes.
//! - `plain-queue`: the block's queue in front of `srtsink` replaced by one with
//!   the same limits and without the block's probes and signal handler.
//! - `no-queue`: `mpegtsmux` linked to `srtsink`, so it runs on the muxer's
//!   thread.
//!
//! Each row also has the user and system CPU and the voluntary context switches
//! per second (how often the thread slept and woke), from `/proc`.
//!
//! The figures come from a shared CI runner and are an indication only. Nothing
//! is asserted on them: the test fails only when the setup does not work (no
//! data at the receiver, a pipeline error, no thread of the block in the
//! registry). Linux only.
//!
//! ```text
//! cargo test --package strom --test srt_output_cpu_bench -- --nocapture
//! ```

pub mod common;

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use strom::blocks::builtin::mpegtssrt::MpegTsSrtOutputBuilder;
use strom::blocks::BlockBuilder;
use strom::process_threads::ProcessThreadSampler;
use strom::thread_registry::ThreadRegistry;
use strom_types::{FlowId, PropertyValue, ThreadPriority};

/// Set in the receiver child: the port its SRT listener binds.
const CHILD_PORT: &str = "STROM_SRT_BENCH_RECEIVER_PORT";
/// Marks the status lines the receiver prints for its parent.
const CHILD_LINE: &str = "SRT_BENCH_RECEIVER ";

const INSTANCE_ID: &str = "srt_out";

/// The SRT payload of seven MPEG-TS packets.
const PAYLOAD: u64 = 1316;

const BITRATE_KBPS: u32 = 10_000;
const FPS: u64 = 50;
/// Encoded frames, looped. Every frame is an IDR, so the loop is a valid stream.
const FRAMES: usize = 100;

/// What another part of a real flow would set. With no latency every buffer is
/// late at `srtsink` and `sync=true` never waits.
const PIPELINE_LATENCY: gst::ClockTime = gst::ClockTime::from_mseconds(200);

const SETTLE: Duration = Duration::from_secs(3);
const WINDOW: Duration = Duration::from_secs(8);

/// `/proc` reports CPU time in `USER_HZ` ticks, 100 a second on Linux.
const TICKS_PER_SECOND: f64 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    Block,
    SyncOff,
    SingleBuffers,
    Alignment70,
    PlainQueue,
    NoQueue,
    BlockAgain,
}

impl Variant {
    const ALL: [Variant; 7] = [
        Variant::Block,
        Variant::SyncOff,
        Variant::SingleBuffers,
        Variant::Alignment70,
        Variant::PlainQueue,
        Variant::NoQueue,
        Variant::BlockAgain,
    ];

    fn name(self) -> &'static str {
        match self {
            Variant::Block => "block",
            Variant::SyncOff => "sync-off",
            Variant::SingleBuffers => "single-buffers",
            Variant::Alignment70 => "alignment-70",
            Variant::PlainQueue => "plain-queue",
            Variant::NoQueue => "no-queue",
            Variant::BlockAgain => "block-again",
        }
    }
}

/// What the receiver has reported so far.
#[derive(Default)]
struct Received {
    bytes: AtomicU64,
    messages: AtomicU64,
    largest: AtomicU64,
    /// Messages that were not [`PAYLOAD`] bytes.
    other_size: AtomicU64,
}

/// The receiver child process. Dropping this kills it, so a failed assertion
/// does not leave it running.
struct Receiver {
    child: Child,
    received: Arc<Received>,
}

impl Receiver {
    fn spawn(port: u16) -> Self {
        let exe = std::env::current_exe().expect("path of this test binary");
        let mut child = Command::new(exe)
            .args(["receiver_child", "--exact", "--ignored", "--nocapture"])
            .env(CHILD_PORT, port.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the receiver process");
        let stdout = child.stdout.take().expect("receiver stdout");
        let received = Arc::new(Received::default());
        let ready = Arc::new(AtomicBool::new(false));
        let (totals, listening) = (received.clone(), ready.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                // libtest writes "test receiver_child ... " with no newline, so
                // the first line does not start with the marker.
                let Some((_, fields)) = line.split_once(CHILD_LINE) else {
                    continue;
                };
                listening.store(true, Ordering::SeqCst);
                for field in fields.split_whitespace() {
                    let Some((key, value)) = field.split_once('=') else {
                        continue;
                    };
                    let Ok(value) = value.parse::<u64>() else {
                        continue;
                    };
                    let total = match key {
                        "bytes" => &totals.bytes,
                        "messages" => &totals.messages,
                        "largest" => &totals.largest,
                        "other_size" => &totals.other_size,
                        _ => continue,
                    };
                    total.store(value, Ordering::SeqCst);
                }
            }
        });
        let receiver = Receiver { child, received };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ready.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the receiver process never started listening on port {port}"
            );
            sleep(Duration::from_millis(20));
        }
        receiver
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The receiving end, run only as a child of [`output_cpu`].
#[test]
#[ignore]
#[serial_test::serial(srt)]
fn receiver_child() {
    let Ok(port) = std::env::var(CHILD_PORT) else {
        return;
    };
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("srtsrc")
        .property("uri", format!("srt://127.0.0.1:{port}?mode=listener"))
        .build()
        .expect("srtsrc");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .expect("fakesink");
    pipeline.add_many([&src, &sink]).expect("add receiver");
    src.link(&sink).expect("link srtsrc -> fakesink");

    let received = Arc::new(Received::default());
    let totals = received.clone();
    // Test receiver: a buffer probe is how it counts what arrived.
    sink.static_pad("sink")
        .expect("fakesink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data {
                let size = buffer.size() as u64;
                totals.bytes.fetch_add(size, Ordering::Relaxed);
                totals.messages.fetch_add(1, Ordering::Relaxed);
                totals.largest.fetch_max(size, Ordering::Relaxed);
                if size != PAYLOAD {
                    totals.other_size.fetch_add(1, Ordering::Relaxed);
                }
            }
            gst::PadProbeReturn::Ok
        });
    pipeline
        .set_state(gst::State::Playing)
        .expect("receiver to PLAYING");

    // The parent kills this process; the deadline is for a parent that died.
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut out = std::io::stdout();
    while Instant::now() < deadline {
        let line = writeln!(
            out,
            "{}bytes={} messages={} largest={} other_size={}",
            CHILD_LINE,
            received.bytes.load(Ordering::Relaxed),
            received.messages.load(Ordering::Relaxed),
            received.largest.load(Ordering::Relaxed),
            received.other_size.load(Ordering::Relaxed)
        );
        if line.and_then(|()| out.flush()).is_err() {
            break;
        }
        sleep(Duration::from_millis(100));
    }
    let _ = pipeline.set_state(gst::State::Null);
}

/// `FRAMES` frames of 10 Mbit/s CBR H.264 and their caps. Not live, so fast.
fn encode_frames() -> (gst::Caps, Vec<gst::Buffer>) {
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc pattern=snow num-buffers={FRAMES} ! \
         video/x-raw,format=I420,width=640,height=360,framerate={FPS}/1 ! \
         x264enc speed-preset=ultrafast bitrate={BITRATE_KBPS} key-int-max=1 \
         option-string=\"nal-hrd=cbr\" ! \
         video/x-h264,stream-format=byte-stream,alignment=au ! \
         appsink name=sink sync=false"
    ))
    .expect("encoder pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = pipeline
        .by_name("sink")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let mut caps = None;
    let mut frames = Vec::new();
    while let Ok(sample) = sink.pull_sample() {
        caps = sample.caps().map(|c| c.to_owned());
        frames.push(sample.buffer().unwrap().to_owned());
    }
    pipeline.set_state(gst::State::Null).unwrap();
    assert_eq!(frames.len(), FRAMES, "encoder produced too few frames");
    (caps.expect("encoded caps"), frames)
}

fn mbit_per_second(frames: &[gst::Buffer]) -> f64 {
    let bytes: usize = frames.iter().map(|f| f.size()).sum();
    bytes as f64 * 8.0 * FPS as f64 / frames.len() as f64 / 1e6
}

/// Cumulative figures of one thread, from `/proc/self/task`.
#[derive(Clone, Copy, Default)]
struct ProcThread {
    user_ticks: u64,
    system_ticks: u64,
    voluntary_switches: u64,
}

fn read_proc_threads() -> HashMap<u64, ProcThread> {
    let mut threads = HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return threads;
    };
    for entry in entries.flatten() {
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        // A thread can exit between the listing and the read: skip it.
        let (Ok(stat), Ok(status)) = (
            std::fs::read_to_string(entry.path().join("stat")),
            std::fs::read_to_string(entry.path().join("status")),
        ) else {
            continue;
        };
        // utime and stime are the 12th and 13th field after the name, which is
        // in parentheses and may hold spaces.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = rest.split_whitespace().skip(11);
        let mut ticks = || {
            fields
                .next()
                .and_then(|f| f.parse::<u64>().ok())
                .unwrap_or(0)
        };
        let user_ticks = ticks();
        let system_ticks = ticks();
        let voluntary_switches = status
            .lines()
            .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        threads.insert(
            tid,
            ProcThread {
                user_ticks,
                system_ticks,
                voluntary_switches,
            },
        );
    }
    threads
}

/// The threads of one element, or of one kind of libsrt thread.
#[derive(Default)]
struct Row {
    threads: usize,
    cpu: f32,
    user: f64,
    system: f64,
    wakeups: f64,
}

struct Outcome {
    /// The block's threads by element.
    block: BTreeMap<String, Row>,
    /// libsrt's threads: `SRT:SndQ`, and every other `SRT:` thread.
    send_queue: Row,
    other_srt: Row,
    process_cpu: f32,
    mbit: f64,
    messages_per_second: f64,
    largest_message: u64,
    other_size_messages: u64,
    errors: Vec<String>,
}

impl Outcome {
    fn block_cpu(&self) -> f32 {
        self.block.values().map(|r| r.cpu).sum()
    }

    /// The acceptance criterion's figure.
    fn output_cpu(&self) -> f32 {
        self.block_cpu() + self.send_queue.cpu
    }
}

/// Change the installed block as `variant` asks. The block itself is unchanged.
fn apply(variant: Variant, pipeline: &gst::Pipeline, by_id: &HashMap<String, gst::Element>) {
    let element = |name: &str| {
        by_id
            .get(&format!("{INSTANCE_ID}:{name}"))
            .unwrap_or_else(|| panic!("block has no {name}"))
            .clone()
    };
    match variant {
        Variant::Block | Variant::SyncOff | Variant::BlockAgain => {}
        Variant::SingleBuffers => {
            // identity takes no buffer lists, so its sink pad splits them.
            let (queue, sink) = (element("srtsink_queue"), element("srtsink"));
            let split = gst::ElementFactory::make("identity")
                .property("silent", true)
                .property("signal-handoffs", false)
                .build()
                .expect("identity");
            queue.unlink(&sink);
            pipeline.add(&split).unwrap();
            gst::Element::link_many([&queue, &split, &sink])
                .expect("link identity");
        }
        Variant::Alignment70 => element("mpegtsmux").set_property("alignment", 70i32),
        Variant::PlainQueue => {
            // Same name, so its thread is filed under the block as before.
            let queue = gst::ElementFactory::make("queue")
                .name(format!("{INSTANCE_ID}:srtsink_queue"))
                .property_from_str("leaky", "downstream")
                .property("max-size-buffers", 0u32)
                .property("max-size-bytes", 0u32)
                .property("max-size-time", gst::ClockTime::from_seconds(3).nseconds())
                .build()
                .expect("queue");
            pipeline.add(&queue).unwrap();
            gst::Element::link_many([&element("mpegtsmux"), &queue, &element("srtsink")])
                .expect("link plain queue");
        }
        Variant::NoQueue => {
            element("mpegtsmux")
                .link(&element("srtsink"))
                .expect("link muxer -> srtsink");
        }
    }
}

fn run(variant: Variant, caps: &gst::Caps, frames: &[gst::Buffer]) -> Outcome {
    let port = common::listener_port();
    let receiver = Receiver::spawn(port);

    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert(
        "srt_uri".to_string(),
        PropertyValue::String(format!("srt://127.0.0.1:{port}?mode=caller")),
    );
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(1));
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(0));
    props.insert(
        "sync".to_string(),
        PropertyValue::Bool(variant != Variant::SyncOff),
    );
    let ctx = common::block::context();
    let built = MpegTsSrtOutputBuilder
        .build(INSTANCE_ID, &props, &ctx)
        .expect("MPEG-TS/SRT Output block builds");

    let pipeline = gst::Pipeline::new();
    let queue_id = format!("{INSTANCE_ID}:srtsink_queue");
    let by_id = if matches!(variant, Variant::PlainQueue | Variant::NoQueue) {
        common::block::install_except(&pipeline, &built, &[queue_id.as_str()])
    } else {
        common::block::install(&pipeline, &built)
    };
    apply(variant, &pipeline, &by_id);
    common::block::run_setups(&ctx);

    let appsrc = gst_app::AppSrc::builder()
        .caps(caps)
        .is_live(true)
        .format(gst::Format::Time)
        .build();
    pipeline.add(&appsrc).unwrap();
    appsrc
        .link(
            by_id
                .get(&format!("{INSTANCE_ID}:video_input"))
                .expect("block exposes a video input"),
        )
        .expect("link appsrc -> SRT output");

    // Register the streaming threads as a flow does.
    let registry = ThreadRegistry::new();
    let _priority_state = strom::gst::setup_thread_priority_handler(
        &pipeline,
        ThreadPriority::Normal,
        None,
        FlowId::nil(),
        Some(registry.clone()),
    );
    pipeline.set_latency(PIPELINE_LATENCY);
    pipeline
        .set_state(gst::State::Playing)
        .expect("sender to PLAYING");

    // Feed frames at FPS, in real time.
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let stop = stop.clone();
        let appsrc = appsrc.clone();
        let frames = frames.to_vec();
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                // Stamp with the running time, as a live source does.
                let mut buffer = frames[(n as usize) % frames.len()].copy();
                let now = appsrc.current_running_time();
                {
                    let b = buffer.make_mut();
                    b.set_pts(now);
                    b.set_dts(now);
                }
                if appsrc.push_buffer(buffer).is_err() {
                    break;
                }
                n += 1;
                let next = start + Duration::from_micros(n * 1_000_000 / FPS);
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        })
    };

    let received = &receiver.received;
    let deadline = Instant::now() + Duration::from_secs(15);
    while received.bytes.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(20));
    }
    sleep(SETTLE);

    let mut sampler = ProcessThreadSampler::new();
    let _ = sampler.refresh(&registry);
    let before = read_proc_threads();
    let bytes_before = received.bytes.load(Ordering::SeqCst);
    let messages_before = received.messages.load(Ordering::SeqCst);
    let started = Instant::now();
    sleep(WINDOW);
    let stats = sampler
        .refresh(&registry)
        .expect("a CPU report for the measurement window");
    let after = read_proc_threads();
    let seconds = started.elapsed().as_secs_f64();
    let bytes = received.bytes.load(Ordering::SeqCst) - bytes_before;
    let messages = received.messages.load(Ordering::SeqCst) - messages_before;

    let mut block: BTreeMap<String, Row> = BTreeMap::new();
    let mut send_queue = Row::default();
    let mut other_srt = Row::default();
    for thread in &stats.threads {
        let row = if thread.block_id.as_deref() == Some(INSTANCE_ID) {
            let element = thread.element_name.clone().unwrap_or_default();
            block.entry(element).or_default()
        } else if thread.name.starts_with("SRT:SndQ") {
            &mut send_queue
        } else if thread.name.starts_with("SRT:") {
            &mut other_srt
        } else {
            continue;
        };
        row.threads += 1;
        row.cpu += thread.cpu_usage;
        let now = after.get(&thread.thread_id).copied().unwrap_or_default();
        // A thread that started inside the window has no baseline.
        if let Some(then) = before.get(&thread.thread_id) {
            let percent = |ticks: u64| ticks as f64 * 100.0 / TICKS_PER_SECOND / seconds;
            row.user += percent(now.user_ticks.saturating_sub(then.user_ticks));
            row.system += percent(now.system_ticks.saturating_sub(then.system_ticks));
            let woke = now
                .voluntary_switches
                .saturating_sub(then.voluntary_switches);
            row.wakeups += woke as f64 / seconds;
        }
    }

    let mut errors = Vec::new();
    let bus = pipeline.bus().expect("pipeline bus");
    while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
        if let gst::MessageView::Error(err) = msg.view() {
            errors.push(format!("{} ({:?})", err.error(), err.debug()));
        }
    }

    let outcome = Outcome {
        block,
        send_queue,
        other_srt,
        process_cpu: stats.process_cpu_usage,
        mbit: bytes as f64 * 8.0 / 1e6 / seconds,
        messages_per_second: messages as f64 / seconds,
        largest_message: received.largest.load(Ordering::SeqCst),
        other_size_messages: received.other_size.load(Ordering::SeqCst),
        errors,
    };
    stop.store(true, Ordering::Relaxed);
    let _ = pipeline.set_state(gst::State::Null);
    let _ = feeder.join();
    outcome
}

fn report(variant: Variant, outcome: &Outcome) -> String {
    let mut out = vec![
        format!("--- variant {} ---", variant.name()),
        format!(
            "received: {:.2} Mbit/s, {:.0} messages/s, largest {} bytes, {} not {PAYLOAD} bytes",
            outcome.mbit,
            outcome.messages_per_second,
            outcome.largest_message,
            outcome.other_size_messages
        ),
        format!(
            "{:<28} {:>7} {:>7} {:>7} {:>7} {:>10}",
            "threads of", "count", "cpu %", "user %", "sys %", "wakeups/s"
        ),
    ];
    let libsrt = [
        ("SRT:SndQ", &outcome.send_queue),
        ("SRT: other", &outcome.other_srt),
    ];
    let rows = outcome
        .block
        .iter()
        .map(|(name, row)| (name.as_str(), row))
        .chain(libsrt);
    for (name, row) in rows {
        out.push(format!(
            "{:<28} {:>7} {:>7.1} {:>7.1} {:>7.1} {:>10.0}",
            name, row.threads, row.cpu, row.user, row.system, row.wakeups
        ));
    }
    for error in &outcome.errors {
        out.push(format!("pipeline error: {error}"));
    }
    out.push(format!(
        "SRT_BENCH_RESULT variant={} output={:.1} block={:.1} sndq={:.1} process={:.1} mbit={:.2} messages_per_s={:.0}",
        variant.name(),
        outcome.output_cpu(),
        outcome.block_cpu(),
        outcome.send_queue.cpu,
        outcome.process_cpu,
        outcome.mbit,
        outcome.messages_per_second
    ));
    out.join("\n")
}

#[test]
#[serial_test::serial(srt)]
fn output_cpu() {
    // Per-thread CPU and the /proc figures are Linux.
    if !cfg!(target_os = "linux") {
        common::skip_notice("SKIP: the SRT output CPU bench runs on Linux only");
        return;
    }
    let required = [
        "mpegtsmux",
        "srtsink",
        "srtsrc",
        "videotestsrc",
        "x264enc",
        "h264parse",
        "appsrc",
        "appsink",
        "queue",
        "identity",
        "fakesink",
    ];
    if !common::plugins_available(&required) {
        return;
    }
    let (caps, frames) = encode_frames();
    let input_mbit = mbit_per_second(&frames);
    assert!(
        (8.0..12.0).contains(&input_mbit),
        "the input is {input_mbit:.2} Mbit/s, not about {BITRATE_KBPS} kbit/s"
    );
    let cores = std::thread::available_parallelism()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    // Written past libtest's capture, so the figures reach the CI log.
    let _ = writeln!(
        std::io::stderr(),
        "SRT output CPU (#1876): input {input_mbit:.2} Mbit/s H.264, {cores} cores, {} s window, \
         % of one core, shared runner",
        WINDOW.as_secs()
    );

    for variant in Variant::ALL {
        let outcome = run(variant, &caps, &frames);
        let _ = writeln!(std::io::stderr(), "{}", report(variant, &outcome));
        // Whether srtsink takes buffers above one payload is one of the things
        // this variant finds out, so it is reported and not asserted.
        if variant == Variant::Alignment70 {
            continue;
        }
        assert!(
            outcome.errors.is_empty(),
            "{}: the sender errored: {:?}",
            variant.name(),
            outcome.errors
        );
        assert!(
            outcome.mbit > 0.0,
            "{}: the receiver got no data in the window",
            variant.name()
        );
        assert!(
            !outcome.block.is_empty(),
            "{}: no thread of the block is in the thread registry",
            variant.name()
        );
    }
}
