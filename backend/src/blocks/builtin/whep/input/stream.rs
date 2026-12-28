//! WHEP Input stream handling: audio is decoded into the liveadder, video is
//! handed to [`VideoSlots`], which routes it to a video output.

use super::video::VideoSlots;
use crate::gst::whep_probe::{self, WhepProbeRegistry};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, error, info, warn};

/// Setup a stream from whepclientsrc/whepsrc with caps detection.
/// Uses an identity element to immediately claim the pad (preventing auto-tee),
/// then a pad probe to detect actual caps before deciding how to handle the stream:
/// - Audio: decode and route to liveadder
/// - Video: register with the video slots, which decide whether and where it
///   is decoded.
pub(super) fn setup_stream_with_caps_detection(
    src: &gst::Element,
    src_pad: &gst::Pad,
    liveadder: &gst::Element,
    video: &Arc<VideoSlots>,
    instance_id: &str,
    stream_num: usize,
    probe_registry: &Option<Arc<WhepProbeRegistry>>,
) -> Result<(), String> {
    // Get the pipeline
    let pipeline = get_pipeline_from_element(src)?;

    // Create identity element IMMEDIATELY to claim the pad and prevent auto-tee
    let identity_name = format!("{}:stream_identity_{}", instance_id, stream_num);
    let identity = gst::ElementFactory::make("identity")
        .name(&identity_name)
        .build()
        .map_err(|e| format!("Failed to create identity: {}", e))?;

    // Add identity to pipeline
    pipeline
        .add(&identity)
        .map_err(|e| format!("Failed to add identity to pipeline: {}", e))?;

    // Sync identity state with pipeline
    identity
        .sync_state_with_parent()
        .map_err(|e| format!("Failed to sync identity state: {}", e))?;

    // Install diagnostic probe on identity if enabled
    if let Some(ref registry) = probe_registry {
        whep_probe::probe_element_src(registry, &identity);
    }

    // Get identity's src pad for the probe
    let identity_src = identity
        .static_pad("src")
        .ok_or("Identity has no src pad")?;

    // Create weak references for the probe callback
    let pipeline_weak = pipeline.downgrade();
    let liveadder_weak = liveadder.downgrade();
    let video = Arc::clone(video);
    let instance_id_owned = instance_id.to_string();
    let probe_registry_clone = probe_registry.clone();

    // Flag to ensure we only handle this once
    let handled = Arc::new(AtomicBool::new(false));
    let handled_clone = Arc::clone(&handled);

    // Add a probe on identity's src pad to detect caps events
    identity_src.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
        // Only handle once
        if handled_clone.load(Ordering::SeqCst) {
            return gst::PadProbeReturn::Pass;
        }

        if let Some(gst::PadProbeData::Event(ref event)) = info.data {
            if event.type_() == gst::EventType::Caps {
                // Get the caps from the event by viewing it as a Caps event
                if let gst::EventView::Caps(c) = event.view() {
                    let caps = c.caps();
                    if let Some(structure) = caps.structure(0) {
                        let caps_name = structure.name();
                        info!("WHEP: Stream {} detected caps: {}", stream_num, caps_name);

                        // Determine media type - for RTP, look at the "media" field
                        let is_audio = if caps_name == "application/x-rtp" {
                            // RTP caps - check the "media" field
                            let media_field = structure.get::<&str>("media").ok().unwrap_or("");
                            let encoding = structure
                                .get::<&str>("encoding-name")
                                .ok()
                                .unwrap_or("unknown");
                            info!(
                                "WHEP: Stream {} RTP media={}, encoding={}",
                                stream_num, media_field, encoding
                            );
                            media_field == "audio"
                        } else {
                            caps_name.starts_with("audio/")
                        };

                        let is_video = if caps_name == "application/x-rtp" {
                            let media_field = structure.get::<&str>("media").ok().unwrap_or("");
                            media_field == "video"
                        } else {
                            caps_name.starts_with("video/")
                        };

                        // Mark as handled
                        handled_clone.store(true, Ordering::SeqCst);

                        // Get pipeline and liveadder
                        let pipeline = match pipeline_weak.upgrade() {
                            Some(p) => p,
                            None => {
                                error!("WHEP: Pipeline no longer exists");
                                return gst::PadProbeReturn::Remove;
                            }
                        };

                        if is_audio {
                            // Audio stream - use decodebin to decode, then route to liveadder
                            info!(
                                "WHEP: Stream {} is audio, setting up decode chain",
                                stream_num
                            );
                            if let Some(liveadder) = liveadder_weak.upgrade() {
                                if let Err(e) = setup_audio_decode_chain(
                                    pad,
                                    &pipeline,
                                    &liveadder,
                                    &instance_id_owned,
                                    stream_num,
                                    &probe_registry_clone,
                                ) {
                                    error!("WHEP: Failed to setup audio decode chain: {}", e);
                                }
                            }
                        } else if is_video {
                            match pad.parent_element() {
                                Some(identity) => {
                                    if let Err(e) = video.register(&identity, &pipeline, stream_num)
                                    {
                                        error!(
                                            "WHEP: Stream {} failed to set up video: {}",
                                            stream_num, e
                                        );
                                    }
                                }
                                None => error!("WHEP: Stream {} identity is gone", stream_num),
                            }
                        } else {
                            warn!(
                                "WHEP: Stream {} has unknown media type: {}",
                                stream_num, caps_name
                            );
                        }

                        return gst::PadProbeReturn::Remove;
                    }
                }
            }
        }

        gst::PadProbeReturn::Pass
    });

    info!(
        "WHEP: Caps probe installed on stream {} (via identity)",
        stream_num
    );

    // Link src_pad to identity now, still inside pad-added, so auto-tee
    // cannot claim the pad. Linked only after the probe is in place: data
    // can flow the moment the pad is linked, and a caps event that passed
    // before the probe existed would leave the stream unrouted.
    let identity_sink = identity
        .static_pad("sink")
        .ok_or("Identity has no sink pad")?;
    src_pad
        .link(&identity_sink)
        .map_err(|e| format!("Failed to link to identity: {:?}", e))?;

    info!(
        "WHEP: Stream {} linked to identity (preventing auto-tee)",
        stream_num
    );
    Ok(())
}

