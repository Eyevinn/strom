//! MPEG-TS over SRT input block builder.
//!
//! This block receives an SRT stream carrying MPEG Transport Stream and demuxes
//! it into separate video and audio output pads.
//!
//! Pipeline structure (decode=true, default):
//! ```text
//! srtsrc -> decodebin -> [deinterlace] -> video_output (identity) -> [external video_out]
//!                     -> audioconvert -> audioresample -> audio_output_0 (identity) -> [external audio_out_0]
//! ```
//!
//! Pipeline structure (decode=false, passthrough):
//! ```text
//! srtsrc -> tsdemux -> video_output (identity) -> [external video_out]
//!                   -> audio_output_0 (identity) -> [external audio_out_0]
//! ```
//!
//! Both `decodebin` and `tsdemux` have dynamic pads — uses `connect_pad_added`
//! to link to identity elements based on caps (video/ or audio/).
//!
//! In decode mode the `decodebin` starts with its state locked and joins the
//! pipeline when SRT data first arrives (see `prepare_idle_decodebin`).
//!
//! By default the first audio streams to arrive take the audio outputs in
//! order. With `map_audio_by_pid`, `audio_out_k` carries the k-th audio stream
//! in PID order instead (see [`audio_by_pid`]).
//!
//! In decode mode, `encoded_audio_outputs` adds `audio_enc_out_k`, the stream
//! `audio_out_k` carries as it arrived (see [`encoded_audio`]).
//!
//! With `ignore_pcr` and `arrival_retiming` (both default), tsdemux's output is
//! retimed from when the SRT data arrives (see `gst::ts_arrival_clock`).

mod aac_output;
pub mod audio_by_pid;
mod encoded_audio;

use self::audio_by_pid::PidOrderedAudio;
use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use crate::events::EventBroadcaster;
use crate::gst::ts_arrival_clock::{self, ArrivalClock};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use strom_types::srt_relay::redact_srt_uri;
use strom_types::{block::*, element::ElementPadRef, PropertyValue, *};
use tracing::{debug, error, info, warn};

/// The latency tsdemux uses, and reports, when its `latency` property is
/// negative: `if (latency < 0) latency = 700;` in tsdemux.c.
const TSDEMUX_LATENCY_FOR_NEGATIVE_MS: i64 = 700;

/// Block definition id; also selects the block's role on the SRT relay.
const BLOCK_DEFINITION_ID: &str = "builtin.mpegtssrt_input";

/// MPEG-TS/SRT Input block builder.
pub struct MpegTsSrtInputBuilder;

