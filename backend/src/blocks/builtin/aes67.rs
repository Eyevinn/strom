//! AES67 audio-over-IP block builders.

use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::str::FromStr;
use strom_types::{block::*, element::ElementPadRef, EnumValue, PropertyValue, *};
use tracing::{debug, error, info, warn};

// AES67 Input defaults
const AES67_INPUT_DEFAULT_DECODE: bool = true;
const AES67_INPUT_DEFAULT_LATENCY_MS: i64 = 20;
const AES67_INPUT_DEFAULT_TIMEOUT_MS: i64 = 0;
const AES67_INPUT_DEFAULT_BUFFER_DURATION_MS: i64 =
    strom_types::block::DEFAULT_AES67_INPUT_BUFFER_DURATION_MS;

// AES67 Output defaults
const AES67_OUTPUT_DEFAULT_TTL: i64 = 32;
const AES67_OUTPUT_DEFAULT_QOS_DSCP: &str = "0x2E"; // DSCP EF (Expedited Forwarding) per AES67 standard
const AES67_OUTPUT_DEFAULT_PAYLOAD_TYPE: i64 =
    strom_types::block::DEFAULT_AES67_OUTPUT_PAYLOAD_TYPE;

/// Parse DSCP value from string (hex like "0x2E" or "disabled")
/// Returns the integer value for udpsink qos-dscp property
fn parse_dscp_value(s: &str) -> i32 {
    match s.trim() {
        "disabled" => -1,
        s if s.starts_with("0x") || s.starts_with("0X") => {
            i32::from_str_radix(&s[2..], 16).unwrap_or(-1)
        }
        s => s.parse().unwrap_or(-1),
    }
}

/// Get DSCP enum values for the block property dropdown
fn dscp_enum_values() -> Vec<EnumValue> {
    vec![
        EnumValue {
            value: "0x2E".to_string(),
            label: Some("EF (0x2E) - Expedited Forwarding".to_string()),
            visible_when: None,
        },
        EnumValue {
            value: "0x22".to_string(),
            label: Some("AF41 (0x22) - Multimedia Streaming".to_string()),
            visible_when: None,
        },
        EnumValue {
            value: "0x1A".to_string(),
            label: Some("AF31 (0x1A) - Multimedia Conferencing".to_string()),
            visible_when: None,
        },
        EnumValue {
            value: "0x00".to_string(),
            label: Some("Best Effort (0x00)".to_string()),
            visible_when: None,
        },
        EnumValue {
            value: "disabled".to_string(),
            label: Some("Disabled".to_string()),
            visible_when: None,
        },
    ]
}

/// AES67 Input block builder.
pub struct AES67InputBuilder;

impl BlockBuilder for AES67InputBuilder {
    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        _ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        debug!("Building AES67 Input block instance: {}", instance_id);

