//! Built-in block definitions organized by protocol/function.

pub mod aes67;
pub mod audio_bridge;
pub mod audioanalyzer;
pub mod audioenc;
pub mod audioformat;
pub mod audiogain;
pub mod audioprocessor;
pub mod audiorouter;
pub(crate) mod branch_guard;
pub mod compositor;
pub mod decklink;
pub(crate) mod decode_chain;
pub mod devicesrc;
#[cfg(feature = "efp")]
pub mod efpsrt;
#[cfg(feature = "efp")]
pub mod efpsrt_input;
pub mod html_input;
pub(crate) mod inputs;
pub mod inter;
pub mod latency;
pub mod live_recorder;
pub mod liveaudiorouter;
pub mod local_output;
pub mod loudness;
pub mod mediaplayer;
pub mod meter;
pub mod mixer;
pub mod mpegtssrt;
pub mod mpegtssrt_input;
pub mod ndi;
pub mod recorder;
pub mod reference_timestamp;
pub(crate) mod refusal;
pub mod rtmp;
pub mod spectrum;
pub(crate) mod srt_sink;
pub(crate) mod srt_uri_check;
pub mod strip_switcher;
pub mod tams_output;
pub mod thumbnail;
pub mod time_offset;
pub mod videoenc;
pub mod videoformat;
pub mod vision_mixer;
pub(crate) mod webrtc_props;
pub mod webrtc_reconnect;
pub(crate) mod webrtcsink_keyframe_gate;
pub(crate) mod webrtcsink_profile_filter;
pub(crate) mod webrtcsink_pt_restore;
pub mod whep;
pub mod whip;

use crate::blocks::BlockBuilder;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use strom_types::BlockDefinition;

/// A built-in block definition by id. The catalog is built once per process,
/// so this is cheap enough for every flow start and every link.
pub fn builtin_definition(id: &str) -> Option<&'static BlockDefinition> {
    static CATALOG: LazyLock<HashMap<String, BlockDefinition>> = LazyLock::new(|| {
        get_all_builtin_blocks()
            .into_iter()
            .map(|d| (d.id.clone(), d))
            .collect()
    });
    CATALOG.get(id)
}

/// Get all built-in block definitions.
pub fn get_all_builtin_blocks() -> Vec<BlockDefinition> {
    let mut blocks = Vec::new();

    // Add AES67 blocks
    blocks.extend(aes67::get_blocks());

    // Add AudioAnalyzer blocks
    blocks.extend(audioanalyzer::get_blocks());

    // Add AudioFormat blocks
    blocks.extend(audioformat::get_blocks());

    // Add AudioGain blocks
    blocks.extend(audiogain::get_blocks());

    // Add Audio Processor blocks (strom-dsp broadcast processor)
    blocks.extend(audioprocessor::get_blocks());

    // Add AudioRouter blocks
    blocks.extend(audiorouter::get_blocks());

    // Add Live AudioRouter blocks
    blocks.extend(liveaudiorouter::get_blocks());

    // Add Compositor blocks (unified CPU/GPU)
    blocks.extend(compositor::get_blocks());
    blocks.extend(strip_switcher::get_blocks());

    // Add DeckLink blocks
    blocks.extend(decklink::get_blocks());

    // Add Local Input block (local video/audio sources via native OS APIs)
    blocks.extend(devicesrc::get_blocks());

    // Add Local Output block (local audio outputs via native OS APIs)
    blocks.extend(local_output::get_blocks());

    // Add EFP/SRT blocks
    #[cfg(feature = "efp")]
    blocks.extend(efpsrt::get_blocks());

    // Add EFP/SRT Input blocks
    #[cfg(feature = "efp")]
    blocks.extend(efpsrt_input::get_blocks());

    // Add HTML Input blocks
    blocks.extend(html_input::get_blocks());

    // Add Inter-pipeline blocks
    blocks.extend(inter::get_blocks());
    blocks.extend(audio_bridge::get_blocks());

    // Add Latency blocks
    blocks.extend(latency::get_blocks());

    // Add Loudness blocks
    blocks.extend(loudness::get_blocks());

    // Add Media Player blocks
    blocks.extend(mediaplayer::get_blocks());

    // Add Meter blocks
    blocks.extend(meter::get_blocks());

    // Add Mixer blocks
    blocks.extend(mixer::get_blocks());

    // Add MPEG-TS/SRT blocks
    blocks.extend(mpegtssrt::get_blocks());

    // Add MPEG-TS/SRT Input blocks
    blocks.extend(mpegtssrt_input::get_blocks());

    // Add NDI blocks
    blocks.extend(ndi::get_blocks());

    // Add Recorder blocks
    blocks.extend(recorder::get_blocks());
    blocks.extend(live_recorder::get_blocks());

    // Add Spectrum blocks
    blocks.extend(spectrum::get_blocks());

    // Add TAMS Output blocks
    blocks.extend(tams_output::get_blocks());

    // Add Thumbnail blocks
    blocks.extend(thumbnail::get_blocks());

    // Add Reference Timestamp block (capture-time meta, optional burn-in)
    blocks.extend(reference_timestamp::get_blocks());

    // Add Time Offset block (generic timestamp shifter)
    blocks.extend(time_offset::get_blocks());

    // Add AudioEncoder blocks
    blocks.extend(audioenc::get_blocks());

    // Add VideoEncoder blocks
    blocks.extend(videoenc::get_blocks());

    // Add VideoFormat blocks
    blocks.extend(videoformat::get_blocks());

    // Add Vision Mixer blocks
    blocks.extend(vision_mixer::get_blocks());

    // Add WHIP blocks
    blocks.extend(whip::get_blocks());

    // Add WHEP blocks
    blocks.extend(whep::get_blocks());

    // Add RTMP blocks
    blocks.extend(rtmp::get_blocks());

    // Future: Add more protocols here
    // blocks.extend(hls::get_blocks());

    blocks
}