impl BlockBuilder for MpegTsSrtInputBuilder {
    fn get_external_pads(
        &self,
        properties: &HashMap<String, PropertyValue>,
    ) -> Option<ExternalPads> {
        let num_video_tracks = properties
            .get("num_video_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(1);

        let num_audio_tracks = properties
            .get("num_audio_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(1);

        let mut outputs = Vec::new();

        // Add video outputs
        for i in 0..num_video_tracks {
            outputs.push(ExternalPad {
                label: Some(format!("V{}", i)),
                name: if num_video_tracks == 1 {
                    "video_out".to_string()
                } else {
                    format!("video_out_{}", i)
                },
                media_type: MediaType::Video,
                internal_element_id: if num_video_tracks == 1 {
                    "video_output".to_string()
                } else {
                    format!("video_output_{}", i)
                },
                internal_pad_name: "src".to_string(),
            });
        }

        // Add audio outputs
        for i in 0..num_audio_tracks {
            outputs.push(ExternalPad {
                label: Some(format!("A{}", i)),
                name: format!("audio_out_{}", i),
                media_type: MediaType::Audio,
                internal_element_id: format!("audio_output_{}", i),
                internal_pad_name: "src".to_string(),
            });
        }

        if encoded_audio::enabled(properties) {
            outputs.extend((0..num_audio_tracks).map(encoded_audio::external_pad));
        }

        Some(ExternalPads {
            inputs: vec![], // No inputs — this is a source block
            outputs,
        })
    }

    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        let decode = properties
            .get("decode")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(true);

        info!(
            "Building MPEG-TS/SRT Input block instance: {} (decode={})",
            instance_id, decode
        );

        // Get SRT URI
        let srt_uri = properties
            .get("srt_uri")
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| DEFAULT_SRT_INPUT_URI.to_string());
        super::srt_uri_check::check_srt_uri_query("srt_uri", &srt_uri)?;
        // `srt+relay://<id>` dials out to the configured SRT relay.
        let srt_uri = ctx.resolve_srt_uri(instance_id, &srt_uri, BLOCK_DEFINITION_ID)?;

        // Get SRT latency
        let latency = properties
            .get("latency")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as i32),
                PropertyValue::Int(i) => Some(*i as i32),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_LATENCY_MS);

        // Get tsdemux latency (applies to tsdemux inside decodebin or in passthrough mode).
        // GStreamer accepts -1..=i32::MAX; clamp to prevent i64→i32 truncation.
        let tsdemux_latency = properties
            .get("tsdemux_latency")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some((*u).min(i32::MAX as u64) as i32),
                PropertyValue::Int(i) => Some((*i).clamp(-1, i32::MAX as i64) as i32),
                _ => None,
            })
            .unwrap_or(DEFAULT_TSDEMUX_LATENCY_MS);

        // Get ignore-pcr setting (default true for live pipelines where SRT handles jitter)
        let ignore_pcr = properties
            .get("ignore_pcr")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(true);

        let arrival_retiming = properties
            .get("arrival_retiming")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_TS_ARRIVAL_RETIMING);

        let arrival_margin_ms = properties
            .get("arrival_margin_ms")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some((*u).min(10_000) as i64),
                PropertyValue::Int(i) => Some((*i).clamp(0, 10_000)),
                _ => None,
            })
            .unwrap_or(DEFAULT_TS_ARRIVAL_MARGIN_MS);

        // Get number of video and audio tracks
        let num_video_tracks = properties
            .get("num_video_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(1);

        let num_audio_tracks = properties
            .get("num_audio_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(1);

        let map_audio_by_pid = properties
            .get("map_audio_by_pid")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_MPEGTSSRT_MAP_AUDIO_BY_PID);

        let encoded_audio = encoded_audio::enabled(properties);
        let always_aac = encoded_audio::always_aac(properties)?;
        if always_aac {
            // Fail the start, not the first caller that needs encoding.
            super::audioenc::make_aac_encoder(&format!("{}:aac_probe", instance_id))?;
        }
        // Each stream then has its own decoder, in either audio order.
        let per_stream_audio = map_audio_by_pid || always_aac;

        // Create srtsrc
        let src_id = format!("{}:srtsrc", instance_id);
        let srtsrc = gst::ElementFactory::make("srtsrc")
            .name(&src_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("srtsrc: {}", e)))?;

        srtsrc.set_property("uri", &srt_uri);
        srtsrc.set_property("latency", latency);

        let keep_listening = properties
            .get("keep_listening")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_KEEP_LISTENING);

        if srtsrc.has_property("keep-listening") {
            srtsrc.set_property("keep-listening", keep_listening);
        }

        let auto_reconnect = properties
            .get("auto_reconnect")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_AUTO_RECONNECT);

        if srtsrc.has_property("auto-reconnect") {
            srtsrc.set_property("auto-reconnect", auto_reconnect);
        }

        let wait_for_connection = properties
            .get("wait_for_connection")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                _ => None,
            })
            .unwrap_or(DEFAULT_SRT_WAIT_FOR_CONNECTION);

        if srtsrc.has_property("wait-for-connection") {
            srtsrc.set_property("wait-for-connection", wait_for_connection);
        }

        info!(
            "SRT source configured: uri={}, latency={}ms, tsdemux_latency={}ms, ignore_pcr={}, keep-listening={}, auto-reconnect={}, wait-for-connection={}",
            redact_srt_uri(&srt_uri), latency, tsdemux_latency, ignore_pcr, keep_listening, auto_reconnect, wait_for_connection
        );

        // With ignore-pcr, tsdemux anchors its timestamps once, on the first PES
        // it parses. Re-anchor them from when the SRT data arrives instead.
        // The budget is the latency srtsrc and tsdemux report: the configured
        // SRT latency, whatever SRT negotiates with the peer.
        let arrival_clock = (ignore_pcr && arrival_retiming).then(|| {
            let tsdemux_reported_ms = if tsdemux_latency < 0 {
                TSDEMUX_LATENCY_FOR_NEGATIVE_MS
            } else {
                tsdemux_latency as i64
            };
            let budget_ns = (latency.max(0) as i64 + tsdemux_reported_ms) * 1_000_000;
            let clock = Arc::new(ArrivalClock::new(arrival_margin_ms * 1_000_000, budget_ns));
            if let Some(pad) = srtsrc.static_pad("src") {
                ts_arrival_clock::watch_arrivals(&pad, &clock);
            }
            for signal in ["caller-added", "caller-removed"] {
                let clock = clock.clone();
                srtsrc.connect(signal, false, move |_| {
                    clock.on_caller_change();
                    None
                });
            }
            info!(
                "MPEGTSSRT Input {}: retiming from arrival, margin {}ms",
                instance_id, arrival_margin_ms
            );
            clock
        });

        // Create demux/decode element
        // NOTE (2026-03-02): Using decodebin (v2) instead of decodebin3 because decodebin3
        // has known issues with MPEG-TS where it only exposes audio and skips video due to
        // its stream-selection model. The older decodebin exposes all streams by default.
        // See also: https://github.com/mavlink/qgroundcontrol/issues/9830
        let (demux_id, demux_element) = if decode {
            let id = format!("{}:decodebin", instance_id);
            let element = gst::ElementFactory::make("decodebin")
                .name(&id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("decodebin: {}", e)))?;

            // Catch tsdemux when decodebin creates it internally, and set its properties.
            let instance_for_deep = instance_id.to_string();
            let clock_for_deep = arrival_clock.clone();
            element.connect("deep-element-added", false, move |args| {
                let added: gst::Element = args[2].get().unwrap();
                let factory = added.factory();
                if let Some(f) = factory {
                    if f.name() == "tsdemux" {
                        added.set_property("latency", tsdemux_latency);
                        if ignore_pcr && added.has_property("ignore-pcr") {
                            added.set_property("ignore-pcr", true);
                        }
                        if let Some(clock) = &clock_for_deep {
                            ts_arrival_clock::retime_demuxer(&added, clock, &instance_for_deep);
                        }
                        info!(
                            "MPEGTSSRT Input {}: Set tsdemux latency={}ms, ignore-pcr={} (inside decodebin)",
                            instance_for_deep, tsdemux_latency, ignore_pcr
                        );
                    }
                }
                None
            });

            if encoded_audio {
                encoded_audio::stop_at_encoded_audio(&element);
            }
            prepare_idle_decodebin(&element);
            activate_decodebin_on_first_data(&srtsrc, &element, instance_id);

            (id, element)
        } else {
            let id = format!("{}:tsdemux", instance_id);
            let element = gst::ElementFactory::make("tsdemux")
                .name(&id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("tsdemux: {}", e)))?;
            element.set_property("latency", tsdemux_latency);
            if ignore_pcr && element.has_property("ignore-pcr") {
                element.set_property("ignore-pcr", true);
            }
            if let Some(clock) = &arrival_clock {
                ts_arrival_clock::retime_demuxer(&element, clock, instance_id);
            }
            (id, element)
        };

        if decode {
            fresh_decodebin_per_caller(&srtsrc, &demux_element, instance_id);
        }

        let mut elements = vec![
            (src_id.clone(), srtsrc),
            (demux_id.clone(), demux_element.clone()),
        ];

        // Create video output identity elements
        let mut video_slots = OutputSlots::default();
        for i in 0..num_video_tracks {
            let element_id = if num_video_tracks == 1 {
                format!("{}:video_output", instance_id)
            } else {
                format!("{}:video_output_{}", instance_id, i)
            };

            let identity = gst::ElementFactory::make("identity")
                .name(&element_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("video identity {}: {}", i, e))
                })?;

            // With several video outputs, which one a decoder will feed is not
            // known until its pad is added, and it keeps the memory it picks
            // before that. So only the single output is forwarded.
            if decode && num_video_tracks == 1 {
                super::decode_chain::forward_video_caps_queries(&demux_element, &identity);
            }

            video_slots.push(&identity);
            elements.push((element_id, identity));
        }

        // Create audio output identity elements
        let mut audio_slots = OutputSlots::default();
        let mut pid_targets = Vec::new();
        let mut encoded_targets = Vec::new();
        let mut internal_links = Vec::new();
        for i in 0..num_audio_tracks {
            let element_id = format!("{}:audio_output_{}", instance_id, i);

            // In PID order both outputs hang off the tees of their stream,
            // which decodes it once.
            if encoded_audio && per_stream_audio {
                let track = encoded_audio::build_pid_track(instance_id, i)?;
                pid_targets.push((format!("audio_out_{}", i), track.decoded));
                encoded_targets.push(track.encoded);
                elements.extend(track.elements);
                internal_links.extend(track.internal_links);
                continue;
            }
            // In arrival order both outputs of a track hang off one tee, which
            // takes the demuxer's audio pad as an output does in passthrough.
            if encoded_audio {
                let track = encoded_audio::build_track(instance_id, i)?;
                audio_slots.push(&track.tee);
                elements.extend(track.elements);
                internal_links.extend(track.internal_links);
                continue;
            }

            let identity = gst::ElementFactory::make("identity")
                .name(&element_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("audio identity {}: {}", i, e))
                })?;

            if !map_audio_by_pid {
                audio_slots.push(&identity);
            } else if decode {
                // PID-ordered outputs are fed by a tee per stream, so each
                // output has its own fixed convert chain.
                let (head, chain) = audio_convert_chain(instance_id, i)?;
                internal_links.push((
                    ElementPadRef::pad(&chain[1].0, "src"),
                    ElementPadRef::pad(&element_id, "sink"),
                ));
                internal_links.push((
                    ElementPadRef::pad(&chain[0].0, "src"),
                    ElementPadRef::pad(&chain[1].0, "sink"),
                ));
                pid_targets.push((format!("audio_out_{}", i), head));
                elements.extend(chain);
            } else {
                let sink = identity.static_pad("sink").ok_or_else(|| {
                    BlockBuildError::ElementCreation(format!("audio identity {}: no sink pad", i))
                })?;
                pid_targets.push((format!("audio_out_{}", i), sink));
            }
            elements.push((element_id, identity));
        }
        let pid_audio = per_stream_audio.then(|| {
            let mut outputs = PidOrderedAudio::new(instance_id, pid_targets)
                .with_encoded_targets(encoded_targets);
            if always_aac {
                outputs = outputs.with_aac_outputs(map_audio_by_pid);
            }
            Arc::new(Mutex::new(outputs))
        });

        // Setup dynamic pad linking
        // Both decodebin and tsdemux emit pad-added signals for their output pads.
        // - decode mode (decodebin): outputs raw pads, we insert videoconvert/audioconvert
        //   to bridge any format differences with downstream elements.
        // - passthrough mode (tsdemux): outputs encoded elementary streams, linked directly.
        let instance_id_clone = instance_id.to_string();
        let mode_label = if decode { "decode" } else { "passthrough" };
        let mode_label_owned = mode_label.to_string();

        let video_slots = Arc::new(Mutex::new(video_slots));
        let audio_slots = Arc::new(Mutex::new(audio_slots));
        let removed_video_slots = video_slots.clone();
        let removed_audio_slots = audio_slots.clone();
        let added_pid_audio = pid_audio.clone();
        demux_element.connect_pad_added(move |element, pad| {
            let caps = pad.current_caps().or_else(|| {
                let query_caps = pad.query_caps(None);
                if !query_caps.is_any() && !query_caps.is_empty() {
                    Some(query_caps)
                } else {
                    None
                }
            });

            let caps_name = caps
                .as_ref()
                .and_then(|c| c.structure(0))
                .map(|s| s.name().to_string());

            let pad_name = pad.name().to_string();

            let is_video = caps_name
                .as_ref()
                .map(|n| n.starts_with("video/"))
                .unwrap_or(false);
            let is_audio = caps_name
                .as_ref()
                .map(|n| n.starts_with("audio/"))
                .unwrap_or(false);

            debug!(
                "MPEGTSSRT Input {} ({}): pad added: {} (caps: {})",
                instance_id_clone,
                mode_label_owned,
                pad_name,
                caps_name.as_deref().unwrap_or("unknown")
            );

            if is_audio {
                if let Some(pid_audio) = &added_pid_audio {
                    pid_audio
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pad_added(element, pad);
                    return;
                }
            }

            let (slots, first_link, media) = match (is_video, is_audio, decode) {
                (true, _, true) => (&video_slots, link_decoded_video as FirstLink, "video"),
                (true, _, false) => (&video_slots, link_passthrough as FirstLink, "video"),
                (_, true, true) if !encoded_audio => {
                    (&audio_slots, link_decoded_audio as FirstLink, "audio")
                }
                (_, true, _) => (&audio_slots, link_passthrough as FirstLink, "audio"),
                _ => {
                    debug!(
                        "MPEGTSSRT Input {}: Ignoring pad {} with caps {}",
                        instance_id_clone,
                        pad_name,
                        caps_name.as_deref().unwrap_or("unknown")
                    );
                    return;
                }
            };

            link_to_output(slots, element, pad, first_link, media, &instance_id_clone);
        });

        // A removed pad is already unlinked, so the output it fed is free.
        // Its caps may be gone, so both media are checked.
        let instance_id_clone = instance_id.to_string();
        let removed_pid_audio = pid_audio.clone();
        demux_element.connect_pad_removed(move |element, pad| {
            if let Some(pid_audio) = &removed_pid_audio {
                pid_audio
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pad_removed(element, pad);
            }
            release_output(
                &removed_video_slots,
                element,
                pad,
                "video",
                &instance_id_clone,
            );
            release_output(
                &removed_audio_slots,
                element,
                pad,
                "audio",
                &instance_id_clone,
            );
        });

        // The demuxer has added every pad of a stream list: rank the audio
        // pads by PID.
        if let Some(pid_audio) = pid_audio {
            demux_element.connect_no_more_pads(move |element| {
                let message = pid_audio
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .no_more_pads(element);
                if let Some(message) = message {
                    let _ = element.post_message(message);
                }
            });
        }

        // Internal link: srtsrc -> decodebin/tsdemux
        internal_links.push((
            ElementPadRef::pad(&src_id, "src"),
            ElementPadRef::pad(&demux_id, "sink"),
        ));

        info!(
            "Created MPEG-TS/SRT Input block ({}) with {} video output(s) and {} audio output(s){}",
            mode_label,
            num_video_tracks,
            num_audio_tracks,
            if map_audio_by_pid {
                ", audio outputs in PID order"
            } else {
                ""
            }
        );

        // Forward the audio map as an event. Without `map_audio_by_pid` the
        // demuxer posts no such message, so no handler is connected.
        let bus_message_handler = if map_audio_by_pid {
            let handler_instance_id = instance_id.to_string();
            Some(Box::new(
                move |bus: &gst::Bus, flow_id: FlowId, events: EventBroadcaster| {
                    audio_by_pid::connect_audio_map_handler(
                        bus,
                        flow_id,
                        events,
                        handler_instance_id,
                    )
                },
            ) as crate::blocks::BusMessageConnectFn)
        } else {
            None
        };

        Ok(BlockBuildResult {
            elements,
            internal_links,
            bus_message_handler,
            pad_properties: HashMap::new(),
        })
    }
}

