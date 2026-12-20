//! Guard test (#1317): the MPEG-TS/SRT Output gives its tracks the same PIDs
//! whatever order they get caps in, and puts the PCR on the first video track.
//!
//! The block used to request an unnamed `mpegtsmux` pad when a track's caps
//! arrived, so the first branch to get caps got the lowest PID and, being the
//! first stream of the program, the PCR. A source that starts late (an encoder
//! that needs a second before its first frame) then left audio on the low PID
//! with the PCR on it, and a receiver that takes the lowest PID as the main
//! stream or the PCR as the clock read the wrong stream.
//!
//! Each test builds the real block, holds the video back until every audio
//! track has its pad on the muxer (audio gets caps first, the failing order),
//! taps the muxed bytes on `mpegtsmux:src`, and reads the PAT and then the PMT
//! out of them. It runs the whole thing twice on fresh pipelines: the layout
//! must be the same after a restart. The video has B-frames, as the
//! rest of the MPEG-TS tests do (a muxer that reads timestamps must see them
//! step back).
//!
//! On the old unnamed-pad code the audio PID is lower than the video PID and
//! `pcr_pid` is the audio PID, so every assertion on the layout fails.

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mpegtssrt::MpegTsSrtOutputBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

/// Elements this test needs beyond core GStreamer. Missing on a bare CI image.
const REQUIRED: &[&str] = &[
    "mpegtsmux",
    "srtsink",
    "x264enc",
    "h264parse",
    "avenc_aac",
    "aacparse",
    "videotestsrc",
    "audiotestsrc",
    "audioconvert",
    "audioresample",
    "capsfilter",
];

const INSTANCE_ID: &str = "tsout";
const VIDEO_PID_BASE: u16 = 0x41;
const STREAM_TYPE_H264: u8 = 0x1b;

/// What the muxed bytes say about the program.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pmt {
    pcr_pid: u16,
    /// `(stream_type, elementary_pid)` in the order the PMT lists them.
    streams: Vec<(u8, u16)>,
}

impl Pmt {
    fn video_pids(&self) -> Vec<u16> {
        self.pids(|t| t == STREAM_TYPE_H264)
    }

    fn audio_pids(&self) -> Vec<u16> {
        self.pids(|t| t != STREAM_TYPE_H264)
    }

    fn pids(&self, keep: impl Fn(u8) -> bool) -> Vec<u16> {
        let mut pids: Vec<u16> = self
            .streams
            .iter()
            .filter(|(t, _)| keep(*t))
            .map(|(_, p)| *p)
            .collect();
        pids.sort_unstable();
        pids
    }
}

/// What one run left: the program the bytes describe, and which element feeds
/// each muxer pad.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    pmt: Pmt,
    /// `(muxer pad name, name of the element linked to it)`, sorted.
    pad_feeds: Vec<(String, String)>,
}

fn pid_of(packet: &[u8]) -> u16 {
    (((packet[1] & 0x1f) as u16) << 8) | packet[2] as u16
}

/// The first section starting in `packet`, when it carries one. Sections of
/// the tables read here (one PAT entry, a PMT of a few streams) fit in the one
/// packet they start in.
fn section_start(packet: &[u8]) -> Option<&[u8]> {
    if packet[1] & 0x40 == 0 {
        return None; // no payload_unit_start_indicator
    }
    let adaptation = (packet[3] >> 4) & 0x3;
    let mut offset = 4;
    if adaptation & 0x2 != 0 {
        offset += 1 + packet[4] as usize;
    }
    if adaptation & 0x1 == 0 || offset >= packet.len() {
        return None;
    }
    let pointer = packet[offset] as usize;
    packet.get(offset + 1 + pointer..)
}

