//! Block definition for the Strip Switcher.

use super::backend::{BACKENDS, BACKEND_PROPERTY};
use super::builder::{
    ACTIVE_INPUT_PROPERTY, PREVIEW_SELECTOR_ID, SELECTOR_ID, STRIP_MIXER_ID, STRIP_SET_PROPERTY,
};
use super::BLOCK_ID;
use strom_types::block::*;
use strom_types::mediaplayer::AUDIO_OUT_TRACKS_PROPERTY;
use strom_types::{
    common_video_framerate_enum_values, common_video_resolution_enum_values, MediaType,
    PropertyValue,
};

/// Most video inputs. 40 is four strip sets of the ten tiles the strip
/// layout holds (5 columns, 2 rows). A constant, not an environment setting:
/// the limit is what the strip can show, and a flow that needs fewer sets
/// asks for fewer.
pub const MAX_INPUTS: usize = 40;
/// Most buses (independent selectors over the same inputs).
pub const MAX_BUSES: usize = 2;
pub const DEFAULT_INPUTS: usize = 4;
pub const DEFAULT_COLUMNS: usize = 4;
pub const DEFAULT_TILE_WIDTH: u32 = 320;
pub const DEFAULT_TILE_HEIGHT: u32 = 180;
pub const DEFAULT_PGM_RESOLUTION: &str = "1280x720";
pub const DEFAULT_FRAMERATE: &str = "25/1";
pub const DEFAULT_LATENCY_MS: u64 = 200;
/// Property that gives the block audio pads.
pub const AUDIO_PROPERTY: &str = "audio";
/// Property that sets the sample rate of the audio pads.
pub const AUDIO_RATE_PROPERTY: &str = "audio_rate";
pub const DEFAULT_AUDIO_RATE: u32 = 48_000;
/// The rates the block accepts for its audio.
pub const AUDIO_RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;

pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![definition()]
}

fn block_property(
    name: &str,
    label: &str,
    description: &str,
    property_type: PropertyType,
    default: PropertyValue,
) -> ExposedProperty {
    ExposedProperty {
        name: name.to_string(),
        label: label.to_string(),
        description: description.to_string(),
        property_type,
        default_value: Some(default),
        mapping: PropertyMapping {
            element_id: "_block".to_string(),
            property_name: name.to_string(),
            transform: None,
        },
        live: false,
        persist: None,
        visible_when: None,
    }
}