/// Give every new SRT caller a fresh decodebin (decode mode).
///
/// decodebin keeps one stream group per caller and switches to the next group
/// only once the old one has drained. When a caller drops before any frame got
/// through (for example a sender cut a few seconds after connecting), a parser
/// ends with "No valid frames found before end of stream", decodebin warns
/// "all streams without buffers", and the next caller's group is built but
/// never exposed: its elements stay in PAUSED and the input outputs nothing
/// until the flow is restarted (reproduced by cutting a live sender for 8 s a
/// few times in a row). Starting each caller on an empty decodebin
/// means no group switch is ever needed.
///
/// `srtsrc` signals `caller-added` for a new caller; the reset is done on the
/// streaming thread at that caller's first buffer, before the buffer reaches
/// the decodebin: unlink, decodebin to NULL and back to the parent's state,
/// relink (so the sticky events are sent again). Removing the decodebin's pads
/// frees the outputs they fed (see [`release_output`]); the new pads take them
/// again as on any reconnect, and the new tsdemux is retimed by the
/// `deep-element-added` handler. The first caller is skipped: the decodebin is
/// still idle then (see [`activate_decodebin_on_first_data`]).
fn fresh_decodebin_per_caller(srtsrc: &gst::Element, decodebin: &gst::Element, instance_id: &str) {
    let Some(src_pad) = srtsrc.static_pad("src") else {
        return;
    };
    let new_caller = Arc::new(AtomicBool::new(false));
    {
        let new_caller = new_caller.clone();
        srtsrc.connect("caller-added", false, move |_| {
            new_caller.store(true, Ordering::SeqCst);
            None
        });
    }
    let decodebin_weak = decodebin.downgrade();
    let instance_id = instance_id.to_string();
    // A BUFFER probe: per buffer it only reads one atomic. The reset below runs
    // once per new caller.
    src_pad.add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST, move |pad, _| {
        if !new_caller.load(Ordering::Relaxed) || !new_caller.swap(false, Ordering::SeqCst) {
            return gst::PadProbeReturn::Ok;
        }
        let Some(decodebin) = decodebin_weak.upgrade() else {
            return gst::PadProbeReturn::Remove;
        };
        if decodebin.is_locked_state() {
            return gst::PadProbeReturn::Ok; // first caller: decodebin not started yet
        }
        let Some(sink_pad) = decodebin.static_pad("sink") else {
            return gst::PadProbeReturn::Ok;
        };
        let _ = pad.unlink(&sink_pad);
        let state = decodebin
            .set_state(gst::State::Null)
            .map_err(|e| e.to_string())
            .and_then(|_| decodebin.sync_state_with_parent().map_err(|e| e.to_string()));
        let link = pad.link(&sink_pad);
        match (state, link) {
            (Ok(()), Ok(_)) => info!(
                "MPEGTSSRT Input {}: new SRT caller, started it on a fresh decodebin",
                instance_id
            ),
            (st, l) => error!(
                "MPEGTSSRT Input {}: fresh decodebin for new caller failed (state: {:?}, link: {:?})",
                instance_id, st, l
            ),
        }
        gst::PadProbeReturn::Ok
    });
}

