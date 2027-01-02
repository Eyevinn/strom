//! Video encoder block with automatic hardware encoder selection.
//!
//! This block automatically selects the best available video encoder for the chosen codec,
//! with priority given to hardware-accelerated encoders (NVIDIA NVENC, Intel QSV, VA-API,
//! Apple VideoToolbox, AMD AMF, Windows Media Foundation, V4L2) and fallback to software
//! encoders when hardware is not available.
//!
//! Media Foundation (`mfh264enc`, `mfh265enc`, `mfvp9enc`) comes after the vendor-native
//! encoders, which expose more control. Older Windows systems expose their hardware encoder
//! only as a Media Foundation transform; only hardware ones are selected (see `mediafoundation`).
//!
//! Supported codecs:
//! - H.264 / AVC
//! - H.265 / HEVC
//! - AV1
//! - VP9
//! - VP8 (for WebRTC receivers that decode nothing newer)
//!
//! The block creates a chain: input -> videoconvert -> [rawcaps] -> encoder -> [parser] -> capsfilter
//! - input: `identity` whose sink pad adapts the memory that arrives to what the
//!   encoder takes, from the negotiated caps (see `gst::download_front`). With an
//!   8-bit 4:2:0 profile, RGB in GL memory is made NV12 before it is downloaded
//! - videoconvert: Ensures compatible pixel format for the encoder. Plain
//!   `videoconvert`, never `autovideoconvert`: it passes GPU memory the encoder
//!   takes straight through, and converts system memory on the CPU
//! - rawcaps: limits system-memory input to 8-bit 4:2:0 for VP9/AV1, unless
//!   profile is "none", so the encoder produces its base profile; and to NV12
//!   for `vtenc_h264`/`vtenc_h264_hw`, which fail at random on 16-bit input
//! - encoder: Selected hardware or software encoder
//! - parser: Codec-specific parser (h264parse, h265parse, etc.) for proper stream
//!   formatting. VP8 has none: GStreamer ships no `vp8parse`, and the encoder
//!   already emits whole frames
//! - capsfilter: Sets output caps for proper codec negotiation, including the
//!   H.264 level (see `level`)

use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use crate::gst::download_front;
use crate::gst::pipeline::properties::set_property_checked;
use crate::gst::video_adapt::VIDEO_CONVERT_FACTORY;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom_types::{
    block::*,
    element::ElementPadRef,
    videoenc::{
        H264Level, Profile, CODECS_WITH_PROFILE, CODEC_AV1, CODEC_H264, CODEC_H265, CODEC_PROPERTY,
        CODEC_VP8, CODEC_VP9,
    },
    EnumValue, PropertyValue, *,
};
use tracing::{info, warn};

/// Video Encoder block builder.
pub struct VideoEncBuilder;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Codec {
    H264,
    H265,
    AV1,
    VP9,
    VP8,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EncoderPreference {
    Auto,
    HardwareOnly,
    SoftwareOnly,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::upper_case_acronyms)]
enum RateControl {
    CBR,
    VBR,
    CQP,
}

impl BlockBuilder for VideoEncBuilder {
    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        _ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        info!("Building VideoEncoder block instance: {}", instance_id);

        // Parse codec (required)
        let codec = parse_codec(properties)?;

        // Parse encoder preference (optional, default: auto)
        let preference = parse_encoder_preference(properties);

        // The profile the capsfilter pins; the encoder must be able to produce it
        let profile = parse_profile(properties);

        // The H.264 level the capsfilter pins (see `level`)
        let h264_level = parse_h264_level(properties);

        // Select best available encoder
        let encoder_name = select_encoder(codec, preference, profile)?;
        info!(
            "Selected encoder '{}' for codec {:?} with preference {:?}",
            encoder_name, codec, preference
        );

        // Parse encoding properties
        let bitrate = properties
            .get("bitrate")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as u32),
                PropertyValue::Int(i) if *i > 0 => Some(*i as u32),
                _ => None,
            })
            .unwrap_or(4000);

        let quality_preset = properties
            .get("quality_preset")
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("ultrafast");

        let tune = properties
            .get("tune")
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("zerolatency");

        let rate_control = parse_rate_control(properties);

        let keyframe_interval = properties
            .get("keyframe_interval")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as u32),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as u32),
                _ => None,
            })
            .unwrap_or(60);

        let min_keyframe_request_interval_ms = parse_min_keyframe_request_interval_ms(properties);

        // Create elements.
        //
        // The converter is plain `videoconvert`, never `autovideoconvert`.
        // `autovideoconvert` turned CUDA memory from
        // `nvh264dec` into GL RGBA that `nvh264enc` never negotiates from
        // (#1104). `videoconvert` passes GPU memory through untouched when the
        // encoder lists it, and converts system memory; the input front puts
        // a download in front of it for GPU memory the encoder does not take.
        let input_id = format!("{}:input", instance_id);
        let convert_id = format!("{}:videoconvert", instance_id);
        let rawcaps_id = format!("{}:rawcaps", instance_id);
        let encoder_id = format!("{}:encoder", instance_id);
        let capsfilter_id = format!("{}:capsfilter", instance_id);

        // What arrives depends on the producer, often a decoder `decodebin`
        // picks at runtime, so the memory is adapted from the negotiated caps.
        // With an 8-bit 4:2:0 output, RGB from the GPU may be subsampled
        // before it is downloaded.
        let convert_front = if encodes_8bit_420(profile) {
            download_front::convert_front_subsampled
        } else {
            download_front::convert_front
        };
        let front = convert_front(
            &input_id,
            &convert_id,
            &format!("Video Encoder ({})", encoder_name),
        )?;

        let encoder = gst::ElementFactory::make(&encoder_name)
            .name(&encoder_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", encoder_name, e)))?;

        // Set encoder properties
        set_encoder_properties(
            &encoder,
            &encoder_name,
            bitrate,
            quality_preset,
            tune,
            rate_control,
            keyframe_interval,
        )?;
        set_min_keyframe_request_interval(&encoder, min_keyframe_request_interval_ms);

        // VP9 and AV1 encoders do not pick their input format from a profile
        // pinned downstream, so the 4:2:0 constraint goes in front of them.
        // VideoToolbox H.264 needs NV12 whatever the profile.
        let input_caps = base_profile_input_caps(codec, profile, &encoder)
            .or_else(|| vtenc_h264_input_caps(&encoder_name, &encoder));
        let rawcaps = match input_caps {
            Some(caps) => {
                info!("Constraining {} input to {}", encoder_name, caps);
                Some(
                    gst::ElementFactory::make("capsfilter")
                        .name(&rawcaps_id)
                        .property("caps", &caps)
                        .build()
                        .map_err(|e| {
                            BlockBuildError::ElementCreation(format!("capsfilter: {}", e))
                        })?,
                )
            }
            None => None,
        };

        // Create parser for the codec (critical for proper MPEG-TS muxing and playback)
        let parser_id = format!("{}:parser", instance_id);
        let parser_name = get_parser_name(codec);
        let parser = match parser_name {
            Some(parser_name) => {
                let parser = gst::ElementFactory::make(parser_name)
                    .name(&parser_id)
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!("{}: {}", parser_name, e))
                    })?;
                // Configure parser for streaming (insert SPS/PPS headers periodically)
                configure_parser(&parser, codec, keyframe_interval);
                info!("Added {} parser for proper stream formatting", parser_name);
                Some(parser)
            }
            None => None,
        };

        // Create capsfilter with codec-specific caps
        let mut caps_str = get_codec_caps_string(codec, profile);
        let base_caps = caps_str.parse::<gst::Caps>().map_err(|_| {
            BlockBuildError::InvalidConfiguration(format!("Invalid caps: {}", caps_str))
        })?;
        let level = applied_h264_level(codec, h264_level, &encoder_name);
        if let Some(pinned) = level.as_caps_str() {
            caps_str.push_str(&format!(",level=(string){}", pinned));
        }
        let caps = caps_str.parse::<gst::Caps>().map_err(|_| {
            BlockBuildError::InvalidConfiguration(format!("Invalid caps: {}", caps_str))
        })?;

        let capsfilter = gst::ElementFactory::make("capsfilter")
            .name(&capsfilter_id)
            .property("caps", &caps)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("capsfilter: {}", e)))?;

        if level != H264Level::None {
            level::install_probe(&encoder, &capsfilter, base_caps, level);
        }

        info!(
            "VideoEncoder block created (chain: input -> {} -> {} -> {} -> capsfilter [{}])",
            VIDEO_CONVERT_FACTORY,
            encoder_name,
            parser_name.unwrap_or("no parser"),
            caps_str
        );

        // Chain: input -> videoconvert -> [rawcaps] -> encoder -> parser -> capsfilter
        let mut internal_links = vec![front.link()];
        if rawcaps.is_some() {
            internal_links.push((
                ElementPadRef::pad(&convert_id, "src"),
                ElementPadRef::pad(&rawcaps_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&rawcaps_id, "src"),
                ElementPadRef::pad(&encoder_id, "sink"),
            ));
        } else {
            internal_links.push((
                ElementPadRef::pad(&convert_id, "src"),
                ElementPadRef::pad(&encoder_id, "sink"),
            ));
        }
        // encoder -> [parser] -> capsfilter
        let mut tail = ElementPadRef::pad(&encoder_id, "src");
        if parser.is_some() {
            internal_links.push((tail, ElementPadRef::pad(&parser_id, "sink")));
            tail = ElementPadRef::pad(&parser_id, "src");
        }
        internal_links.push((tail, ElementPadRef::pad(&capsfilter_id, "sink")));

        let mut elements = vec![(input_id, front.front), (convert_id, front.convert)];
        if let Some(rawcaps) = rawcaps {
            elements.push((rawcaps_id, rawcaps));
        }
        elements.push((encoder_id, encoder));
        if let Some(parser) = parser {
            elements.push((parser_id, parser));
        }
        elements.push((capsfilter_id, capsfilter));

        Ok(BlockBuildResult {
            elements,
            internal_links,
            bus_message_handler: None,
            pad_properties: HashMap::new(),
        })
    }
}

