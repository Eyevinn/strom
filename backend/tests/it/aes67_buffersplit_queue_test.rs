//! AES67 Input compacts the 1 ms packets it receives with `audiobuffersplit`.
//! The split pushes from the jitterbuffer's streaming thread, so without a
//! thread boundary after it a downstream that blocks now and then (an encoder,
//! a syncing sink) stalls the receive path. Audio then goes missing before the
//! split, and every gap makes it resync: a WHIP output to an intercom sounded
//! broken until `buffer_duration_ms` was set to 0.
//!
//! The test builds the real block, feeds it 1 ms L24 packets over loopback and
//! puts a syncing sink behind it that blocks every few buffers. It requires all
//! of the audio to come out. Without the queue after the split, about two
//! thirds of it is lost.
//!
//! It also prints where along the way audio went missing, one `aes67 loss
//! diag:` line per measuring point, to tell a loss in Strom's pipeline from one
//! on the runner (#1786). The probes only count.
//!
//! A second test runs the same measurement with the queue taken out of the
//! built block and asserts nothing about the audio: its log shows whether the
//! first test would still notice the queue missing on that platform.

use crate::common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::builtin::get_builder;
use strom_types::PropertyValue;

const RATE: u64 = 48_000;
const CHANNELS: u64 = 2;
const BYTES_PER_FRAME: u64 = CHANNELS * 3;
/// The sender's RTP header: no CSRC and no extension.
const RTP_HEADER_BYTES: u64 = 12;
const DIAG: &str = "aes67 loss diag:";
const QUEUE: &str = "aes67:audiobuffersplit_queue";

/// The measuring points, in the order the audio passes them.
const STAGES: [&str; 9] = [
    "sender_udpsink_in",
    "udpsrc_out",
    "jitterbuffer_in",
    "jitterbuffer_out",
    "depay_out",
    "split_in",
    "split_out",
    "queue_out",
    "block_out",
];
const SENT: usize = 0;
const UDPSRC: usize = 1;
const JB_IN: usize = 2;
const JB_OUT: usize = 3;
const DEPAY: usize = 4;
const SPLIT_IN: usize = 5;
const SPLIT_OUT: usize = 6;
const QUEUE_OUT: usize = 7;
const BLOCK_OUT: usize = 8;

/// What passed one measuring point.
#[derive(Default)]
struct Tap {
    buffers: AtomicU64,
    bytes: AtomicU64,
    disconts: AtomicU64,
}

impl Tap {
    fn count(&self, buffer: &gst::BufferRef) {
        self.buffers.fetch_add(1, Ordering::Relaxed);
        self.bytes
            .fetch_add(buffer.size() as u64, Ordering::Relaxed);
        if buffer.flags().contains(gst::BufferFlags::DISCONT) {
            self.disconts.fetch_add(1, Ordering::Relaxed);
        }
    }
}

type Taps = Arc<[Tap; STAGES.len()]>;