/// The outputs of one medium, in the order of their `identity` elements.
#[derive(Default)]
struct OutputSlots {
    slots: Vec<OutputSlot>,
    /// Pads that arrived while every output was fed, oldest first. Each takes
    /// the first output a removed pad leaves.
    parked: Vec<ParkedPad>,
}

/// One output: the `identity` it ends in, and the pad a demuxer pad links into.
///
/// Only weak references: the slots live in the demuxer's pad closures, which
/// the demuxer owns.
struct OutputSlot {
    identity: gst::glib::WeakRef<gst::Element>,
    /// Where a demuxer pad links: the identity's sink pad in passthrough, the
    /// head of the convert chain in decode mode. `None` until the first link
    /// builds it. Its peer is the pad currently feeding this output.
    target: Option<gst::glib::WeakRef<gst::Pad>>,
}

/// A demuxer pad waiting for an output.
struct ParkedPad {
    pad: gst::glib::WeakRef<gst::Pad>,
    first_link: FirstLink,
}

impl OutputSlots {
    fn push(&mut self, identity: &gst::Element) {
        self.slots.push(OutputSlot {
            identity: identity.downgrade(),
            target: None,
        });
    }
}

impl OutputSlot {
    fn target(&self) -> Option<gst::Pad> {
        self.target.as_ref().and_then(|t| t.upgrade())
    }
}