/// Get the parser element name for the given codec, if it has one.
/// GStreamer has no VP8 parser; `vp8enc` and the hardware VP8 encoders emit
/// one whole frame per buffer, which is what the payloaders and muxers take.
fn get_parser_name(codec: Codec) -> Option<&'static str> {
    match codec {
        Codec::H264 => Some("h264parse"),
        Codec::H265 => Some("h265parse"),
        Codec::AV1 => Some("av1parse"),
        Codec::VP9 => Some("vp9parse"),
        Codec::VP8 => None,
    }
}

/// Configure parser for streaming (insert codec headers periodically).
fn configure_parser(parser: &gst::Element, codec: Codec, _keyframe_interval: u32) {
    match codec {
        // For H.264/H.265: Insert SPS/PPS headers frequently for best streaming
        // config-interval: -1 = only at start, 0 = disabled, >0 = every N seconds
        //
        // Best practice for live streaming: Insert at EVERY keyframe (IDR)
        // - Minimal overhead (SPS/PPS are tiny: ~20-50 bytes)
        // - Instant stream join at any keyframe
        // - Better resilience to packet loss
        // - Proper sync with keyframes
        //
        // We set config-interval=1 to insert headers every second, which ensures
        // headers are present at every keyframe for typical GOP sizes (30-120 frames)
        Codec::H264 | Codec::H265 if parser.has_property("config-interval") => {
            // Set to 1 second for frequent SPS/PPS insertion
            // This is better than time-based on GOP because:
            // 1. Viewers can join stream instantly at any keyframe
            // 2. No waiting for next config interval
            // 3. Overhead is negligible (~50 bytes per second)
            parser.set_property("config-interval", 1i32);
            info!("Parser configured: config-interval=1s (SPS/PPS at every keyframe for instant stream join)");
        }
        // av1parse and vp9parse need no configuration: they handle sequence
        // headers themselves. VP8 has no parser, so this is not called for it.
        _ => {}
    }
}

/// Parse codec from properties.
fn parse_codec(properties: &HashMap<String, PropertyValue>) -> Result<Codec, BlockBuildError> {
    let codec_str = properties
        .get(CODEC_PROPERTY)
        .and_then(|v| match v {
            PropertyValue::String(s) => Some(s.as_str()),
            _ => None,
        })
        .unwrap_or(CODEC_H264); // Default to H.264 if not specified

    match codec_str {
        CODEC_H264 => Ok(Codec::H264),
        CODEC_H265 => Ok(Codec::H265),
        CODEC_AV1 => Ok(Codec::AV1),
        CODEC_VP9 => Ok(Codec::VP9),
        CODEC_VP8 => Ok(Codec::VP8),
        _ => Err(BlockBuildError::InvalidConfiguration(format!(
            "Invalid codec: {}",
            codec_str
        ))),
    }
}

/// Environment variable that sets the process-wide default encoder preference (`software` or
/// `hardware`). It only changes what `auto` means: a block that asks for `hardware` or `software`
/// itself keeps that. Unset, or any other value, leaves `auto` as it is (hardware first, then
/// software). For a machine whose GPU encoders should not be used, such as a development laptop.
const ENCODER_PREFERENCE_ENV: &str = "STROM_ENCODER_PREFERENCE";

/// Apply the process-wide default (`env_value`) to a preference that came out as `Auto`.
fn with_default_preference(pref: EncoderPreference, env_value: Option<&str>) -> EncoderPreference {
    if pref != EncoderPreference::Auto {
        return pref;
    }
    match env_value {
        Some("software") => EncoderPreference::SoftwareOnly,
        Some("hardware") => EncoderPreference::HardwareOnly,
        _ => EncoderPreference::Auto,
    }
}

/// Parse encoder preference from properties.
fn parse_encoder_preference(properties: &HashMap<String, PropertyValue>) -> EncoderPreference {
    with_default_preference(
        parse_block_encoder_preference(properties),
        strom_types::env::var_opt(ENCODER_PREFERENCE_ENV).as_deref(),
    )
}

fn parse_block_encoder_preference(
    properties: &HashMap<String, PropertyValue>,
) -> EncoderPreference {
    properties
        .get("encoder_preference")
        .and_then(|v| match v {
            PropertyValue::String(s) => match s.as_str() {
                "hardware" => Some(EncoderPreference::HardwareOnly),
                "software" => Some(EncoderPreference::SoftwareOnly),
                _ => Some(EncoderPreference::Auto),
            },
            _ => None,
        })
        .unwrap_or(EncoderPreference::Auto)
}

/// Parse rate control mode from properties.
fn parse_rate_control(properties: &HashMap<String, PropertyValue>) -> RateControl {
    properties
        .get("rate_control")
        .and_then(|v| match v {
            PropertyValue::String(s) => match s.as_str() {
                "cbr" => Some(RateControl::CBR),
                "cqp" => Some(RateControl::CQP),
                _ => Some(RateControl::VBR),
            },
            _ => None,
        })
        .unwrap_or(RateControl::VBR)
}

/// Select the best available encoder for the given codec, preference and
/// profile. An encoder whose source template cannot produce the profile the
/// block pins on its capsfilter is skipped (see `selection::choose_encoder`).
fn select_encoder(
    codec: Codec,
    preference: EncoderPreference,
    profile: Profile,
) -> Result<String, BlockBuildError> {
    let wanted = EncoderOutput {
        media_type: codec_media_type(codec),
        profile: pinned_profile(codec, profile),
    };
    // Get priority list of encoders to try
    let encoder_list = get_encoder_priority_list(codec, preference);
    let factories = registry_snapshot(&encoder_list);
    if let Some(encoder_name) = choose_encoder(&encoder_list, &wanted, &factories) {
        return Ok(encoder_name);
    }

    // If we get here, no encoder from the priority list was found
    match preference {
        EncoderPreference::SoftwareOnly => {
            // Software encoders should always be available, this is an error
            Err(BlockBuildError::InvalidConfiguration(format!(
                "No software encoder found for {:?}",
                codec
            )))
        }
        EncoderPreference::HardwareOnly => {
            // Hardware-only mode, no fallback allowed
            Err(BlockBuildError::InvalidConfiguration(format!(
                "No hardware encoder available for {:?}",
                codec
            )))
        }
        EncoderPreference::Auto => {
            // Try software encoders as fallback
            let software_list = named(&get_software_encoder_list(codec));
            let factories = registry_snapshot(&software_list);
            if let Some(encoder_name) = choose_encoder(&software_list, &wanted, &factories) {
                warn!("Using software fallback encoder: {}", encoder_name);
                return Ok(encoder_name);
            }
            Err(BlockBuildError::InvalidConfiguration(format!(
                "No encoder available for {:?} (tried hardware and software)",
                codec
            )))
        }
    }
}

/// Get priority-ordered list of encoders to try for the given codec and preference.
fn get_encoder_priority_list(codec: Codec, preference: EncoderPreference) -> Vec<Candidate> {
    match preference {
        EncoderPreference::SoftwareOnly => named(&get_software_encoder_list(codec)),
        EncoderPreference::HardwareOnly | EncoderPreference::Auto => {
            get_hardware_encoder_list(codec)
        }
    }
}