/// The PMT PID of the first program in the first PAT.
fn pmt_pid_from_pat(bytes: &[u8]) -> Option<u16> {
    for packet in bytes
        .as_chunks::<188>()
        .0
        .iter()
        .filter(|p| pid_of(p.as_slice()) == 0)
    {
        let Some(s) = section_start(packet) else {
            continue;
        };
        if s.len() < 12 || s[0] != 0x00 {
            continue;
        }
        let end = 3 + ((((s[1] & 0x0f) as usize) << 8) | s[2] as usize) - 4; // before the CRC
        let mut i = 8;
        while i + 4 <= end.min(s.len()) {
            let program = ((s[i] as u16) << 8) | s[i + 1] as u16;
            let pid = (((s[i + 2] & 0x1f) as u16) << 8) | s[i + 3] as u16;
            if program != 0 {
                return Some(pid);
            }
            i += 4;
        }
    }
    None
}

/// Every PMT on `pmt_pid`, in stream order.
fn pmts(bytes: &[u8], pmt_pid: u16) -> Vec<Pmt> {
    let mut out = Vec::new();
    for packet in bytes
        .as_chunks::<188>()
        .0
        .iter()
        .filter(|p| pid_of(p.as_slice()) == pmt_pid)
    {
        let Some(s) = section_start(packet) else {
            continue;
        };
        if s.len() < 12 || s[0] != 0x02 {
            continue;
        }
        let end = 3 + ((((s[1] & 0x0f) as usize) << 8) | s[2] as usize) - 4; // before the CRC
        if end > s.len() {
            continue; // spans packets; not expected for a few streams
        }
        let pcr_pid = (((s[8] & 0x1f) as u16) << 8) | s[9] as u16;
        let program_info = (((s[10] & 0x0f) as usize) << 8) | s[11] as usize;
        let mut streams = Vec::new();
        let mut i = 12 + program_info;
        while i + 5 <= end {
            let stream_type = s[i];
            let pid = (((s[i + 1] & 0x1f) as u16) << 8) | s[i + 2] as u16;
            let es_info = (((s[i + 3] & 0x0f) as usize) << 8) | s[i + 4] as usize;
            streams.push((stream_type, pid));
            i += 5 + es_info;
        }
        out.push(Pmt { pcr_pid, streams });
    }
    out
}

/// The PMT the bytes ended on: it lists every stream once all branches linked.
fn final_pmt(bytes: &[u8]) -> Pmt {
    assert!(
        !bytes.is_empty() && bytes.len().is_multiple_of(188),
        "the muxer tap holds {} bytes, not a whole number of 188-byte packets",
        bytes.len()
    );
    assert!(
        bytes.as_chunks::<188>().0.iter().all(|p| p[0] == 0x47),
        "lost TS sync in the muxed bytes"
    );
    let pmt_pid = pmt_pid_from_pat(bytes).expect("a PAT with a program in the muxed bytes");
    pmts(bytes, pmt_pid)
        .pop()
        .expect("a PMT on the PAT's PMT PID in the muxed bytes")
}