/// Take the audio chains of the first `cut` streams out of `pipeline`: a lost
/// session leaves them behind, and its replacement counts its streams on.
///
/// A stream's audio chain is decodebin_N -> stream_audioconvert_N ->
/// stream_audioresample_N -> a liveadder request pad, behind stream_identity_N.
/// Video streams free their own elements when their pad goes away. Runs on the
/// supervisor thread, never a streaming one.
pub(super) fn remove_audio_chains(
    pipeline: &gst::Pipeline,
    instance_id: &str,
    liveadder: Option<&gst::Element>,
    cut: usize,
) {
    for n in 0..cut {
        let probe = format!("{}:decodebin_{}", instance_id, n);
        if pipeline.by_name(&probe).is_none() {
            continue;
        }
        let names = [
            format!("{}:stream_identity_{}", instance_id, n),
            format!("{}:decodebin_{}", instance_id, n),
            format!("{}:stream_audioconvert_{}", instance_id, n),
            format!("{}:stream_audioresample_{}", instance_id, n),
        ];
        let mut elements = Vec::new();
        for name in &names {
            if let Some(element) = pipeline.by_name(name) {
                elements.push(element);
            }
        }
        let resample_src = pipeline
            .by_name(&names[3])
            .and_then(|e| e.static_pad("src"));
        let mixer_pad = resample_src.and_then(|pad| pad.peer());
        for element in &elements {
            if let Err(e) = element.set_state(gst::State::Null) {
                debug!(
                    "WHEP Input: old audio chain element did not reach NULL: {}",
                    e
                );
            }
            if let Err(e) = pipeline.remove(element) {
                debug!(
                    "WHEP Input: could not remove an old audio chain element: {}",
                    e
                );
            }
        }
        if let (Some(liveadder), Some(pad)) = (liveadder, mixer_pad) {
            liveadder.release_request_pad(&pad);
        }
    }
}

/// Get the pipeline from an element, handling nested bins
pub(super) fn get_pipeline_from_element(element: &gst::Element) -> Result<gst::Pipeline, String> {
    let parent = element
        .parent()
        .ok_or("Could not get parent from element")?;

    // Try direct pipeline
    if let Ok(pipeline) = parent.clone().downcast::<gst::Pipeline>() {
        return Ok(pipeline);
    }

    // Try parent of parent (for nested bins)
    if let Some(grandparent) = parent.parent() {
        if let Ok(pipeline) = grandparent.downcast::<gst::Pipeline>() {
            return Ok(pipeline);
        }
    }

    // Try to get from bin
    if let Ok(bin) = parent.downcast::<gst::Bin>() {
        if let Some(p) = bin.parent() {
            if let Ok(pipeline) = p.downcast::<gst::Pipeline>() {
                return Ok(pipeline);
            }
        }
    }

    Err("Could not find pipeline from element".to_string())
}