/// Get priority-ordered list of hardware encoders for the given codec.
fn get_hardware_encoder_list(codec: Codec) -> Vec<Candidate> {
    use Candidate::{Named, Plugin};
    match codec {
        Codec::H264 => vec![
            // NVIDIA (best for NVIDIA GPUs)
            // NOTE: nvh264enc is prioritized over nvautogpuh264enc due to keyframe bug in nvautogpu*
            // nvautogpuh264enc has a bug where it doesn't generate keyframes regardless of gop-size settings
            Named("nvh264enc"),        // CUDA mode - WORKS correctly for keyframes
            Named("nvautogpuh264enc"), // Auto GPU select mode - HAS KEYFRAME BUG (doesn't respect gop-size)
            Named("nvd3d11h264enc"),   // Direct3D11 mode (Windows)
            // Intel QSV
            Named("qsvh264enc"),
            // VA-API (Intel/AMD on Linux)
            Named("vah264enc"),
            Named("vah264lpenc"), // Low power variant
            // Apple VideoToolbox (macOS)
            Named("vtenc_h264_hw"), // Hardware-only variant
            Named("vtenc_h264"),    // May use software fallback
            // AMD AMF (Windows)
            Named("amfh264enc"),
            // Windows Media Foundation hardware MFTs (any vendor; older Windows
            // systems with no NVENC/QSV/AMF element)
            Plugin(MEDIA_FOUNDATION_PLUGIN),
            // V4L2 (Raspberry Pi, embedded Linux)
            Named("v4l2h264enc"),
        ],
        Codec::H265 => vec![
            // NVIDIA
            Named("nvautogpuh265enc"),
            Named("nvh265enc"),
            Named("nvd3d11h265enc"),
            // Intel QSV
            Named("qsvh265enc"),
            // VA-API
            Named("vah265enc"),
            Named("vah265lpenc"),
            // Apple VideoToolbox (macOS)
            Named("vtenc_h265_hw"), // Hardware-only variant
            Named("vtenc_h265"),    // May use software fallback
            // AMD AMF
            Named("amfh265enc"),
            // Windows Media Foundation hardware MFTs
            Plugin(MEDIA_FOUNDATION_PLUGIN),
            // V4L2 (Raspberry Pi 4+, embedded Linux)
            Named("v4l2h265enc"),
        ],
        Codec::AV1 => vec![
            // NVIDIA
            Named("nvautogpuav1enc"),
            Named("nvav1enc"),
            Named("nvd3d11av1enc"),
            // Intel QSV
            Named("qsvav1enc"),
            // VA-API (1.24+). Intel encodes AV1 only on the low-power (VDEnc)
            // entrypoint, so on Arc and Meteor Lake only `vaav1lpenc` exists.
            Named("vaav1enc"),
            Named("vaav1lpenc"),
            // AMD AMF
            Named("amfav1enc"),
            // No Media Foundation entry: GStreamer's `mediafoundation` plugin
            // has no AV1 encoder (H.264, H.265 and VP9 only, through 1.28).
        ],
        Codec::VP9 => vec![
            // Intel QSV
            Named("qsvvp9enc"),
            // VA-API (1.26+). Intel Gen11 and later encode VP9 only on the
            // low-power (VDEnc) entrypoint, which registers `vavp9lpenc`.
            Named("vavp9enc"),
            Named("vavp9lpenc"),
            // Windows Media Foundation hardware MFTs
            Plugin(MEDIA_FOUNDATION_PLUGIN),
            // V4L2 stateful encoders (embedded Linux, e.g. Rockchip/Amlogic)
            Named("v4l2vp9enc"),
        ],
        // NVENC, QSV, AMF, VideoToolbox and Media Foundation have no VP8
        // encoder element through 1.28.
        Codec::VP8 => vec![
            // VA-API (1.26+), full and low-power entrypoints as for VP9
            Named("vavp8enc"),
            Named("vavp8lpenc"),
            // V4L2 stateful encoders (Raspberry Pi 3 and older, embedded Linux)
            Named("v4l2vp8enc"),
        ],
    }
}

/// Get list of software encoders for the given codec.
fn get_software_encoder_list(codec: Codec) -> Vec<&'static str> {
    match codec {
        Codec::H264 => vec!["x264enc"],
        Codec::H265 => vec!["x265enc"],
        Codec::AV1 => vec![
            "svtav1enc", // SVT-AV1 (high quality, good performance)
            "av1enc",    // libaom (reference encoder, slower)
        ],
        Codec::VP9 => vec!["vp9enc"],
        Codec::VP8 => vec!["vp8enc"],
    }
}

/// Apply one encoder property from its text form, checked against the spec.
///
/// The bare `set_property_from_str` this replaces panics rather than fails on a
/// value the property's `GParamSpec` would have to clamp, and `bitrate`, `tune`
/// and `keyframe_interval` come from the flow definition — so that panic was
/// reachable straight from a request body (#769).
fn set_encoder_property(
    encoder: &gst::Element,
    property_name: &str,
    value: &str,
) -> Result<(), BlockBuildError> {
    set_property_checked(
        encoder,
        property_name,
        &PropertyValue::String(value.to_string()),
    )
    .map_err(|reason| BlockBuildError::InvalidProperty(format!("{}: {}", property_name, reason)))
}

/// Clamp a value the block derived from `bitrate` to its target's range.
///
/// A cap such as `max-bitrate`, or a kbps-to-bits/s conversion, can fall
/// outside the range of the property it is written to even when the client's
/// `bitrate` was in range. Refusing the flow over a number the operator never
/// supplied is wrong, so derived values are clamped here; the client's own
/// values still go through `set_encoder_property` and are refused (#769).
fn clamp_to_property_range(encoder: &gst::Element, property_name: &str, value: u64) -> u64 {
    let Some(pspec) = encoder.find_property(property_name) else {
        return value;
    };
    let (min, max) = if let Some(p) = pspec.downcast_ref::<gst::glib::ParamSpecUInt>() {
        (u64::from(p.minimum()), u64::from(p.maximum()))
    } else if let Some(p) = pspec.downcast_ref::<gst::glib::ParamSpecInt>() {
        (p.minimum().max(0) as u64, p.maximum().max(0) as u64)
    } else if let Some(p) = pspec.downcast_ref::<gst::glib::ParamSpecUInt64>() {
        (p.minimum(), p.maximum())
    } else if let Some(p) = pspec.downcast_ref::<gst::glib::ParamSpecInt64>() {
        (p.minimum().max(0) as u64, p.maximum().max(0) as u64)
    } else {
        return value;
    };
    value.clamp(min, max.max(min))
}

/// Default for `min_keyframe_request_interval_ms`: one forced keyframe per
/// second at most, which keeps WebRTC viewers' PLIs from driving the bitrate.
const DEFAULT_MIN_KEYFRAME_REQUEST_INTERVAL_MS: u64 = 1000;

/// Upper bound for `min_keyframe_request_interval_ms`. A longer floor would
/// leave a new WebRTC viewer without a picture for longer than the default
/// GOP, and keeps the value well inside the clock's range.
const MAX_MIN_KEYFRAME_REQUEST_INTERVAL_MS: u64 = 60_000;

/// `min_keyframe_request_interval_ms` from the block properties, in ms.
/// Missing or negative falls back to the default; 0 means no limit. Values
/// above 60000 are clamped to it.
fn parse_min_keyframe_request_interval_ms(properties: &HashMap<String, PropertyValue>) -> u64 {
    properties
        .get("min_keyframe_request_interval_ms")
        .and_then(|v| match v {
            PropertyValue::UInt(u) => Some(*u),
            PropertyValue::Int(i) if *i >= 0 => Some(*i as u64),
            _ => None,
        })
        .unwrap_or(DEFAULT_MIN_KEYFRAME_REQUEST_INTERVAL_MS)
        .min(MAX_MIN_KEYFRAME_REQUEST_INTERVAL_MS)
}

/// Rate-limit keyframes forced by downstream requests. WebRTC viewers send a
/// PLI on picture loss and webrtcsink converts each one into a force-keyunit
/// event. With no floor, a burst-induced loss spiral (big frame -> loss ->
/// PLI -> outsized IDR -> more loss -> more PLIs) makes the encoder emit
/// back-to-back keyframes and multiplies the burst it started from. A 1 s
/// floor (the block default) caps PLI-driven IDRs at one per second: new
/// viewers and genuine recoveries still get their keyframe quickly, but a PLI
/// storm can no longer drive the output to many times the target bitrate.
///
/// Only requests without a running time ("now") are limited; an early one is
/// held back until the floor runs out, not lost. Scheduled requests, such as
/// TAMS Output's keyframe on every point of its TAI segment grid, always
/// pass: the base-class `min-force-key-unit-interval` delayed them too and
/// moved segment boundaries off the grid. See `keyframe_requests`.
fn set_min_keyframe_request_interval(encoder: &gst::Element, interval_ms: u64) {
    keyframe_requests::install(encoder, interval_ms);
}

