//! `audio_enc_out_k`: each audio track of the MPEG-TS/SRT input as it arrived,
//! beside the decoded `audio_out_k` (`encoded_audio_outputs`, decode mode).
//!
//! The block's `decodebin` stops at the encoded audio, so both outputs come
//! from its one retimed `tsdemux`. In arrival order each track then splits in
//! a `tee`:
//! ```text
//! tee -> queue (audio_enc_output_k) -> [external audio_enc_out_k]
//!     -> decodebin -> audioconvert -> audioresample -> queue (audio_output_k)
//! ```
//! The tee takes the demuxer's pad, so output k carries one stream on both
//! pads. A demuxer pad feeds one track, so each stream is decoded once.
//!
//! With `map_audio_by_pid` several outputs can carry one stream, so the decoder
//! belongs to the stream (see [`super::audio_by_pid`]), and a track is its two
//! ends:
//! ```text
//! -> queue (audio_enc_output_k) -> [external audio_enc_out_k]
//! -> audioconvert -> audioresample -> queue (audio_output_k)
//! ```
//!
//! Both outputs end in a `queue`: a queue whose source pad nothing is linked
//! to is not reported as a stall (see `gst::pipeline::health`), so either one
//! may be left unconnected.
//!
//! With `encoded_audio_codec: "aac"` the tracks are built as in PID order in
//! either order, since each stream then needs its own decoder and encoder (see
//! [`super::aac_output`]).

use super::{activate_decodebin_on_event, audio_convert_chain, prepare_idle_decodebin};
use crate::blocks::BlockBuildError;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom_types::block::{
    ExternalPad, DEFAULT_MPEGTSSRT_ENCODED_AUDIO_CODEC, DEFAULT_MPEGTSSRT_ENCODED_AUDIO_OUTPUTS,
};
use strom_types::{element::ElementPadRef, MediaType, PropertyValue};
use tracing::error;

pub(super) const PROPERTY: &str = "encoded_audio_outputs";
pub(super) const CODEC_PROPERTY: &str = "encoded_audio_codec";

/// Whether `audio_enc_out_k` is always to be AAC-LC 48 kHz (see
/// [`super::aac_output`]). False without the outputs.
pub(super) fn always_aac(
    properties: &HashMap<String, PropertyValue>,
) -> Result<bool, BlockBuildError> {
    if !enabled(properties) {
        return Ok(false);
    }
    let value = match properties.get(CODEC_PROPERTY) {
        Some(PropertyValue::String(s)) => s.as_str(),
        _ => DEFAULT_MPEGTSSRT_ENCODED_AUDIO_CODEC,
    };
    match value {
        "as_arrived" => Ok(false),
        "aac" => Ok(true),
        other => Err(BlockBuildError::InvalidConfiguration(format!(
            "Invalid {}: {}",
            CODEC_PROPERTY, other
        ))),
    }
}

/// Whether the block has `audio_enc_out_k`: asked for, and in decode mode.
pub(super) fn enabled(properties: &HashMap<String, PropertyValue>) -> bool {
    let flag = |name: &str, default: bool| match properties.get(name) {
        Some(PropertyValue::Bool(b)) => *b,
        _ => default,
    };
    flag("decode", true) && flag(PROPERTY, DEFAULT_MPEGTSSRT_ENCODED_AUDIO_OUTPUTS)
}

pub(super) fn external_pad(index: usize) -> ExternalPad {
    ExternalPad {
        label: Some(format!("E{}", index)),
        name: format!("audio_enc_out_{}", index),
        media_type: MediaType::Audio,
        internal_element_id: format!("audio_enc_output_{}", index),
        internal_pad_name: "src".to_string(),
    }
}

/// Make `decodebin` expose audio as the demuxer gives it, undecoded.
pub(super) fn stop_at_encoded_audio(decodebin: &gst::Element) {
    decodebin.connect("autoplug-continue", false, |args| {
        // A signal handler must not panic: unreadable caps carry on.
        let encoded_audio = args
            .get(2)
            .and_then(|v| v.get::<gst::Caps>().ok())
            .and_then(|caps| {
                caps.structure(0).map(|s| {
                    let name = s.name();
                    name.starts_with("audio/") && name != "audio/x-raw"
                })
            })
            .unwrap_or(false);
        Some((!encoded_audio).to_value())
    });
}