        // Get SDP property
        let sdp_content = properties
            .get("SDP")
            .and_then(|v| {
                if let PropertyValue::String(s) = v {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .ok_or_else(|| BlockBuildError::InvalidProperty("SDP property required".to_string()))?;

        // Get decode property
        let decode = properties
            .get("decode")
            .and_then(|v| match v {
                PropertyValue::Bool(b) => Some(*b),
                PropertyValue::String(s) => s.parse::<bool>().ok(),
                _ => None,
            })
            .unwrap_or(AES67_INPUT_DEFAULT_DECODE);

        // Get latency_ms property
        let latency_ms = properties
            .get("latency_ms")
            .and_then(|v| match v {
                PropertyValue::Int(i) => Some(*i as u32),
                PropertyValue::String(s) => s.parse::<u32>().ok(),
                _ => None,
            })
            .unwrap_or(AES67_INPUT_DEFAULT_LATENCY_MS as u32);

        // Get timeout_ms property (0 = disabled/indefinite)
        let timeout_ms = properties
            .get("timeout_ms")
            .and_then(|v| match v {
                PropertyValue::Int(i) => Some(*i as u64),
                PropertyValue::String(s) => s.parse::<u64>().ok(),
                _ => None,
            })
            .unwrap_or(AES67_INPUT_DEFAULT_TIMEOUT_MS as u64);

        // Get interface property
        let interface = properties.get("interface").and_then(|v| {
            if let PropertyValue::String(s) = v {
                if s.is_empty() {
                    None
                } else {
                    Some(s.clone())
                }
            } else {
                None
            }
        });

        // Get buffer_duration_ms property (for audiobuffersplit, 0 = disabled)
        let buffer_duration_ms = properties
            .get("buffer_duration_ms")
            .and_then(|v| match v {
                PropertyValue::Int(i) => Some(*i),
                PropertyValue::String(s) => s.parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or(AES67_INPUT_DEFAULT_BUFFER_DURATION_MS);

        debug!(
            "AES67 Input [{}]: decode={}, latency_ms={}, timeout_ms={}, buffer_duration_ms={}, interface={:?}",
            instance_id, decode, latency_ms, timeout_ms, buffer_duration_ms, interface
        );

        // Write SDP to temp file
        let sdp_file_path = write_temp_file(sdp_content)?;

        // Create elements with namespaced IDs
        let filesrc_id = format!("{}:filesrc", instance_id);
        let sdpdemux_id = format!("{}:sdpdemux", instance_id);

        let filesrc = gst::ElementFactory::make("filesrc")
            .name(&filesrc_id)
            .property("location", &sdp_file_path)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("filesrc: {}", e)))?;

        let sdpdemux = gst::ElementFactory::make("sdpdemux")
            .name(&sdpdemux_id)
            .property("latency", latency_ms) // Jitterbuffer latency in ms
            .property("timeout", timeout_ms * 1000) // Convert ms to microseconds (0 = disabled)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("sdpdemux: {}", e)))?;

        // Keep RTP sources even if inactive (GStreamer 1.24+)
        if sdpdemux.has_property("timeout-inactive-rtp-sources") {
            sdpdemux.set_property("timeout-inactive-rtp-sources", false);
        }

        // Disable RTCP for AES67 input (GStreamer 1.24+)
        if sdpdemux.has_property("rtcp-mode") {
            sdpdemux.set_property_from_str("rtcp-mode", "inactivate");
        }

        // Set up pad-added handler on sdpdemux to log new streams
        let sdpdemux_id_for_pad_handler = sdpdemux_id.clone();
        sdpdemux.connect_pad_added(move |element, new_pad| {
            let pad_name = new_pad.name();
            info!(
                "AES67 Input [{}]: New pad added: {}",
                sdpdemux_id_for_pad_handler, pad_name
            );

            // Log element state for debugging
            let (_, current_state, _) = element.state(gst::ClockTime::ZERO);
            info!(
                "AES67 Input [{}]: Element state when pad added: {:?}",
                sdpdemux_id_for_pad_handler, current_state
            );

            // Check if pad is already linked
            if new_pad.is_linked() {
                info!(
                    "AES67 Input [{}]: Pad {} is already linked",
                    sdpdemux_id_for_pad_handler, pad_name
                );
            } else {
                warn!(
                    "AES67 Input [{}]: Pad {} is NOT linked - downstream needs to handle this!",
                    sdpdemux_id_for_pad_handler, pad_name
                );
            }
        });

        // sdpdemux is a GstBin - we can listen for element-added to find internal rtpbin
        // and attach handlers for SSRC changes, and set multicast interface on udpsrc
        let sdpdemux_id_for_element_handler = sdpdemux_id.clone();
        let interface_for_handler = interface.clone();
        let sdpdemux_bin = sdpdemux
            .clone()
            .dynamic_cast::<gst::Bin>()
            .expect("sdpdemux should be a Bin");

        sdpdemux_bin.connect_element_added(move |bin, element| {
            let element_name = element.name();
            let factory_name = element
                .factory()
                .map(|f| f.name().to_string())
                .unwrap_or_else(|| "unknown".to_string());

            info!(
                "AES67 Input [{}]: Internal element added: {} (type: {})",
                sdpdemux_id_for_element_handler, element_name, factory_name
            );

            // Set multicast interface on udpsrc elements
            if factory_name == "udpsrc" {
                if let Some(ref iface) = interface_for_handler {
                    info!(
                        "AES67 Input [{}]: Setting multicast interface '{}' on {}",
                        sdpdemux_id_for_element_handler, iface, element_name
                    );
                    element.set_property("multicast-iface", iface);
                }
            }

            // Workaround for GStreamer rtpjitterbuffer packet_spacing bug:
            // see comment in whep.rs build_whepsrc iterate_recurse for details.
            if factory_name == "rtpbin" && element.has_property("drop-on-latency") {
                element.set_property("drop-on-latency", true);
                info!(
                    "AES67 Input [{}]: Set drop-on-latency=true on {}",
                    sdpdemux_id_for_element_handler, element_name
                );
            }

            // Look for rtpbin to attach SSRC change handlers
            if factory_name == "rtpbin" {
                info!(
                    "AES67 Input [{}]: Found rtpbin '{}', attaching SSRC handlers",
                    sdpdemux_id_for_element_handler, element_name
                );

                let sdpdemux_id_for_rtpbin = sdpdemux_id_for_element_handler.clone();
                let bin_weak = bin.downgrade();

                // Handle new pads from rtpbin (new SSRCs)
                element.connect_pad_added(move |_rtpbin, new_pad| {
                    let pad_name = new_pad.name();
                    info!(
                        "AES67 Input [{}]: rtpbin pad added: {}",
                        sdpdemux_id_for_rtpbin, pad_name
                    );

                    // rtpbin pads are named like: recv_rtp_src_<session>_<ssrc>_<pt>
                    // e.g., recv_rtp_src_0_2370698924_96
                    // Split: [recv, rtp, src, 0, 2370698924, 96] -> indices 0-5
                    if pad_name.to_string().starts_with("recv_rtp_src_") {
                        // Extract SSRC from pad name
                        let parts: Vec<&str> = pad_name.split('_').collect();
                        if parts.len() >= 6 {
                            let session = parts[3];
                            let ssrc = parts[4];
                            let pt = parts[5];
                            info!(
                                "AES67 Input [{}]: New SSRC detected: {} (session: {}, PT: {})",
                                sdpdemux_id_for_rtpbin, ssrc, session, pt
                            );
                        }

                        // Check if pad is linked
                        if new_pad.is_linked() {
                            info!(
                                "AES67 Input [{}]: rtpbin pad {} is linked",
                                sdpdemux_id_for_rtpbin, pad_name
                            );
                        } else {
                            warn!(
                                "AES67 Input [{}]: rtpbin pad {} is NOT linked - SSRC change may need handling!",
                                sdpdemux_id_for_rtpbin, pad_name
                            );

                            // Try to find the ghost pad (stream_0) and reconnect
                            // bin_weak points to sdpdemux itself (from connect_element_added)
                            if let Some(sdpdemux_bin) = bin_weak.upgrade() {
                                // sdpdemux_bin IS the sdpdemux, stream_0 is directly on it
                                // Look for stream_0 ghost pad
                                if let Some(stream_pad) = sdpdemux_bin.static_pad("stream_0") {
                                    info!(
                                        "AES67 Input [{}]: Found stream_0 pad, attempting retarget",
                                        sdpdemux_id_for_rtpbin
                                    );

                                    // Check if stream_0's internal target is linked to old SSRC
                                    if let Some(ghost_pad) =
                                        stream_pad.dynamic_cast_ref::<gst::GhostPad>()
                                    {
                                        if let Some(target) = ghost_pad.target() {
                                            info!(
                                                "AES67 Input [{}]: stream_0 current target: {}",
                                                sdpdemux_id_for_rtpbin,
                                                target.name()
                                            );
                                        }

                                        // Retarget ghost pad to new SSRC pad
                                        if ghost_pad.set_target(Some(new_pad)).is_ok() {
                                            info!(
                                                "AES67 Input [{}]: Successfully retargeted stream_0 to new SSRC pad {}",
                                                sdpdemux_id_for_rtpbin, pad_name
                                            );
                                        } else {
                                            warn!(
                                                "AES67 Input [{}]: Failed to retarget stream_0 to {}",
                                                sdpdemux_id_for_rtpbin, pad_name
                                            );
                                        }
                                    } else {
                                        warn!(
                                            "AES67 Input [{}]: stream_0 is not a GhostPad",
                                            sdpdemux_id_for_rtpbin
                                        );
                                    }
                                } else {
                                    warn!(
                                        "AES67 Input [{}]: Could not find stream_0 pad on sdpdemux",
                                        sdpdemux_id_for_rtpbin
                                    );
                                }
                            } else {
                                warn!(
                                    "AES67 Input [{}]: Could not upgrade weak reference to sdpdemux",
                                    sdpdemux_id_for_rtpbin
                                );
                            }
                        }
                    }
                });

                // Also handle pad-removed for cleanup
                let sdpdemux_id_for_removed = sdpdemux_id_for_element_handler.clone();
                element.connect_pad_removed(move |_rtpbin, removed_pad| {
                    let pad_name = removed_pad.name();
                    info!(
                        "AES67 Input [{}]: rtpbin pad removed: {}",
                        sdpdemux_id_for_removed, pad_name
                    );
                });
            }
        });

        // Build result depends on decode setting
        if decode {
            // Decode chain: decodebin -> capssetter -> audioconvert -> audioresample
            // capssetter dynamically fixes channel-mask only when needed (8ch with wrong surround layout)
            let decodebin_id = format!("{}:decodebin", instance_id);
            let capssetter_id = format!("{}:capssetter", instance_id);
            let audioconvert_id = format!("{}:audioconvert", instance_id);
            let audioresample_id = format!("{}:audioresample", instance_id);

            let decodebin = gst::ElementFactory::make("decodebin")
                .name(&decodebin_id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("decodebin: {}", e)))?;

            // Create capssetter without initial caps - we'll configure it dynamically
            // based on the actual audio format we receive
            let capssetter = gst::ElementFactory::make("capssetter")
                .name(&capssetter_id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("capssetter: {}", e)))?;

            // audiobuffersplit (gst-plugins-bad, available since GStreamer 1.12) compacts
            // 1ms AES67 buffers into larger chunks, reducing downstream wakeups and
            // context switches significantly. Falls back to identity if not available.
            let buffersplit_id = format!("{}:audiobuffersplit", instance_id);
            let audiobuffersplit = if buffer_duration_ms > 0 {
                match gst::ElementFactory::make("audiobuffersplit")
                    .name(&buffersplit_id)
                    .property(
                        "output-buffer-duration",
                        gst::Fraction::new(buffer_duration_ms as i32, 1000),
                    )
                    .build()
                {
                    Ok(elem) => {
                        info!(
                            "AES67 Input [{}]: audiobuffersplit output-buffer-duration={}ms",
                            instance_id, buffer_duration_ms
                        );
                        elem
                    }
                    Err(_) => {
                        error!(
                            "AES67 Input [{}]: audiobuffersplit not available (install gstreamer1.0-plugins-bad), \
                             falling back to identity - 1ms buffers will pass through without compaction",
                            instance_id
                        );
                        gst::ElementFactory::make("identity")
                            .name(&buffersplit_id)
                            .build()
                            .map_err(|e| {
                                BlockBuildError::ElementCreation(format!("identity: {}", e))
                            })?
                    }
                }
            } else {
                info!(
                    "AES67 Input [{}]: buffer compaction disabled (buffer_duration_ms=0)",
                    instance_id
                );
                gst::ElementFactory::make("identity")
                    .name(&buffersplit_id)
                    .build()
                    .map_err(|e| BlockBuildError::ElementCreation(format!("identity: {}", e)))?
            };

            // audiobuffersplit pushes a whole output buffer at once from the
            // jitterbuffer's streaming thread. Without a thread boundary right
            // after it, a downstream that blocks (an encoder, a syncing sink)
            // stalls the receive path, buffers go missing before the split, and
            // every gap makes it resync: audible clicks on every output.
            let split_queue = audiobuffersplit
                .factory()
                .is_some_and(|f| f.name() == "audiobuffersplit")
                .then(|| {
                    let queue_id = format!("{}:audiobuffersplit_queue", instance_id);
                    gst::ElementFactory::make("queue")
                        .name(&queue_id)
                        .build()
                        .map(|queue| (queue_id, queue))
                        .map_err(|e| BlockBuildError::ElementCreation(format!("queue: {}", e)))
                })
                .transpose()?;
            let split_out_id = split_queue
                .as_ref()
                .map_or_else(|| buffersplit_id.clone(), |(id, _)| id.clone());

            let audioconvert = gst::ElementFactory::make("audioconvert")
                .name(&audioconvert_id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("audioconvert: {}", e)))?;

            let audioresample = gst::ElementFactory::make("audioresample")
                .name(&audioresample_id)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("audioresample: {}", e)))?;

            // Set up pad-added handler on decodebin to link to capssetter
            // and dynamically configure channel-mask override if needed
            let capssetter_weak = capssetter.downgrade();
            let decodebin_id_clone = decodebin_id.clone();
            decodebin.connect_pad_added(move |_element, new_pad| {
                let pad_name = new_pad.name();
                info!(
                    "AES67 Input decodebin [{}]: New pad added: {}",
                    decodebin_id_clone, pad_name
                );

                // Only link audio pads
                if let Some(caps) = new_pad.current_caps() {
                    let structure = caps.structure(0);
                    if let Some(s) = structure {
                        let name = s.name();
                        if name.starts_with("audio/") {
                            if let Some(capssetter) = capssetter_weak.upgrade() {
                                // Check if we need to fix the channel-mask
                                // For 1-2 channels, leave channel-mask as is (mono/stereo positioning is correct)
                                // For 3+ channels, set to 0x0 (unpositioned) since RTP depayloaders often
                                // incorrectly assume surround layouts for multi-channel AES67 streams
                                let channels = s.get::<i32>("channels").unwrap_or(0);
                                let channel_mask = s
                                    .get::<gst::Bitmask>("channel-mask")
                                    .map(|m| *m)
                                    .unwrap_or(0);

                                if channels > 2 {
                                    info!(
                                        "AES67 Input decodebin [{}]: Detected {}-channel audio with channel-mask 0x{:x}, overriding to 0x0 (unpositioned)",
                                        decodebin_id_clone, channels, channel_mask
                                    );
                                    let fix_caps = gst::Caps::builder("audio/x-raw")
                                        .field("channel-mask", gst::Bitmask::new(0x0))
                                        .build();
                                    capssetter.set_property("caps", &fix_caps);
                                } else {
                                    info!(
                                        "AES67 Input decodebin [{}]: Audio has {} channels with channel-mask 0x{:x}, keeping as is",
                                        decodebin_id_clone, channels, channel_mask
                                    );
                                }

                                if let Some(sink_pad) = capssetter.static_pad("sink") {
                                    if !sink_pad.is_linked() && new_pad.link(&sink_pad).is_ok() {
                                        info!(
                                            "AES67 Input decodebin [{}]: Linked {} to capssetter",
                                            decodebin_id_clone, pad_name
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            });

            let mut elements = vec![
                (filesrc_id.clone(), filesrc),
                (sdpdemux_id.clone(), sdpdemux),
                (decodebin_id.clone(), decodebin),
                (capssetter_id.clone(), capssetter),
                (buffersplit_id.clone(), audiobuffersplit),
            ];
            let mut internal_links = vec![
                (
                    ElementPadRef::pad(&filesrc_id, "src"),
                    ElementPadRef::pad(&sdpdemux_id, "sink"),
                ),
                // sdpdemux:stream_0 -> decodebin:sink (dynamic pad - pipeline builder handles)
                (
                    ElementPadRef::pad(&sdpdemux_id, "stream_0"),
                    ElementPadRef::pad(&decodebin_id, "sink"),
                ),
                // decodebin -> capssetter is dynamic (handled by pad-added above)
                // capssetter -> audiobuffersplit [-> queue] (or identity) -> audioconvert -> audioresample
                (
                    ElementPadRef::pad(&capssetter_id, "src"),
                    ElementPadRef::pad(&buffersplit_id, "sink"),
                ),
            ];
            if let Some((queue_id, queue)) = split_queue {
                internal_links.push((
                    ElementPadRef::pad(&buffersplit_id, "src"),
                    ElementPadRef::pad(&queue_id, "sink"),
                ));
                elements.push((queue_id, queue));
            }
            elements.push((audioconvert_id.clone(), audioconvert));
            elements.push((audioresample_id.clone(), audioresample));
            internal_links.push((
                ElementPadRef::pad(&split_out_id, "src"),
                ElementPadRef::pad(&audioconvert_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&audioconvert_id, "src"),
                ElementPadRef::pad(&audioresample_id, "sink"),
            ));

            Ok(BlockBuildResult {
                elements,
                internal_links,
                bus_message_handler: None,
                pad_properties: HashMap::new(),
            })
        } else {
            // No decode - output RTP stream directly
            Ok(BlockBuildResult {
                elements: vec![
                    (filesrc_id.clone(), filesrc),
                    (sdpdemux_id.clone(), sdpdemux),
                ],
                internal_links: vec![(
                    ElementPadRef::pad(&filesrc_id, "src"),
                    ElementPadRef::pad(&sdpdemux_id, "sink"),
                )],
                bus_message_handler: None,
                pad_properties: HashMap::new(),
            })
        }
    }
}

/// Largest RTP payload an AES67 packet may carry: 1500 MTU - 20 IP - 8 UDP -
/// 12 RTP - ~20 safety margin.
const MAX_RTP_PAYLOAD_BYTES: i64 = 1440;

/// Reject a ptime that makes one RTP packet larger than the Ethernet MTU allows.
///
/// Payload size = framecount x channels x bytes_per_sample, where
/// framecount = ptime_ms x sample_rate / 1000.
fn check_rtp_payload_size(
    channels: i64,
    bit_depth: i64,
    sample_rate: i64,
    ptime_ms: f64,
) -> Result<(), BlockBuildError> {
    let bytes_per_sample = bit_depth / 8;
    let framecount = (ptime_ms * sample_rate as f64 / 1000.0).round() as i64;
    let payload_size = framecount * channels * bytes_per_sample;

    if payload_size > MAX_RTP_PAYLOAD_BYTES {
        let max_framecount = MAX_RTP_PAYLOAD_BYTES / (channels * bytes_per_sample);
        let max_ptime_ms = max_framecount as f64 * 1000.0 / sample_rate as f64;
        return Err(BlockBuildError::InvalidConfiguration(format!(
            "RTP packet too large: {} bytes (max {}). With {} channels at {}-bit, \
             ptime {}ms produces {} samples/packet. Maximum ptime for this configuration is {:.3}ms.",
            payload_size, MAX_RTP_PAYLOAD_BYTES, channels, bit_depth,
            ptime_ms, framecount, max_ptime_ms
        )));
    }
    Ok(())
}

/// AES67 Output block builder.
pub struct AES67OutputBuilder;

impl BlockBuilder for AES67OutputBuilder {
    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        _ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        debug!("Building AES67 Output block instance: {}", instance_id);

        // Extract properties with defaults
        let bit_depth = properties
            .get("bit_depth")
            .and_then(|v| match v {
                PropertyValue::Int(i) => Some(*i),
                PropertyValue::String(s) => s.parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or(24);

        let sample_rate = properties
            .get("sample_rate")
            .and_then(|v| match v {
                PropertyValue::Int(i) => Some(*i),
                PropertyValue::String(s) => s.parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or(48000);

        let channels = properties
            .get("channels")
            .and_then(|v| {
                if let PropertyValue::Int(i) = v {
                    Some(*i)
                } else {
                    None
                }
            })
            .unwrap_or(2);

        let ptime_ms = properties
            .get("ptime")
            .and_then(|v| match v {
                PropertyValue::Float(f) => Some(*f),
                PropertyValue::String(s) => s.parse::<f64>().ok(),
                _ => None,
            })
            .unwrap_or(1.0);

        let host = properties
            .get("host")
            .and_then(|v| {
                if let PropertyValue::String(s) = v {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "239.69.1.1".to_string());

        let port = properties
            .get("port")
            .and_then(|v| {
                if let PropertyValue::Int(i) = v {
                    Some(*i as i32)
                } else {
                    None
                }
            })
            .unwrap_or(5004);

        let source_port = properties
            .get("source_port")
            .and_then(|v| {
                if let PropertyValue::Int(i) = v {
                    Some(*i as i32)
                } else {
                    None
                }
            })
            .unwrap_or(5004);

        let interface = properties.get("interface").and_then(|v| {
            if let PropertyValue::String(s) = v {
                if s.is_empty() {
                    None
                } else {
                    Some(s.clone())
                }
            } else {
                None
            }
        });

        let ttl = properties
            .get("ttl")
            .and_then(|v| {
                if let PropertyValue::Int(i) = v {
                    Some(*i as i32)
                } else {
                    None
                }
            })
            .unwrap_or(AES67_OUTPUT_DEFAULT_TTL as i32);

        let qos_dscp = properties
            .get("qos_dscp")
            .map(|v| match v {
                PropertyValue::String(s) => parse_dscp_value(s),
                PropertyValue::Int(i) => *i as i32, // Backwards compatibility
                _ => parse_dscp_value(AES67_OUTPUT_DEFAULT_QOS_DSCP),
            })
            .unwrap_or_else(|| parse_dscp_value(AES67_OUTPUT_DEFAULT_QOS_DSCP));

        let payload_type = properties
            .get("payload_type")
            .and_then(|v| match v {
                PropertyValue::Int(i) => Some(*i),
                PropertyValue::String(s) => s.parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or(AES67_OUTPUT_DEFAULT_PAYLOAD_TYPE);

        if !(0..=127).contains(&payload_type) {
            return Err(BlockBuildError::InvalidConfiguration(format!(
                "Invalid RTP payload type: {}. Must be between 0 and 127.",
                payload_type
            )));
        }

        if !(96..=127).contains(&payload_type) {
            warn!(
                "AES67 Output [{}]: Payload type {} is outside the dynamic range (96-127). \
                 AES67 requires a dynamic payload type for L16/L24 streams; receivers may reject the stream.",
                instance_id, payload_type
            );
        }

        check_rtp_payload_size(channels, bit_depth, sample_rate, ptime_ms)?;

        // Create namespaced element IDs
        let audioconvert_id = format!("{}:audioconvert", instance_id);
        let audioresample_id = format!("{}:audioresample", instance_id);
        let capsfilter_id = format!("{}:capsfilter", instance_id);
        let payloader_id = format!("{}:payloader", instance_id);
        let udpsink_id = format!("{}:udpsink", instance_id);

        // Create elements
        let audioconvert = gst::ElementFactory::make("audioconvert")
            .name(&audioconvert_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("audioconvert: {}", e)))?;

        let audioresample = gst::ElementFactory::make("audioresample")
            .name(&audioresample_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("audioresample: {}", e)))?;

        // Build caps string
        let caps_str = format!("audio/x-raw,channels={},rate={}", channels, sample_rate);
        let caps = gst::Caps::from_str(&caps_str)
            .map_err(|_| BlockBuildError::InvalidProperty(format!("Invalid caps: {}", caps_str)))?;

        let capsfilter = gst::ElementFactory::make("capsfilter")
            .name(&capsfilter_id)
            .property("caps", &caps)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("capsfilter: {}", e)))?;

        // Select payloader based on bit depth
        let payloader_type = match bit_depth {
            16 => "rtpL16pay",
            24 => "rtpL24pay",
            _ => {
                return Err(BlockBuildError::InvalidConfiguration(format!(
                    "Unsupported bit depth: {}. Must be 16 or 24.",
                    bit_depth
                )))
            }
        };

        // Convert ptime from ms to ns
        let ptime_ns = (ptime_ms * 1_000_000.0) as i64;

        let payloader = gst::ElementFactory::make(payloader_type)
            .name(&payloader_id)
            .property("timestamp-offset", 0u32)
            .property("pt", payload_type as u32)
            .property("min-ptime", ptime_ns)
            .property("max-ptime", ptime_ns)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", payloader_type, e)))?;

        // Set processing-deadline to match ptime for proper timing
        let processing_deadline_ns = ptime_ns as u64;

        let mut udpsink_builder = gst::ElementFactory::make("udpsink")
            .name(&udpsink_id)
            .property("host", &host)
            .property("port", port)
            .property("bind-port", source_port)
            .property("async", false)
            .property("sync", true)
            .property("ttl-mc", ttl)
            .property("qos-dscp", qos_dscp)
            .property(
                "processing-deadline",
                gst::ClockTime::from_nseconds(processing_deadline_ns),
            );

        // Set multicast interface if specified
        if let Some(ref iface) = interface {
            debug!(
                "AES67 Output [{}]: Using network interface '{}' for multicast",
                instance_id, iface
            );
            udpsink_builder = udpsink_builder.property("multicast-iface", iface);
        }

        debug!(
            "AES67 Output [{}]: Multicast TTL={}, QoS DSCP={}, payload type={}",
            instance_id, ttl, qos_dscp, payload_type
        );

        let udpsink = udpsink_builder
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("udpsink: {}", e)))?;

        // A thread of its own for the synced sink (#926). `udpsink sync=true`
        // holds each buffer until its time plus the pipeline latency, on the
        // thread that pushed it. Strom links one block output to several
        // blocks through a `tee` without queues, so with AES67 Output on a
        // mixer's `main_out` that thread was the mixer's, and the mixer's
        // monitor branch got Main too late and dropped it. The queue is leaky
        // and bounded by time from the pipeline latency, like the SRT callers'
        // (docs/BLOCK_GUIDELINES.md, "Sinks That Block"); `srt_sink::sink_queue`
        // sets the limits, justifies them and counts and logs the drops.
        let udpsink_queue_id = format!("{}:udpsink_queue", instance_id);
        let udpsink_queue = super::srt_sink::sink_queue(
            instance_id,
            "AES67 output",
            "udpsink",
            udpsink_queue_id.clone(),
        )?;

        // Define internal links
        let internal_links = vec![
            (
                ElementPadRef::pad(&audioconvert_id, "src"),
                ElementPadRef::pad(&audioresample_id, "sink"),
            ),
            (
                ElementPadRef::pad(&audioresample_id, "src"),
                ElementPadRef::pad(&capsfilter_id, "sink"),
            ),
            (
                ElementPadRef::pad(&capsfilter_id, "src"),
                ElementPadRef::pad(&payloader_id, "sink"),
            ),
            (
                ElementPadRef::pad(&payloader_id, "src"),
                ElementPadRef::pad(&udpsink_queue_id, "sink"),
            ),
            (
                ElementPadRef::pad(&udpsink_queue_id, "src"),
                ElementPadRef::pad(&udpsink_id, "sink"),
            ),
        ];

        Ok(BlockBuildResult {
            elements: vec![
                (audioconvert_id, audioconvert),
                (audioresample_id, audioresample),
                (capsfilter_id, capsfilter),
                (payloader_id, payloader),
                (udpsink_queue_id, udpsink_queue),
                (udpsink_id, udpsink),
            ],
            internal_links,
            bus_message_handler: None,
            pad_properties: HashMap::new(),
        })
    }
}

/// Get metadata for AES67 blocks (for UI/API).
pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![aes67_input_definition(), aes67_output_definition()]
}

/// Get AES67 Input block definition (metadata only).
fn aes67_input_definition() -> BlockDefinition {
    BlockDefinition {
        id: "builtin.aes67_input".to_string(),
        name: "AES67 Input".to_string(),
        description: "Receives AES67/Ravenna audio via RTP multicast. Uses sdpdemux to parse SDP and decode the incoming stream.".to_string(),
        category: "Inputs".to_string(),
        exposed_properties: vec![
            ExposedProperty {
                name: "SDP".to_string(),
                label: "SDP".to_string(),
                description: "Session Description Protocol content describing the stream source"
                    .to_string(),
                property_type: PropertyType::Multiline,
                default_value: None,
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "SDP".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "decode".to_string(),
                label: "Decode".to_string(),
                description: "Decode RTP to raw audio (decodebin + audioconvert + audioresample)"
                    .to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(AES67_INPUT_DEFAULT_DECODE)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "decode".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "latency_ms".to_string(),
                label: "Latency (ms)".to_string(),
                description: "Jitterbuffer latency in milliseconds".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(AES67_INPUT_DEFAULT_LATENCY_MS)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "latency_ms".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "timeout_ms".to_string(),
                label: "Timeout (ms)".to_string(),
                description: "UDP timeout in milliseconds (0 = disabled/indefinite)".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(AES67_INPUT_DEFAULT_TIMEOUT_MS)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "timeout_ms".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "interface".to_string(),
                label: "Network Interface".to_string(),
                description: "Network interface to use for multicast. Leave empty for system default.".to_string(),
                property_type: PropertyType::NetworkInterface,
                default_value: Some(PropertyValue::String(String::new())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "interface".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "buffer_duration_ms".to_string(),
                label: "Buffer Duration (ms)".to_string(),
                description: "Compact small AES67 buffers into larger chunks to reduce downstream wakeups. Set to 0 to disable.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(AES67_INPUT_DEFAULT_BUFFER_DURATION_MS)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "buffer_duration_ms".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
        ],
        external_pads: ExternalPads {
            inputs: vec![],
            outputs: vec![ExternalPad {
                label: None,
                name: "audio_out".to_string(),
                media_type: MediaType::Audio,
                // When decode=true (default), output is from audioresample
                // decodebin has caps set to channel-mask=0x0 for unpositioned mono channels
                // When decode=false, pipeline builder will use sdpdemux:stream_0 directly
                internal_element_id: "audioresample".to_string(),
                internal_pad_name: "src".to_string(),
            }],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: Some("🎵".to_string()),
            width: Some(2.0),
            height: Some(1.5),
            ..Default::default()
        }),
    }
}

/// Get AES67 Output block definition (metadata only).
fn aes67_output_definition() -> BlockDefinition {
    BlockDefinition {
        id: "builtin.aes67_output".to_string(),
        name: "AES67 Output".to_string(),
        description: "Sends AES67/Ravenna audio via RTP multicast. Supports L16/L24 encoding with configurable packet time.".to_string(),
        category: "Outputs".to_string(),
        exposed_properties: vec![
            ExposedProperty {
                name: "session_name".to_string(),
                label: "Session Name".to_string(),
                description: "Custom SDP session name (s= field). Leave empty to use flow name.".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String(String::new())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "session_name".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "bit_depth".to_string(),
                label: "Bit Depth".to_string(),
                description: "Audio sample bit depth (16 or 24 bit PCM)".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "16".to_string(), label: Some("16-bit".to_string()), visible_when: None },
                        EnumValue { value: "24".to_string(), label: Some("24-bit".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("24".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "bit_depth".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "sample_rate".to_string(),
                label: "Sample Rate".to_string(),
                description: "Audio sample rate in Hz".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "32000".to_string(), label: Some("32 kHz".to_string()), visible_when: None },
                        EnumValue { value: "44100".to_string(), label: Some("44.1 kHz".to_string()), visible_when: None },
                        EnumValue { value: "48000".to_string(), label: Some("48 kHz".to_string()), visible_when: None },
                        EnumValue { value: "88200".to_string(), label: Some("88.2 kHz".to_string()), visible_when: None },
                        EnumValue { value: "96000".to_string(), label: Some("96 kHz".to_string()), visible_when: None },
                        EnumValue { value: "176400".to_string(), label: Some("176.4 kHz".to_string()), visible_when: None },
                        EnumValue { value: "192000".to_string(), label: Some("192 kHz".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("48000".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "sample_rate".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "channels".to_string(),
                label: "Channels".to_string(),
                description: "Number of audio channels (1-8)".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(2)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "channels".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "ptime".to_string(),
                label: "Packet Time (ms)".to_string(),
                description: "RTP packet duration in milliseconds".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "0.125".to_string(), label: Some("0.125 ms".to_string()), visible_when: None },
                        EnumValue { value: "0.25".to_string(), label: Some("0.25 ms".to_string()), visible_when: None },
                        EnumValue { value: "1.0".to_string(), label: Some("1.0 ms".to_string()), visible_when: None },
                        EnumValue { value: "4.0".to_string(), label: Some("4.0 ms".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("1.0".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "ptime".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "payload_type".to_string(),
                label: "Payload Type".to_string(),
                description: "RTP payload type used in the packets and announced in the SDP. Must be in the dynamic range 96-127 for AES67.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(AES67_OUTPUT_DEFAULT_PAYLOAD_TYPE)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "payload_type".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "host".to_string(),
                label: "Multicast Address".to_string(),
                description: "Destination multicast IP address".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String("239.69.1.1".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "host".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "port".to_string(),
                label: "Destination Port".to_string(),
                description: "Destination UDP port number".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(5004)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "port".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "source_port".to_string(),
                label: "Source Port".to_string(),
                description: "Local UDP port to send from. Should match destination port for AES67 compliance.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(5004)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "source_port".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "interface".to_string(),
                label: "Network Interface".to_string(),
                description: "Network interface to use for multicast. Leave empty for system default.".to_string(),
                property_type: PropertyType::NetworkInterface,
                default_value: Some(PropertyValue::String(String::new())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "interface".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "ttl".to_string(),
                label: "Multicast TTL".to_string(),
                description: "Time-to-live for multicast packets. Controls how many network hops the stream can traverse. Default 32 is suitable for most networks.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(AES67_OUTPUT_DEFAULT_TTL)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "ttl".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "qos_dscp".to_string(),
                label: "QoS DSCP".to_string(),
                description: "DSCP value for QoS marking. EF (Expedited Forwarding) is recommended for AES67/Dante/Ravenna.".to_string(),
                property_type: PropertyType::Enum {
                    values: dscp_enum_values(),
                },
                default_value: Some(PropertyValue::String(AES67_OUTPUT_DEFAULT_QOS_DSCP.to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "qos_dscp".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "ravenna_extensions".to_string(),
                label: "RAVENNA Extensions".to_string(),
                description: "Include RAVENNA-specific SDP attributes (clock-domain, framecount, sync-time) for improved compatibility with RAVENNA devices.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(false)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "ravenna_extensions".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
        ],
        external_pads: ExternalPads {
            inputs: vec![ExternalPad {
                label: None,
                name: "audio_in".to_string(),
                media_type: MediaType::Audio,
                internal_element_id: "audioconvert".to_string(),
                internal_pad_name: "sink".to_string(),
            }],
            outputs: vec![],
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

/// Write content to a temporary file and return its path.
fn write_temp_file(content: &str) -> Result<String, BlockBuildError> {
    use tempfile::NamedTempFile;

    let mut temp_file = NamedTempFile::new().map_err(|e| {
        BlockBuildError::InvalidConfiguration(format!("Failed to create temp file: {}", e))
    })?;

    temp_file.write_all(content.as_bytes()).map_err(|e| {
        BlockBuildError::InvalidConfiguration(format!("Failed to write temp file: {}", e))
    })?;

    temp_file.flush().map_err(|e| {
        BlockBuildError::InvalidConfiguration(format!("Failed to flush temp file: {}", e))
    })?;

    let (_file, path) = temp_file.keep().map_err(|e| {
        BlockBuildError::InvalidConfiguration(format!("Failed to keep temp file: {}", e))
    })?;

    let path_str = path.to_string_lossy().to_string();
    debug!("Created temp file for SDP: {}", path_str);

    Ok(path_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn test_parse_dscp_value_hex() {
        // Standard DSCP values in hex
        assert_eq!(parse_dscp_value("0x2E"), 46); // EF
        assert_eq!(parse_dscp_value("0x22"), 34); // AF41
        assert_eq!(parse_dscp_value("0x1A"), 26); // AF31
        assert_eq!(parse_dscp_value("0x00"), 0); // Best Effort
    }

    #[test]
    fn test_parse_dscp_value_hex_uppercase() {
        assert_eq!(parse_dscp_value("0X2E"), 46);
        assert_eq!(parse_dscp_value("0X22"), 34);
    }

    #[test]
    fn test_parse_dscp_value_disabled() {
        assert_eq!(parse_dscp_value("disabled"), -1);
        assert_eq!(parse_dscp_value(" disabled "), -1); // with whitespace
    }

    #[test]
    fn test_parse_dscp_value_decimal_fallback() {
        assert_eq!(parse_dscp_value("46"), 46);
        assert_eq!(parse_dscp_value("34"), 34);
        assert_eq!(parse_dscp_value("0"), 0);
    }

    #[test]
    fn test_parse_dscp_value_invalid() {
        assert_eq!(parse_dscp_value("invalid"), -1);
        assert_eq!(parse_dscp_value("0xZZ"), -1);
        assert_eq!(parse_dscp_value(""), -1);
    }

    /// Table of (channels, bit_depth, ptime_ms, fits) at 48 kHz, on both sides
    /// of the 1440-byte payload limit.
    #[test]
    fn test_rtp_payload_size_limit() {
        let cases: &[(i64, i64, f64, bool)] = &[
            // 2ch 24-bit: 240 frames x 6 bytes = 1440, exactly at the limit
            (2, 24, 5.0, true),
            (2, 24, 1.0, true),
            // 8ch 24-bit: 1ms = 48 x 24 = 1152 fits, 2ms = 2304 does not
            (8, 24, 1.0, true),
            (8, 24, 2.0, false),
            // 16ch 24-bit: 0.5ms = 24 x 48 = 1152 fits, 1ms = 2304 does not
            (16, 24, 0.5, true),
            (16, 24, 1.0, false),
            // 64ch 24-bit: 0.125ms = 6 x 192 = 1152 fits, 0.25ms = 2304 does not
            (64, 24, 0.125, true),
            (64, 24, 0.25, false),
            // 64ch 16-bit: 0.125ms = 6 x 128 = 768 fits where 24-bit 0.25ms did not;
            // 0.25ms = 12 x 128 = 1536 still does not
            (64, 16, 0.125, true),
            (64, 16, 0.25, false),
        ];
        for &(channels, bit_depth, ptime, fits) in cases {
            let result = check_rtp_payload_size(channels, bit_depth, 48000, ptime);
            match (fits, result) {
                (true, Ok(())) => {}
                (false, Err(BlockBuildError::InvalidConfiguration(msg))) => {
                    assert!(msg.contains("RTP packet too large"), "{}", msg)
                }
                (fits, other) => panic!(
                    "{}ch {}-bit {}ms: expected fits={}, got {:?}",
                    channels, bit_depth, ptime, fits, other
                ),
            }
        }
    }

    /// The builder must run the payload-size check: 8 channels at 2ms is
    /// rejected before any element is created.
    #[test]
    fn test_aes67_output_build_rejects_oversized_packet() {
        let _ = gst::init();
        let mut properties = HashMap::new();
        properties.insert("channels".to_string(), PropertyValue::Int(8));
        properties.insert("ptime".to_string(), PropertyValue::Float(2.0));
        let ctx = BlockBuildContext::new(Vec::new(), "all".to_string());

        match AES67OutputBuilder.build("aes67-out-test", &properties, &ctx) {
            Err(BlockBuildError::InvalidConfiguration(msg)) => {
                assert!(msg.contains("RTP packet too large"), "{}", msg)
            }
            Err(other) => panic!("rejected by the wrong check: {:?}", other),
            Ok(_) => panic!("8ch at 2ms was accepted"),
        }
    }

    /// The builder must reject an RTP payload type outside the 7-bit range
    /// (0-127) before it creates a single GStreamer element.
    ///
    /// This guards more than a malformed SDP. With the check removed, the build
    /// walks on to `.property("pt", payload_type as u32)` on the payloader and
    /// glib panics there — "property 'pt' of type 'GstRtpL24Pay' can't be set
    /// from given value" — so the range check is what stops a stored
    /// out-of-range value from taking the process down. GStreamer does not
    /// clamp it.
    ///
    /// The variant and message are asserted rather than just `is_err()`, so a
    /// rejection from a later check (packet size, bit depth) cannot stand in
    /// for this one. `gst::init` is called because the panic above only
    /// reproduces with GStreamer initialised; otherwise element creation aborts
    /// on the uninitialised library first, which depends on whether another
    /// test in this binary happened to initialise it.
    #[test]
    fn test_aes67_output_rejects_out_of_range_payload_type() {
        let _ = gst::init();

        let builder = AES67OutputBuilder;
        let ctx = BlockBuildContext::new(Vec::new(), "all".to_string());

        for pt in [-1, 128, 200] {
            let mut properties = HashMap::new();
            properties.insert("payload_type".to_string(), PropertyValue::Int(pt));

            let result = builder.build("aes67-out-test", &properties, &ctx);

            match result {
                Err(BlockBuildError::InvalidConfiguration(msg)) => {
                    assert!(
                        msg.contains("payload type") && msg.contains(&pt.to_string()),
                        "payload type {} was rejected, but not by the range check: {}",
                        pt,
                        msg
                    );
                }
                Err(other) => panic!(
                    "payload type {} was rejected by the wrong check: {:?}",
                    pt, other
                ),
                Ok(_) => panic!("payload type {} was accepted", pt),
            }
        }
    }

    // ---- The queue in front of udpsink (#926) ----

    /// Elements the tests below need beyond core GStreamer.
    const QUEUE_TEST_ELEMENTS: &[&str] = &[
        "queue",
        "udpsink",
        "rtpL24pay",
        "audioconvert",
        "audioresample",
        "capsfilter",
        "audiotestsrc",
        "audiomixer",
        "fakesink",
    ];

    /// Whether this runner has the elements; says so on stderr when it has not.
    fn have_elements(names: &[&str]) -> bool {
        let missing: Vec<&&str> = names
            .iter()
            .filter(|n| gst::ElementFactory::find(n).is_none())
            .collect();
        if !missing.is_empty() {
            eprintln!("skipping: GStreamer elements missing: {:?}", missing);
        }
        missing.is_empty()
    }

    /// A free UDP port on loopback for the output to send to.
    fn free_udp_port() -> i64 {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .and_then(|s| s.local_addr())
            .expect("a free UDP port")
            .port() as i64
    }

    /// AES67 Output properties that send to loopback from any local port.
    fn loopback_output_props() -> HashMap<String, PropertyValue> {
        let mut props = HashMap::new();
        props.insert(
            "host".to_string(),
            PropertyValue::String("127.0.0.1".to_string()),
        );
        props.insert("port".to_string(), PropertyValue::Int(free_udp_port()));
        // 0 lets the OS pick: the default 5004 would collide between tests.
        props.insert("source_port".to_string(), PropertyValue::Int(0));
        props
    }

    /// Add a block's elements to `pipeline` and make its internal links the
    /// way the pipeline manager does (named pads pad to pad, element refs by
    /// `Element::link`). Returns the elements by id.
    fn add_block(
        pipeline: &gst::Pipeline,
        result: &BlockBuildResult,
    ) -> HashMap<String, gst::Element> {
        let mut by_id = HashMap::new();
        for (id, element) in &result.elements {
            pipeline.add(element).expect("add block element");
            by_id.insert(id.clone(), element.clone());
        }
        for (from, to) in &result.internal_links {
            let src = &by_id[&from.element_id];
            let dst = &by_id[&to.element_id];
            match (&from.pad_name, &to.pad_name) {
                (Some(sp), Some(dp)) => {
                    resolve_pad(src, sp)
                        .link(&resolve_pad(dst, dp))
                        .unwrap_or_else(|e| panic!("link {:?} -> {:?}: {:?}", from, to, e));
                }
                (sp, dp) => src
                    .link_pads(sp.as_deref(), dst, dp.as_deref())
                    .unwrap_or_else(|e| panic!("link {:?} -> {:?}: {}", from, to, e)),
            }
        }
        by_id
    }

    /// A static pad, an existing request pad, or a new request pad.
    fn resolve_pad(element: &gst::Element, name: &str) -> gst::Pad {
        element
            .static_pad(name)
            .or_else(|| element.pads().into_iter().find(|p| p.name() == name))
            .or_else(|| element.request_pad_simple(name))
            .unwrap_or_else(|| panic!("{} has no pad {}", element.name(), name))
    }

    /// The block puts a queue between the payloader and `udpsink`, bounded the
    /// way "Sinks That Block" in docs/BLOCK_GUIDELINES.md requires: leaky
    /// downstream, by time only, 3 s until the pipeline latency is known.
    /// Fails if the queue, or any one of its limits, is removed.
    #[test]
    fn test_aes67_output_has_a_bounded_leaky_queue_before_udpsink() {
        let _ = gst::init();
        if !have_elements(QUEUE_TEST_ELEMENTS) {
            return;
        }

        let ctx = BlockBuildContext::new(Vec::new(), "all".to_string());
        let built = AES67OutputBuilder
            .build("q", &loopback_output_props(), &ctx)
            .expect("AES67 Output builds");

        let queue = built
            .elements
            .iter()
            .find(|(id, _)| id == "q:udpsink_queue")
            .map(|(_, e)| e.clone())
            .expect("udpsink has a queue in front of it");
        let leaky = queue.property_value("leaky");
        assert!(
            gst::glib::EnumValue::from_value(&leaky).is_some_and(|(_, v)| v.nick() == "downstream"),
            "the queue must be leaky=downstream, got {leaky:?}"
        );
        assert_eq!(queue.property::<u32>("max-size-buffers"), 0);
        assert_eq!(queue.property::<u32>("max-size-bytes"), 0);
        assert_eq!(
            queue.property::<u64>("max-size-time"),
            super::super::srt_sink::QUEUE_MIN_SIZE_TIME.nseconds()
        );

        let has_link = |from: &str, to: &str| {
            built
                .internal_links
                .iter()
                .any(|(f, t)| f.element_id == from && t.element_id == to)
        };
        assert!(has_link("q:payloader", "q:udpsink_queue"));
        assert!(has_link("q:udpsink_queue", "q:udpsink"));
        assert!(
            !has_link("q:payloader", "q:udpsink"),
            "the payloader must not feed udpsink directly"
        );
    }

    /// With the pipeline latency far above the queue's 3 s floor, the queue
    /// must follow it and drop nothing while the sink keeps up: a syncing sink
    /// holds each buffer for the latency, so the queue holds that much media.
    /// Asserts that the queue never overran (an `overrun` counter, read after
    /// the run), that buffers reached `udpsink` at the expected rate, and that
    /// `max-size-time` followed the latency. A limit stuck at the 3 s floor
    /// overruns after 3 s and fails the overrun assertion. Without the queue
    /// at all the test fails at the queue lookup, before the pipeline starts;
    /// that lookup is the only part that fails on revert. The guard for the
    /// behaviour (`monitor_out` audible) is the monitor_out test below.
    #[test]
    fn test_aes67_output_queue_does_not_drop_at_high_pipeline_latency() {
        let _ = gst::init();
        if !have_elements(QUEUE_TEST_ELEMENTS) {
            return;
        }

        let ctx = BlockBuildContext::new(Vec::new(), "all".to_string());
        let built = AES67OutputBuilder
            .build("q", &loopback_output_props(), &ctx)
            .expect("AES67 Output builds");
        let pipeline = gst::Pipeline::new();
        let by_id = add_block(&pipeline, &built);

        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .build()
            .expect("audiotestsrc");
        pipeline.add(&src).expect("add source");
        src.link_pads(None, &by_id["q:audioconvert"], Some("sink"))
            .expect("link source to AES67 Output");

        // Another branch of a real flow would raise this; the output does not.
        pipeline.set_latency(gst::ClockTime::from_seconds(4));

        // Overruns of the queue: it leaks only when full. The handler captures
        // an atomic only, no GStreamer object.
        let queue = by_id
            .get("q:udpsink_queue")
            .expect("udpsink has a queue in front of it");
        let overruns = Arc::new(AtomicUsize::new(0));
        let overruns_seen = overruns.clone();
        queue.connect("overrun", false, move |_| {
            overruns_seen.fetch_add(1, Ordering::Relaxed);
            None
        });

        // Test-only BUFFER probes (they only touch atomics): buffers the
        // payloader produced, and buffers that reached udpsink.
        let produced = Arc::new(AtomicUsize::new(0));
        let at_sink = Arc::new(AtomicUsize::new(0));
        for (element, counter) in [
            ("q:payloader", produced.clone()),
            ("q:udpsink", at_sink.clone()),
        ] {
            let pad_name = if element == "q:payloader" {
                "src"
            } else {
                "sink"
            };
            by_id[element]
                .static_pad(pad_name)
                .expect("pad to count on")
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
        }

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline to PLAYING");
        std::thread::sleep(Duration::from_millis(5500));
        let produced = produced.load(Ordering::Relaxed);
        let at_sink = at_sink.load(Ordering::Relaxed);
        let overruns = overruns.load(Ordering::Relaxed);
        let limit: u64 = queue.property("max-size-time");
        let _ = pipeline.set_state(gst::State::Null);

        // After 5.5 s with 4 s latency about 1.5 s of the 5.5 s produced has
        // been released to udpsink (about 27%). Take 18% as the bound: a queue
        // that overran at 3 s leaks the oldest media, and then only a couple
        // of buffers reached the sink by now.
        assert!(
            produced >= 100,
            "the payloader produced only {produced} buffers in 5.5 s: the source was held up"
        );
        assert!(
            at_sink * 100 >= produced * 18,
            "only {at_sink} of {produced} buffers reached udpsink: the queue dropped media \
             while the pipeline latency was 4 s"
        );

        assert_eq!(
            overruns, 0,
            "the queue overran {overruns} time(s) while the pipeline latency was 4 s"
        );
        assert!(
            limit >= 6_000_000_000,
            "max-size-time {limit} ns did not follow the 4 s pipeline latency"
        );
    }

    /// Count the audible buffers on `monitor_out` while AES67 Output is linked
    /// to the real mixer's `main_out` (#926). Without the queue, `udpsink`
    /// holds the thread that pushes Main for the pipeline latency; the mixer
    /// links `main_out_tee` to several branches without queues, so the
    /// monitor branch gets Main late and the monitor mixer drops it:
    /// `monitor_out` is silent.
    ///
    /// The pipeline latency is 4 s and `udpsink` keeps `sync=true`, as in a
    /// flow where another branch raises the latency. This is the guard for
    /// the behaviour: it fails with the queue links removed.
    ///
    /// Both outputs are counted over the same range of running time, told by
    /// each buffer's timestamp, so when the buffers arrive at the taps does
    /// not move the counts apart (#1436).
    #[test]
    #[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
    fn test_monitor_out_stays_audible_when_main_out_feeds_aes67_output() {
        use std::io::Write as _;
        let _ = gst::init();
        crate::gst::register_dsp_plugins();
        if !have_elements(QUEUE_TEST_ELEMENTS) {
            // Panics on CI, where a skip would pass green.
            crate::blocks::builtin::mediaplayer::replay::skip_for_missing_elements(
                "the AES67 monitor_out test elements",
            );
            return;
        }

        let ctx = BlockBuildContext::new(Vec::new(), "all".to_string());
        let mut mixer_props: HashMap<String, PropertyValue> = HashMap::new();
        mixer_props.insert("num_channels".to_string(), PropertyValue::UInt(2));
        mixer_props.insert("num_aux_buses".to_string(), PropertyValue::UInt(0));
        mixer_props.insert("num_groups".to_string(), PropertyValue::UInt(0));
        mixer_props.insert(
            "dsp_backend".to_string(),
            PropertyValue::String("stromdsp".to_string()),
        );
        let mixer = crate::blocks::builtin::mixer::MixerBuilder
            .build("mx", &mixer_props, &ctx)
            .expect("mixer builds");
        let output = AES67OutputBuilder
            .build("out", &loopback_output_props(), &ctx)
            .expect("AES67 Output builds");

        let pipeline = gst::Pipeline::new();
        // Latency another branch of a real flow would set; udpsink holds each
        // buffer this long when nothing decouples it from the mixer thread.
        pipeline.set_latency(gst::ClockTime::from_seconds(4));
        let mixer_els = add_block(&pipeline, &mixer);
        let output_els = add_block(&pipeline, &output);

        // A live tone into channel 1; channel 2 stays unconnected.
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("volume", 0.5f64)
            .build()
            .expect("audiotestsrc");
        pipeline.add(&src).expect("add source");
        src.link_pads(None, &mixer_els["mx:convert_0"], Some("sink"))
            .expect("link source to mixer");

        // main_out -> AES67 Output, as the flow links a block output.
        mixer_els["mx:main_out_tee"]
            .link_pads(
                Some("src_%u"),
                &output_els["out:audioconvert"],
                Some("sink"),
            )
            .expect("link main_out to AES67 Output");

        // The running time both outputs are counted in: past the latency.
        const FROM: gst::ClockTime = gst::ClockTime::from_seconds(5);
        const TO: gst::ClockTime = gst::ClockTime::from_seconds(8);

        // Counters on main_out and monitor_out. Test-only BUFFER probes on
        // fakesink pads: the monitor one maps each buffer and scans it for a
        // non-silent sample, which is more than the atomics-only rule for
        // production probes allows; acceptable here, the tap is a fakesink
        // with sync=false and nothing else waits on it.
        let main_buffers = Arc::new(AtomicUsize::new(0));
        let monitor_audible = Arc::new(AtomicUsize::new(0));
        // Set once a tap has seen a buffer at or past the end of the range.
        let main_done = Arc::new(AtomicBool::new(false));
        let monitor_done = Arc::new(AtomicBool::new(false));
        for (tee, audible_only, counter, done) in [
            (
                "mx:main_out_tee",
                false,
                main_buffers.clone(),
                main_done.clone(),
            ),
            (
                "mx:monitor_out_tee",
                true,
                monitor_audible.clone(),
                monitor_done.clone(),
            ),
        ] {
            let filter = gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("audio/x-raw")
                        .field("format", "F32LE")
                        .field("channels", 2i32)
                        .build(),
                )
                .build()
                .expect("capsfilter");
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                .expect("fakesink");
            pipeline.add_many([&filter, &sink]).expect("add tap");
            mixer_els[tee]
                .link_pads(Some("src_%u"), &filter, None)
                .expect("link tap");
            filter.link(&sink).expect("link tap sink");
            sink.static_pad("sink").expect("sink pad").add_probe(
                gst::PadProbeType::BUFFER,
                move |pad, info| {
                    if let Some(buffer) = info.buffer() {
                        let segment = pad
                            .sticky_event::<gst::event::Segment>(0)
                            .expect("a segment before the first buffer");
                        let running_time = segment
                            .segment()
                            .downcast_ref::<gst::format::Time>()
                            .expect("a time segment")
                            .to_running_time(buffer.pts().expect("a PTS"));
                        if running_time.is_some_and(|t| t >= TO) {
                            done.store(true, Ordering::Relaxed);
                        }
                        if !running_time.is_some_and(|t| (FROM..TO).contains(&t)) {
                            return gst::PadProbeReturn::Ok;
                        }
                        let audible = !audible_only
                            || buffer.map_readable().is_ok_and(|map| {
                                map.as_slice()
                                    .as_chunks::<4>()
                                    .0
                                    .iter()
                                    .any(|b| f32::from_le_bytes(*b).abs() > 0.01)
                            });
                        if audible {
                            counter.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    gst::PadProbeReturn::Ok
                },
            );
        }

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline to PLAYING");
        // Until both outputs are past the range. Main arrives late by the
        // latency at least, and much later without the queue.
        let started = std::time::Instant::now();
        while !(main_done.load(Ordering::Relaxed) && monitor_done.load(Ordering::Relaxed))
            && started.elapsed() < Duration::from_secs(30)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = pipeline.set_state(gst::State::Null);
        let main = main_buffers.load(Ordering::Relaxed);
        let monitor = monitor_audible.load(Ordering::Relaxed);
        // Not `eprintln!`: the log of a passing test must show the counts.
        writeln!(
            std::io::stderr(),
            "AES67 monitor_out: {monitor} audible buffers against {main} on main_out \
             in running time 5 s to 8 s"
        )
        .unwrap();

        assert!(
            main_done.load(Ordering::Relaxed),
            "main_out did not reach running time 8 s within 30 s"
        );
        assert!(main >= 20, "main_out produced only {main} buffers in 3 s");
        assert!(
            monitor * 100 >= main * 95,
            "monitor_out had {monitor} audible buffers against {main} on main_out: \
             AES67 Output on main_out held up the mixer's monitor branch"
        );
    }
}