/// Setup audio decode chain: decodebin -> audioconvert -> audioresample -> liveadder
fn setup_audio_decode_chain(
    src_pad: &gst::Pad,
    pipeline: &gst::Pipeline,
    liveadder: &gst::Element,
    instance_id: &str,
    stream_num: usize,
    probe_registry: &Option<Arc<WhepProbeRegistry>>,
) -> Result<(), String> {
    // Create unique element names
    let decodebin_name = format!("{}:decodebin_{}", instance_id, stream_num);
    let audioconvert_name = format!("{}:stream_audioconvert_{}", instance_id, stream_num);
    let audioresample_name = format!("{}:stream_audioresample_{}", instance_id, stream_num);

    // Create decodebin for audio decoding
    let decodebin = gst::ElementFactory::make("decodebin")
        .name(&decodebin_name)
        // Added to a running pipeline: its async preroll must stay inside it.
        // Posted to the pipeline, it would put the whole flow back to PAUSED
        // until every sink prerolls, and a decoder added while the pipeline
        // is changing state then stays in READY (#1594).
        .property("async-handling", true)
        .build()
        .map_err(|e| format!("Failed to create decodebin: {}", e))?;

    // Create audioconvert and audioresample
    let audioconvert = gst::ElementFactory::make("audioconvert")
        .name(&audioconvert_name)
        .build()
        .map_err(|e| format!("Failed to create audioconvert: {}", e))?;

    let audioresample = gst::ElementFactory::make("audioresample")
        .name(&audioresample_name)
        .build()
        .map_err(|e| format!("Failed to create audioresample: {}", e))?;

    // Add elements to pipeline IMMEDIATELY so they don't get dropped when this function returns
    // The callback will fire later, and we need these elements to still exist
    pipeline
        .add(&audioconvert)
        .map_err(|e| format!("Failed to add audioconvert to pipeline: {}", e))?;
    pipeline
        .add(&audioresample)
        .map_err(|e| format!("Failed to add audioresample to pipeline: {}", e))?;

    info!(
        "WHEP: Added stream {} audioconvert and audioresample to pipeline",
        stream_num
    );

    // Clone references for decodebin's pad-added callback
    let audioconvert_weak = audioconvert.downgrade();
    let audioresample_weak = audioresample.downgrade();
    let liveadder_weak = liveadder.downgrade();
    let stream_num_clone = stream_num;
    let probe_registry_clone = probe_registry.clone();

    // Set up decodebin's pad-added callback to link to audioconvert
    decodebin.connect_pad_added(move |_decodebin, pad| {
        let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
        if let Some(caps) = caps {
            if let Some(structure) = caps.structure(0) {
                if structure.name().starts_with("audio/") {
                    info!(
                        "WHEP: Stream {} decodebin output pad is audio, linking to processing chain",
                        stream_num_clone
                    );

                    // Upgrade weak refs - elements are already in the pipeline so they should exist
                    let (audioconvert, audioresample, liveadder) = match (
                        audioconvert_weak.upgrade(),
                        audioresample_weak.upgrade(),
                        liveadder_weak.upgrade(),
                    ) {
                        (Some(a), Some(b), Some(c)) => (a, b, c),
                        _ => {
                            error!(
                                "WHEP: Stream {} - Failed to upgrade element refs in callback",
                                stream_num_clone
                            );
                            return;
                        }
                    };

                    // Sync element states BEFORE linking (need at least READY state)
                    if let Err(e) = audioconvert.sync_state_with_parent() {
                        error!("Failed to sync audioconvert state: {}", e);
                        return;
                    }
                    if let Err(e) = audioresample.sync_state_with_parent() {
                        error!("Failed to sync audioresample state: {}", e);
                        return;
                    }
                    info!(
                        "WHEP: Stream {} synced audioconvert and audioresample states",
                        stream_num_clone
                    );

                    // Link decodebin -> audioconvert
                    let audioconvert_sink = audioconvert.static_pad("sink").unwrap();
                    if let Err(e) = pad.link(&audioconvert_sink) {
                        error!("Failed to link decodebin to audioconvert: {:?}", e);
                        return;
                    }
                    info!("WHEP: Stream {} linked decodebin to audioconvert", stream_num_clone);

                    // Link audioconvert -> audioresample
                    if let Err(e) = audioconvert.link(&audioresample) {
                        error!("Failed to link audioconvert to audioresample: {:?}", e);
                        return;
                    }
                    info!(
                        "WHEP: Stream {} linked audioconvert to audioresample",
                        stream_num_clone
                    );

                    // Request a sink pad from liveadder and link
                    if let Some(liveadder_sink) = liveadder.request_pad_simple("sink_%u") {
                        info!(
                            "WHEP: Stream {} got liveadder sink pad: {}",
                            stream_num_clone,
                            liveadder_sink.name()
                        );
                        // Enable QoS messages on this pad so we can see if buffers are being dropped
                        liveadder_sink.set_property("qos-messages", true);
                        // Probe reason: this is an event probe on the liveadder
                        // sink pad, not a buffer probe; it fires once per flush
                        // event, which only a session teardown sends. When a
                        // WHEP session is lost, webrtcsrc takes the session's bin
                        // down on its own thread and the audio chain pushes
                        // FLUSH_START/FLUSH_STOP into the block's shared
                        // liveadder. liveadder forwards a flush from any one sink
                        // pad to its src pad, so the block's output sink loses
                        // its preroll and the whole flow pipeline drops to PAUSED
                        // (#1358). This stream is dead after such a flush and the
                        // supervisor removes its chain and pad, so the flush is
                        // dropped here. The block never seeks, and a flush on
                        // another sink pad or on liveadder's src pad is not
                        // touched. The closure holds no element.
                        liveadder_sink.add_probe(gst::PadProbeType::EVENT_FLUSH, |_pad, _info| {
                            gst::PadProbeReturn::Drop
                        });
                        let audioresample_src = audioresample.static_pad("src").unwrap();
                        if let Err(e) = audioresample_src.link(&liveadder_sink) {
                            error!("Failed to link audioresample to liveadder: {:?}", e);
                            return;
                        }
                        info!(
                            "WHEP: Stream {} successfully linked audio stream to liveadder",
                            stream_num_clone
                        );

                        // Install diagnostic probes on the decode chain
                        if let Some(ref registry) = probe_registry_clone {
                            whep_probe::probe_element_src(registry, &audioconvert);
                            whep_probe::probe_element_src(registry, &audioresample);
                            whep_probe::probe_pad(registry, &liveadder, &liveadder_sink);
                        }
                    } else {
                        error!("Failed to request sink pad from liveadder");
                    }
                }
            }
        }
    });

    // Add decodebin to pipeline
    pipeline
        .add(&decodebin)
        .map_err(|e| format!("Failed to add decodebin to pipeline: {}", e))?;

    // Link src_pad to decodebin sink
    let decodebin_sink = decodebin
        .static_pad("sink")
        .ok_or("Decodebin has no sink pad")?;
    src_pad
        .link(&decodebin_sink)
        .map_err(|e| format!("Failed to link to decodebin: {:?}", e))?;

    // Sync decodebin state with pipeline
    decodebin
        .sync_state_with_parent()
        .map_err(|e| format!("Failed to sync decodebin state: {}", e))?;

    info!(
        "WHEP: Audio decode chain setup complete for stream {}",
        stream_num
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::slot_plan::Assignment;
    use super::super::video::make_selector;
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const REQUIRED: [&str; 7] = [
        "videotestsrc",
        "vp8enc",
        "rtpvp8pay",
        "vp8dec",
        "rtpvp8depay",
        "input-selector",
        "valve",
    ];

    fn plugins_available() -> bool {
        gst::init().unwrap();
        for factory in REQUIRED {
            if gst::ElementFactory::find(factory).is_none() {
                assert!(
                    std::env::var("STROM_REQUIRE_GST_PLUGINS").is_err(),
                    "{factory} is missing"
                );
                return false;
            }
        }
        true
    }

    /// A source bin that exposes RTP VP8 at `width` x 180 through ghost pads
    /// the test adds and removes, as whepsrc does with a session's pads. The
    /// tee keeps the live source running while no pad is exposed; closing the
    /// valve makes the stream go silent while its pad stays, as an SFU does.
    fn rtp_source(width: i32) -> (gst::Bin, gst::Element, gst::Element) {
        let bin = gst::Bin::new();
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", width)
                    .field("height", 180i32)
                    .field("framerate", gst::Fraction::new(30, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = gst::ElementFactory::make("vp8enc")
            .property("deadline", 1i64)
            .property("keyframe-max-dist", 10i32)
            .build()
            .unwrap();
        let pay = gst::ElementFactory::make("rtpvp8pay").build().unwrap();
        let valve = gst::ElementFactory::make("valve").build().unwrap();
        let tee = gst::ElementFactory::make("tee")
            .property("allow-not-linked", true)
            .build()
            .unwrap();
        bin.add_many([&src, &caps, &enc, &pay, &valve, &tee])
            .unwrap();
        gst::Element::link_many([&src, &caps, &enc, &pay, &valve, &tee]).unwrap();
        (bin, tee, valve)
    }

    /// Add a ghost pad for a new branch of `tee`, which is already pushing.
    /// The ghost pad is activated before it is linked: an inactive one fails a
    /// push with `GST_FLOW_ERROR`, and the source stops for good (#1587, see
    /// `docs/UPSTREAM_NOTES.md`).
    fn expose(bin: &gst::Bin, tee: &gst::Element) -> gst::Pad {
        let target = tee.request_pad_simple("src_%u").unwrap();
        let ghost = gst::GhostPad::builder(gst::PadDirection::Src)
            .name(target.name())
            .build();
        ghost.set_active(true).unwrap();
        ghost.set_target(Some(&target)).unwrap();
        bin.add_pad(&ghost).unwrap();
        ghost.upcast()
    }

    fn unexpose(bin: &gst::Bin, tee: &gst::Element, pad: &gst::Pad) {
        let target = pad
            .downcast_ref::<gst::GhostPad>()
            .and_then(|g| g.target())
            .unwrap();
        // The tee first: it treats a released branch as not linked, while a
        // deactivated ghost pad still on a branch returns flushing, which
        // stops the source too.
        tee.release_request_pad(&target);
        pad.set_active(false).unwrap();
        bin.remove_pad(pad).unwrap();
    }

    /// A tee in a playing bin that the test pushes into by hand through the
    /// returned pad, so a buffer can arrive at a chosen point inside `expose`
    /// or `unexpose`.
    fn hand_fed_tee() -> (gst::Bin, gst::Element, gst::Pad) {
        let bin = gst::Bin::new();
        let tee = gst::ElementFactory::make("tee")
            .property("allow-not-linked", true)
            .build()
            .unwrap();
        bin.add(&tee).unwrap();
        bin.set_state(gst::State::Playing).unwrap();
        let feeder = gst::Pad::builder(gst::PadDirection::Src)
            .name("feeder")
            .build();
        feeder.set_active(true).unwrap();
        feeder.link(&tee.static_pad("sink").unwrap()).unwrap();
        assert!(feeder.push_event(gst::event::StreamStart::new("feeder")));
        let caps = gst::Caps::builder("application/x-rtp").build();
        assert!(feeder.push_event(gst::event::Caps::new(&caps)));
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        assert!(feeder.push_event(gst::event::Segment::new(&segment)));
        (bin, tee, feeder)
    }

    /// What each push from a signal handler returned.
    type Pushes = Arc<Mutex<Vec<Result<gst::FlowSuccess, gst::FlowError>>>>;

    /// A buffer that reaches the new branch as soon as it is linked, as one
    /// from the live source can, must not fail (#1587).
    #[test]
    fn a_buffer_that_arrives_while_a_pad_is_exposed_does_not_stop_the_source() {
        if !plugins_available() {
            return;
        }
        let (bin, tee, feeder) = hand_fed_tee();
        let pushes = Pushes::default();
        let feeder_weak = feeder.downgrade();
        let seen = Arc::clone(&pushes);
        tee.connect_pad_added(move |_, branch| {
            let feeder_weak = feeder_weak.clone();
            let seen = Arc::clone(&seen);
            branch.connect_linked(move |_, _| {
                if let Some(feeder) = feeder_weak.upgrade() {
                    let result = feeder.push(gst::Buffer::new());
                    seen.lock().unwrap().push(result);
                }
            });
        });

        expose(&bin, &tee);

        assert_eq!(*pushes.lock().unwrap(), [Ok(gst::FlowSuccess::Ok)]);
        bin.set_state(gst::State::Null).unwrap();
    }

    /// The same while the pad is taken away: a buffer that arrives as the bin
    /// drops the pad must not fail either.
    #[test]
    fn a_buffer_that_arrives_while_a_pad_is_unexposed_does_not_stop_the_source() {
        if !plugins_available() {
            return;
        }
        let (bin, tee, feeder) = hand_fed_tee();
        let pad = expose(&bin, &tee);
        assert_eq!(feeder.push(gst::Buffer::new()), Ok(gst::FlowSuccess::Ok));
        let pushes = Pushes::default();
        let feeder_weak = feeder.downgrade();
        let seen = Arc::clone(&pushes);
        bin.connect_pad_removed(move |_, _| {
            if let Some(feeder) = feeder_weak.upgrade() {
                let result = feeder.push(gst::Buffer::new());
                seen.lock().unwrap().push(result);
            }
        });

        unexpose(&bin, &tee, &pad);

        assert_eq!(*pushes.lock().unwrap(), [Ok(gst::FlowSuccess::Ok)]);
        bin.set_state(gst::State::Null).unwrap();
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        wait_until_or(what, done, String::new);
    }

    /// Like `wait_until`, and on timeout the panic also carries what
    /// `describe` reports, so a failure on CI names the stage reached (#1587).
    fn wait_until_or(what: &str, done: impl Fn() -> bool, describe: impl Fn() -> String) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            if Instant::now() >= deadline {
                let detail = describe();
                if detail.is_empty() {
                    panic!("timed out waiting for {what}");
                }
                panic!("timed out waiting for {what}\n{detail}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// One video output (selector -> tee -> fakesink) in a pipeline, with a
    /// count of decoded frames and the width of the frames that reach it.
    struct Output {
        pipeline: gst::Pipeline,
        liveadder: gst::Element,
        sink: gst::Element,
        decoded: Arc<AtomicUsize>,
        video: Arc<VideoSlots>,
    }

    impl Output {
        fn new(policy: Assignment, timeout_ms: u64) -> Self {
            let pipeline = gst::Pipeline::new();
            let liveadder = gst::ElementFactory::make("identity").build().unwrap();
            let selector = make_selector("selector").unwrap();
            let tee = gst::ElementFactory::make("tee")
                .property("allow-not-linked", true)
                .build()
                .unwrap();
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                .unwrap();
            pipeline
                .add_many([&liveadder, &selector, &tee, &sink])
                .unwrap();
            gst::Element::link_many([&selector, &tee, &sink]).unwrap();
            let decoded = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&decoded);
            sink.static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            let video = VideoSlots::for_test(&[(&selector, &tee, true)], policy, timeout_ms);
            Output {
                pipeline,
                liveadder,
                sink,
                decoded,
                video,
            }
        }

        fn add_source(&self, width: i32) -> (gst::Bin, gst::Element, gst::Element) {
            let (bin, tee, valve) = rtp_source(width);
            self.pipeline.add(&bin).unwrap();
            bin.sync_state_with_parent().unwrap();
            (bin, tee, valve)
        }

        fn connect(&self, bin: &gst::Bin, pad: &gst::Pad, stream: usize) {
            setup_stream_with_caps_detection(
                bin.upcast_ref(),
                pad,
                &self.liveadder,
                &self.video,
                "whep",
                stream,
                &None,
            )
            .unwrap();
        }

        fn decoded(&self) -> usize {
            self.decoded.load(Ordering::Relaxed)
        }

        fn width(&self) -> Option<i32> {
            self.sink
                .static_pad("sink")
                .unwrap()
                .current_caps()
                .and_then(|c| c.structure(0).and_then(|s| s.get::<i32>("width").ok()))
        }

        /// Where a stream that did not decode stopped (diagnostic, #1587): the
        /// caps and link state of its pad, every video decodebin with its
        /// state, caps and pads, the selector's active pad, the decoded count
        /// now against `before`, and the errors and warnings on the bus.
        /// Drains the bus's errors and warnings, so call it once, on failure.
        fn describe(&self, pad: &gst::Pad, before: usize) -> String {
            use std::fmt::Write as _;
            let mut out = String::new();
            let caps = |p: &gst::Pad| {
                p.current_caps()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "none".into())
            };
            let _ = writeln!(
                out,
                "new pad {}: caps {}, linked {}",
                pad.name(),
                caps(pad),
                pad.is_linked()
            );
            let mut found = false;
            for e in self.pipeline.children() {
                if !e.name().starts_with("whep:video_decodebin_") {
                    continue;
                }
                found = true;
                let (_, cur, pending) = e.state(gst::ClockTime::ZERO);
                let _ = writeln!(
                    out,
                    "decodebin {}: state {:?}, pending {:?}",
                    e.name(),
                    cur,
                    pending
                );
                for p in e.pads() {
                    let _ = writeln!(
                        out,
                        "  pad {} ({:?}): caps {}, linked {}",
                        p.name(),
                        p.direction(),
                        caps(&p),
                        p.is_linked()
                    );
                }
            }
            if !found {
                out.push_str("no whep:video_decodebin_* child in the pipeline\n");
            }
            match self.pipeline.by_name("selector") {
                Some(sel) => {
                    let active = sel.property::<Option<gst::Pad>>("active-pad");
                    let _ = writeln!(
                        out,
                        "selector active-pad: {}",
                        active
                            .map(|p| p.name().to_string())
                            .unwrap_or_else(|| "none".into())
                    );
                    for p in sel.sink_pads() {
                        let _ = writeln!(out, "  selector {}: caps {}", p.name(), caps(&p));
                    }
                }
                None => out.push_str("selector not found\n"),
            }
            let _ = writeln!(
                out,
                "decoded before {before}, now {}; output width {:?}",
                self.decoded(),
                self.width()
            );
            if let Some(bus) = self.pipeline.bus() {
                let mut any = false;
                while let Some(msg) =
                    bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Warning])
                {
                    any = true;
                    let src = msg
                        .src()
                        .map(|s| s.path_string().to_string())
                        .unwrap_or_default();
                    match msg.view() {
                        gst::MessageView::Error(e) => {
                            let _ = writeln!(
                                out,
                                "bus error from {src}: {} ({:?})",
                                e.error(),
                                e.debug()
                            );
                        }
                        gst::MessageView::Warning(w) => {
                            let _ = writeln!(
                                out,
                                "bus warning from {src}: {} ({:?})",
                                w.error(),
                                w.debug()
                            );
                        }
                        _ => {}
                    }
                }
                if !any {
                    out.push_str("no error or warning on the bus\n");
                }
            }
            out
        }

        /// Wait until frames of `width` keep arriving at the output.
        fn wait_for_width(&self, what: &str, width: i32) {
            wait_until(what, || self.width() == Some(width));
            let before = self.decoded();
            wait_until(what, || self.decoded() >= before + 5);
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }

    /// Count the buffers and buffer lists that cross `pad`.
    fn count_buffers(pad: &gst::Pad, counter: &Arc<AtomicUsize>) {
        let counter = Arc::clone(counter);
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            },
        );
    }

    /// Every pad in `pipeline`: its last flow return and which of the sticky
    /// events a buffer needs ahead of it the pad holds. A failed push leaves
    /// its flow return on the source pads it went through, and a sink pad that
    /// refused an event does not hold it.
    fn pad_snapshot(pipeline: &gst::Pipeline) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for element in pipeline.iterate_recurse().into_iter().flatten() {
            for pad in element.pads() {
                let _ = writeln!(
                    out,
                    "  {}: flow {:?}, stream-start {}, caps {}, segment {}, peer {}",
                    pad.path_string(),
                    pad.last_flow_result(),
                    pad.sticky_event::<gst::event::StreamStart>(0).is_some(),
                    pad.sticky_event::<gst::event::Caps>(0).is_some(),
                    pad.sticky_event::<gst::event::Segment>(0).is_some(),
                    pad.peer()
                        .map_or_else(|| "none".into(), |p| p.path_string()),
                );
            }
        }
        out
    }

    /// What happened, and when, around a stream that comes back (diagnostic,
    /// #1587).
    struct Trace {
        started: Instant,
        timeline: Mutex<Vec<String>>,
        source_tee_in: Arc<AtomicUsize>,
        second_pad: Arc<AtomicUsize>,
        identity_out: Arc<AtomicUsize>,
        fakesink_in: Arc<AtomicUsize>,
        decodebin_in: Arc<AtomicUsize>,
        selector_out: Arc<AtomicUsize>,
        /// `pad_snapshot` taken on the thread that posted the first error,
        /// before the slot timeout removes anything.
        pads_at_error: Mutex<Option<String>>,
    }

    impl Trace {
        /// Record the block's elements as they come and go, the buffers of
        /// stream 1, and the first error. Call before the pipeline starts.
        fn watch(pipeline: &gst::Pipeline, source_tee: &gst::Element) -> Arc<Self> {
            let trace = Arc::new(Trace {
                started: Instant::now(),
                timeline: Mutex::default(),
                source_tee_in: Arc::default(),
                second_pad: Arc::default(),
                identity_out: Arc::default(),
                fakesink_in: Arc::default(),
                decodebin_in: Arc::default(),
                selector_out: Arc::default(),
                pads_at_error: Mutex::default(),
            });
            let tee_sink = source_tee.static_pad("sink").unwrap();
            count_buffers(&tee_sink, &trace.source_tee_in);
            let selector = pipeline.by_name("selector").unwrap();
            let selector_src = selector.static_pad("src").unwrap();
            count_buffers(&selector_src, &trace.selector_out);

            // The handlers take the element from the signal and hold none.
            let added = Arc::clone(&trace);
            pipeline.connect_element_added(move |_, element| {
                let name = element.name();
                added.mark(&format!("added {name}"));
                let (pad, counter) = if name.starts_with("whep:stream_identity_1") {
                    ("src", &added.identity_out)
                } else if name.starts_with("whep:video_fakesink_1_") {
                    ("sink", &added.fakesink_in)
                } else if name.starts_with("whep:video_decodebin_1_") {
                    ("sink", &added.decodebin_in)
                } else {
                    return;
                };
                if let Some(pad) = element.static_pad(pad) {
                    count_buffers(&pad, counter);
                }
            });
            let removed = Arc::clone(&trace);
            pipeline.connect_element_removed(move |_, element| {
                removed.mark(&format!("removed {}", element.name()));
            });

            let posted = Arc::clone(&trace);
            let pipeline_weak = pipeline.downgrade();
            pipeline.bus().unwrap().set_sync_handler(move |_, msg| {
                if let gst::MessageView::Error(e) = msg.view() {
                    let src = msg.src().map(|s| s.name().to_string());
                    posted.mark(&format!(
                        "error posted by {}: {:?}",
                        src.unwrap_or_default(),
                        e.debug()
                    ));
                    if let Some(pipeline) = pipeline_weak.upgrade() {
                        posted
                            .pads_at_error
                            .lock()
                            .unwrap()
                            .get_or_insert_with(|| pad_snapshot(&pipeline));
                    }
                }
                gst::BusSyncReply::Pass
            });
            trace
        }

        fn mark(&self, what: &str) {
            let ms = self.started.elapsed().as_millis();
            self.timeline
                .lock()
                .unwrap()
                .push(format!("{ms:>6} ms  {what}"));
        }

        fn counts(&self) -> String {
            let n = |c: &AtomicUsize| c.load(Ordering::Relaxed);
            format!(
                "buffers: source tee in {}, second pad {}, identity_1 out {}, \
                 fakesink_1 in {}, decodebin_1 in {}, selector out {}",
                n(&self.source_tee_in),
                n(&self.second_pad),
                n(&self.identity_out),
                n(&self.fakesink_in),
                n(&self.decodebin_in),
                n(&self.selector_out),
            )
        }

        fn report(&self, pipeline: &gst::Pipeline) -> String {
            use std::fmt::Write as _;
            let mut out = String::from("timeline:\n");
            for line in self.timeline.lock().unwrap().iter() {
                let _ = writeln!(out, "  {line}");
            }
            let _ = writeln!(out, "{}", self.counts());
            match self.pads_at_error.lock().unwrap().as_deref() {
                Some(pads) => {
                    let _ = write!(out, "pads when the first error was posted:\n{pads}");
                }
                None => out.push_str("no error was posted\n"),
            }
            let _ = write!(out, "pads now:\n{}", pad_snapshot(pipeline));
            out
        }
    }

    /// A session that ends and starts again within one run: the new video
    /// stream must decode into the same output, not be discarded because the
    /// slot still counts as taken or the old decoder still feeds it.
    #[test]
    fn a_video_stream_that_comes_back_decodes_into_its_slot_again() {
        if !plugins_available() {
            return;
        }
        // The failures were intermittent (#1587): repeat on fresh pipelines.
        for cycle in 0..30 {
            a_stream_comes_back(cycle);
        }
    }

    /// One run of `a_video_stream_that_comes_back_decodes_into_its_slot_again`.
    fn a_stream_comes_back(cycle: usize) {
        let out = Output::new(Assignment::Fill, 1000);
        let (bin, source_tee, _valve) = out.add_source(320);
        let trace = Trace::watch(&out.pipeline, &source_tee);
        out.pipeline.set_state(gst::State::Playing).unwrap();

        let first = expose(&bin, &source_tee);
        out.connect(&bin, &first, 0);
        out.wait_for_width("the first stream to decode", 320);

        // The session ends: its pad goes away, and its decoder with it.
        trace.mark("unexposing the first pad");
        unexpose(&bin, &source_tee, &first);
        trace.mark("first pad unexposed");
        wait_until("the old decoder to be removed", || {
            !out.pipeline
                .children()
                .iter()
                .any(|e| e.name().starts_with("whep:video_decodebin_0_"))
        });
        trace.mark("old decoder gone");

        // A new session: a new pad, a new stream.
        let second = expose(&bin, &source_tee);
        count_buffers(&second, &trace.second_pad);
        trace.mark(&format!("second pad exposed; {}", trace.counts()));
        out.connect(&bin, &second, 1);
        trace.mark("second pad connected");
        let before = out.decoded();
        wait_until_or(
            &format!("the second stream to decode into the same slot (cycle {cycle})"),
            || out.decoded() >= before + 5,
            || out.describe(&second, before) + &trace.report(&out.pipeline),
        );
    }

    /// A decoder added to a running flow must not put the flow back to
    /// PAUSED. Its preroll would reach the pipeline, which then waits for
    /// every sink to preroll; in a flow the sink of an output no stream feeds
    /// never does, and the flow hangs in PAUSED.
    #[test]
    fn adding_a_decoder_keeps_the_flow_playing() {
        if !plugins_available() {
            return;
        }
        let out = Output::new(Assignment::Fill, 1000);
        let (bin, source_tee, _valve) = out.add_source(320);
        out.pipeline.set_state(gst::State::Playing).unwrap();
        wait_until("the flow to play", || {
            out.pipeline.current_state() == gst::State::Playing
        });
        let bus = out.pipeline.bus().unwrap();
        while bus.pop().is_some() {}

        let pad = expose(&bin, &source_tee);
        out.connect(&bin, &pad, 0);
        out.wait_for_width("the stream to decode", 320);

        while let Some(msg) = bus.pop() {
            if let gst::MessageView::StateChanged(sc) = msg.view() {
                let from_pipeline = msg.src() == Some(out.pipeline.upcast_ref::<gst::Object>());
                assert!(
                    !(from_pipeline && sc.current() == gst::State::Paused),
                    "the flow went back to PAUSED when the decoder was added"
                );
            }
        }
    }

    /// Whether a relink during the push of a sticky event loses that event.
    /// From GStreamer 1.28.5 the pad sends its sticky events again to the new
    /// peer (upstream f5fd830c, "pad: Implement sticky event resending on
    /// linking", MR 11948; not on 1.26), so the decoder gets the caps (#1962).
    fn relink_loses_the_pushed_sticky_event(version: (u32, u32, u32, u32)) -> bool {
        version < (1, 28, 5, 0)
    }

    #[test]
    fn the_caps_event_is_lost_only_before_gstreamer_1_28_5() {
        for (version, lost) in [
            ((1, 22, 0, 0), true),
            ((1, 28, 4, 0), true),
            ((1, 28, 5, 0), false),
            ((1, 28, 8, 0), false),
            ((1, 28, 10, 0), false),
            ((1, 30, 0, 0), false),
        ] {
            assert_eq!(
                relink_loses_the_pushed_sticky_event(version),
                lost,
                "{version:?}"
            );
        }
    }

    /// The decoder is relinked in while the parked fakesink is still taking
    /// the stream's caps event, so the relink runs as that push ends. Before
    /// GStreamer 1.28.5 the event is then recorded as received and the decoder
    /// never gets it: it must still decode, from the caps it was given up front
    /// (#1338). From 1.28.5 GStreamer sends the event again, and the decoder
    /// gets it.
    #[test]
    fn a_decoder_linked_during_the_caps_push_still_decodes() {
        if !plugins_available() {
            return;
        }
        let mut out = Output::new(Assignment::Fill, 60_000);
        // Not connected yet, so nothing but the test assigns the slot.
        let selector = out.pipeline.by_name("selector").unwrap();
        let tee = out
            .sink
            .static_pad("sink")
            .and_then(|p| p.peer())
            .and_then(|p| p.parent_element())
            .unwrap();
        out.video = VideoSlots::for_test(&[(&selector, &tee, false)], Assignment::Fill, 60_000);
        let (bin, source_tee, _valve) = out.add_source(320);

        let relinked = Arc::new(AtomicBool::new(false));
        let raced = Arc::clone(&relinked);
        let video = Arc::downgrade(&out.video);
        let pipeline_weak = out.pipeline.downgrade();
        // Runs inside `gst_bin_add`, before the element is linked. The handler
        // holds no element.
        out.pipeline.connect_element_added(move |_, element| {
            let Some(pad) = element.static_pad("sink") else {
                return;
            };
            if element.name().starts_with("whep:stream_identity_") {
                // A WebRTC source does not renegotiate when the stream is
                // relinked. A payloader can, and new caps from it would hide
                // the loss.
                pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| {
                    let reconfigure = matches!(
                        &info.data,
                        Some(gst::PadProbeData::Event(e))
                            if e.type_() == gst::EventType::Reconfigure
                    );
                    if reconfigure {
                        gst::PadProbeReturn::Drop
                    } else {
                        gst::PadProbeReturn::Ok
                    }
                });
            } else if element.name().starts_with("whep:video_fakesink_") {
                let raced = Arc::clone(&raced);
                let video = video.clone();
                let pipeline_weak = pipeline_weak.clone();
                pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                    let is_caps = matches!(
                        &info.data,
                        Some(gst::PadProbeData::Event(e)) if e.type_() == gst::EventType::Caps
                    );
                    if is_caps && !raced.swap(true, Ordering::SeqCst) {
                        if let (Some(video), Some(pipeline)) =
                            (video.upgrade(), pipeline_weak.upgrade())
                        {
                            video.assign_now_for_test(&pipeline, 0, 0);
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
        });

        out.pipeline.set_state(gst::State::Playing).unwrap();
        wait_until("the flow to play", || {
            out.pipeline.current_state() == gst::State::Playing
        });
        let pad = expose(&bin, &source_tee);
        out.connect(&bin, &pad, 0);
        wait_until_or(
            "a decoder linked during the caps push to decode",
            || out.decoded() >= 5 && out.width() == Some(320),
            || out.describe(&pad, 0) + &pad_snapshot(&out.pipeline),
        );

        assert!(
            relinked.load(Ordering::SeqCst),
            "the decoder was not added during the caps push"
        );
        // Where the race loses the event, a decoder that got it was not raced,
        // and the test would say nothing about a lost caps event.
        let decodebin = out
            .pipeline
            .children()
            .into_iter()
            .find(|e| e.name().starts_with("whep:video_decodebin_"))
            .unwrap();
        let got_caps = decodebin
            .static_pad("sink")
            .unwrap()
            .sticky_event::<gst::event::Caps>(0)
            .is_some();
        let version = gst::version();
        if relink_loses_the_pushed_sticky_event(version) {
            assert!(
                !got_caps,
                "the caps event reached the decoder, so the relink did not race it"
            );
        } else {
            assert!(
                got_caps,
                "GStreamer {version:?} did not send the caps event again after the relink"
            );
        }
    }

    /// What `run_audio_decoder_case` saw.
    struct AudioCase {
        /// The pipeline posted a state change to PAUSED, while the decoder was
        /// added or in the settle window after it.
        went_paused: bool,
        /// The pipeline's state at the end.
        pipeline_state: gst::State,
        /// The audio decodebin's state at the end, `None` if it was not added.
        decoder_state: Option<gst::State>,
    }

    /// Add a stream's audio decoder to a running flow the way the block does
    /// and report whether the flow left PLAYING. With `async_handling` false
    /// the decodebin is built as before the fix: a hook on the pipeline turns
    /// the property off on the element `setup_audio_decode_chain` adds, so the
    /// control runs the product code and differs from the guard in that one
    /// property. `None` when a plugin is missing.
    fn run_audio_decoder_case(async_handling: bool) -> Option<AudioCase> {
        const AUDIO: [&str; 4] = ["audiotestsrc", "mulawenc", "rtppcmupay", "mulawdec"];
        if !plugins_available() {
            return None;
        }
        for factory in AUDIO {
            if gst::ElementFactory::find(factory).is_none() {
                assert!(
                    std::env::var("STROM_REQUIRE_GST_PLUGINS").is_err(),
                    "{factory} is missing"
                );
                return None;
            }
        }
        let out = Output::new(Assignment::Fill, 1000);
        if !async_handling {
            // Runs inside `gst_bin_add`, before the decodebin changes state.
            // Holds no element, only the one it is given.
            out.pipeline.connect_element_added(|_, element| {
                if element.factory().is_some_and(|f| f.name() == "decodebin") {
                    element.set_property("async-handling", false);
                }
            });
        }

        // A live audio source that exposes RTP PCMU through a ghost pad.
        let bin = gst::Bin::new();
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("format", "S16LE")
                    .field("rate", 8000i32)
                    .field("channels", 1i32)
                    .build(),
            )
            .build()
            .unwrap();
        let enc = gst::ElementFactory::make("mulawenc").build().unwrap();
        let pay = gst::ElementFactory::make("rtppcmupay").build().unwrap();
        let tee = gst::ElementFactory::make("tee")
            .property("allow-not-linked", true)
            .build()
            .unwrap();
        bin.add_many([&src, &caps, &enc, &pay, &tee]).unwrap();
        gst::Element::link_many([&src, &caps, &enc, &pay, &tee]).unwrap();
        out.pipeline.add(&bin).unwrap();
        bin.sync_state_with_parent().unwrap();

        out.pipeline.set_state(gst::State::Playing).unwrap();
        wait_until_or(
            "the flow to play",
            || out.pipeline.current_state() == gst::State::Playing,
            || {
                let (_, current, pending) = out.pipeline.state(gst::ClockTime::ZERO);
                format!("pipeline: state {current:?}, pending {pending:?}")
            },
        );
        let bus = out.pipeline.bus().unwrap();
        // The bus's errors and warnings, for the timeout report (#1832).
        let faults = std::cell::RefCell::new(Vec::new());
        let keep_fault = |msg: &gst::Message| {
            let (kind, error, detail) = match msg.view() {
                gst::MessageView::Error(e) => ("error", e.error(), e.debug()),
                gst::MessageView::Warning(w) => ("warning", w.error(), w.debug()),
                _ => return,
            };
            let from = msg
                .src()
                .map(|s| s.path_string().to_string())
                .unwrap_or_default();
            faults
                .borrow_mut()
                .push(format!("bus {kind} from {from}: {error} ({detail:?})"));
        };
        while let Some(msg) = bus.pop() {
            keep_fault(&msg);
        }

        let pad = expose(&bin, &tee);
        out.connect(&bin, &pad, 0);

        // The decoder is added once the stream's caps arrive. Find it by its
        // factory, not by the name the block gives it.
        let decoder = || {
            out.pipeline
                .children()
                .into_iter()
                .find(|e| e.factory().is_some_and(|f| f.name() == "decodebin"))
        };
        let went_paused = std::cell::Cell::new(false);
        // The pipeline's state changes, for the timeout report (#1665).
        let seen = std::cell::RefCell::new(Vec::new());
        let drain = || {
            while let Some(msg) = bus.pop() {
                keep_fault(&msg);
                if let gst::MessageView::StateChanged(sc) = msg.view() {
                    let from_pipeline = msg.src() == Some(out.pipeline.upcast_ref::<gst::Object>());
                    if from_pipeline {
                        seen.borrow_mut().push(format!(
                            "{:?} -> {:?} (pending {:?})",
                            sc.old(),
                            sc.current(),
                            sc.pending()
                        ));
                    }
                    if from_pipeline && sc.current() == gst::State::Paused {
                        went_paused.set(true);
                    }
                }
            }
        };

        // Give the decoder the time to take its state change, and watch the
        // pipeline meanwhile.
        wait_until_or(
            "the audio decoder to play or the flow to pause",
            || {
                drain();
                went_paused.get()
                    || decoder().is_some_and(|d| d.current_state() == gst::State::Playing)
            },
            || {
                let decodebin = match decoder() {
                    Some(d) => {
                        let (_, current, pending) = d.state(gst::ClockTime::ZERO);
                        format!("state {current:?}, pending {pending:?}")
                    }
                    None => "not in the pipeline".into(),
                };
                let (_, current, pending) = out.pipeline.state(gst::ClockTime::ZERO);
                let (_, source, source_pending) = src.state(gst::ClockTime::ZERO);
                let pad_caps = pad
                    .current_caps()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "none".into());
                let faults = faults.borrow();
                let faults = if faults.is_empty() {
                    "no error or warning on the bus".to_string()
                } else {
                    faults.join("\n")
                };
                format!(
                    "decodebin: {decodebin}\n\
                     new pad {}: caps {pad_caps}, linked {}\n\
                     audiotestsrc: state {source:?}, pending {source_pending:?}\n\
                     pipeline: state {current:?}, pending {pending:?}\n\
                     pipeline state changes since the flow played: {:?}\n\
                     {faults}",
                    pad.name(),
                    pad.is_linked(),
                    seen.borrow()
                )
            },
        );
        // The decoder may get to PLAYING before the pipeline's change is
        // posted: keep reading after it, as the video twin does.
        std::thread::sleep(Duration::from_millis(750));
        drain();

        Some(AudioCase {
            went_paused: went_paused.get(),
            pipeline_state: out.pipeline.current_state(),
            decoder_state: decoder().map(|d| d.current_state()),
        })
    }

    /// The audio twin of `adding_a_decoder_keeps_the_flow_playing`: the audio
    /// decodebin that a stream adds to a running flow must keep its async
    /// preroll to itself. Without `async-handling` it reaches the pipeline,
    /// which leaves PLAYING for PAUSED and can stay there (#1594). The control
    /// below shows this test can see that.
    #[test]
    fn adding_an_audio_decoder_keeps_the_flow_playing() {
        let Some(case) = run_audio_decoder_case(true) else {
            return;
        };
        assert!(
            !case.went_paused,
            "the flow went back to PAUSED when the audio decoder was added"
        );
        assert_eq!(
            case.pipeline_state,
            gst::State::Playing,
            "the flow is not PLAYING after the audio decoder was added"
        );
        assert_eq!(
            case.decoder_state,
            Some(gst::State::Playing),
            "the audio decoder did not reach PLAYING"
        );
    }

    /// Negative control for `adding_an_audio_decoder_keeps_the_flow_playing`
    /// (#1594): the same flow with the decodebin's `async-handling` off, as it
    /// was before the fix. The pipeline must then post a change to PAUSED. If
    /// this fails, the guard cannot tell the bug from its absence.
    #[test]
    fn an_audio_decoder_without_async_handling_pauses_the_flow() {
        let Some(case) = run_audio_decoder_case(false) else {
            return;
        };
        assert!(
            case.went_paused,
            "the flow stayed PLAYING without async-handling: the guard cannot see the bug"
        );
    }

    /// Fill: a second stream waits while the first holds the only output.
    /// When the first goes silent, its pad still in place as an SFU leaves
    /// it, the second takes the output after the timeout.
    #[test]
    fn fill_hands_the_output_to_a_waiting_stream_when_the_holder_goes_silent() {
        if !plugins_available() {
            return;
        }
        let out = Output::new(Assignment::Fill, 300);
        let (bin_a, tee_a, valve_a) = out.add_source(320);
        let (bin_b, tee_b, _valve_b) = out.add_source(160);
        out.pipeline.set_state(gst::State::Playing).unwrap();

        let pad_a = expose(&bin_a, &tee_a);
        out.connect(&bin_a, &pad_a, 0);
        out.wait_for_width("stream A to decode", 320);

        let pad_b = expose(&bin_b, &tee_b);
        out.connect(&bin_b, &pad_b, 1);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(out.width(), Some(320), "B must wait while A sends");

        valve_a.set_property("drop", true);
        out.wait_for_width("stream B to take over after A went silent", 160);
    }

    /// Newest: a second stream takes the only output at once, well before
    /// the timeout, as when an SFU switches its pinned source to a new SSRC.
    #[test]
    fn newest_hands_the_output_to_a_new_stream_at_once() {
        if !plugins_available() {
            return;
        }
        let out = Output::new(Assignment::Newest, 5000);
        let (bin_a, tee_a, _valve_a) = out.add_source(320);
        let (bin_b, tee_b, _valve_b) = out.add_source(160);
        out.pipeline.set_state(gst::State::Playing).unwrap();

        let pad_a = expose(&bin_a, &tee_a);
        out.connect(&bin_a, &pad_a, 0);
        out.wait_for_width("stream A to decode", 320);

        let started = Instant::now();
        let pad_b = expose(&bin_b, &tee_b);
        out.connect(&bin_b, &pad_b, 1);
        out.wait_for_width("stream B to take over", 160);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "B took over through the timeout, not at once"
        );
    }
}