/// Set encoder properties based on the encoder type.
///
/// Values go in through their text form, which lets GStreamer's own deserializer
/// handle the type conversion; `set_encoder_property` adds the range and
/// writability check the raw setter signals by aborting the thread.
fn set_encoder_properties(
    encoder: &gst::Element,
    encoder_name: &str,
    bitrate: u32,
    quality_preset: &str,
    tune: &str,
    rate_control: RateControl,
    keyframe_interval: u32,
) -> Result<(), BlockBuildError> {
    let bitrate_str = bitrate.to_string();
    let keyframe_str = keyframe_interval.to_string();

    // Bitrate mapping (different encoders use different property names and units)
    let plugin_name = encoder.factory().and_then(|f| f.plugin_name());
    if is_media_foundation_plugin(plugin_name.as_deref()) {
        // Identified by plugin, not name: the plugin names its features per
        // device, `mf{codec}enc` and `mf{codec}device{N}enc`.
        set_mf_encoder_properties(
            encoder,
            encoder_name,
            bitrate,
            quality_preset,
            tune,
            rate_control,
        )?;
    } else if encoder_name.starts_with("x264") || encoder_name.starts_with("x265") {
        // x264/x265: bitrate in kbps
        set_encoder_property(encoder, "bitrate", &bitrate_str)?;
        // x264/x265: speed-preset
        let preset_nick = map_quality_preset_x264(quality_preset);
        set_encoder_property(encoder, "speed-preset", preset_nick)?;
        // x264/x265: tune - optimize for specific use case
        set_encoder_property(encoder, "tune", tune)?;
        // VBV buffer capacity in ms. Set explicitly instead of relying on the
        // upstream default (600 ms) so single frames cannot spike far above
        // the target bitrate — large frame bursts overflow shallow buffers on
        // constrained viewer paths (observed as bursty packet loss on WebRTC).
        if encoder.has_property("vbv-buf-capacity") {
            set_encoder_property(
                encoder,
                "vbv-buf-capacity",
                &BURST_VBV_WINDOW_MS.to_string(),
            )?;
        }
    } else if encoder_name.starts_with("nv") {
        // NVENC encoders: bitrate in kbps
        set_encoder_property(encoder, "bitrate", &bitrate_str)?;

        // NVENC: preset - different naming for nvautogpu* vs regular nv*
        // nvautogpu* uses p1-p7 (newer), regular nv* uses default/hp/hq (older)
        let preset_nick = if encoder_name.starts_with("nvautogpu") {
            map_quality_preset_nvenc_new(quality_preset)
        } else {
            map_quality_preset_nvenc_old(quality_preset)
        };
        if encoder.has_property("preset") {
            set_encoder_property(encoder, "preset", preset_nick)?;
        }

        // Rate control is `rate-control` on some nv* encoders and `rc-mode` on
        // others. Use whichever the element exposes: a name prefix covers only
        // nvautogpu*, and the nvd3d11*/nvav1enc encoders we also select would
        // otherwise fail the build on a property they lack (#769).
        let rc_property = ["rate-control", "rc-mode"]
            .into_iter()
            .find(|name| encoder.has_property(name));
        let rc_nick = match rate_control {
            RateControl::CQP => "cqp",
            RateControl::VBR => "vbr",
            RateControl::CBR => "cbr",
        };
        if let Some(rc_property) = rc_property {
            set_encoder_property(encoder, rc_property, rc_nick)?;
        } else {
            warn!(
                "{} has neither rate-control nor rc-mode; rate_control={} is not applied",
                encoder_name, rc_nick
            );
        }

        // NVENC defaults leave VBR excursions unconstrained: max-bitrate is
        // unset and vbv-buffer-size=0 ("NVENC default"), so single frames can
        // spike to ~10x the average frame size. Those frames leave the NIC as
        // line-rate packet bursts that overflow shallow buffers on constrained
        // viewer paths (observed as bursty packet loss on WebRTC outputs).
        // - max-bitrate (kbit/s): cap VBR at the peak (ignored in CBR mode)
        // - vbv-buffer-size (kbits): one VBV window of target bitrate,
        //   bounding how large any single frame can get
        let limits = BurstLimits::for_bitrate_kbps(bitrate);
        set_peak_bitrate_cap(encoder, limits)?;
        if encoder.has_property("vbv-buffer-size") {
            let vbv_size =
                clamp_to_property_range(encoder, "vbv-buffer-size", limits.vbv_bits / 1000);
            set_encoder_property(encoder, "vbv-buffer-size", &vbv_size.to_string())?;
        }

        // NVENC: Disable adaptive I-frame insertion to respect gop-size
        if encoder.has_property("i-adapt") {
            set_encoder_property(encoder, "i-adapt", "false")?;
        }

        // NVENC: Enable strict GOP mode for consistent keyframe intervals
        if encoder.has_property("strict-gop") {
            set_encoder_property(encoder, "strict-gop", "true")?;
        }

        // NVENC: Disable B-frames for simpler GOP structure (helps with keyframe consistency)
        if encoder.has_property("b-frames") {
            set_encoder_property(encoder, "b-frames", "0")?;
        }
    } else if encoder_name.starts_with("qsv") {
        // Intel QSV: bitrate in kbps
        set_encoder_property(encoder, "bitrate", &bitrate_str)?;
        // QSV: target-usage for quality/speed tradeoff (1=best quality, 7=fastest)
        let target_usage = map_quality_preset_qsv(quality_preset);
        set_encoder_property(encoder, "target-usage", &target_usage.to_string())?;
        // QSV: without low-latency the encoder holds several frames. Driven
        // by the tune, like VideoToolbox `realtime`, not by the quality preset.
        if let Some(low_latency) = qsv_low_latency(tune, |name| encoder.has_property(name)) {
            let value = if low_latency { "true" } else { "false" };
            set_encoder_property(encoder, "low-latency", value)?;
        }
        // QSV: `max-bitrate` is 0 unless set, which leaves VBR peaks
        // uncapped (#1902). Same peak as NVENC.
        set_peak_bitrate_cap(encoder, BurstLimits::for_bitrate_kbps(bitrate))?;
        set_listed_rate_control(encoder, encoder_name, rate_control)?;
    } else if encoder_name.starts_with("va") {
        // VA-API: bitrate in kbps. The keyframe interval goes to `key-int-max`
        // below, as for every encoder that names it so.
        set_encoder_property(encoder, "bitrate", &bitrate_str)?;
        // VA-API: the same 1-7 `target-usage` scale as QSV (#1903). Not every
        // va encoder has it.
        if encoder.has_property("target-usage") {
            let target_usage = map_quality_preset_qsv(quality_preset);
            set_encoder_property(encoder, "target-usage", &target_usage.to_string())?;
        }
        set_listed_rate_control(encoder, encoder_name, rate_control)?;
    } else if encoder_name.starts_with("amf") {
        // AMD AMF: bitrate in kbps
        set_encoder_property(encoder, "bitrate", &bitrate_str)?;
        // AMF: usage for quality preset
        let usage = map_quality_preset_amf(quality_preset);
        if encoder.has_property("usage") {
            set_encoder_property(encoder, "usage", usage)?;
        }
    } else if encoder_name.starts_with("vtenc") {
        // Apple VideoToolbox (macOS): bitrate property is in kbps
        set_encoder_property(encoder, "bitrate", &bitrate_str)?;
        // VideoToolbox: realtime mode disables frame buffering / lookahead.
        // That is a *latency* property, orthogonal to compression quality.
        // Strom is a live mixer/streamer (WebRTC/SRT), so drive it from the
        // low-latency tune (the same signal x264/x265 use), not the quality
        // preset — otherwise picking medium/slow would silently add encoder
        // latency in a live context.
        if encoder.has_property("realtime") {
            let realtime = tune == "zerolatency";
            set_encoder_property(encoder, "realtime", if realtime { "true" } else { "false" })?;
        }
        // VideoToolbox rate control. Measured on Apple Silicon hardware
        // (GStreamer 1.28, 720p30, 5 Mbit/s target, noise content):
        //
        // - ABR does NOT follow the bitrate: vtenc unconditionally sets
        //   kVTCompressionPropertyKey_Quality (property default 0.5) after
        //   AverageBitRate, and the hardware then encodes at constant quality
        //   and ignores the bitrate target entirely (~95 Mbit/s measured
        //   against a 5 Mbit/s target; a direct VTCompressionSession with the
        //   same settings minus Quality tracks the target fine). Upstream
        //   GStreamer bug.
        // - CBR uses a different VT key (ConstantBitRate) that IS honored in
        //   steady state.
        //
        // So map VBR to CBR too: a user asking for VBR means "roughly the
        // target bitrate", never "unbounded constant quality". CQP maps to
        // ABR, whose constant-quality behavior is exactly what CQP requests
        // (the encoder's `quality` property is the dial). Note: scene changes
        // still produce a multi-frame overshoot (~2-4 MB at 720p30) that no
        // exposed VT property bounds, in CBR as well — for strictly capped
        // bursts (e.g. WebRTC on constrained paths) use a software encoder
        // (x264 with VBV) via encoder_preference=software.
        if encoder.has_property("rate-control") {
            let rc = match rate_control {
                RateControl::CBR | RateControl::VBR => "cbr",
                RateControl::CQP => "abr",
            };
            set_encoder_property(encoder, "rate-control", rc)?;
        }
        // data-rate-limits (the VT counterpart of a VBV cap, 1.2x target over
        // a 0.5 s window). vtenc skips it in CBR mode, and on Apple Silicon
        // hardware it is accepted (noErr) but measured to have no effect even
        // in ABR. Still set it: it costs nothing where ignored and other
        // VideoToolbox backends may honor it on the ABR (CQP) path.
        if bitrate > 0 && encoder.has_property("data-rate-limits") {
            let max_kbps = bitrate.saturating_mul(12) / 10;
            set_encoder_property(encoder, "data-rate-limits", &format!("{},0.5", max_kbps))?;
        }
        // VideoToolbox: cap the wall-clock gap between keyframes in addition
        // to the frame-based max-keyframe-interval set below. WebRTC clients
        // need a keyframe to start decoding when they join, so an unbounded
        // wall-clock gap hurts join latency if the source runs slower than
        // expected. keyframe_interval is in frames; the block's convention
        // (see property docs) is "60 frames = 2 s at 30 fps", so derive the
        // ns cap at the same nominal 30 fps. Above 30 fps the frame cap fires
        // first (tighter); below it this duration holds the line.
        if keyframe_interval > 0 && encoder.has_property("max-keyframe-interval-duration") {
            let duration_ns = u64::from(keyframe_interval) * 1_000_000_000 / 30;
            set_encoder_property(
                encoder,
                "max-keyframe-interval-duration",
                &duration_ns.to_string(),
            )?;
        }
        // VideoToolbox defaults to allow-frame-reordering=true, which emits
        // B-frames. B-frames cause non-monotonic PTS in decode order —
        // rtph264pay uses PTS for RTP timestamps, so the RTP stream becomes
        // invalid and WebRTC clients (Chrome desktop especially) fail to
        // decode. Disable unconditionally: VT HW produces good quality at
        // streaming bitrates without B-frames.
        if encoder.has_property("allow-frame-reordering") {
            encoder.set_property("allow-frame-reordering", false);
        }
    } else if encoder_name.starts_with("v4l2") {
        // V4L2 encoders (Raspberry Pi, embedded Linux) take bitrate, rate
        // control and GOP size as V4L2 controls through `extra-controls`. A
        // control the driver lacks is skipped by the element with a warning.
        if encoder.has_property("extra-controls") {
            let controls = v4l2_extra_controls(bitrate, rate_control, keyframe_interval);
            info!("V4L2 encoder: extra-controls {}", controls);
            encoder.set_property("extra-controls", &controls);
        }
    } else if encoder_name == "svtav1enc" || encoder_name == "av1enc" {
        av1::set_av1_properties(
            encoder,
            encoder_name,
            bitrate,
            quality_preset,
            tune,
            keyframe_interval,
        )?;
    } else if encoder_name == "vp9enc" || encoder_name == "vp8enc" {
        set_vpx_properties(
            encoder,
            encoder_name,
            bitrate,
            quality_preset,
            tune,
            rate_control,
            keyframe_interval,
        )?;
    }

    // Keyframe interval (GOP size) - try different property names
    if keyframe_interval > 0 {
        if let Some(property) = keyframe_interval_property(|name| encoder.has_property(name)) {
            set_encoder_property(encoder, property, &keyframe_str)?;
        }
    }

    info!(
        "Set encoder properties: bitrate={} kbps, preset={}, tune={}, rate_control={:?}, gop={}",
        bitrate, quality_preset, tune, rate_control, keyframe_interval
    );

    Ok(())
}