/// Builds the first link from a demuxer pad into an output `identity`.
type FirstLink = fn(&gst::Element, &gst::Pad, &gst::Element, &str) -> Result<(), String>;

/// Link a new demuxer pad to one of a medium's outputs, or park it until one
/// is free.
///
/// The first pads of a medium take its outputs in order, and further pads
/// wait: with one audio output and two audio streams, the first stream plays.
///
/// A demuxer replaces its pad when a reconnecting caller's stream moves a PID
/// or changes codec, and the two demuxers do it in opposite orders:
/// - `decodebin` removes the old pad first, which unlinks it, so the output is
///   free again. The new pad links into the chain the old one fed, which is
///   still linked to the identity.
/// - `tsdemux` adds the new pad first. It is parked, and takes the output when
///   the old pad is removed (see [`release_output`]).
fn link_to_output(
    slots: &Mutex<OutputSlots>,
    element: &gst::Element,
    pad: &gst::Pad,
    first_link: FirstLink,
    media: &str,
    instance_id: &str,
) {
    let mut state = slots.lock().unwrap_or_else(|e| e.into_inner());
    if link_free_output(&mut state, element, pad, first_link, media, instance_id) {
        return;
    }
    state.parked.push(ParkedPad {
        pad: pad.downgrade(),
        first_link,
    });
    info!(
        "MPEGTSSRT Input {}: Every {} output is fed, pad {} waits for one to free up",
        instance_id,
        media,
        pad.name()
    );
}

/// After the demuxer removed a pad: forget it if it was parked, and give any
/// output it fed to the pad parked longest.
fn release_output(
    slots: &Mutex<OutputSlots>,
    element: &gst::Element,
    removed: &gst::Pad,
    media: &str,
    instance_id: &str,
) {
    let mut state = slots.lock().unwrap_or_else(|e| e.into_inner());
    state
        .parked
        .retain(|parked| parked.pad.upgrade().is_some_and(|p| &p != removed));

    while let Some(parked) = state.parked.first() {
        let first_link = parked.first_link;
        let Some(pad) = parked.pad.upgrade() else {
            state.parked.remove(0);
            continue;
        };
        if !link_free_output(&mut state, element, &pad, first_link, media, instance_id) {
            break;
        }
        state.parked.remove(0);
    }
}

