//! Regression test for a WHIP Input slot reused by a second publisher.
//!
//! A slot's video chain (`appsrc_video_<slot>` → decodebin →
//! tee) stays in the running pipeline while sessions come and go. The decoder
//! `decodebin` plugged for the first session kept that session's reference
//! frames, reorder queue and configuration, and on macOS VideoToolbox then
//! decoded a later Safari publisher slowly or not at all.
//!
//! The guard: a session that reuses a slot decodes through a different video
//! decoder instance than the previous session did, and still produces frames.
//! A fresh decoder also lets a publisher that negotiated another codec reuse
//! the slot: the kept one refused it with `not-negotiated`.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom::blocks::builtin::whip::WHIPInputBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom::whip_session_manager::{WhipEndpointConfig, INPUT_RESTART_BOUND};
use strom_types::element::ElementPadRef;
use strom_types::PropertyValue;

/// Elements this test needs beyond core GStreamer. Missing on a bare CI image.
const REQUIRED: &[&str] = &[
    "appsrc",
    "decodebin",
    "videoconvert",
    "audioconvert",
    "audioresample",
    "tee",
    "videotestsrc",
    "x264enc",
    "h264parse",
    "vp8enc",
    "vp8dec",
    "appsink",
    "fakesink",
    // `WHIPInputBuilder::build` refuses to build without ICE.
    "nicesrc",
    "nicesink",
];

/// Skipping on a missing element passes green and guards nothing, so CI sets
/// `STROM_REQUIRE_GST_PLUGINS=1` to turn a skip into a failure.
fn plugins_available() -> bool {
    let missing: Vec<&str> = REQUIRED
        .iter()
        .copied()
        .filter(|e| gst::ElementFactory::find(e).is_none())
        .collect();
    if missing.is_empty() {
        return true;
    }
    assert!(
        strom_types::env::var_opt("STROM_REQUIRE_GST_PLUGINS").is_none(),
        "STROM_REQUIRE_GST_PLUGINS is set but these elements are missing: {}",
        missing.join(", ")
    );
    false
}