/// libvpx `deadline` value for real-time mode: encode each frame within the
/// frame duration, using the `cpu-used` speed.
const VPX_DEADLINE_REALTIME: i64 = 1;

/// Upper bound on libvpx threads per encoder. Measured with `vp9enc` at
/// 1080p30 on 18 cores: 4 threads 134 fps, 8 threads 158 fps. Several encoders
/// often run in one Strom (one per rendition, one per flow), and libvpx
/// threads busy-wait for each other, so one encoder must not take every core.
const VPX_MAX_THREADS: usize = 4;

/// libvpx `cq-level` (0-63, lower is better) when `rate_control` is CQP. The
/// block has no quality setting, so this is a fixed default: 31 is Google's
/// recommended VP9 constant-quality level for 1080p. GStreamer's `end-usage`
/// offers libvpx's constrained quality (`cq`), not pure constant quality
/// (`q`), so `target-bitrate` stays the ceiling.
const VPX_CQ_LEVEL: i32 = 31;

/// Settings for libvpx (`vp8enc`, `vp9enc`) in a live flow.
///
/// libvpx defaults are tuned for off-line "best quality" and cannot keep up
/// with live 1080p: `deadline` 1 s per frame (`vp8enc` measured 18 fps at
/// 1080p on an M-series Mac), `lag-in-frames` 25 (~833 ms of look-ahead at
/// 30 fps), `vp8enc` single-threaded, `vp9enc` without row-based threading.
fn set_vpx_properties(
    encoder: &gst::Element,
    encoder_name: &str,
    bitrate: u32,
    quality_preset: &str,
    tune: &str,
    rate_control: RateControl,
    keyframe_interval: u32,
) -> Result<(), BlockBuildError> {
    let vp8 = encoder_name == "vp8enc";
    // Without this libvpx places a keyframe at most every 128 frames, and
    // a WebRTC viewer joining waits for one.
    if keyframe_interval > 0 {
        set_encoder_property(encoder, "keyframe-max-dist", &keyframe_interval.to_string())?;
    }
    // target-bitrate is in BITS/SEC, not kbps (gst-inspect-1.0 on 1.28:
    // "Target bitrate (in bits/sec)"). The block exposes kbps.
    let bitrate_bps = clamp_to_property_range(encoder, "target-bitrate", u64::from(bitrate) * 1000);
    set_encoder_property(encoder, "target-bitrate", &bitrate_bps.to_string())?;
    set_encoder_property(encoder, "end-usage", vpx_end_usage(rate_control))?;
    if rate_control == RateControl::CQP {
        set_encoder_property(encoder, "cq-level", &VPX_CQ_LEVEL.to_string())?;
    }

    // Real time for every preset a live flow can sustain; slow and veryslow
    // keep libvpx's "good" deadline for an operator who chose quality.
    if vpx_realtime(quality_preset) {
        encoder.set_property("deadline", VPX_DEADLINE_REALTIME);
    }
    let cpu_used = if vp8 {
        map_quality_preset_vp8enc(quality_preset)
    } else {
        map_quality_preset_vp9enc(quality_preset)
    };
    set_encoder_property(encoder, "cpu-used", &cpu_used.to_string())?;

    if vpx_no_lookahead(quality_preset, tune) {
        encoder.set_property("lag-in-frames", 0i32);
    }
    if vpx_error_resilient(vp8, tune) {
        set_encoder_property(encoder, "error-resilient", "default")?;
    }

    // vp8enc defaults to threads=0 (one thread): 84 fps against 136 fps with
    // 8 at 1080p. vp9enc's default differs between versions.
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    encoder.set_property("threads", vpx_threads(cores));
    // VP9: rows within a tile in parallel, 95 -> 158 fps at 1080p30. This is
    // what lets VP9 use its threads; tile-columns stays at its default (6,
    // log2), which libvpx caps to what the width allows (4 columns at 1080p).
    if encoder.has_property("row-mt") {
        encoder.set_property("row-mt", true);
    }
    Ok(())
}

/// Whether libvpx runs in real-time mode for `quality_preset`.
fn vpx_realtime(quality_preset: &str) -> bool {
    !matches!(quality_preset, "slow" | "veryslow")
}

/// Whether libvpx runs without look-ahead (`lag-in-frames=0`). ultrafast and
/// fast always do, as they did before VP8 was added: look-ahead costs the CPU
/// they are chosen to save. `tune=zerolatency` does for every preset, as it
/// turns off look-ahead on x264 and VideoToolbox.
fn vpx_no_lookahead(quality_preset: &str, tune: &str) -> bool {
    matches!(quality_preset, "ultrafast" | "fast") || tune == "zerolatency"
}

/// Whether libvpx gets `error-resilient=default`: VP8 under
/// `tune=zerolatency`, so a receiver recovers from a lost packet without
/// waiting for the next keyframe, as libwebrtc runs VP8. Not VP9: libwebrtc
/// does not enable it for non-SVC VP9, and it costs compression that a
/// recorder or HLS output pays for nothing.
fn vpx_error_resilient(vp8: bool, tune: &str) -> bool {
    vp8 && tune == "zerolatency"
}

/// libvpx threads for one encoder on a machine with `cores` cores: half the
/// cores, at most [`VPX_MAX_THREADS`], at least one.
fn vpx_threads(cores: usize) -> i32 {
    (cores / 2).clamp(1, VPX_MAX_THREADS) as i32
}