/// Link `pad` to the first output nothing feeds: never linked, or its feeder
/// was removed. Returns `false` if every output is fed.
fn link_free_output(
    state: &mut OutputSlots,
    element: &gst::Element,
    pad: &gst::Pad,
    first_link: FirstLink,
    media: &str,
    instance_id: &str,
) -> bool {
    for slot in state.slots.iter_mut() {
        let Some(identity) = slot.identity.upgrade() else {
            continue;
        };
        let result = match slot.target() {
            Some(target) if target.peer().is_some() => continue,
            Some(target) => pad
                .link(&target)
                .map(|_| ())
                .map_err(|e| format!("{:?}", e)),
            None => first_link(element, pad, &identity, instance_id),
        };
        if let Err(e) = result {
            error!(
                "MPEGTSSRT Input {}: Failed to link {} pad {}: {}",
                instance_id,
                media,
                pad.name(),
                e
            );
            continue;
        }
        slot.target = pad.peer().map(|p| p.downgrade());
        info!(
            "MPEGTSSRT Input {}: Linked {} pad {} -> {}",
            instance_id,
            media,
            pad.name(),
            identity.name()
        );
        return true;
    }
    false
}

/// tsdemux pad -> identity, no conversion.
fn link_passthrough(
    _element: &gst::Element,
    src_pad: &gst::Pad,
    identity: &gst::Element,
    _instance_id: &str,
) -> Result<(), String> {
    let sink_pad = identity
        .static_pad("sink")
        .ok_or("identity has no sink pad")?;
    src_pad
        .link(&sink_pad)
        .map(|_| ())
        .map_err(|e| format!("{:?}", e))
}

/// Keep an SRT input with no peer from holding the pipeline out of PLAYING.
///
/// A `decodebin` cannot complete READY->PAUSED until data arrives and it can
/// typefind, and a pipeline with any child still ASYNC never completes its own
/// transition. A listener whose caller has not connected (or a caller whose
/// listener is not up) delivers no data.
/// - Locked state keeps the decodebin out of the pipeline's state changes
///   until `activate_decodebin_on_first_data` brings it in.
/// - `async-handling` makes the decodebin absorb its own ASYNC once unlocked,
///   so activating it in a running pipeline cannot pull that pipeline back
///   out of PLAYING while it typefinds.
fn prepare_idle_decodebin(decodebin: &gst::Element) {
    decodebin.set_property("async-handling", true);
    decodebin.set_locked_state(true);
}

/// Unlock the decodebin when `srtsrc` is about to push its first data.
///
/// `srtsrc` pushes STREAM_START as soon as its streaming task starts, peer or
/// no peer, and nothing else until it has read data. Every later event (the
/// SEGMENT, or a STREAM_START retried ahead of it) precedes the first buffer,
/// so the decodebin is activated from the streaming thread before any buffer
/// can reach its stopped decoder. Activation happens once; after that the
/// decodebin stays in the pipeline across caller disconnects and reconnects.
fn activate_decodebin_on_first_data(
    srtsrc: &gst::Element,
    decodebin: &gst::Element,
    instance_id: &str,
) {
    let Some(src_pad) = srtsrc.static_pad("src") else {
        warn!(
            "MPEGTSSRT Input {}: srtsrc has no src pad; decodebin left unlocked",
            instance_id
        );
        decodebin.set_locked_state(false);
        return;
    };

    activate_decodebin_on_event(&src_pad, decodebin, instance_id, true);
}

/// Unlock `decodebin` at the first downstream event on `pad`, or at the second
/// stream-start if `skip_first_stream_start` and the first event is one.
fn activate_decodebin_on_event(
    pad: &gst::Pad,
    decodebin: &gst::Element,
    instance_id: &str,
    skip_first_stream_start: bool,
) {
    let decodebin_weak = decodebin.downgrade();
    let instance_id = instance_id.to_string();
    let startup_stream_start_seen = AtomicBool::new(false);
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
        let is_stream_start = matches!(info.data, Some(gst::PadProbeData::Event(ref e)) if e.type_() == gst::EventType::StreamStart);
        if skip_first_stream_start
            && is_stream_start
            && !startup_stream_start_seen.swap(true, Ordering::SeqCst)
        {
            return gst::PadProbeReturn::Ok;
        }

        let Some(decodebin) = decodebin_weak.upgrade() else {
            return gst::PadProbeReturn::Remove;
        };
        decodebin.set_locked_state(false);
        match decodebin.sync_state_with_parent() {
            Ok(()) => info!(
                "MPEGTSSRT Input {}: SRT data arriving, activated decodebin",
                instance_id
            ),
            Err(e) => error!(
                "MPEGTSSRT Input {}: failed to sync decodebin with pipeline state: {}",
                instance_id, e
            ),
        }
        gst::PadProbeReturn::Remove
    });
}

/// decodebin (raw) pad -> [deinterlace] -> identity
///
/// The GL-based vision mixer rejects interlaced frames at `glupload`, so
/// interlaced broadcast feeds (e.g. 1080i50) are deinterlaced here. A
/// progressive stream skips `deinterlace`, so a GPU decoder's frames stay in
/// GPU memory. See [`super::decode_chain::link_raw_video`].
fn link_decoded_video(
    element: &gst::Element,
    src_pad: &gst::Pad,
    identity: &gst::Element,
    instance_id: &str,
) -> Result<(), String> {
    let bin = element
        .parent()
        .and_then(|p| p.downcast::<gst::Bin>().ok())
        .ok_or("parent is not a Bin")?;

    super::decode_chain::link_raw_video(&bin, src_pad, identity, instance_id, &src_pad.name())
}