/// Build the block with `nv` video and `na` audio tracks, hold the video back
/// until every audio track has requested its muxer pad, then let it through
/// (last track first) and run to EOS. Returns what the muxed bytes say.
fn run_once(nv: usize, na: usize) -> Observed {
    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert(
        "num_video_tracks".to_string(),
        PropertyValue::UInt(nv as u64),
    );
    props.insert(
        "num_audio_tracks".to_string(),
        PropertyValue::UInt(na as u64),
    );
    // Listener that nothing connects to: the test reads the muxer's output,
    // never the socket. wait_for_connection=false keeps srtsink from blocking.
    props.insert(
        "srt_uri".to_string(),
        PropertyValue::String(format!(
            "srt://127.0.0.1:{}?mode=listener",
            common::free_udp_port()
        )),
    );
    props.insert(
        "wait_for_connection".to_string(),
        PropertyValue::Bool(false),
    );

    let ctx = common::block::context();
    let built = MpegTsSrtOutputBuilder
        .build(INSTANCE_ID, &props, &ctx)
        .expect("mpegts/srt output block builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);
    let input = |name: &str| {
        by_id
            .get(&format!("{}:{}", INSTANCE_ID, name))
            .unwrap_or_else(|| panic!("block exposes {name}"))
            .clone()
    };
    let mux = input("mpegtsmux");

    // The video: B-frames, held on the encoder's src pad. A blocking probe
    // holds back the caps event and every buffer, so the block's video branch
    // sees nothing and requests no muxer pad until the test lets it.
    let mut held = Vec::new();
    for i in 0..nv {
        let src = gst::ElementFactory::make("videotestsrc")
            .property("num-buffers", 75i32)
            .property("is-live", true)
            .build()
            .expect("videotestsrc");
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 320i32)
                    .field("height", 240i32)
                    .field("framerate", gst::Fraction::new(25, 1))
                    .build(),
            )
            .build()
            .expect("capsfilter");
        let enc = gst::ElementFactory::make("x264enc")
            .property("key-int-max", 10u32)
            .property("bframes", 2u32)
            .property("b-adapt", false)
            .property("rc-lookahead", 5i32)
            .property_from_str("speed-preset", "superfast")
            .build()
            .expect("x264enc");
        pipeline.add_many([&src, &caps, &enc]).unwrap();
        gst::Element::link_many([&src, &caps, &enc]).unwrap();
        let target = if nv == 1 {
            "video_input".to_string()
        } else {
            format!("video_input_{}", i)
        };
        enc.link(&input(&target))
            .expect("link video into the block");
        let pad = enc.static_pad("src").expect("encoder src pad");
        let id = pad
            .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                gst::PadProbeReturn::Ok
            })
            .expect("block probe attaches");
        held.push((pad, id));
    }

    // The audio: raw, so the block encodes it to AAC.
    for j in 0..na {
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("num-buffers", 150i32)
            .property("is-live", true)
            .property("samplesperbuffer", 1024i32)
            .property("freq", 440.0 * (j + 1) as f64)
            .build()
            .expect("audiotestsrc");
        pipeline.add(&src).unwrap();
        src.link(&input(&format!("audio_input_{}", j)))
            .expect("link audio into the block");
    }

    common::block::run_setups(&ctx);

    // Tap the muxed bytes before they reach srtsink.
    let bytes: Arc<Mutex<Vec<u8>>> = Arc::default();
    let tap = bytes.clone();
    mux.static_pad("src")
        .expect("mpegtsmux src pad")
        // Test tap on the muxer output, never in the block: a buffer probe is
        // how the test reads the muxed bytes without a network round trip.
        // mpegtsmux pushes buffer lists, so the probe takes both.
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                let append = |b: &gst::BufferRef| {
                    if let Ok(map) = b.map_readable() {
                        tap.lock().unwrap().extend_from_slice(map.as_slice());
                    }
                };
                match info.data {
                    Some(gst::PadProbeData::Buffer(ref b)) => append(b),
                    Some(gst::PadProbeData::BufferList(ref l)) => l.iter().for_each(append),
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        )
        .expect("tap attaches to the muxer src pad");

    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline goes to PLAYING");

    let bus = pipeline.bus().expect("pipeline has a bus");
    let deadline = Instant::now() + Duration::from_secs(20);
    let fail_on_error = |msg: &gst::Message| {
        if let gst::MessageView::Error(err) = msg.view() {
            let src = err
                .src()
                .map(|o| o.name().to_string())
                .unwrap_or_else(|| "unknown".to_string());
            panic!(
                "pipeline errored: {}: {} ({:?})",
                src,
                err.error(),
                err.debug()
            );
        }
    };

    // Audio gets caps first: wait until every audio track has its muxer pad.
    while mux.sink_pads().len() < na {
        assert!(
            Instant::now() < deadline,
            "audio never requested its muxer pad(s): {} of {}",
            mux.sink_pads().len(),
            na
        );
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(20)) {
            fail_on_error(&msg);
        }
    }
    assert_eq!(
        mux.sink_pads().len(),
        na,
        "a video pad was requested before the video was let through"
    );

    // Let the video through, last track first.
    for (pad, id) in held.into_iter().rev() {
        pad.remove_probe(id);
    }

    let mut eos = false;
    while !eos {
        assert!(Instant::now() < deadline, "no EOS within the deadline");
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) {
            fail_on_error(&msg);
            eos = matches!(msg.view(), gst::MessageView::Eos(_));
        }
    }

    let mut pad_feeds: Vec<(String, String)> = mux
        .sink_pads()
        .iter()
        .map(|pad| {
            let feeder = pad
                .peer()
                .and_then(|p| p.parent_element())
                .map(|e| e.name().to_string())
                .unwrap_or_else(|| "(unlinked)".to_string());
            (pad.name().to_string(), feeder)
        })
        .collect();
    pad_feeds.sort();

    let _ = pipeline.set_state(gst::State::Null);

    let captured = bytes.lock().unwrap().clone();
    Observed {
        pmt: final_pmt(&captured),
        pad_feeds,
    }
}