/// libvpx `end-usage` for the block's rate control. CQP maps to constrained
/// quality at [`VPX_CQ_LEVEL`].
fn vpx_end_usage(rate_control: RateControl) -> &'static str {
    match rate_control {
        RateControl::CBR => "cbr",
        RateControl::VBR => "vbr",
        RateControl::CQP => "cq",
    }
}

/// Set `rate-control` on a VA-API or QSV encoder, if the element lists the
/// mode. The va elements list only the modes the driver supports, so the values
/// differ between GPUs. A mode that is not listed leaves the element at its
/// default, with a warning.
fn set_listed_rate_control(
    encoder: &gst::Element,
    encoder_name: &str,
    rate_control: RateControl,
) -> Result<(), BlockBuildError> {
    let rc_nick = va_rate_control_nick(rate_control);
    if enum_property_has_nick(encoder, "rate-control", rc_nick) {
        set_encoder_property(encoder, "rate-control", rc_nick)?;
    } else {
        warn!(
            "{} does not offer rate-control={}; the element's default is used",
            encoder_name, rc_nick
        );
    }
    Ok(())
}

/// `rate-control` value for the block's rate control. The va and qsv elements
/// name these modes alike.
fn va_rate_control_nick(rate_control: RateControl) -> &'static str {
    match rate_control {
        RateControl::CBR => "cbr",
        RateControl::VBR => "vbr",
        RateControl::CQP => "cqp",
    }
}

/// Whether `property` is an enum on `element` that offers `nick`.
fn enum_property_has_nick(element: &gst::Element, property: &str, nick: &str) -> bool {
    element
        .find_property(property)
        .and_then(|pspec| {
            pspec
                .downcast_ref::<gst::glib::ParamSpecEnum>()
                .map(|p| p.enum_class().value_by_nick(nick).is_some())
        })
        .unwrap_or(false)
}

/// V4L2 `video_bitrate_mode` menu values (V4L2_MPEG_VIDEO_BITRATE_MODE_*).
const V4L2_BITRATE_MODE_VBR: i32 = 0;
const V4L2_BITRATE_MODE_CBR: i32 = 1;
const V4L2_BITRATE_MODE_CQ: i32 = 2;

/// `extra-controls` for a V4L2 encoder: bitrate in bits/s, rate control, and
/// the keyframe interval as the GOP size. Control names are the kernel's
/// control names as GStreamer spells them. Values are `int`: the element
/// skips a control whose value is of any other type.
fn v4l2_extra_controls(
    bitrate_kbps: u32,
    rate_control: RateControl,
    keyframe_interval: u32,
) -> gst::Structure {
    let bitrate_bps = i32::try_from(u64::from(bitrate_kbps) * 1000).unwrap_or(i32::MAX);
    let mode = match rate_control {
        RateControl::VBR => V4L2_BITRATE_MODE_VBR,
        RateControl::CBR => V4L2_BITRATE_MODE_CBR,
        RateControl::CQP => V4L2_BITRATE_MODE_CQ,
    };
    let mut controls = gst::Structure::builder("extra-controls")
        .field("video_bitrate", bitrate_bps)
        .field("video_bitrate_mode", mode)
        .build();
    if keyframe_interval > 0 {
        controls.set(
            "video_gop_size",
            i32::try_from(keyframe_interval).unwrap_or(i32::MAX),
        );
    }
    controls
}

/// Peak bitrate allowed in VBR, as a percentage of the target.
const BURST_PEAK_PERCENT: u64 = 120;

/// VBV (HRD) window: how much of the target bitrate one burst may take.
const BURST_VBV_WINDOW_MS: u64 = 500;

/// The block's burst policy in explicit units, for encoders whose defaults
/// leave single-frame excursions unbounded. Frames far above the average
/// leave the NIC as line-rate packet bursts that overflow shallow buffers on
/// constrained viewer paths (observed as bursty packet loss on WebRTC). Each
/// encoder branch converts these to its own property units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BurstLimits {
    /// VBR peak cap, bits per second (1000-based, as the block's `bitrate`).
    peak_bits_per_sec: u64,
    /// VBV buffer, bits: one [`BURST_VBV_WINDOW_MS`] window of target bitrate.
    vbv_bits: u64,
}

impl BurstLimits {
    fn for_bitrate_kbps(bitrate_kbps: u32) -> Self {
        let bits_per_sec = u64::from(bitrate_kbps) * 1000;
        Self {
            peak_bits_per_sec: bits_per_sec * BURST_PEAK_PERCENT / 100,
            vbv_bits: bits_per_sec * BURST_VBV_WINDOW_MS / 1000,
        }
    }
}

/// Write the VBR peak of `limits` to `max-bitrate` (kbit/s), where the element
/// has that property. The peak is derived from `bitrate`, so it is clamped to
/// the property's range rather than refused.
fn set_peak_bitrate_cap(
    encoder: &gst::Element,
    limits: BurstLimits,
) -> Result<(), BlockBuildError> {
    if encoder.has_property("max-bitrate") {
        let max_bitrate =
            clamp_to_property_range(encoder, "max-bitrate", limits.peak_bits_per_sec / 1000);
        set_encoder_property(encoder, "max-bitrate", &max_bitrate.to_string())?;
    }
    Ok(())
}

/// The encoded media type `codec` produces, as it appears in an encoder's
/// source pad template.
fn codec_media_type(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "video/x-h264",
        Codec::H265 => "video/x-h265",
        Codec::AV1 => "video/x-av1",
        Codec::VP9 => "video/x-vp9",
        Codec::VP8 => "video/x-vp8",
    }
}

/// The property that takes the keyframe interval in frames, by the names
/// encoders use for it: `key-int-max` (x264/x265, VA-API), `gop-size` (NVENC,
/// QSV, AMF, Media Foundation), `keyint-max`, and `max-keyframe-interval`
/// (Apple VideoToolbox). libvpx's `keyframe-max-dist` is set with the other
/// libvpx settings (see `set_vpx_properties`).
fn keyframe_interval_property(has_property: impl Fn(&str) -> bool) -> Option<&'static str> {
    [
        "key-int-max",
        "gop-size",
        "keyint-max",
        "max-keyframe-interval",
    ]
    .into_iter()
    .find(|name| has_property(name))
}

/// The value for a QSV encoder's `low-latency` property, or `None` when the
/// element has no such property and nothing is to be set.
fn qsv_low_latency(tune: &str, has_property: impl Fn(&str) -> bool) -> Option<bool> {
    has_property("low-latency").then(|| tune == "zerolatency")
}

/// Map quality preset to x264/x265 speed-preset enum nick (string value for enum lookup).
fn map_quality_preset_x264(quality_preset: &str) -> &str {
    match quality_preset {
        "ultrafast" => "ultrafast",
        "fast" => "fast",
        "slow" => "slow",
        "veryslow" => "veryslow",
        _ => "medium", // default
    }
}

/// Map quality preset to x264/x265 speed-preset enum value (for testing).
/// Values: 0=none, 1=ultrafast, 2=superfast, 3=veryfast, 4=faster, 5=fast,
///         6=medium, 7=slow, 8=slower, 9=veryslow, 10=placebo
#[cfg(test)]
fn map_quality_preset_x264_enum(quality_preset: &str) -> i32 {
    match quality_preset {
        "ultrafast" => 1,
        "fast" => 5,
        "slow" => 7,
        "veryslow" => 9,
        _ => 6, // medium (default)
    }
}

/// Map quality preset to NVENC preset enum nick (p1-p7 style for nvautogpu* encoders).
fn map_quality_preset_nvenc_new(quality_preset: &str) -> &str {
    match quality_preset {
        "ultrafast" => "p1", // fastest
        "fast" => "p3",      // fast
        "slow" => "p6",      // slower
        "veryslow" => "p7",  // slowest
        _ => "p4",           // medium (default)
    }
}

/// Map quality preset to NVENC preset enum nick (old style for regular nv* encoders).
fn map_quality_preset_nvenc_old(quality_preset: &str) -> &str {
    match quality_preset {
        "ultrafast" => "hp",            // high performance (fastest)
        "fast" => "low-latency-hp",     // low latency high performance
        "slow" => "hq",                 // high quality
        "veryslow" => "low-latency-hq", // low latency high quality
        _ => "default",                 // default (medium)
    }
}

/// Map quality preset to NVENC preset enum value (for testing).
/// Values: 8=p1 (fastest), 9=p2, 10=p3, 11=p4 (medium), 12=p5, 13=p6, 14=p7 (slowest)
#[cfg(test)]
fn map_quality_preset_nvenc_enum(quality_preset: &str) -> i32 {
    match quality_preset {
        "ultrafast" => 8, // p1 - fastest
        "fast" => 10,     // p3 - fast
        "slow" => 13,     // p6 - slower
        "veryslow" => 14, // p7 - slowest
        _ => 11,          // p4 - medium (default)
    }
}