/// Dynamically insert audioconvert + audioresample between a decoded audio pad and an identity element.
/// decodebin pad -> audioconvert -> audioresample -> identity
fn link_decoded_audio(
    element: &gst::Element,
    src_pad: &gst::Pad,
    identity: &gst::Element,
    instance_id: &str,
) -> Result<(), String> {
    let bin = element
        .parent()
        .and_then(|p| p.downcast::<gst::Bin>().ok())
        .ok_or("parent is not a Bin")?;

    let convert_name = format!("{}:audioconvert_{}", instance_id, src_pad.name());
    let resample_name = format!("{}:audioresample_{}", instance_id, src_pad.name());

    let audioconvert = gst::ElementFactory::make("audioconvert")
        .name(&convert_name)
        .build()
        .map_err(|e| format!("audioconvert: {}", e))?;
    let audioresample = gst::ElementFactory::make("audioresample")
        .name(&resample_name)
        .build()
        .map_err(|e| format!("audioresample: {}", e))?;

    // Add to bin, link internal chain, sync state, then connect source pad LAST
    // to avoid data flowing before the chain is fully connected.
    bin.add_many([&audioconvert, &audioresample])
        .map_err(|e| format!("add audio converters: {}", e))?;

    let convert_sink = audioconvert
        .static_pad("sink")
        .ok_or("audioconvert has no sink pad")?;
    let resample_src = audioresample
        .static_pad("src")
        .ok_or("audioresample has no src pad")?;
    let identity_sink = identity
        .static_pad("sink")
        .ok_or("identity has no sink pad")?;

    // Link downstream chain first: audioconvert -> audioresample -> identity
    audioconvert
        .link(&audioresample)
        .map_err(|e| format!("link audioconvert -> audioresample: {}", e))?;
    resample_src
        .link(&identity_sink)
        .map_err(|e| format!("link audioresample -> identity: {:?}", e))?;

    audioconvert
        .sync_state_with_parent()
        .map_err(|e| format!("sync audioconvert: {}", e))?;
    audioresample
        .sync_state_with_parent()
        .map_err(|e| format!("sync audioresample: {}", e))?;

    // Link source pad last to start data flow only when chain is ready
    src_pad
        .link(&convert_sink)
        .map_err(|e| format!("link pad -> audioconvert: {:?}", e))?;

    debug!(
        "MPEGTSSRT Input {}: Inserted audioconvert + audioresample for pad {}",
        instance_id,
        src_pad.name()
    );
    Ok(())
}

/// `audioconvert -> audioresample` for PID-ordered output `index` in decode
/// mode. Returns the chain's sink pad and its elements, convert first.
fn audio_convert_chain(
    instance_id: &str,
    index: usize,
) -> Result<(gst::Pad, Vec<(String, gst::Element)>), BlockBuildError> {
    let convert_id = format!("{}:audioconvert_out_{}", instance_id, index);
    let resample_id = format!("{}:audioresample_out_{}", instance_id, index);
    let audioconvert = gst::ElementFactory::make("audioconvert")
        .name(&convert_id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("audioconvert: {}", e)))?;
    let audioresample = gst::ElementFactory::make("audioresample")
        .name(&resample_id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("audioresample: {}", e)))?;
    let head = audioconvert.static_pad("sink").ok_or_else(|| {
        BlockBuildError::ElementCreation("audioconvert has no sink pad".to_string())
    })?;
    Ok((
        head,
        vec![(convert_id, audioconvert), (resample_id, audioresample)],
    ))
}

/// Get metadata for MPEG-TS/SRT input blocks (for UI/API).
pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![mpegtssrt_input_definition()]
}