fn resolve_pad(
    by_id: &HashMap<String, gst::Element>,
    reference: &ElementPadRef,
    request: bool,
) -> gst::Pad {
    let element = by_id
        .get(&reference.element_id)
        .unwrap_or_else(|| panic!("unknown element {}", reference.element_id));
    let pad_name = reference.pad_name.as_deref().unwrap_or("src");
    element
        .static_pad(pad_name)
        .or_else(|| {
            if request {
                element.request_pad_simple(pad_name)
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("{} has no pad {}", reference.element_id, pad_name))
}

/// Build one single-slot WHIP Input through the real block builder and wire up
/// its declared internal links, as the pipeline manager does.
fn build_whip_input(
    instance_id: &str,
) -> (
    gst::Pipeline,
    HashMap<String, gst::Element>,
    WhipEndpointConfig,
) {
    let pipeline = gst::Pipeline::new();
    let mut by_id: HashMap<String, gst::Element> = HashMap::new();

    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert(
        "endpoint_id".to_string(),
        PropertyValue::String(instance_id.to_string()),
    );
    props.insert(
        "mode".to_string(),
        PropertyValue::String("audio_video".to_string()),
    );
    props.insert("max_sessions".to_string(), PropertyValue::Int(1));
    props.insert("decode".to_string(), PropertyValue::Bool(true));

    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = WHIPInputBuilder
        .build(instance_id, &props, &ctx)
        .expect("WHIP Input block builds");
    for (id, element) in &built.elements {
        pipeline.add(element).expect("add block element");
        by_id.insert(id.clone(), element.clone());
    }
    for (from, to) in &built.internal_links {
        let src = resolve_pad(&by_id, from, true);
        let sink = resolve_pad(&by_id, to, true);
        src.link(&sink)
            .unwrap_or_else(|e| panic!("link {:?} -> {:?}: {:?}", from, to, e));
    }

    let (_, config) = ctx
        .take_whip_endpoint_configs()
        .into_iter()
        .next()
        .expect("the WHIP input registered an endpoint config");
    (pipeline, by_id, config)
}

const H264: &str = "x264enc tune=zerolatency key-int-max=15 ! h264parse";
const VP8: &str = "vp8enc deadline=1 keyframe-max-dist=15";

/// One publisher: video encoded with `encoder`, pushed into the slot appsrc
/// the way a session's appsink bridge does.
fn start_publisher(slot_appsrc: gst_app::AppSrc, encoder: &str) -> gst::Element {
    start_publisher_paced(slot_appsrc, encoder, true)
}

/// `start_publisher`; with `live` false the media is pushed as fast as it is
/// encoded, so a stalled chain backs up into the appsrc at once.
fn start_publisher_paced(slot_appsrc: gst_app::AppSrc, encoder: &str, live: bool) -> gst::Element {
    let feeder = gst::parse::launch(&format!(
        "videotestsrc is-live={} ! video/x-raw,width=320,height=240,framerate=30/1 \
         ! {} ! appsink name=out emit-signals=true sync=false",
        live, encoder
    ))
    .expect("feeder pipeline");
    let appsink = feeder
        .downcast_ref::<gst::Bin>()
        .unwrap()
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let _ = slot_appsrc.push_sample(&sample);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    feeder.set_state(gst::State::Playing).expect("feeder plays");
    feeder
}

/// Wait until the slot has put `count` frames out past `from`.
fn wait_for_frames(frames: &AtomicUsize, from: usize, count: usize) -> usize {
    wait_for_frames_within(frames, from, count, Duration::from_secs(20))
}

/// `wait_for_frames` with its own limit.
fn wait_for_frames_within(
    frames: &AtomicUsize,
    from: usize,
    count: usize,
    limit: Duration,
) -> usize {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline && frames.load(Ordering::Relaxed) < from + count {
        std::thread::sleep(Duration::from_millis(50));
    }
    frames.load(Ordering::Relaxed) - from
}

/// The video decoder `decodebin` has plugged, if any.
fn video_decoder(decodebin: &gst::Element) -> Option<gst::Element> {
    decodebin
        .downcast_ref::<gst::Bin>()
        .unwrap()
        .iterate_recurse()
        .into_iter()
        .filter_map(Result::ok)
        .find(|element| {
            element.factory().is_some_and(|factory| {
                let klass = factory.metadata(gst::ELEMENT_METADATA_KLASS).unwrap_or("");
                klass.contains("Decoder") && klass.contains("Video")
            })
        })
}

/// A running WHIP Input with one slot, and a count of the frames leaving it.
struct Slot {
    pipeline: gst::Pipeline,
    decodebin: gst::Element,
    config: WhipEndpointConfig,
    frames: Arc<AtomicUsize>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn start_slot(instance_id: &str) -> Slot {
    let (pipeline, by_id, config) = build_whip_input(instance_id);
    let decodebin = by_id
        .get(&format!("{}:decodebin_video_0", instance_id))
        .expect("slot 0 has a video decodebin")
        .clone();

    // Count frames where they leave the slot.
    let tee = by_id
        .get(&format!("{}:video_out_tee_0", instance_id))
        .expect("slot 0 has a video output tee");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        // Not `async`: an unprerolled sink would hold the pipeline ASYNC.
        .property("async", false)
        .property("signal-handoffs", true)
        .build()
        .expect("fakesink");
    let frames = Arc::new(AtomicUsize::new(0));
    let frames_for_handoff = frames.clone();
    sink.connect("handoff", false, move |_| {
        frames_for_handoff.fetch_add(1, Ordering::Relaxed);
        None
    });
    pipeline.add(&sink).expect("add probe sink");
    tee.link(&sink).expect("link tee -> probe sink");

    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    let (result, current, _) = pipeline.state(gst::ClockTime::from_seconds(10));
    assert_eq!(
        (result.expect("pipeline state readable"), current),
        (gst::StateChangeSuccess::Success, gst::State::Playing)
    );

    Slot {
        pipeline,
        decodebin,
        config,
        frames,
    }
}

#[test]
fn reused_slot_decodes_through_a_fresh_video_decoder() {
    gst::init().expect("gstreamer init");
    if !plugins_available() {
        eprintln!("skipping: required GStreamer elements missing");
        return;
    }
    let slot = start_slot("whip_reuse");
    let (decodebin, config, frames) = (&slot.decodebin, &slot.config, &slot.frames);

    // First session.
    let slot = config.allocate_slot("first").expect("a free slot");
    let publisher = start_publisher(config.slot_video_appsrcs[slot].clone(), H264);
    let first_frames = wait_for_frames(frames, 0, 10);
    let first_decoder = video_decoder(decodebin);
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");
    assert!(config.release_slot(slot, "first"));

    // Second session on the same slot. A new session re-arms the slot's
    // "video is decoding" flag (`create_whipserversrc_for_session` does), and
    // its keyframe requester stops once the flag is set again.
    config.video_decoding[slot].store(false, Ordering::Relaxed);
    let before = frames.load(Ordering::Relaxed);
    let slot_again = config.allocate_slot("second").expect("a free slot");
    let publisher = start_publisher(config.slot_video_appsrcs[slot_again].clone(), H264);
    let second_frames = wait_for_frames(frames, before, 10);
    let second_decoder = video_decoder(decodebin);
    let second_decoding = config.video_decoding[slot_again].load(Ordering::Relaxed);
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");

    assert!(
        first_frames >= 10,
        "the first session decoded {} frames",
        first_frames
    );
    assert_eq!(
        slot_again, slot,
        "the second session did not reuse the slot"
    );
    let first_decoder = first_decoder.expect("the first session plugged a video decoder");
    let second_decoder = second_decoder.expect("the second session has a video decoder");
    assert_ne!(
        first_decoder,
        second_decoder,
        "the second session decoded through the first session's {} instead of a fresh decoder",
        first_decoder.name()
    );
    assert!(
        second_frames >= 10,
        "the second session on a reused slot decoded {} frames",
        second_frames
    );
    // Without it, a reconnecting publisher is asked for every keyframe in the
    // request budget while its video decodes fine (#805).
    assert!(
        second_decoding,
        "the second session decoded, but the slot never reported its video as decoding"
    );
}

/// A publisher whose browser negotiated VP8 reuses a slot an H.264 publisher
/// left. WHIP publishers choose their codec.
#[test]
fn reused_slot_accepts_a_different_codec() {
    gst::init().expect("gstreamer init");
    if !plugins_available() {
        eprintln!("skipping: required GStreamer elements missing");
        return;
    }
    let slot = start_slot("whip_codec");
    let bus = slot.pipeline.bus().expect("pipeline bus");

    let index = slot.config.allocate_slot("h264").expect("a free slot");
    let publisher = start_publisher(slot.config.slot_video_appsrcs[index].clone(), H264);
    let h264_frames = wait_for_frames(&slot.frames, 0, 10);
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");
    assert!(slot.config.release_slot(index, "h264"));

    let before = slot.frames.load(Ordering::Relaxed);
    let index = slot.config.allocate_slot("vp8").expect("a free slot");
    let publisher = start_publisher(slot.config.slot_video_appsrcs[index].clone(), VP8);
    let vp8_frames = wait_for_frames(&slot.frames, before, 10);
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");

    let errors: Vec<String> = bus
        .iter_filtered(&[gst::MessageType::Error])
        .map(|message| format!("{:?}", message))
        .collect();
    assert!(
        h264_frames >= 10,
        "the H.264 session decoded {} frames",
        h264_frames
    );
    assert!(
        vp8_frames >= 10,
        "the VP8 session on a reused slot decoded {} frames; errors: {:?}",
        vp8_frames,
        errors
    );
}

/// Link one more consumer to the slot's video tee and count the flush events
/// that reach it.
fn watch_consumer_flushes(slot: &Slot, instance_id: &str) -> Arc<AtomicUsize> {
    let tee = slot
        .pipeline
        .by_name(&format!("{}:video_out_tee_0", instance_id))
        .expect("slot 0 has a video output tee");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .expect("fakesink");
    slot.pipeline.add(&sink).expect("add consumer");
    let tee_src = tee.request_pad_simple("src_%u").expect("tee src pad");
    tee_src
        .link(&sink.static_pad("sink").unwrap())
        .expect("link tee to consumer");
    sink.sync_state_with_parent().expect("consumer plays");
    let flushes = Arc::new(AtomicUsize::new(0));
    let flushes_for_probe = flushes.clone();
    tee_src.add_probe(gst::PadProbeType::EVENT_FLUSH, move |_, _| {
        flushes_for_probe.fetch_add(1, Ordering::SeqCst);
        gst::PadProbeReturn::Ok
    });
    flushes
}

/// A stall that only a flush clears: the first buffer to reach `pad` waits in
/// its probe until a flush-start arrives on that pad, then every buffer passes.
/// It holds the thread that pushed the buffer, as a decoder wedged in its
/// output does, and it keeps the slot's appsrc pad from ever going idle.
struct FlushClearedStall {
    pad: gst::Pad,
    open: Arc<AtomicBool>,
    /// Set once the stall has held something on the pad.
    held: Arc<AtomicBool>,
    probes: Vec<gst::PadProbeId>,
}

impl FlushClearedStall {
    fn install(pad: gst::Pad) -> Self {
        let open = Arc::new(AtomicBool::new(false));
        let open_for_buffers = open.clone();
        let held = Arc::new(AtomicBool::new(false));
        let held_for_buffers = held.clone();
        let hold = pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            held_for_buffers.store(true, Ordering::SeqCst);
            // Bounded, so a broken run cannot keep a thread for ever.
            let give_up = Instant::now() + Duration::from_secs(120);
            while !open_for_buffers.load(Ordering::SeqCst) && Instant::now() < give_up {
                std::thread::sleep(Duration::from_millis(10));
            }
            gst::PadProbeReturn::Ok
        });
        let open_for_flush = open.clone();
        let watch = pad.add_probe(gst::PadProbeType::EVENT_FLUSH, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = &info.data {
                if event.type_() == gst::EventType::FlushStart {
                    open_for_flush.store(true, Ordering::SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        });
        Self {
            pad,
            open,
            held,
            probes: hold.into_iter().chain(watch).collect(),
        }
    }
}

impl FlushClearedStall {
    /// The issue's repro: a `BLOCK_DOWNSTREAM` probe on `pad` that holds every
    /// buffer, and every serialized event, until a flush-start arrives on the
    /// pad. A flush-start also sets the pad flushing, which wakes a blocked
    /// push; from then on the probe lets data through.
    fn install_block(pad: gst::Pad) -> Self {
        let open = Arc::new(AtomicBool::new(false));
        let open_for_probe = open.clone();
        let held = Arc::new(AtomicBool::new(false));
        let held_for_probe = held.clone();
        let block = pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = &info.data {
                if event.type_() == gst::EventType::FlushStart {
                    open_for_probe.store(true, Ordering::SeqCst);
                    return gst::PadProbeReturn::Pass;
                }
            }
            if open_for_probe.load(Ordering::SeqCst) {
                gst::PadProbeReturn::Pass
            } else {
                held_for_probe.store(true, Ordering::SeqCst);
                // Ok keeps the pad blocked.
                gst::PadProbeReturn::Ok
            }
        });
        Self {
            pad,
            open,
            held,
            probes: block.into_iter().collect(),
        }
    }
}

impl FlushClearedStall {
    /// Whether a flush-start has reached the stalled pad, for the diagnostics.
    fn released(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// Whether the stall has held something on the pad.
    fn holding(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }
}

impl Drop for FlushClearedStall {
    fn drop(&mut self) {
        self.open.store(true, Ordering::SeqCst);
        for probe in self.probes.drain(..) {
            self.pad.remove_probe(probe);
        }
    }
}

/// #906: the slot's video chain is stalled when the next session claims the
/// slot, so its appsrc pad never goes idle and the queued decoder restart never
/// runs. The claim must still end with decoded video, through a flush that is
/// let into the decoder and kept away from the slot's tee.
///
/// Fails without the fix: nothing flushes the stalled chain, the restart stays
/// queued, and the second session decodes no frame.
#[test]
fn stalled_video_chain_is_unstuck_for_a_new_session() {
    gst::init().expect("gstreamer init");
    if !plugins_available() {
        eprintln!("skipping: required GStreamer elements missing");
        return;
    }
    let slot = start_slot("whip_stalled");
    let index = slot.config.allocate_slot("first").expect("a free slot");
    let publisher = start_publisher(slot.config.slot_video_appsrcs[index].clone(), H264);
    let first_frames = wait_for_frames(&slot.frames, 0, 10);

    // A consumer of the slot's tee, to see whether a flush reaches it.
    let consumer_flushes = watch_consumer_flushes(&slot, "whip_stalled");
    let stall = FlushClearedStall::install(slot.decodebin.static_pad("sink").unwrap());
    std::thread::sleep(Duration::from_millis(500));
    let stalled_at = slot.frames.load(Ordering::Relaxed);

    // The first session leaves with its media in flight, the next one claims.
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");
    assert!(slot.config.release_slot(index, "first"));
    slot.config.video_decoding[index].store(false, Ordering::Relaxed);
    let started = Instant::now();
    let again = slot.config.allocate_slot("second").expect("a free slot");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "allocate_slot waited on the stalled chain"
    );
    assert_eq!(again, index, "the second session did not reuse the slot");
    let publisher = start_publisher(slot.config.slot_video_appsrcs[again].clone(), H264);

    let second_frames = wait_for_frames_within(
        &slot.frames,
        stalled_at,
        10,
        INPUT_RESTART_BOUND + Duration::from_secs(10),
    );
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");
    let expired = slot.config.slot_input_work[again].video.expired_restarts();
    drop(stall);

    assert!(
        first_frames >= 10,
        "the first session decoded {} frames",
        first_frames
    );
    assert!(
        expired >= 1,
        "the claim's decoder restart was never reported as overdue"
    );
    assert_eq!(
        consumer_flushes.load(Ordering::SeqCst),
        0,
        "the decoder flush reached a consumer past the slot's tee"
    );
    assert!(
        second_frames >= 10,
        "the second session decoded {} frames behind a stalled chain",
        second_frames
    );
}

/// #906, a stall past the tee: a consumer of the slot's tee holds the decoder's
/// streaming thread. The flush for the decoder cannot reach it and must not
/// reach the consumer; `allocate_slot` must not wait.
///
/// This is a demonstration, not a guard for the timeout: it passes with the fix
/// reverted, except for the overdue count. What it keeps is the containment: a
/// flush that leaks past the tee fails the consumer check.
#[test]
fn stall_past_the_tee_is_reported_and_leaves_the_consumer_alone() {
    gst::init().expect("gstreamer init");
    if !plugins_available() {
        eprintln!("skipping: required GStreamer elements missing");
        return;
    }
    let slot = start_slot("whip_past_tee");
    let index = slot.config.allocate_slot("first").expect("a free slot");
    let consumer_flushes = watch_consumer_flushes(&slot, "whip_past_tee");

    // A second consumer that does not take its buffers.
    let tee = slot
        .pipeline
        .by_name("whip_past_tee:video_out_tee_0")
        .expect("slot 0 has a video output tee");
    let stuck = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .expect("fakesink");
    slot.pipeline.add(&stuck).expect("add consumer");
    let stuck_pad = tee.request_pad_simple("src_%u").expect("tee src pad");
    stuck_pad
        .link(&stuck.static_pad("sink").unwrap())
        .expect("link tee to consumer");
    stuck.sync_state_with_parent().expect("consumer plays");
    let block = stuck_pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
        gst::PadProbeReturn::Ok
    });

    let publisher =
        start_publisher_paced(slot.config.slot_video_appsrcs[index].clone(), H264, false);
    std::thread::sleep(Duration::from_secs(1));
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");
    assert!(slot.config.release_slot(index, "first"));
    let started = Instant::now();
    let again = slot.config.allocate_slot("second").expect("a free slot");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "allocate_slot waited on the stalled consumer"
    );
    assert_eq!(again, index, "the second session did not reuse the slot");

    std::thread::sleep(INPUT_RESTART_BOUND + Duration::from_secs(2));
    let expired = slot.config.slot_input_work[again].video.expired_restarts();
    let flushed = consumer_flushes.load(Ordering::SeqCst);
    if let Some(block) = block {
        stuck_pad.remove_probe(block);
    }
    assert!(expired >= 1, "the overdue decoder restart was not reported");
    assert_eq!(
        flushed, 0,
        "the decoder flush reached a consumer past the slot's tee"
    );
}