/// Map quality preset to Intel QSV target-usage (1=best quality, 7=fastest).
fn map_quality_preset_qsv(quality_preset: &str) -> u32 {
    match quality_preset {
        "ultrafast" => 7,
        "fast" => 5,
        "slow" => 2,
        "veryslow" => 1,
        _ => 4, // medium
    }
}

/// Map quality preset to AMD AMF usage.
fn map_quality_preset_amf(quality_preset: &str) -> &str {
    match quality_preset {
        "ultrafast" => "lowlatency",
        "fast" => "lowlatency",
        "slow" => "quality",
        "veryslow" => "quality",
        _ => "transcoding", // balanced
    }
}

/// Map quality preset to VP9 cpu-used. Real-time speeds run 5-9 in libvpx;
/// measured at 1080p30 (18-core Mac): 5 158 fps, 6 207, 7 228, 8 251. On noise
/// content 5 reaches only 32 fps, 7 64, so the live presets start at 6.
/// slow and veryslow use the "good" deadline, where 0-5 apply.
fn map_quality_preset_vp9enc(quality_preset: &str) -> i32 {
    match quality_preset {
        "ultrafast" => 8,
        "fast" => 7,
        "slow" => 1,
        "veryslow" => 0,
        _ => 6, // medium
    }
}

/// Map quality preset to VP8 cpu-used. In real-time mode a negative value is
/// a fixed speed (a positive one lets libvpx adapt it to the frame budget);
/// -6 is what libwebrtc uses on desktop. slow and veryslow use the "good"
/// deadline.
fn map_quality_preset_vp8enc(quality_preset: &str) -> i32 {
    match quality_preset {
        "ultrafast" => -8,
        "fast" => -6,
        "slow" => 1,
        "veryslow" => 0,
        _ => -4, // medium
    }
}

/// Get codec-specific caps string for capsfilter, given a profile selection.
///
/// For H.264/H.265: pins `profile=<name>` on the capsfilter. [`Profile::Auto`]
/// resolves to the codec's 8-bit 4:2:0 profile; [`Profile::None`] adds no
/// profile field and lets the encoder negotiate freely with downstream.
/// For AV1/VP9: caps only contain the codec media type; the profile is kept
/// by constraining the encoder's input instead (see [`base_profile_input_caps`]).
///
/// The pinned field is what keeps the output 4:2:0. It propagates back up
/// through the parser to the encoder, which picks an input format that can
/// produce the profile; without it the encoder follows whatever pixel format
/// arrives and a 4:2:2, 4:4:4 or 10-bit input escalates the output profile.
fn get_codec_caps_string(codec: Codec, profile: Profile) -> String {
    let media_type = codec_media_type(codec);
    if matches!(codec, Codec::AV1 | Codec::VP9 | Codec::VP8) {
        return media_type.to_string();
    }
    match pinned_profile(codec, profile) {
        None => format!("{},alignment=au", media_type),
        Some(p) => format!("{},alignment=au,profile={}", media_type, p),
    }
}

/// The `profile` caps value the capsfilter pins for `codec`, if any.
/// [`Profile::Auto`] resolves to the codec's 8-bit 4:2:0 profile; AV1 and
/// VP9 pin none.
fn pinned_profile(codec: Codec, profile: Profile) -> Option<&'static str> {
    let auto = match codec {
        // High rather than Main: same 8-bit 4:2:0, better compression, and
        // every H.264 target that takes Main takes High.
        Codec::H264 => Profile::High,
        Codec::H265 => Profile::Main,
        Codec::AV1 | Codec::VP9 | Codec::VP8 => return None,
    };
    let effective = if profile == Profile::Auto {
        auto
    } else {
        profile
    };
    effective.as_caps_str()
}

/// True for the profiles whose output is 8-bit 4:2:0: [`Profile::Auto`] and
/// the 8-bit 4:2:0 ones. False for [`Profile::None`], where the encoder follows
/// its input, and for the 10-bit, 4:2:2 and 4:4:4 profiles.
fn encodes_8bit_420(profile: Profile) -> bool {
    matches!(
        profile,
        Profile::Auto
            | Profile::ConstrainedBaseline
            | Profile::Baseline
            | Profile::Main
            | Profile::High
            | Profile::MainStillPicture
    )
}

/// 8-bit 4:2:0 raw formats: the input that gives VP9 profile 0 and AV1 Main.
const BASE_PROFILE_FORMATS: [&str; 3] = ["I420", "YV12", "NV12"];

/// Input caps that keep a VP9 or AV1 encoder on its 8-bit 4:2:0 base profile
/// (VP9 profile 0, AV1 Main), or `None` when no constraint applies.
///
/// H.264/H.265 get this from the profile pinned after the encoder (see
/// [`get_codec_caps_string`]); `vp9enc` instead fails with "Invalid vpx
/// profile" on a pinned profile, and follows whatever format arrives, so a
/// 4:4:4 input gives VP9 profile 1 or AV1 High (#1176).
///
/// The caps come from the encoder's sink template. System-memory structures
/// keep only [`BASE_PROFILE_FORMATS`], since the 4:2:0 formats each encoder
/// takes differ (`vp9enc` takes `I420`, not `NV12`). GPU-memory structures are
/// kept as they are, so `videoconvert` still passes GPU memory through (#1104).
/// [`Profile::None`] keeps free negotiation.
fn base_profile_input_caps(
    codec: Codec,
    profile: Profile,
    encoder: &gst::Element,
) -> Option<gst::Caps> {
    if !matches!(codec, Codec::VP9 | Codec::AV1) || profile == Profile::None {
        return None;
    }
    let template = encoder.pad_template("sink")?.caps().clone();
    let caps = constrain_system_memory_formats(&template, &BASE_PROFILE_FORMATS);
    if caps.is_none() {
        warn!(
            "{} takes no 8-bit 4:2:0 format in system memory; its output profile follows the input",
            encoder
                .factory()
                .map(|f| f.name().to_string())
                .unwrap_or_default()
        );
    }
    caps
}

/// Input caps that keep the VideoToolbox H.264 encoders on NV12, or `None` for
/// any other encoder.
///
/// `vtenc` takes no 8-bit RGB, so `videoconvert` turns the RGBA of a GL mixer
/// into a 16-bit format (`ARGB64_BE` in the flows that failed). VideoToolbox
/// converts that to 4:2:0 itself, and the conversion fails at random with
/// -12905, which ends the encoder (see `docs/UPSTREAM_NOTES.md`). The encoders
/// write 8-bit 4:2:0 from every input format, so NV12 loses nothing.
///
/// `None` as well where `vtenc` cannot take NV12 at all, which leaves the
/// 16-bit input: an encoder that may fail beats one that always does.
fn vtenc_h264_input_caps(encoder_name: &str, encoder: &gst::Element) -> Option<gst::Caps> {
    if !matches!(encoder_name, "vtenc_h264" | "vtenc_h264_hw") {
        return None;
    }
    let macos = sysinfo::System::os_version().unwrap_or_default();
    let plugin = encoder
        .factory()
        .and_then(|factory| factory.plugin())
        .map(|plugin| plugin.version().to_string())
        .unwrap_or_default();
    if vtenc_refuses_nv12(&macos, &plugin) {
        warn!(
            "{} in GStreamer {} cannot encode NV12 on macOS {}, and may stop at random on other \
             input. Upgrade GStreamer to 1.28.10 or later",
            encoder_name, plugin, macos
        );
        return None;
    }
    let template = encoder.pad_template("sink")?.caps().clone();
    constrain_system_memory_formats(&template, &["NV12"])
}

/// Whether `vtenc` fails on its first NV12 frame with
/// `CVPixelBufferCreateWithPlanarBytes failed: -6661`: on macOS 27.3 and later,
/// with an `applemedia` plugin before 1.28.10. A version that cannot be read
/// counts as one that works.
fn vtenc_refuses_nv12(macos: &str, plugin: &str) -> bool {
    let parse = |version: &str| -> Option<Vec<u32>> {
        version.split('.').map(|part| part.parse().ok()).collect()
    };
    match (parse(macos), parse(plugin)) {
        (Some(macos), Some(plugin)) => macos >= vec![27, 3] && plugin < vec![1, 28, 10],
        _ => false,
    }
}