/// The elements of one track.
pub(super) struct Track {
    pub(super) tee: gst::Element,
    pub(super) elements: Vec<(String, gst::Element)>,
    pub(super) internal_links: Vec<(ElementPadRef, ElementPadRef)>,
}

pub(super) fn build_track(instance_id: &str, index: usize) -> Result<Track, BlockBuildError> {
    let make = |factory: &str, id: &str| {
        gst::ElementFactory::make(factory)
            .name(id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", factory, e)))
    };
    let tee_id = format!("{}:audio_enc_tee_{}", instance_id, index);
    let encoded_id = format!("{}:audio_enc_output_{}", instance_id, index);
    let decodebin_id = format!("{}:audio_decodebin_{}", instance_id, index);
    let output_id = format!("{}:audio_output_{}", instance_id, index);

    let tee = make("tee", &tee_id)?;
    tee.set_property("allow-not-linked", true);
    let encoded = make("queue", &encoded_id)?;
    let decodebin = make("decodebin", &decodebin_id)?;
    let output = make("queue", &output_id)?;
    let (head, chain) = audio_convert_chain(instance_id, index)?;
    let input = tee
        .static_pad("sink")
        .ok_or_else(|| BlockBuildError::ElementCreation("tee has no sink pad".to_string()))?;

    // A track the feed does not have must not hold the flow out of PLAYING.
    prepare_idle_decodebin(&decodebin);
    activate_decodebin_on_event(&input, &decodebin, instance_id, false);

    let head = head.downgrade();
    let label = instance_id.to_string();
    decodebin.connect_pad_added(move |_, pad| {
        let Some(head) = head.upgrade() else {
            return;
        };
        if head.is_linked() {
            return;
        }
        if let Err(e) = pad.link(&head) {
            error!(
                "MPEGTSSRT Input {}: Failed to link decoded audio pad {}: {:?}",
                label,
                pad.name(),
                e
            );
        }
    });

    let internal_links = vec![
        (
            ElementPadRef::pad(&tee_id, "src_0"),
            ElementPadRef::pad(&encoded_id, "sink"),
        ),
        (
            ElementPadRef::pad(&tee_id, "src_1"),
            ElementPadRef::pad(&decodebin_id, "sink"),
        ),
        (
            ElementPadRef::pad(&chain[0].0, "src"),
            ElementPadRef::pad(&chain[1].0, "sink"),
        ),
        (
            ElementPadRef::pad(&chain[1].0, "src"),
            ElementPadRef::pad(&output_id, "sink"),
        ),
    ];
    let mut elements = vec![
        (tee_id, tee.clone()),
        (encoded_id, encoded),
        (decodebin_id, decodebin),
    ];
    elements.extend(chain);
    elements.push((output_id, output));

    Ok(Track {
        tee,
        elements,
        internal_links,
    })
}

/// The elements of one track in PID order.
pub(super) struct PidTrack {
    /// Where the stream's decoded sound links.
    pub(super) decoded: gst::Pad,
    /// Where the stream links as it arrived.
    pub(super) encoded: gst::Pad,
    pub(super) elements: Vec<(String, gst::Element)>,
    pub(super) internal_links: Vec<(ElementPadRef, ElementPadRef)>,
}

pub(super) fn build_pid_track(
    instance_id: &str,
    index: usize,
) -> Result<PidTrack, BlockBuildError> {
    let queue = |id: &str| {
        gst::ElementFactory::make("queue")
            .name(id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("queue: {}", e)))
    };
    let encoded_id = format!("{}:audio_enc_output_{}", instance_id, index);
    let output_id = format!("{}:audio_output_{}", instance_id, index);
    let encoded = queue(&encoded_id)?;
    let output = queue(&output_id)?;
    let (decoded, chain) = audio_convert_chain(instance_id, index)?;
    let encoded_sink = encoded
        .static_pad("sink")
        .ok_or_else(|| BlockBuildError::ElementCreation("queue has no sink pad".to_string()))?;

    let internal_links = vec![
        (
            ElementPadRef::pad(&chain[0].0, "src"),
            ElementPadRef::pad(&chain[1].0, "sink"),
        ),
        (
            ElementPadRef::pad(&chain[1].0, "src"),
            ElementPadRef::pad(&output_id, "sink"),
        ),
    ];
    let mut elements = vec![(encoded_id, encoded)];
    elements.extend(chain);
    elements.push((output_id, output));

    Ok(PidTrack {
        decoded,
        encoded: encoded_sink,
        elements,
        internal_links,
    })
}