fn definition() -> BlockDefinition {
    let exposed_properties = vec![
        block_property(
            BACKEND_PROPERTY,
            "Backend",
            "auto (default) uses the GPU where the host has the GL elements and hardware OpenGL, otherwise the CPU. cpu composes the strip on the CPU. gpu composes it with OpenGL and fails the build if the host lacks the GL elements. The cut and the outputs stay in system memory.",
            PropertyType::Enum {
                values: BACKENDS
                    .iter()
                    .map(|b| EnumValue {
                        value: b.to_string(),
                        label: Some(b.to_uppercase()),
                        visible_when: None,
                    })
                    .collect(),
            },
            PropertyValue::String("auto".to_string()),
        ),
        block_property(
            "num_inputs",
            "Number of Inputs",
            "Video inputs (1-40). Every input can go to every bus.",
            PropertyType::UInt,
            PropertyValue::UInt(DEFAULT_INPUTS as u64),
        ),
        block_property(
            "strip_inputs",
            "Inputs in the Strip",
            "Tiles in the strip. With one strip set these are the first inputs and the rest are bus-only. 0 = all inputs (needs strip sets = 1).",
            PropertyType::UInt,
            PropertyValue::UInt(0),
        ),
        block_property(
            "columns",
            "Tiles per Row",
            "Tiles in a row of the strip (1-5). The strip is 1 or 2 rows.",
            PropertyType::UInt,
            PropertyValue::UInt(DEFAULT_COLUMNS as u64),
        ),
        block_property(
            "tile_width",
            "Tile Width",
            "Width of one strip tile in pixels (even, 16-960).",
            PropertyType::UInt,
            PropertyValue::UInt(DEFAULT_TILE_WIDTH as u64),
        ),
        block_property(
            "tile_height",
            "Tile Height",
            "Height of one strip tile in pixels (even, 16-960).",
            PropertyType::UInt,
            PropertyValue::UInt(DEFAULT_TILE_HEIGHT as u64),
        ),
        block_property(
            "strip_framerate",
            "Strip Framerate",
            "Framerate of the strip video.",
            PropertyType::Enum {
                values: common_video_framerate_enum_values(false),
            },
            PropertyValue::String(DEFAULT_FRAMERATE.to_string()),
        ),
        block_property(
            "pgm_resolution",
            "PGM Resolution",
            "Resolution of the program output. The selected input is scaled to it, keeping its aspect ratio.",
            PropertyType::Enum {
                values: common_video_resolution_enum_values(false),
            },
            PropertyValue::String(DEFAULT_PGM_RESOLUTION.to_string()),
        ),
        block_property(
            "pgm_framerate",
            "PGM Framerate",
            "Framerate of the program output.",
            PropertyType::Enum {
                values: common_video_framerate_enum_values(false),
            },
            PropertyValue::String(DEFAULT_FRAMERATE.to_string()),
        ),
        block_property(
            "latency",
            "Latency (ms)",
            "How long the strip compositor waits for a late input before it goes on without it.",
            PropertyType::UInt,
            PropertyValue::UInt(DEFAULT_LATENCY_MS),
        ),
        block_property(
            AUDIO_PROPERTY,
            "Audio",
            "Adds audio_in_<n> pads, one per input, and audio_pgm_out: the program input's audio, cut with the video. Off = video only.",
            PropertyType::Bool,
            PropertyValue::Bool(false),
        ),
        block_property(
            AUDIO_RATE_PROPERTY,
            "Audio sample rate (Hz)",
            "With audio on: sample rate of the audio pads in Hz (8000 to 192000).",
            PropertyType::UInt,
            PropertyValue::UInt(DEFAULT_AUDIO_RATE as u64),
        ),
        block_property(
            AUDIO_OUT_TRACKS_PROPERTY,
            "Audio track pads",
            "Needs audio. 0-8 pads audio_in_<i>_<k> and audio_pgm/prv_out_<k>, cut with the video. Unlinked input: gap while on a bus. 0 = off.",
            PropertyType::UInt,
            PropertyValue::UInt(0),
        ),
        block_property(
            "buses",
            "Buses",
            "1 or 2 independent selectors over the same inputs. 2 adds the pad prv_out (and audio_prv_out with audio), cut by the live property preview.",
            PropertyType::UInt,
            PropertyValue::UInt(1),
        ),
        block_property(
            "strip_sets",
            "Strip Sets",
            "Sets of sources the strip can show (default 1). Tile i of set s shows input s*strip_inputs+i; the live property strip_set picks the set. Needs strip_sets*strip_inputs inputs.",
            PropertyType::UInt,
            PropertyValue::UInt(1),
        ),
        ExposedProperty {
            name: "program".to_string(),
            label: "Program Input".to_string(),
            description: "The input on the program output. Cut only; changes the picture at once."
                .to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(0)),
            mapping: PropertyMapping {
                element_id: SELECTOR_ID.to_string(),
                property_name: ACTIVE_INPUT_PROPERTY.to_string(),
                transform: None,
            },
            live: true,
            persist: None,
            visible_when: None,
        },
        ExposedProperty {
            name: "preview".to_string(),
            label: "Preview Input".to_string(),
            description: "Input on the second bus (prv_out), with buses = 2. Cut only. Same bounds as program.".to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(0)),
            mapping: PropertyMapping {
                element_id: PREVIEW_SELECTOR_ID.to_string(),
                property_name: ACTIVE_INPUT_PROPERTY.to_string(),
                transform: None,
            },
            live: true,
            persist: None,
            visible_when: None,
        },
        ExposedProperty {
            name: STRIP_SET_PROPERTY.to_string(),
            label: "Strip Set".to_string(),
            description: "The set of sources the strip shows (0 .. strip_sets-1): tile i shows input strip_set*strip_inputs+i. One live call moves every tile.".to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(0)),
            mapping: PropertyMapping {
                element_id: STRIP_MIXER_ID.to_string(),
                property_name: STRIP_SET_PROPERTY.to_string(),
                transform: None,
            },
            live: true,
            persist: None,
            visible_when: None,
        },
    ];

    BlockDefinition {
        id: BLOCK_ID.to_string(),
        name: "Strip Switcher".to_string(),
        description: "Cut-only switcher with a strip: the selected input as program, and all the inputs as tiles in one video (1 or 2 rows) for a monitor. One encode for the whole strip instead of one per source. The strip is composed with OpenGL or on the CPU: backend auto (the default) uses the GPU where the host has the GL elements and hardware OpenGL, and the CPU otherwise; cpu and gpu force one.".to_string(),
        category: "Video".to_string(),
        exposed_properties,
        external_pads: ExternalPads {
            inputs: (0..DEFAULT_INPUTS)
                .map(|i| ExternalPad {
                    label: Some(format!("V{}", i)),
                    name: format!("video_in_{}", i),
                    media_type: MediaType::Video,
                    internal_element_id: format!("queue_{}", i),
                    internal_pad_name: "sink".to_string(),
                })
                .collect(),
            outputs: vec![
                ExternalPad {
                    label: Some("PGM".to_string()),
                    name: "pgm_out".to_string(),
                    media_type: MediaType::Video,
                    internal_element_id: "pgm_caps".to_string(),
                    internal_pad_name: "src".to_string(),
                },
                ExternalPad {
                    label: Some("Strip".to_string()),
                    name: "strip_out".to_string(),
                    media_type: MediaType::Video,
                    internal_element_id: "strip_caps".to_string(),
                    internal_pad_name: "src".to_string(),
                },
            ],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: Some("🎞".to_string()),
            width: Some(2.0),
            height: Some(2.5),
            ..Default::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_property_defaults_to_auto_and_offers_all_three() {
        let defs = get_blocks();
        let def = defs.iter().find(|d| d.id == BLOCK_ID).expect("definition");
        let prop = def
            .exposed_properties
            .iter()
            .find(|p| p.name == BACKEND_PROPERTY)
            .expect("backend property");
        assert!(
            matches!(&prop.default_value, Some(PropertyValue::String(s)) if s == "auto"),
            "default is {:?}",
            prop.default_value
        );
        let PropertyType::Enum { values } = &prop.property_type else {
            panic!("backend is not an enum");
        };
        let offered: Vec<&str> = values.iter().map(|v| v.value.as_str()).collect();
        for want in ["auto", "cpu", "gpu"] {
            assert!(offered.contains(&want), "{want} not offered: {offered:?}");
        }
    }
}