/// `template` with its system-memory raw video limited to `formats` and
/// everything else kept, or `None` when no system-memory structure takes one
/// of them.
fn constrain_system_memory_formats(
    template: &gst::CapsRef,
    formats: &[&'static str],
) -> Option<gst::Caps> {
    let mut caps = gst::Caps::new_empty();
    let mut constrained = false;
    for (structure, features) in template.iter_with_features() {
        let system_memory =
            features.is_any() || features.contains(gst::CAPS_FEATURE_MEMORY_SYSTEM_MEMORY);
        if structure.name() != "video/x-raw" || !system_memory {
            caps.get_mut()
                .unwrap()
                .append_structure_full(structure.to_owned(), Some(features.to_owned()));
            continue;
        }
        let accepted: Vec<&str> = formats
            .iter()
            .copied()
            .filter(|format| match structure.value("format") {
                Ok(value) => format.to_value().intersect(value).is_some(),
                Err(_) => true,
            })
            .collect();
        if accepted.is_empty() {
            continue;
        }
        let mut structure = structure.to_owned();
        structure.set("format", gst::List::new(accepted));
        caps.get_mut()
            .unwrap()
            .append_structure_full(structure, Some(features.to_owned()));
        constrained = true;
    }
    constrained.then_some(caps)
}

/// Parse the `profile` property. Unknown / missing values fall back to the
/// enum's `Default` ([`Profile::Auto`]).
fn parse_profile(properties: &HashMap<String, PropertyValue>) -> Profile {
    properties
        .get("profile")
        .and_then(|v| match v {
            PropertyValue::String(s) => {
                let parsed = Profile::from_property_str(s);
                if parsed.is_none() {
                    warn!(
                        "videoenc: invalid profile value '{}', falling back to default",
                        s
                    );
                }
                parsed
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// Get metadata for VideoEncoder block (for UI/API).
pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![videoenc_definition()]
}

/// Get VideoEncoder block definition (metadata only).
fn videoenc_definition() -> BlockDefinition {
    BlockDefinition {
        id: "builtin.videoenc".to_string(),
        name: "Video Encoder".to_string(),
        description: "Video encoder with automatic hardware acceleration selection. Supports H.264, H.265, AV1, VP9 and VP8 with automatic selection of NVIDIA NVENC, Intel QSV, VA-API, Apple VideoToolbox, AMD AMF, Windows Media Foundation, V4L2, or software encoders.".to_string(),
        category: "Video".to_string(),
        exposed_properties: vec![
            ExposedProperty {
                name: CODEC_PROPERTY.to_string(),
                label: "Codec".to_string(),
                description: "Video codec to encode to".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: CODEC_H264.to_string(), label: Some("H.264 / AVC".to_string()), visible_when: None },
                        EnumValue { value: CODEC_H265.to_string(), label: Some("H.265 / HEVC".to_string()), visible_when: None },
                        EnumValue { value: CODEC_AV1.to_string(), label: Some("AV1".to_string()), visible_when: None },
                        EnumValue { value: CODEC_VP9.to_string(), label: Some("VP9".to_string()), visible_when: None },
                        EnumValue { value: CODEC_VP8.to_string(), label: Some("VP8".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String(CODEC_H264.to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: CODEC_PROPERTY.to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "profile".to_string(),
                label: "Profile".to_string(),
                description: "Codec profile of the encoded output. Auto: High for H.264, Main for H.265, 8-bit 4:2:0 for VP9 and AV1, which every common player decodes. None: the encoder follows the input format.".to_string(),
                property_type: PropertyType::Enum {
                    values: Profile::block_enum_values(),
                },
                default_value: Some(PropertyValue::String(
                    Profile::default().as_property_str().to_string(),
                )),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "profile".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: Some(PropertyCondition::one_of_strings(
                    CODEC_PROPERTY,
                    CODECS_WITH_PROFILE,
                )),
            },
            ExposedProperty {
                name: "level".to_string(),
                label: "Level".to_string(),
                description: "H.264 level of the encoded output. None (default): the encoder picks the level and changes it with the input. A fixed level, or Auto (the lowest of 4.2, 5.1 and 5.2 that fits the first input), keeps it the same when the input changes size mid-stream, for players that cannot follow a level change. Applies to VideoToolbox and x264 only.".to_string(),
                property_type: PropertyType::Enum {
                    values: H264Level::block_enum_values(),
                },
                default_value: Some(PropertyValue::String(
                    H264Level::default().as_property_str().to_string(),
                )),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "level".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: Some(PropertyCondition::one_of_strings(CODEC_PROPERTY, &[CODEC_H264])),
            },
            ExposedProperty {
                name: "encoder_preference".to_string(),
                label: "Encoder Preference".to_string(),
                description: "Prefer hardware or software encoding".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "auto".to_string(), label: Some("Auto (Hardware first, then software)".to_string()), visible_when: None },
                        EnumValue { value: "hardware".to_string(), label: Some("Hardware Only".to_string()), visible_when: None },
                        EnumValue { value: "software".to_string(), label: Some("Software Only".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("auto".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "encoder_preference".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "bitrate".to_string(),
                label: "Bitrate (kbps)".to_string(),
                description: "Target bitrate in kilobits per second (100-100000 kbps)".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(4000)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "bitrate".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "quality_preset".to_string(),
                label: "Quality Preset".to_string(),
                description: "Encoding quality/speed tradeoff. Slower presets provide better quality at same bitrate.".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "ultrafast".to_string(), label: Some("Ultra Fast".to_string()), visible_when: None },
                        EnumValue { value: "fast".to_string(), label: Some("Fast".to_string()), visible_when: None },
                        EnumValue { value: "medium".to_string(), label: Some("Medium".to_string()), visible_when: None },
                        EnumValue { value: "slow".to_string(), label: Some("Slow".to_string()), visible_when: None },
                        EnumValue { value: "veryslow".to_string(), label: Some("Very Slow".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("ultrafast".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "quality_preset".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "tune".to_string(),
                label: "Tune".to_string(),
                description: "Encoder tuning (x264/x265). Zero latency minimizes delay, and sets QSV low-latency, VideoToolbox real-time, live software AV1 and VP8 resilience.".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "zerolatency".to_string(), label: Some("Zero Latency (streaming/real-time)".to_string()), visible_when: None },
                        EnumValue { value: "film".to_string(), label: Some("Film (high quality)".to_string()), visible_when: None },
                        EnumValue { value: "animation".to_string(), label: Some("Animation".to_string()), visible_when: None },
                        EnumValue { value: "grain".to_string(), label: Some("Grain (preserve film grain)".to_string()), visible_when: None },
                        EnumValue { value: "stillimage".to_string(), label: Some("Still Image".to_string()), visible_when: None },
                        EnumValue { value: "fastdecode".to_string(), label: Some("Fast Decode".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("zerolatency".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "tune".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "rate_control".to_string(),
                label: "Rate Control".to_string(),
                description: "Rate control mode for encoding. CQP on VP8/VP9 is a fixed quality (cq-level 31), capped at the bitrate.".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "vbr".to_string(), label: Some("VBR (Variable Bitrate)".to_string()), visible_when: None },
                        EnumValue { value: "cbr".to_string(), label: Some("CBR (Constant Bitrate)".to_string()), visible_when: None },
                        EnumValue { value: "cqp".to_string(), label: Some("CQP (Constant Quality)".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("vbr".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "rate_control".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "keyframe_interval".to_string(),
                label: "Keyframe Interval".to_string(),
                description: "GOP size (keyframe interval) in frames. 0 = automatic. Typical: 60 frames = 2 seconds at 30fps. Range: 0-600.".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(60)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "keyframe_interval".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "min_keyframe_request_interval_ms".to_string(),
                label: "Min Keyframe Request Interval (ms)".to_string(),
                description: "Shortest time between keyframes forced by immediate requests (WebRTC PLIs), in ms, 0-60000. Scheduled requests always pass. 0 = no limit.".to_string(),
                property_type: PropertyType::UInt,
                default_value: Some(PropertyValue::UInt(DEFAULT_MIN_KEYFRAME_REQUEST_INTERVAL_MS)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "min_keyframe_request_interval_ms".to_string(),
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
                name: "video_in".to_string(),
                media_type: MediaType::Video,
                internal_element_id: "input".to_string(),
                internal_pad_name: "sink".to_string(),
            }],
            outputs: vec![ExternalPad {
                label: None,
                name: "encoded_out".to_string(),
                media_type: MediaType::Video,
                internal_element_id: "capsfilter".to_string(),
                internal_pad_name: "src".to_string(),
            }],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: Some("🎞".to_string()),
            width: Some(1.5),
            height: Some(2.5),
            ..Default::default()
        }),
    }
}

mod av1;
mod keyframe_requests;
mod level;
mod mediafoundation;
mod selection;
mod svtav1_version;
#[cfg(test)]
use av1::{
    svtav1_intra_period, svtav1_live_parameters, SVTAV1_LIVE_PARAMETERS, SVTAV1_LIVE_PARAMETERS_V4,
};
use level::{applied_h264_level, parse_h264_level};
use mediafoundation::{
    is_media_foundation_plugin, set_mf_encoder_properties, MEDIA_FOUNDATION_PLUGIN,
};
use selection::{choose_encoder, named, registry_snapshot, Candidate, EncoderOutput};
#[cfg(test)]
use svtav1_version::svtav1_library_version;

#[cfg(test)]
mod tests;