/// Run on a fresh pipeline twice: the second run is the restart.
fn run_and_restart(nv: usize, na: usize) -> Observed {
    gst::init().unwrap();
    common::init_static_plugins();
    let first = run_once(nv, na);
    let second = run_once(nv, na);
    assert_eq!(first, second, "the layout changed across a restart");
    first
}

fn feeder(name: &str) -> String {
    format!("{}:{}", INSTANCE_ID, name)
}

#[test]
#[serial_test::serial(srt)]
fn video_gets_the_lower_pid_and_the_pcr_when_audio_gets_caps_first() {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let seen = run_and_restart(1, 1);
    let video = VIDEO_PID_BASE;
    let audio = VIDEO_PID_BASE + 1;

    assert_eq!(seen.pmt.video_pids(), vec![video], "{:?}", seen.pmt);
    assert_eq!(seen.pmt.audio_pids(), vec![audio], "{:?}", seen.pmt);
    assert!(video < audio);
    assert_eq!(seen.pmt.pcr_pid, video, "the PCR is on the video PID");
    assert_eq!(
        seen.pad_feeds,
        vec![
            (format!("sink_{}", video), feeder("video_parser")),
            (format!("sink_{}", audio), feeder("audio_parser_0")),
        ]
    );
}

#[test]
#[serial_test::serial(srt)]
fn two_video_and_two_audio_tracks_keep_their_pids() {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let seen = run_and_restart(2, 2);
    let base = VIDEO_PID_BASE;

    assert_eq!(
        seen.pmt.video_pids(),
        vec![base, base + 1],
        "{:?}",
        seen.pmt
    );
    assert_eq!(
        seen.pmt.audio_pids(),
        vec![base + 2, base + 3],
        "{:?}",
        seen.pmt
    );
    assert_eq!(seen.pmt.pcr_pid, base, "the PCR is on the first video PID");
    // Video track 1 was let through first, and still has the higher PID.
    assert_eq!(
        seen.pad_feeds,
        vec![
            (format!("sink_{}", base), feeder("video_parser_0")),
            (format!("sink_{}", base + 1), feeder("video_parser_1")),
            (format!("sink_{}", base + 2), feeder("audio_parser_0")),
            (format!("sink_{}", base + 3), feeder("audio_parser_1")),
        ]
    );
}

#[test]
#[serial_test::serial(srt)]
fn audio_only_puts_the_pcr_on_the_first_audio_pid() {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let seen = run_and_restart(0, 2);
    let base = VIDEO_PID_BASE;

    assert!(seen.pmt.video_pids().is_empty(), "{:?}", seen.pmt);
    assert_eq!(
        seen.pmt.audio_pids(),
        vec![base, base + 1],
        "{:?}",
        seen.pmt
    );
    assert_eq!(seen.pmt.pcr_pid, base, "the PCR is on the first audio PID");
    assert_eq!(
        seen.pad_feeds,
        vec![
            (format!("sink_{}", base), feeder("audio_parser_0")),
            (format!("sink_{}", base + 1), feeder("audio_parser_1")),
        ]
    );
}