/// How a stall-and-claim cycle ended when nothing was wrong.
enum Cycle {
    /// The claim's decoder restart was overdue, and the claim still ended with
    /// decoded video.
    Unstuck,
    /// The stall did not keep the slot's input busy: the restart ran without
    /// the overdue path and the second session decoded. The cycle says nothing
    /// about unsticking. Holds what was counted.
    NotReproduced(String),
}

/// One cycle of the issue's repro on a fresh pipeline: a `BLOCK_DOWNSTREAM`
/// probe on the video decoder's source pad holds the decoder's streaming thread,
/// so the slot's appsrc pad never goes idle when the next session claims the
/// slot. The flush that the timer sends through the decodebin must reach the
/// blocked pad, and the claim must end with decoded video from a fresh decoder.
///
/// The probe holds the thread that pushes out of the decoder. Where that did
/// not keep the appsrc's pad busy (#1861), the pad goes idle, the claim's
/// restart runs at once and there is nothing to unstick. That is told apart by
/// the restart having run, seen as the old decoder leaving the decodebin, with
/// no overdue restart and no flush. A stuck chain decodes nothing, so it is
/// never taken for that.
///
/// `bound` replaces `INPUT_RESTART_BOUND` for the claim, so a repeat run takes
/// seconds. The report names the path the claim's restart took and what was
/// counted: frames before, at and after, whether the stall held anything,
/// whether the flush reached the stalled pad, how many restarts were overdue
/// and whether a flush leaked past the tee.
fn stalled_decoder_cycle(name: &str, bound: Option<Duration>) -> Result<Cycle, String> {
    let slot = start_slot(name);
    let index = slot.config.allocate_slot("first").expect("a free slot");
    let publisher = start_publisher(slot.config.slot_video_appsrcs[index].clone(), H264);
    let first_frames = wait_for_frames(&slot.frames, 0, 10);

    // A consumer of the slot's tee, to see whether a flush reaches it.
    let consumer_flushes = watch_consumer_flushes(&slot, name);
    let decoder = video_decoder(&slot.decodebin).expect("the first session plugged a decoder");
    let decoder_factory = decoder
        .factory()
        .map(|factory| factory.name().to_string())
        .unwrap_or_default();

    // When the claim's restart takes the old decoder out of the decodebin.
    let removed_at = Arc::new(OnceLock::<Instant>::new());
    let removed_at_for_signal = removed_at.clone();
    let decoder_name = decoder.name();
    slot.decodebin
        .downcast_ref::<gst::Bin>()
        .expect("decodebin is a bin")
        .connect_deep_element_removed(move |_, _, element| {
            if element.name() == decoder_name {
                let _ = removed_at_for_signal.set(Instant::now());
            }
        });

    let stall = FlushClearedStall::install_block(
        decoder
            .static_pad("src")
            .expect("the video decoder has a src pad"),
    );
    std::thread::sleep(Duration::from_millis(500));
    // A loaded runner can take longer than that to bring the next frame.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !stall.holding() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let stall_held = stall.holding();
    let stalled_at = slot.frames.load(Ordering::Relaxed);

    // The first session leaves with its media in flight, the next one claims.
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");
    assert!(slot.config.release_slot(index, "first"));
    slot.config.video_decoding[index].store(false, Ordering::Relaxed);
    let work = &slot.config.slot_input_work[index].video;
    let bound = match bound {
        Some(bound) => {
            work.set_restart_bound(bound);
            bound
        }
        None => INPUT_RESTART_BOUND,
    };
    let started = Instant::now();
    let again = slot.config.allocate_slot("second").expect("a free slot");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "allocate_slot waited on the stalled chain"
    );
    assert_eq!(again, index, "the second session did not reuse the slot");
    let publisher = start_publisher(slot.config.slot_video_appsrcs[again].clone(), H264);

    let second_frames = wait_for_frames_within(
        &slot.frames,
        stalled_at,
        10,
        bound + Duration::from_secs(10),
    );
    publisher
        .set_state(gst::State::Null)
        .expect("publisher stops");
    let expired = slot.config.slot_input_work[again].video.expired_restarts();
    let restart_ran = removed_at
        .get()
        .map(|at| at.saturating_duration_since(started));
    let flush_reached_stall = stall.released();
    let leaked = consumer_flushes.load(Ordering::SeqCst);
    drop(stall);

    let path = match (expired, restart_ran) {
        (0, Some(after)) => format!("ran {:?} after the claim, never overdue", after),
        (0, None) => "had not run, and was not reported overdue".to_string(),
        (_, Some(after)) => format!(
            "was queued past the bound (overdue path) and ran {:?} after the claim",
            after
        ),
        (_, None) => "was queued past the bound (overdue path) and had not run".to_string(),
    };
    let report = format!(
        "the claim's decoder restart {} (bound {:?}); \
         frames before the stall {}, at the stall {}, after the claim {} (wanted 10); \
         overdue restarts {}; {} stall held data {}; flush reached the stalled pad {}; \
         flushes past the tee {}",
        path,
        bound,
        first_frames,
        stalled_at,
        second_frames,
        expired,
        decoder_factory,
        stall_held,
        flush_reached_stall,
        leaked
    );
    let decoded = first_frames >= 10 && second_frames >= 10 && leaked == 0;
    if decoded && expired >= 1 {
        Ok(Cycle::Unstuck)
    } else if decoded && restart_ran.is_some() && !flush_reached_stall {
        Ok(Cycle::NotReproduced(report))
    } else {
        Err(report)
    }
}

