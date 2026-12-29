//! Block definition for the Vision Mixer block.

use strom_types::block::*;
use strom_types::vision_mixer::*;
use strom_types::{
    common_video_framerate_enum_values, common_video_pixel_format_enum_values,
    common_video_resolution_enum_values, MediaType, PropertyValue,
};

/// Get block definitions for the vision mixer.
pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![vision_mixer_definition()]
}

fn vision_mixer_definition() -> BlockDefinition {
    let mut exposed_properties = vec![
        // Backend preference
        ExposedProperty {
            name: "compositor_preference".to_string(),
            label: "Backend".to_string(),
            description:
                "Compositor backend: Auto (GPU first, fallback to CPU), GPU Only, or CPU Only"
                    .to_string(),
            property_type: PropertyType::Enum {
                values: vec![
                    EnumValue {
                        value: "auto".to_string(),
                        label: Some("Auto (GPU first)".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: "gpu".to_string(),
                        label: Some("GPU Only (OpenGL)".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: "cpu".to_string(),
                        label: Some("CPU Only (Software)".to_string()),
                        visible_when: None,
                    },
                ],
            },
            default_value: Some(PropertyValue::String("auto".to_string())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "compositor_preference".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Number of inputs
        ExposedProperty {
            name: "num_inputs".to_string(),
            label: "Number of Inputs".to_string(),
            description: format!(
                "Number of video inputs ({}-{})",
                MIN_NUM_INPUTS, MAX_NUM_INPUTS
            ),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(DEFAULT_NUM_INPUTS as u64)),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "num_inputs".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // PGM output resolution
        ExposedProperty {
            name: "pgm_resolution".to_string(),
            label: "PGM Resolution".to_string(),
            description: "Distribution/PGM output resolution".to_string(),
            property_type: PropertyType::Enum {
                values: common_video_resolution_enum_values(false),
            },
            default_value: Some(PropertyValue::String(DEFAULT_PGM_RESOLUTION.to_string())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "pgm_resolution".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Multiview output resolution
        ExposedProperty {
            name: "multiview_resolution".to_string(),
            label: "Multiview Resolution".to_string(),
            description: "Multiview monitor output resolution".to_string(),
            property_type: PropertyType::Enum {
                values: common_video_resolution_enum_values(false),
            },
            default_value: Some(PropertyValue::String(
                DEFAULT_MULTIVIEW_RESOLUTION.to_string(),
            )),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "multiview_resolution".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // PGM output framerate
        ExposedProperty {
            name: "pgm_framerate".to_string(),
            label: "PGM Framerate".to_string(),
            description: "Distribution/PGM output framerate".to_string(),
            property_type: PropertyType::Enum {
                values: common_video_framerate_enum_values(false),
            },
            default_value: Some(PropertyValue::String(
                DEFAULT_PGM_FRAMERATE.to_string(),
            )),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "pgm_framerate".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Multiview output framerate
        ExposedProperty {
            name: "multiview_framerate".to_string(),
            label: "Multiview Framerate".to_string(),
            description: "Multiview monitor output framerate".to_string(),
            property_type: PropertyType::Enum {
                values: common_video_framerate_enum_values(false),
            },
            default_value: Some(PropertyValue::String(
                DEFAULT_MULTIVIEW_FRAMERATE.to_string(),
            )),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "multiview_framerate".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Latency
        ExposedProperty {
            name: "latency".to_string(),
            label: "Latency (ms)".to_string(),
            description: "Compositor latency in milliseconds".to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(
                strom_types::vision_mixer::DEFAULT_LATENCY_MS,
            )),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "latency".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Min upstream latency
        ExposedProperty {
            name: "min_upstream_latency".to_string(),
            label: "Min Upstream Latency (ms)".to_string(),
            description: "Latency in milliseconds reserved for inputs that join after the flow starts, for example 700 for SRT latency 500 with a software decoder".to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(
                strom_types::vision_mixer::DEFAULT_MIN_UPSTREAM_LATENCY_MS,
            )),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "min_upstream_latency".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Initial PGM input
        ExposedProperty {
            name: "initial_pgm_input".to_string(),
            label: "Initial PGM Input".to_string(),
            description: "Input index initially on program (0-based)".to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(DEFAULT_PGM_INPUT as u64)),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "initial_pgm_input".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Initial PVW input
        ExposedProperty {
            name: "initial_pvw_input".to_string(),
            label: "Initial Preview Input".to_string(),
            description: "Input index initially on preview (0-based)".to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(DEFAULT_PVW_INPUT as u64)),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "initial_pvw_input".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Initial PGM source — overrides initial_pgm_input when non-empty.
        // Format: "input:N" or "pip:N".
        ExposedProperty {
            name: "initial_pgm_source".to_string(),
            label: "Initial PGM Source".to_string(),
            description:
                "Initial PGM source as 'input:N' or 'pip:N'. Empty falls back to Initial PGM Input."
                    .to_string(),
            property_type: PropertyType::String,
            default_value: Some(PropertyValue::String(String::new())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "initial_pgm_source".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Initial PVW source — overrides initial_pvw_input when non-empty.
        ExposedProperty {
            name: "initial_pvw_source".to_string(),
            label: "Initial PVW Source".to_string(),
            description:
                "Initial PVW source as 'input:N' or 'pip:N'. Empty falls back to Initial Preview Input."
                    .to_string(),
            property_type: PropertyType::String,
            default_value: Some(PropertyValue::String(String::new())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "initial_pvw_source".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Swap PVW/PGM positions in the multiview layout
        ExposedProperty {
            name: "swap_pvw_pgm".to_string(),
            label: "Swap PVW/PGM Positions".to_string(),
            description:
                "Mirror the multiview layout so PGM is on the left and PVW on the right."
                    .to_string(),
            property_type: PropertyType::Bool,
            default_value: Some(PropertyValue::Bool(
                strom_types::vision_mixer::DEFAULT_SWAP_PVW_PGM,
            )),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "swap_pvw_pgm".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Size of the thumbnail tiles in the multiview layout
        ExposedProperty {
            name: MULTIVIEW_LAYOUT_PROPERTY.to_string(),
            label: "Multiview Layout".to_string(),
            description: "Fill enlarges the multiview tiles to use the area below PVW and PGM."
                .to_string(),
            property_type: PropertyType::Enum {
                values: vec![
                    EnumValue {
                        value: MULTIVIEW_LAYOUT_STANDARD.to_string(),
                        label: Some("Standard".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: MULTIVIEW_LAYOUT_FILL.to_string(),
                        label: Some("Fill (larger tiles)".to_string()),
                        visible_when: None,
                    },
                ],
            },
            default_value: Some(PropertyValue::String(MULTIVIEW_LAYOUT_STANDARD.to_string())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: MULTIVIEW_LAYOUT_PROPERTY.to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Output pixel format
        ExposedProperty {
            name: "output_format".to_string(),
            label: "Output Pixel Format".to_string(),
            description: "Pixel format for the CPU compositor's outputs. Auto lets GStreamer negotiate. The GPU mixer emits RGBA in GL memory; a consumer converts it.".to_string(),
            property_type: PropertyType::Enum {
                values: {
                    let mut v = vec![EnumValue {
                        value: String::new(),
                        label: Some("Auto".to_string()),
                        visible_when: None,
                    }];
                    v.extend(common_video_pixel_format_enum_values(false));
                    v
                },
            },
            default_value: Some(PropertyValue::String("".to_string())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "output_format".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Shader FX engine (GPU path only)
        ExposedProperty {
            name: "enable_fx".to_string(),
            label: "Shader FX".to_string(),
            description: "Build the shader FX engine (per-source looks, wipe transitions, master FX) into the pipeline. GPU backend only — ignored on CPU.".to_string(),
            property_type: PropertyType::Bool,
            default_value: Some(PropertyValue::Bool(DEFAULT_ENABLE_FX)),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "enable_fx".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Stinger input
        ExposedProperty {
            name: strom_types::stinger::ENABLE_STINGER_PROPERTY.to_string(),
            label: "Stinger Input".to_string(),
            description: "Add a stinger input: wire a Media Player with Mode set to Stinger clip source into it, and take stingers from the vision mixer panel. Classic stingers run on both backends; track-matte and mask-only stingers need the GPU backend and play as classic on the CPU one.".to_string(),
            property_type: PropertyType::Bool,
            default_value: Some(PropertyValue::Bool(false)),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: strom_types::stinger::ENABLE_STINGER_PROPERTY.to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        ExposedProperty {
            name: strom_types::stinger::STINGER_PREROLL_PROPERTY.to_string(),
            label: "Stinger Preroll (ms)".to_string(),
            description: "Delay from a stinger take to its first frame on air. Every take is programmed for that frame before the clip starts, so it lands frame-accurately; too short a delay for the machine and the clip's first frames arrive late (the take report says so).".to_string(),
            property_type: PropertyType::UInt,
            default_value: Some(PropertyValue::UInt(strom_types::stinger::DEFAULT_STINGER_PREROLL_MS)),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: strom_types::stinger::STINGER_PREROLL_PROPERTY.to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Show VU meters in multiview overlay
        ExposedProperty {
            name: "show_vu_meters".to_string(),
            label: "Show VU Meters".to_string(),
            description:
                "Render per-input and PGM audio VU meters on the multiview overlay".to_string(),
            property_type: PropertyType::Bool,
            default_value: Some(PropertyValue::Bool(DEFAULT_SHOW_VU_METERS)),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "show_vu_meters".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
        // Number of DSK inputs
        ExposedProperty {
            name: "num_dsk_inputs".to_string(),
            label: "DSK Inputs".to_string(),
            description: "Number of Downstream Keyer inputs for graphics overlay (0-4)".to_string(),
            property_type: PropertyType::Enum {
                values: vec![
                    EnumValue {
                        value: "0".to_string(),
                        label: Some("None".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: "1".to_string(),
                        label: Some("1 DSK".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: "2".to_string(),
                        label: Some("2 DSK".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: "3".to_string(),
                        label: Some("3 DSK".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: "4".to_string(),
                        label: Some("4 DSK".to_string()),
                        visible_when: None,
                    },
                ],
            },
            default_value: Some(PropertyValue::String(DEFAULT_DSK_INPUTS.to_string())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "num_dsk_inputs".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        },
    ];

    // Per-input labels. We expose one property per possible input slot
    // (`MAX_NUM_INPUTS`); the frontend property panel hides entries for slots
    // beyond the configured `num_inputs` (see `vision_mixer_skip_set`).
    for i in 0..MAX_NUM_INPUTS {
        exposed_properties.push(ExposedProperty {
            name: format!("input_{}_label", i),
            label: format!("Input {} Label", i + 1),
            description: format!(
                "Label for input {} shown on multiview. Can be changed while the flow runs.",
                i + 1
            ),
            property_type: PropertyType::String,
            default_value: Some(PropertyValue::String(format!("In {}", i + 1))),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: format!("input_{}_label", i),
                transform: None,
            },
            live: true,
            persist: None,
            visible_when: None,
        });
    }

    // Per-DSK alpha mode, one property per possible DSK slot; the frontend
    // hides slots beyond `num_dsk_inputs` (see `vision_mixer_skip_set`).
    for i in 0..MAX_DSK_INPUTS {
        let name = dsk_alpha_mode_property(i);
        exposed_properties.push(ExposedProperty {
            name: name.clone(),
            label: format!("DSK{} Alpha", i + 1),
            description: format!(
                "How DSK{}'s source encodes alpha. HTML sources (cefsrc) emit premultiplied, \
                 which composites too dark as straight. Leave straight if the source already \
                 outputs straight alpha; converting twice comes out too bright. On the CPU \
                 mixer, feed a premultiplied source at program resolution (e.g. through a \
                 Video Format block), or its edges come out slightly dark",
                i + 1
            ),
            property_type: PropertyType::Enum {
                values: vec![
                    EnumValue {
                        value: AlphaMode::Straight.as_str().to_string(),
                        label: Some("Straight".to_string()),
                        visible_when: None,
                    },
                    EnumValue {
                        value: AlphaMode::Premultiplied.as_str().to_string(),
                        label: Some("Premultiplied".to_string()),
                        visible_when: None,
                    },
                ],
            },
            default_value: Some(PropertyValue::String(
                AlphaMode::default().as_str().to_string(),
            )),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: name,
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        });
    }

    // Number of PiP tiles
    {
        let mut pip_values = vec![EnumValue {
            value: "0".to_string(),
            label: Some("None".to_string()),
            visible_when: None,
        }];
        for i in 1..=MAX_NUM_PIPS {
            pip_values.push(EnumValue {
                value: i.to_string(),
                label: Some(format!("{} PiP", i)),
                visible_when: None,
            });
        }
        exposed_properties.push(ExposedProperty {
            name: "num_pips".to_string(),
            label: "PiP Tiles".to_string(),
            description:
                "Number of Picture-in-Picture tiles rendered virtually in the multiview grid"
                    .to_string(),
            property_type: PropertyType::Enum { values: pip_values },
            default_value: Some(PropertyValue::String(DEFAULT_NUM_PIPS.to_string())),
            mapping: PropertyMapping {
                element_id: "_block".to_string(),
                property_name: "num_pips".to_string(),
                transform: None,
            },
            live: false,
            persist: None,
            visible_when: None,
        });
    }

    // PiP bg + overlay sources are not exposed as static block properties —
    // they're configured at runtime through the operator HTML page (which
    // POSTs `/pip/{idx}`). A freshly created PiP starts empty;
    // the operator picks its bg and overlays from the dedicated PiP panel.

    BlockDefinition {
        id: super::BLOCK_ID.to_string(),
        name: "Vision Mixer".to_string(),
        description:
            "TV broadcast vision mixer with PVW/PGM workflow, transitions, and multiview output"
                .to_string(),
        category: "Production".to_string(),
        exposed_properties,
        external_pads: ExternalPads {
            inputs: {
                let mut pads: Vec<ExternalPad> = (0..DEFAULT_NUM_INPUTS)
                    .map(|i| {
                        ExternalPad::with_label(
                            format!("video_in_{}", i),
                            format!("V{}", i),
                            MediaType::Video,
                            format!("guard_{}", i),
                            "sink".to_string(),
                        )
                    })
                    .collect();
                for i in 0..DEFAULT_NUM_INPUTS {
                    pads.push(ExternalPad::with_label(
                        format!("audio_in_{}", i),
                        format!("A{}", i),
                        MediaType::Audio,
                        format!("audioconvert_audio_{}", i),
                        "sink".to_string(),
                    ));
                }
                pads.push(ExternalPad::with_label(
                    "pgm_audio_in",
                    "PGM Audio",
                    MediaType::Audio,
                    "audioconvert_audio_pgm",
                    "sink".to_string(),
                ));
                pads
            },
            outputs: vec![
                ExternalPad::with_label(
                    "pgm_out",
                    "PGM",
                    MediaType::Video,
                    "queue_dist_out",
                    "src",
                ),
                ExternalPad::with_label(
                    "multiview_out",
                    "MV",
                    MediaType::Video,
                    "queue_mv_out",
                    "src",
                ),
            ],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: None,
            width: Some(4.0),
            height: Some(5.0),
            ..Default::default()
        }),
    }
}