fn tap(element: &gst::Element, pad: &str, taps: &Taps, stage: usize) {
    let Some(pad) = element.static_pad(pad) else {
        common::skip_notice(&format!("{DIAG} no {pad} pad for {}", STAGES[stage]));
        return;
    };
    let taps = taps.clone();
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, info| {
            match &info.data {
                Some(gst::PadProbeData::Buffer(buffer)) => taps[stage].count(buffer),
                Some(gst::PadProbeData::BufferList(list)) => {
                    list.iter().for_each(|buffer| taps[stage].count(buffer))
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
}

/// Buffers and audio frames seen so far at each measuring point.
fn snapshot(taps: &Taps) -> [(u64, u64); STAGES.len()] {
    std::array::from_fn(|stage| {
        let buffers = taps[stage].buffers.load(Ordering::Relaxed);
        let mut bytes = taps[stage].bytes.load(Ordering::Relaxed);
        if matches!(stage, SENT | UDPSRC | JB_IN | JB_OUT) {
            bytes = bytes.saturating_sub(buffers * RTP_HEADER_BYTES);
        }
        (buffers, bytes / BYTES_PER_FRAME)
    })
}

fn elements_of(pipeline: &gst::Pipeline, factory: &str) -> Vec<gst::Element> {
    pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|e| e.factory().is_some_and(|f| f.name() == factory))
        .collect()
}

/// num-pushed, num-lost, num-late and num-duplicates of each jitterbuffer.
fn jitterbuffer_stats(pipeline: &gst::Pipeline) -> String {
    let stats: Vec<String> = elements_of(pipeline, "rtpjitterbuffer")
        .iter()
        .map(|jb| jb.property::<gst::Structure>("stats").to_string())
        .collect();
    if stats.is_empty() {
        "no rtpjitterbuffer found".to_string()
    } else {
        stats.join(" | ")
    }
}

/// Datagrams this host has dropped because a UDP socket's receive buffer was
/// full. Host-wide, so tests running beside this one count too.
fn udp_full_socket_drops() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let snmp = std::fs::read_to_string("/proc/net/snmp").ok()?;
        let mut udp = snmp.lines().filter(|line| line.starts_with("Udp:"));
        let column = udp
            .next()?
            .split_whitespace()
            .position(|name| name == "RcvbufErrors")?;
        udp.next()?.split_whitespace().nth(column)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("netstat")
            .args(["-s", "-p", "udp"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find(|line| line.contains("dropped due to full socket buffers"))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Hold the calling thread for `duration`. The macOS CI runner stretched 25 ms
/// sleeps to about 103 ms (#1786), which left the sink slower than real time, so
/// there the thread spins until the deadline.
fn stall(duration: Duration) {
    if cfg!(target_os = "macos") {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            std::hint::spin_loop();
        }
    } else {
        std::thread::sleep(duration);
    }
}

/// Audio frames the sink got in the measuring window, and how many were sent in
/// a window of that length.
struct Measured {
    received: u64,
    expected: u64,
}

#[test]
#[serial_test::serial(aes67_buffersplit)]
fn aes67_input_keeps_all_audio_when_downstream_blocks() {
    let Some(Measured { received, expected }) = measure(true) else {
        return;
    };
    assert!(
        received * 100 >= expected * 90,
        "AES67 Input delivered {received} of {expected} frames ({}%) while downstream \
         blocked now and then; audio is lost before the buffer split",
        received * 100 / expected
    );
}

/// Measuring only: the same run without the queue after the split (#1786).
#[test]
#[serial_test::serial(aes67_buffersplit)]
fn aes67_input_without_the_split_queue_is_measured() {
    let Some(Measured { received, expected }) = measure(false) else {
        return;
    };
    common::skip_notice(&format!(
        "{DIAG} without_queue received_frames={received} expected_frames={expected} \
         percent={}",
        received * 100 / expected
    ));
}

/// Build the AES67 Input, feed it over loopback behind a sink that stalls, and
/// count what comes out. `with_queue = false` links around the queue after
/// `audiobuffersplit`. Returns `None` if a plugin is missing.
fn measure(with_queue: bool) -> Option<Measured> {
    if !common::plugins_available(&[
        "filesrc",
        "sdpdemux",
        "rtpbin",
        "udpsrc",
        "udpsink",
        "decodebin",
        "rtpL24depay",
        "rtpL24pay",
        "capssetter",
        "audiobuffersplit",
        "queue",
        "audioconvert",
        "audioresample",
        "audiotestsrc",
        "fakesink",
    ]) {
        return None;
    }
    common::skip_notice(&format!("{DIAG} run with_queue={with_queue}"));

    let port = common::listener_port();
    let sdp = format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=buffersplit queue test\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 96\r\n\
         a=rtpmap:96 L24/48000/2\r\n\
         a=ptime:1\r\n"
    );

    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert("SDP".to_string(), PropertyValue::String(sdp));
    props.insert("buffer_duration_ms".to_string(), PropertyValue::Int(10));
    let ctx = common::block::context();
    let built = get_builder("builtin.aes67_input")
        .expect("AES67 Input has a builder")
        .build("aes67", &props, &ctx)
        .expect("AES67 Input builds");

    let pipeline = gst::Pipeline::new();
    for (_, element) in &built.elements {
        if with_queue || element.name() != QUEUE {
            pipeline.add(element).expect("add block element");
        }
    }
    let mut links = built.internal_links.clone();
    if !with_queue {
        let into = links
            .iter()
            .position(|(_, to)| to.element_id == QUEUE)
            .expect("a link into the split queue");
        let (before, _) = links.remove(into);
        let out_of = links
            .iter()
            .position(|(from, _)| from.element_id == QUEUE)
            .expect("a link out of the split queue");
        links[out_of].0 = before;
    }
    for (from, to) in &links {
        let src = pipeline
            .by_name(&from.element_id)
            .expect("internal link source is in the pipeline");
        let dst = pipeline
            .by_name(&to.element_id)
            .expect("internal link sink is in the pipeline");
        // sdpdemux's stream pad only exists once the SDP is parsed; the
        // pipeline manager defers that link, and so does this test.
        if let Some(pad) = from.pad_name.as_deref() {
            if src.static_pad(pad).is_none() {
                let dst = dst.downgrade();
                let sink_pad = to.pad_name.clone();
                let wanted = pad.to_string();
                src.connect_pad_added(move |_, new_pad| {
                    if new_pad.name() != wanted.as_str() {
                        return;
                    }
                    let Some(dst) = dst.upgrade() else { return };
                    let sink = dst
                        .static_pad(sink_pad.as_deref().expect("named sink pad"))
                        .expect("deferred link sink pad");
                    new_pad.link(&sink).expect("deferred internal link");
                });
                continue;
            }
        }
        src.link_pads(from.pad_name.as_deref(), &dst, to.pad_name.as_deref())
            .expect("internal AES67 link");
    }
    common::block::run_setups(&ctx);

    let out = pipeline
        .by_name("aes67:audioresample")
        .expect("AES67 Input ends in audioresample");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", true)
        .build()
        .expect("fakesink");
    pipeline.add(&sink).expect("add sink");
    out.link(&sink).expect("link block output to sink");

    let taps: Taps = Arc::new(std::array::from_fn(|_| Tap::default()));
    for (name, pad, stage) in [
        ("aes67:audiobuffersplit", "sink", SPLIT_IN),
        ("aes67:audiobuffersplit", "src", SPLIT_OUT),
        (QUEUE, "src", QUEUE_OUT),
        ("aes67:audioresample", "src", BLOCK_OUT),
    ] {
        match pipeline.by_name(name) {
            Some(element) => tap(&element, pad, &taps, stage),
            None => common::skip_notice(&format!("{DIAG} no element {name}")),
        }
    }
    // sdpdemux and decodebin add these once the pipeline starts.
    {
        let taps = taps.clone();
        pipeline.connect_deep_element_added(move |_, _, element| {
            let Some(factory) = element.factory() else {
                return;
            };
            match factory.name().as_str() {
                "udpsrc" => tap(element, "src", &taps, UDPSRC),
                "rtpjitterbuffer" => {
                    tap(element, "sink", &taps, JB_IN);
                    tap(element, "src", &taps, JB_OUT);
                }
                "rtpL24depay" => tap(element, "src", &taps, DEPAY),
                _ => {}
            }
        });
    }
    // How long the sink's stalls really take: a runner that overshoots them
    // makes a slower consumer than the test means to be.
    let sleeps = Arc::new(AtomicU64::new(0));
    let slept_us = Arc::new(AtomicU64::new(0));
    let longest_sleep_us = Arc::new(AtomicU64::new(0));

    // Count what leaves the block, and block the streaming thread now and
    // then, as an encoder or a WebRTC sink does.
    let frames = Arc::new(AtomicU64::new(0));
    let buffers = Arc::new(AtomicU64::new(0));
    {
        let frames = frames.clone();
        let buffers = buffers.clone();
        let sleeps = sleeps.clone();
        let slept_us = slept_us.clone();
        let longest_sleep_us = longest_sleep_us.clone();
        out.static_pad("src")
            .expect("audioresample src pad")
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buffer) = info.buffer() {
                    frames.fetch_add(buffer.size() as u64 / BYTES_PER_FRAME, Ordering::Relaxed);
                    if buffers.fetch_add(1, Ordering::Relaxed) % 5 == 4 {
                        let before = Instant::now();
                        stall(Duration::from_millis(25));
                        let took = before.elapsed().as_micros() as u64;
                        sleeps.fetch_add(1, Ordering::Relaxed);
                        slept_us.fetch_add(took, Ordering::Relaxed);
                        longest_sleep_us.fetch_max(took, Ordering::Relaxed);
                    }
                }
                gst::PadProbeReturn::Ok
            });
    }

    let sender = gst::parse::launch(&format!(
        "audiotestsrc is-live=true wave=red-noise samplesperbuffer=48 \
         ! audio/x-raw,format=S24BE,rate={RATE},channels={CHANNELS} \
         ! rtpL24pay pt=96 min-ptime=1000000 max-ptime=1000000 \
         ! udpsink name=send host=127.0.0.1 port={port}"
    ))
    .expect("sender pipeline");
    let send = sender
        .downcast_ref::<gst::Bin>()
        .and_then(|bin| bin.by_name("send"))
        .expect("sender has its udpsink");
    tap(&send, "sink", &taps, SENT);

    let drops_before = udp_full_socket_drops();

    pipeline
        .set_state(gst::State::Playing)
        .expect("receiver to PLAYING");
    sender
        .set_state(gst::State::Playing)
        .expect("sender to PLAYING");

    // Let the stream settle, then measure over a fixed window.
    std::thread::sleep(Duration::from_secs(1));
    let at_start = snapshot(&taps);
    let jb_at_start = jitterbuffer_stats(&pipeline);
    let start_frames = frames.load(Ordering::Relaxed);
    let window = Duration::from_secs(4);
    let started = Instant::now();
    std::thread::sleep(window);
    let received = frames.load(Ordering::Relaxed) - start_frames;
    let measured = started.elapsed();
    let at_end = snapshot(&taps);
    let jb_at_end = jitterbuffer_stats(&pipeline);

    let error = common::bus::first_error(&pipeline.bus().expect("bus"), Duration::ZERO);
    sender.set_state(gst::State::Null).expect("sender to NULL");

    // Let what is still on its way arrive, then report. The totals include
    // what was sent before the receiver's socket was open; the window does not.
    std::thread::sleep(Duration::from_secs(1));
    let total = snapshot(&taps);
    for (stage, name) in STAGES.iter().enumerate() {
        common::skip_notice(&format!(
            "{DIAG} stage={name} window_buffers={} window_frames={} total_buffers={} \
             total_frames={} disconts={}",
            at_end[stage].0 - at_start[stage].0,
            at_end[stage].1 - at_start[stage].1,
            total[stage].0,
            total[stage].1,
            taps[stage].disconts.load(Ordering::Relaxed),
        ));
    }
    for (at, stats) in [
        ("window_start", jb_at_start),
        ("window_end", jb_at_end),
        ("drained", jitterbuffer_stats(&pipeline)),
    ] {
        common::skip_notice(&format!("{DIAG} jitterbuffer at={at} {stats}"));
    }
    let udpsrc_buffers: Vec<i32> = elements_of(&pipeline, "udpsrc")
        .iter()
        .map(|src| src.property::<i32>("buffer-size"))
        .collect();
    common::skip_notice(&format!(
        "{DIAG} socket udp_full_drops_before={drops_before:?} udp_full_drops_after={:?} \
         udpsrc_buffer_size={udpsrc_buffers:?} udpsink_bytes_served={}",
        udp_full_socket_drops(),
        send.property::<u64>("bytes-served"),
    ));
    common::skip_notice(&format!(
        "{DIAG} sink expected_frames={} received_frames={received} window_ms={} sleeps={} \
         slept_ms={} longest_sleep_ms={}",
        RATE * window.as_secs(),
        measured.as_millis(),
        sleeps.load(Ordering::Relaxed),
        slept_us.load(Ordering::Relaxed) / 1000,
        longest_sleep_us.load(Ordering::Relaxed) / 1000,
    ));

    pipeline
        .set_state(gst::State::Null)
        .expect("receiver to NULL");
    assert!(error.is_none(), "receiver posted an error: {:?}", error);

    Some(Measured {
        received,
        expected: RATE * window.as_secs(),
    })
}