/// #906, the issue's repro, with the real bound.
///
/// Fails without the fix: nothing flushes the blocked chain, the restart stays
/// queued, and the second session decodes no frame (and no restart is ever
/// reported as overdue).
#[test]
fn stalled_decoder_output_is_unstuck_for_a_new_session() {
    gst::init().expect("gstreamer init");
    if !plugins_available() {
        eprintln!("skipping: required GStreamer elements missing");
        return;
    }
    match stalled_decoder_cycle("whip_stalled_dec", None) {
        Ok(Cycle::Unstuck) => {}
        Ok(Cycle::NotReproduced(report)) => {
            panic!("the stall did not reach the slot's input: {}", report)
        }
        Err(report) => panic!("a stalled decoder output was not unstuck: {}", report),
    }
}

/// #906, repeated: the stall-and-claim cycle on a fresh pipeline each time. The
/// first version of this fix failed 4 of 6 runs in CI, so one pass proves
/// little; this runs the cycle `CYCLES` times in one test, with a short bound
/// to keep it near a minute and a half, and names the cycle and the counts of
/// the one that fails.
///
/// Every cycle must unstick a stall. An attempt whose stall did not reach the
/// slot's input (`Cycle::NotReproduced`) is written to stderr and run again on
/// a fresh pipeline, `ATTEMPTS` times at most. A stuck chain that was not
/// unstuck fails at once.
///
/// Fails without the fix, in the first attempt that reproduces the stall, for
/// the reason above.
#[test]
fn stalled_decoder_output_is_unstuck_every_time() {
    gst::init().expect("gstreamer init");
    if !plugins_available() {
        eprintln!("skipping: required GStreamer elements missing");
        return;
    }
    const CYCLES: usize = 30;
    const ATTEMPTS: usize = 3;
    for cycle in 1..=CYCLES {
        let mut unstuck = false;
        for attempt in 1..=ATTEMPTS {
            let name = format!("whip_stalled_rep{}_{}", cycle, attempt);
            match stalled_decoder_cycle(&name, Some(Duration::from_millis(300))) {
                Ok(Cycle::Unstuck) => {
                    unstuck = true;
                    break;
                }
                Ok(Cycle::NotReproduced(report)) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "cycle {} of {}, attempt {} of {}: the stall did not reach the \
                         slot's input: {}",
                        cycle,
                        CYCLES,
                        attempt,
                        ATTEMPTS,
                        report
                    );
                }
                Err(report) => panic!(
                    "cycle {} of {}, attempt {} of {} did not unstick the decoder: {}",
                    cycle,
                    CYCLES,
                    attempt,
                    ATTEMPTS,
                    report
                ),
            }
        }
        assert!(
            unstuck,
            "cycle {} of {}: the stall did not reach the slot's input in {} attempts",
            cycle,
            CYCLES,
            ATTEMPTS
        );
    }
}