/// Get a BlockBuilder instance for a built-in block by its definition ID.
pub fn get_builder(block_definition_id: &str) -> Option<Arc<dyn BlockBuilder>> {
    match block_definition_id {
        "builtin.aes67_input" => Some(Arc::new(aes67::AES67InputBuilder)),
        "builtin.aes67_output" => Some(Arc::new(aes67::AES67OutputBuilder)),
        "builtin.audioanalyzer" => Some(Arc::new(audioanalyzer::AudioAnalyzerBuilder)),
        "builtin.audioenc" => Some(Arc::new(audioenc::AudioEncBuilder)),
        "builtin.audioformat" => Some(Arc::new(audioformat::AudioFormatBuilder)),
        "builtin.audiogain" => Some(Arc::new(audiogain::AudioGainBuilder)),
        strom_types::audioprocessor::BLOCK_ID => {
            Some(Arc::new(audioprocessor::AudioProcessorBuilder))
        }
        "builtin.audiorouter" => Some(Arc::new(audiorouter::AudioRouterBuilder)),
        "builtin.liveaudiorouter" => Some(Arc::new(liveaudiorouter::LiveAudioRouterBuilder)),
        "builtin.compositor" => Some(Arc::new(compositor::CompositorBuilder)),
        "builtin.strip_switcher" => Some(Arc::new(strip_switcher::StripSwitcherBuilder)),
        "builtin.decklink_input" => Some(Arc::new(decklink::DeckLinkInputBuilder)),
        "builtin.decklink_output" => Some(Arc::new(decklink::DeckLinkOutputBuilder)),
        "builtin.local_input" => Some(Arc::new(devicesrc::LocalInputBuilder)),
        "builtin.local_output" => Some(Arc::new(local_output::LocalOutputBuilder)),
        "builtin.html_input" => Some(Arc::new(html_input::HtmlInputBuilder)),
        "builtin.inter_output" => Some(Arc::new(inter::InterOutputBuilder)),
        "builtin.inter_input" => Some(Arc::new(inter::InterInputBuilder)),
        audio_bridge::OUTPUT_BLOCK_ID => Some(Arc::new(audio_bridge::AudioBridgeOutputBuilder)),
        audio_bridge::INPUT_BLOCK_ID => Some(Arc::new(audio_bridge::AudioBridgeInputBuilder)),
        "builtin.latency" => Some(Arc::new(latency::LatencyBuilder)),
        "builtin.loudness" => Some(Arc::new(loudness::LoudnessBuilder)),
        "builtin.media_player" => Some(Arc::new(mediaplayer::MediaPlayerBuilder)),
        "builtin.meter" => Some(Arc::new(meter::MeterBuilder)),
        "builtin.mixer" => Some(Arc::new(mixer::MixerBuilder)),
        #[cfg(feature = "efp")]
        "builtin.efpsrt_output" => Some(Arc::new(efpsrt::EfpSrtOutputBuilder)),
        #[cfg(feature = "efp")]
        "builtin.efpsrt_input" => Some(Arc::new(efpsrt_input::EfpSrtInputBuilder)),
        "builtin.mpegtssrt_output" => Some(Arc::new(mpegtssrt::MpegTsSrtOutputBuilder)),
        "builtin.mpegtssrt_input" => Some(Arc::new(mpegtssrt_input::MpegTsSrtInputBuilder)),
        "builtin.ndi_input" => Some(Arc::new(ndi::NDIInputBuilder)),
        "builtin.ndi_output" => Some(Arc::new(ndi::NDIOutputBuilder)),
        "builtin.recorder" => Some(Arc::new(recorder::RecorderBuilder)),
        "builtin.liverecorder" => Some(Arc::new(live_recorder::LiveRecorderBuilder)),
        "builtin.rtmp_output" => Some(Arc::new(rtmp::RtmpOutputBuilder)),
        "builtin.spectrum" => Some(Arc::new(spectrum::SpectrumBuilder)),
        "builtin.tams_output" => Some(Arc::new(tams_output::TamsOutputBuilder)),
        "builtin.thumbnail" => Some(Arc::new(thumbnail::ThumbnailBuilder)),
        reference_timestamp::BLOCK_ID => {
            Some(Arc::new(reference_timestamp::ReferenceTimestampBuilder))
        }
        "builtin.time_offset" => Some(Arc::new(time_offset::TimeOffsetBuilder)),
        "builtin.videoenc" => Some(Arc::new(videoenc::VideoEncBuilder)),
        "builtin.videoformat" => Some(Arc::new(videoformat::VideoFormatBuilder)),
        "builtin.vision_mixer" => Some(Arc::new(vision_mixer::VisionMixerBuilder)),
        "builtin.whip_output" => Some(Arc::new(whip::WHIPOutputBuilder)),
        "builtin.whip_input" => Some(Arc::new(whip::WHIPInputBuilder)),
        "builtin.whep_input" => Some(Arc::new(whep::WHEPInputBuilder)),
        "builtin.whep_output" => Some(Arc::new(whep::WHEPOutputBuilder)),
        // Future: Add more builders here
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer as gst;
    use strom_types::block::PropertyType;
    use strom_types::PropertyValue;

    /// Every WebRTC block must let an operator force TURN relay on its own,
    /// without changing the server-wide policy. A block that misses the
    /// property silently ignores the setting in the UI.
    #[test]
    fn webrtc_blocks_expose_the_ice_transport_policy_override() {
        // Some block definitions query the GStreamer registry while building.
        gst::init().expect("gst init");

        let blocks = get_all_builtin_blocks();

        for id in [
            "builtin.whip_input",
            "builtin.whip_output",
            "builtin.whep_input",
            "builtin.whep_output",
        ] {
            let block = blocks
                .iter()
                .find(|b| b.id == id)
                .unwrap_or_else(|| panic!("{} missing from the built-in blocks", id));

            let prop = block
                .exposed_properties
                .iter()
                .find(|p| p.name == "ice_transport_policy")
                .unwrap_or_else(|| panic!("{} does not expose ice_transport_policy", id));

            match &prop.property_type {
                PropertyType::Enum { values } => {
                    let values: Vec<&str> = values.iter().map(|v| v.value.as_str()).collect();
                    assert_eq!(
                        values,
                        vec!["", "all", "relay"],
                        "{} exposes unexpected ice_transport_policy values",
                        id
                    );
                }
                other => panic!(
                    "{} ice_transport_policy is {:?}, expected an enum",
                    id, other
                ),
            }

            // The default must inherit the server setting: adding this property
            // may not change how any existing flow negotiates.
            match &prop.default_value {
                Some(PropertyValue::String(s)) if s.is_empty() => {}
                other => panic!(
                    "{} ice_transport_policy defaults to {:?}, expected the empty \
                     value that inherits the server setting",
                    id, other
                ),
            }
        }
    }

    /// Every `visible_when` points at a property of the same block that has
    /// no condition of its own (conditions are flat), and names only values
    /// that property can hold. A typo would hide a property for good.
    #[test]
    fn visible_when_conditions_point_at_real_unconditioned_properties() {
        gst::init().expect("gst init");
        for block in get_all_builtin_blocks() {
            let exposed = &block.exposed_properties;
            let mut conditions = Vec::new();
            for p in exposed {
                if let Some(c) = &p.visible_when {
                    conditions.push((p.name.clone(), c));
                }
                if let PropertyType::Enum { values } = &p.property_type {
                    for v in values {
                        if let Some(c) = &v.visible_when {
                            conditions.push((format!("{}={}", p.name, v.value), c));
                        }
                    }
                }
            }
            for (owner, c) in conditions {
                let target = exposed
                    .iter()
                    .find(|p| p.name == c.property)
                    .unwrap_or_else(|| {
                        panic!("{}: {} depends on unknown {}", block.id, owner, c.property)
                    });
                assert!(
                    target.visible_when.is_none(),
                    "{}: {} depends on {}, which has a condition itself",
                    block.id,
                    owner,
                    c.property
                );
                assert!(!c.one_of.is_empty(), "{}: {}", block.id, owner);
                if let PropertyType::Enum { values } = &target.property_type {
                    for want in &c.one_of {
                        let PropertyValue::String(want) = want else {
                            panic!("{}: {} compares an enum to {:?}", block.id, owner, want);
                        };
                        assert!(
                            values.iter().any(|v| &v.value == want),
                            "{}: {} names {}={}, which is not an option",
                            block.id,
                            owner,
                            c.property,
                            want
                        );
                    }
                }
            }
        }
    }
}