/// Get MPEG-TS/SRT Input block definition (metadata only).
fn mpegtssrt_input_definition() -> BlockDefinition {
    BlockDefinition {
        id: BLOCK_DEFINITION_ID.to_string(),
        name: "MPEG-TS/SRT Input".to_string(),
        description: "Receives an SRT stream carrying MPEG Transport Stream and demuxes it into separate video and audio outputs. Supports decode (default) and passthrough modes.".to_string(),
        category: "Inputs".to_string(),
        exposed_properties: vec![
            ExposedProperty {
                name: "num_video_tracks".to_string(),
                label: "Number of Video Tracks".to_string(),
                description: "Number of video output tracks".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(1)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "num_video_tracks".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "num_audio_tracks".to_string(),
                label: "Number of Audio Tracks".to_string(),
                description: "Number of audio output tracks".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(1)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "num_audio_tracks".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: encoded_audio::PROPERTY.to_string(),
                label: "Encoded Audio Outputs".to_string(),
                description: "Also give out each audio track as it arrived, on audio_enc_out_k beside the decoded audio_out_k, so a consumer that takes encoded sound need not encode it again. Ignored with Decode off, where audio_out_k is already encoded.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(
                    DEFAULT_MPEGTSSRT_ENCODED_AUDIO_OUTPUTS,
                )),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: encoded_audio::PROPERTY.to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: Some(PropertyCondition {
                    property: "decode".to_string(),
                    one_of: vec![PropertyValue::Bool(true)],
                }),
            },
            ExposedProperty {
                name: encoded_audio::CODEC_PROPERTY.to_string(),
                label: "Encoded Audio Codec".to_string(),
                description: "What audio_enc_out_k carries, so it is used only with Encoded Audio Outputs on. As arrived: the stream as it came in. AAC: always AAC-LC 48 kHz; a stream that already is one passes unchanged, any other is encoded from the decoded sound at 128 kbit/s. Known limitation: HE-AAC with a 48 kHz core (96 kHz output) reads as AAC-LC 48 kHz and passes unchanged.".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue {
                            value: DEFAULT_MPEGTSSRT_ENCODED_AUDIO_CODEC.to_string(),
                            label: Some("As arrived".to_string()),
                            visible_when: None,
                        },
                        EnumValue {
                            value: "aac".to_string(),
                            label: Some("AAC-LC 48 kHz".to_string()),
                            visible_when: None,
                        },
                    ],
                },
                default_value: Some(PropertyValue::String(
                    DEFAULT_MPEGTSSRT_ENCODED_AUDIO_CODEC.to_string(),
                )),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: encoded_audio::CODEC_PROPERTY.to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                // Conditions are flat: `encoded_audio_outputs` has its own,
                // so this one cannot depend on it.
                visible_when: Some(PropertyCondition {
                    property: "decode".to_string(),
                    one_of: vec![PropertyValue::Bool(true)],
                }),
            },
            ExposedProperty {
                name: "map_audio_by_pid".to_string(),
                label: "Map Audio by PID".to_string(),
                description: "Feed audio_out_k from the k-th audio stream in ascending PID order, in both modes and across reconnects. An output with no stream of its own carries the first audio stream. Off (default): the first audio streams to arrive take the outputs in order.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_MPEGTSSRT_MAP_AUDIO_BY_PID)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "map_audio_by_pid".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "srt_uri".to_string(),
                label: "SRT URI".to_string(),
                description: "SRT URI, e.g. 'srt://:4000?mode=listener', 'srt://192.0.2.1:4000?mode=caller', or 'srt+relay://<id>' to receive via the SRT relay".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String(
                    DEFAULT_SRT_INPUT_URI.to_string(),
                )),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "srt_uri".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "latency".to_string(),
                label: "SRT Latency (ms)".to_string(),
                description: "SRT latency in milliseconds".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(DEFAULT_SRT_LATENCY_MS as i64)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "latency".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "wait_for_connection".to_string(),
                label: "Wait For Connection".to_string(),
                description: "Block the stream until a peer connects (default: false). Same default across all SRT input/output blocks.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_SRT_WAIT_FOR_CONNECTION)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "wait_for_connection".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "auto_reconnect".to_string(),
                label: "Auto Reconnect".to_string(),
                description: "Automatically reconnect when connection fails (default: true). Same default across all SRT input/output blocks.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_SRT_AUTO_RECONNECT)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "auto_reconnect".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "keep_listening".to_string(),
                label: "Keep Listening".to_string(),
                description: "Keep SRT source alive after peer disconnect so reconnects don't require a flow restart (default: true). Same default across all SRT input/output blocks (where applicable).".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_SRT_KEEP_LISTENING)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "keep_listening".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "decode".to_string(),
                label: "Decode".to_string(),
                description: "Decode video/audio streams (true) or pass through encoded elementary streams (false)".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(true)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "decode".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },            ExposedProperty {
                name: "tsdemux_latency".to_string(),
                label: "TS Demux Latency (ms)".to_string(),
                description: "MPEG-TS demuxer latency in milliseconds. GStreamer defaults to 700ms for PCR synchronization; lower values reduce end-to-end latency in live pipelines.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(DEFAULT_TSDEMUX_LATENCY_MS as i64)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "tsdemux_latency".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "ignore_pcr".to_string(),
                label: "Ignore PCR".to_string(),
                description: "Ignore PCR (Program Clock Reference) timestamps in the MPEG-TS stream. Recommended: many senders get PCR wrong. With Retime From Arrival the timestamps then follow when the data arrives.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(true)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "ignore_pcr".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "arrival_retiming".to_string(),
                label: "Retime From Arrival".to_string(),
                description: "With Ignore PCR, time the stream from when its data arrives. Off: tsdemux anchors once on the first packet and keeps that error for the whole connection.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_TS_ARRIVAL_RETIMING)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "arrival_retiming".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "arrival_margin_ms".to_string(),
                label: "Arrival Margin (ms)".to_string(),
                description: "With Retime From Arrival: jitter margin in ms kept inside the SRT latency. Late data moves the timing forward.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(DEFAULT_TS_ARRIVAL_MARGIN_MS)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "arrival_margin_ms".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
        ],
        external_pads: ExternalPads {
            inputs: vec![],
            outputs: vec![
                ExternalPad {
                    label: Some("V0".to_string()),
                    name: "video_out".to_string(),
                    media_type: MediaType::Video,
                    internal_element_id: "video_output".to_string(),
                    internal_pad_name: "src".to_string(),
                },
                ExternalPad {
                    label: Some("A0".to_string()),
                    name: "audio_out_0".to_string(),
                    media_type: MediaType::Audio,
                    internal_element_id: "audio_output_0".to_string(),
                    internal_pad_name: "src".to_string(),
                },
            ],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: Some("📡".to_string()),
            width: Some(2.5),
            height: Some(2.0),
            ..Default::default()
        }),
    }
}
