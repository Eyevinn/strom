use crate::blocks::builtin::srt_sink::bus_queue;
use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use crate::events::EventBroadcaster;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom_types::{block::*, element::ElementPadRef, FlowId, MediaType, PropertyValue};
use tracing::{debug, info, warn};

use super::elements::*;
use super::metering::connect_mixer_meter_handler;
use super::properties::*;
use super::returns::{build_returns, parse_returns, return_pads, ReturnSettings};
use super::{METER_INTERVAL_NS, MIN_KNEE_LINEAR};
use strom_types::mixer::{
    DEFAULT_DSP_BACKEND, DEFAULT_INTERNAL_BUS_LATENCY_MS, DEFAULT_LATENCY_MS,
    DEFAULT_LIMITER_THRESHOLD, DEFAULT_MIN_UPSTREAM_LATENCY_MS, DSP_BACKENDS,
};

/// Follow a bus mixer with its rate pin at `rate`. Returns the pin's id: the
/// bus's output now leaves from there.
fn push_rate_pin(
    mixer_id: &str,
    rate: u32,
    elements: &mut Vec<(String, gst::Element)>,
    internal_links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<String, BlockBuildError> {
    let pin_id = format!("{}_rate", mixer_id);
    elements.push((pin_id.clone(), make_rate_pin(&pin_id, rate)?));
    internal_links.push((
        ElementPadRef::pad(mixer_id, "src"),
        ElementPadRef::pad(&pin_id, "sink"),
    ));
    Ok(pin_id)
}

/// Link a send branch's `volume` to its `queue`, through a gate that starts
/// closed when the send does.
///
/// For sends to a group or an aux bus. The solo (PFL and AFL) sends have no
/// gate: with them gated, a Monitor consumer that waits starved the other
/// buses of the channel (#1977, #1798).
///
/// Only a `force_live` mixer gets gates. A bus of a mixer that is not live
/// waits for data on every pad, so a send with no buffers would stop it.
fn link_send(
    send_id: &str,
    queue_id: &str,
    open: bool,
    force_live: bool,
    elements: &mut Vec<(String, gst::Element)>,
    internal_links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(), BlockBuildError> {
    let mut from = send_id.to_string();
    if force_live {
        let gate_id = send_gate_id(send_id);
        elements.push((gate_id.clone(), make_send_gate(&gate_id, open)?));
        internal_links.push((
            ElementPadRef::pad(send_id, "src"),
            ElementPadRef::pad(&gate_id, "sink"),
        ));
        from = gate_id;
    }
    internal_links.push((
        ElementPadRef::pad(&from, "src"),
        ElementPadRef::pad(queue_id, "sink"),
    ));
    Ok(())
}

/// Mixer block builder.
pub struct MixerBuilder;

impl BlockBuilder for MixerBuilder {
    fn get_external_pads(
        &self,
        properties: &HashMap<String, PropertyValue>,
    ) -> Option<ExternalPads> {
        let num_channels = parse_num_channels(properties);
        let num_aux_buses = parse_num_aux_buses(properties);
        let num_groups = parse_num_groups(properties);
        // Create input pads dynamically
        let inputs = (0..num_channels)
            .map(|i| ExternalPad {
                name: format!("input_{}", i + 1),
                label: Some(format!("A{}", i)),
                media_type: MediaType::Audio,
                internal_element_id: format!("convert_{}", i),
                internal_pad_name: "sink".to_string(),
            })
            .collect();

        // Output pads - point to output tees so unconnected outputs don't cause
        // NOT_LINKED flow errors. Each output tee has allow-not-linked=true.
        let mut outputs = vec![
            // Main stereo output
            ExternalPad {
                name: "main_out".to_string(),
                label: Some("Main".to_string()),
                media_type: MediaType::Audio,
                internal_element_id: "main_out_tee".to_string(),
                internal_pad_name: "src_%u".to_string(),
            },
            // Monitor output: follows Main when no PFL/AFL is active anywhere,
            // and the solo mix the moment any channel engages PFL or AFL.
            ExternalPad {
                name: "monitor_out".to_string(),
                label: Some("Monitor".to_string()),
                media_type: MediaType::Audio,
                internal_element_id: "monitor_out_tee".to_string(),
                internal_pad_name: "src_%u".to_string(),
            },
        ];

        // Add aux outputs
        for aux in 0..num_aux_buses {
            outputs.push(ExternalPad {
                name: format!("aux_out_{}", aux + 1),
                label: Some(format!("Aux{}", aux + 1)),
                media_type: MediaType::Audio,
                internal_element_id: format!("aux{}_out_tee", aux),
                internal_pad_name: "src_%u".to_string(),
            });
        }

        // Add group outputs
        for sg in 0..num_groups {
            outputs.push(ExternalPad {
                name: format!("group_out_{}", sg + 1),
                label: Some(format!("Grp{}", sg + 1)),
                media_type: MediaType::Audio,
                internal_element_id: format!("group{}_out_tee", sg),
                internal_pad_name: "src_%u".to_string(),
            });
        }

        // Add per-channel direct outputs
        if get_bool_prop(properties, "direct_outs", false) {
            for ch in 0..num_channels {
                outputs.push(ExternalPad {
                    name: format!("direct_out_{}", ch + 1),
                    label: Some(format!("D{}", ch + 1)),
                    media_type: MediaType::Audio,
                    internal_element_id: format!("direct_out_tee_{}", ch),
                    internal_pad_name: "src_%u".to_string(),
                });
            }
        }

        outputs.extend(return_pads(&parse_returns(properties, num_channels)));

        Some(ExternalPads { inputs, outputs })
    }

    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        _ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        info!("Building Mixer block instance: {}", instance_id);

        let num_channels = parse_num_channels(properties);
        let num_aux_buses = parse_num_aux_buses(properties);
        let num_groups = parse_num_groups(properties);
        let sample_rate = parse_sample_rate(properties);
        let direct_outs = get_bool_prop(properties, "direct_outs", false);
        let requested_backend = get_string_prop(properties, "dsp_backend", DEFAULT_DSP_BACKEND);
        let requested_backend = dsp_backend_alias(requested_backend).unwrap_or(requested_backend);
        let dsp_backend = if DSP_BACKENDS.contains(&requested_backend) {
            requested_backend
        } else {
            warn!(
                "Unrecognized dsp_backend '{}', falling back to '{}'",
                requested_backend, DEFAULT_DSP_BACKEND
            );
            DEFAULT_DSP_BACKEND
        };
        info!(
            "Mixer config: {} channels, {} aux buses, {} groups, dsp={}, rate={}",
            num_channels, num_aux_buses, num_groups, dsp_backend, sample_rate,
        );

        let mut elements = Vec::new();
        let mut internal_links = Vec::new();

        // Mixer aggregator settings
        let force_live = get_bool_prop(properties, "force_live", true);
        let latency_ms = get_u64_prop(properties, "latency", DEFAULT_LATENCY_MS);
        let min_upstream_latency_ms = get_u64_prop(
            properties,
            "min_upstream_latency",
            DEFAULT_MIN_UPSTREAM_LATENCY_MS,
        );
        // Aggregator latency of Solo, Monitor, and Main when it has groups to
        // sum: buses whose inputs come from other buses of this block. An
        // aggregator's latency is slack for late inputs, and it adds to the
        // latency the aggregator reports downstream. The buses they sum
        // already carry the block's slack, so giving them the block `latency`
        // again stacks it (channel → aux → solo → monitor would be three times
        // the block latency, channel → group → main twice), and a pipeline
        // runs every sink at its largest reported latency.
        //
        // It is still the slack for a late buffer from those buses. Once any
        // channel input stops delivering, a bus produces at its own deadline,
        // so a hiccup on Main's thread longer than this leaves a gap in
        // Monitor, and one on a group's thread a gap in Main. 30 ms rode out
        // 25 ms hiccups in tests; 10 ms did not survive 15 ms. Capped at the
        // block latency: more than that would stack again.
        let internal_bus_latency_ms = get_u64_prop(
            properties,
            "internal_bus_latency",
            DEFAULT_INTERNAL_BUS_LATENCY_MS,
        )
        .min(latency_ms);
        // A bus that also takes channel taps straight from the channels keeps
        // the block's slack for them as long as another bus feeds it too: it
        // then reports that bus's latency plus its own. A bus fed only by
        // channels keeps the block latency.
        let bus_latency_ms = |sums_buses: bool| {
            if sums_buses {
                internal_bus_latency_ms
            } else {
                latency_ms
            }
        };

        // ========================================================================
        // Create main audiomixer
        // ========================================================================
        let mixer_id = format!("{}:audiomixer", instance_id);
        // Every channel feeds Main and every group bus, and each group bus
        // feeds Main too. The groups are the first to sum the channels, so they
        // keep the block latency.
        let audiomixer = make_audiomixer(
            &mixer_id,
            force_live,
            bus_latency_ms(num_groups > 0),
            min_upstream_latency_ms,
        )?;
        elements.push((mixer_id.clone(), audiomixer.clone()));
        let mixer_out_id =
            push_rate_pin(&mixer_id, sample_rate, &mut elements, &mut internal_links)?;

        // ========================================================================
        // Main bus processing: comp → EQ → limiter
        // ========================================================================
        let main_comp_enabled = get_bool_prop(properties, "main_comp_enabled", false);
        let main_comp_threshold = get_float_prop(properties, "main_comp_threshold", -20.0);
        let main_comp_ratio = get_float_prop(properties, "main_comp_ratio", 4.0);
        let main_comp_attack = get_float_prop(properties, "main_comp_attack", 10.0);
        let main_comp_release = get_float_prop(properties, "main_comp_release", 100.0);
        let main_comp_makeup = get_float_prop(properties, "main_comp_makeup", 0.0);
        let main_comp_knee = get_float_prop(properties, "main_comp_knee", -6.0);

        let main_comp_id = format!("{}:main_comp", instance_id);
        let main_comp = make_compressor_element(
            &main_comp_id,
            main_comp_enabled,
            main_comp_threshold,
            main_comp_ratio,
            main_comp_attack,
            main_comp_release,
            main_comp_makeup,
            dsp_backend,
        )?;
        // Set knee - Rust backend uses "knee" (linear), LV2 uses "kn" (linear)
        if main_comp.find_property("knee").is_some() {
            let kn_val = db_to_linear(main_comp_knee).clamp(MIN_KNEE_LINEAR, 1.0) as f32;
            main_comp.set_property("knee", kn_val);
        } else if main_comp.find_property("kn").is_some() {
            let kn_val = db_to_linear(main_comp_knee).clamp(MIN_KNEE_LINEAR, 1.0) as f32;
            main_comp.set_property("kn", kn_val);
        }
        elements.push((main_comp_id.clone(), main_comp));

        let main_eq_enabled = get_bool_prop(properties, "main_eq_enabled", false);
        let main_eq_bands = [
            (
                get_float_prop(properties, "main_eq1_freq", 80.0),
                get_float_prop(properties, "main_eq1_gain", 0.0),
                get_float_prop(properties, "main_eq1_q", 1.0),
            ),
            (
                get_float_prop(properties, "main_eq2_freq", 400.0),
                get_float_prop(properties, "main_eq2_gain", 0.0),
                get_float_prop(properties, "main_eq2_q", 1.0),
            ),
            (
                get_float_prop(properties, "main_eq3_freq", 2000.0),
                get_float_prop(properties, "main_eq3_gain", 0.0),
                get_float_prop(properties, "main_eq3_q", 1.0),
            ),
            (
                get_float_prop(properties, "main_eq4_freq", 8000.0),
                get_float_prop(properties, "main_eq4_gain", 0.0),
                get_float_prop(properties, "main_eq4_q", 1.0),
            ),
        ];
        let main_eq_id = format!("{}:main_eq", instance_id);
        let main_eq = make_eq_element(&main_eq_id, main_eq_enabled, &main_eq_bands, dsp_backend)?;
        elements.push((main_eq_id.clone(), main_eq));

        // The limiter is the last stage of the main bus, after the master
        // fader (see the link order below), so a fader above unity cannot push
        // program audio past its ceiling. On by default (#1023).
        let main_limiter_enabled = get_bool_prop(properties, "main_limiter_enabled", true);
        let main_limiter_threshold = get_float_prop(
            properties,
            "main_limiter_threshold",
            DEFAULT_LIMITER_THRESHOLD as f64,
        );
        let main_limiter_id = format!("{}:main_limiter", instance_id);
        let main_limiter = make_limiter_element(
            &main_limiter_id,
            main_limiter_enabled,
            main_limiter_threshold,
            dsp_backend,
        )?;
        elements.push((main_limiter_id.clone(), main_limiter));

        // Main output volume (master fader)
        let main_volume_id = format!("{}:main_volume", instance_id);
        let main_volume = gst::ElementFactory::make("volume")
            .name(&main_volume_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("main volume: {}", e)))?;

        // Fader and mute are independent properties on the GstVolume element —
        // the native `mute` property handles anti-click via the volume_ramps
        // manager so we don't need the legacy "volume = 0 if mute" trick.
        let main_fader = properties
            .get("main_fader")
            .and_then(|v| match v {
                PropertyValue::Float(f) => Some(*f),
                _ => None,
            })
            .unwrap_or(1.0);
        let main_mute = get_bool_prop(properties, "main_mute", false);
        main_volume.set_property("volume", main_fader);
        main_volume.set_property("mute", main_mute);
        elements.push((main_volume_id.clone(), main_volume));

        // Main level meter (for main mix metering)
        let main_level_id = format!("{}:main_level", instance_id);
        let main_level = gst::ElementFactory::make("level")
            .name(&main_level_id)
            .property("interval", METER_INTERVAL_NS) // 100ms
            .property("post-messages", true)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("main level: {}", e)))?;
        elements.push((main_level_id.clone(), main_level));

        // Main output tee (allow-not-linked so unconnected main_out doesn't stall pipeline)
        let main_out_tee_id = format!("{}:main_out_tee", instance_id);
        let main_out_tee = gst::ElementFactory::make("tee")
            .name(&main_out_tee_id)
            .property("allow-not-linked", true)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("main_out_tee: {}", e)))?;
        elements.push((main_out_tee_id.clone(), main_out_tee));

        // Link: mixer → main_comp → main_eq → main_volume → main_limiter → main_level → main_out_tee
        internal_links.push((
            ElementPadRef::pad(&mixer_out_id, "src"),
            ElementPadRef::pad(&main_comp_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&main_comp_id, "src"),
            ElementPadRef::pad(&main_eq_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&main_eq_id, "src"),
            ElementPadRef::pad(&main_volume_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&main_volume_id, "src"),
            ElementPadRef::pad(&main_limiter_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&main_limiter_id, "src"),
            ElementPadRef::pad(&main_level_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&main_level_id, "src"),
            ElementPadRef::pad(&main_out_tee_id, "sink"),
        ));

        // ========================================================================
        // Create solo bus (sums PFL pre-fader + AFL post-fader sends from every
        // channel) and the Monitor bus that listens to either Main or solo.
        //
        // Routing rule (driven by the state layer as a side effect of any
        // ch{N}_pfl/ch{N}_afl write, not by clients):
        //   - no PFL/AFL active anywhere → main_to_mon=1, solo_to_mon=0
        //   - any PFL/AFL active        → main_to_mon=0, solo_to_mon=1
        // PFL/AFL bools are `persist: false`, so the build-time defaults below
        // are always the no-solo case — no need to inspect properties here.
        // ========================================================================
        let solo_mixer_id = format!("{}:solo_mixer", instance_id);
        // Solo takes each channel's PFL/AFL tap, and the AFL taps of the aux
        // and group buses.
        let solo_mixer = make_audiomixer(
            &solo_mixer_id,
            force_live,
            bus_latency_ms(num_aux_buses + num_groups > 0),
            min_upstream_latency_ms,
        )?;
        elements.push((solo_mixer_id.clone(), solo_mixer));
        let solo_out_id = push_rate_pin(
            &solo_mixer_id,
            sample_rate,
            &mut elements,
            &mut internal_links,
        )?;

        // Gates feeding monitor_mixer
        let solo_to_mon_id = format!("{}:solo_to_mon", instance_id);
        let solo_to_mon = gst::ElementFactory::make("volume")
            .name(&solo_to_mon_id)
            .property("volume", 0.0_f64)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("solo_to_mon: {}", e)))?;
        elements.push((solo_to_mon_id.clone(), solo_to_mon));

        let main_to_mon_id = format!("{}:main_to_mon", instance_id);
        let main_to_mon = gst::ElementFactory::make("volume")
            .name(&main_to_mon_id)
            .property("volume", 1.0_f64)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("main_to_mon: {}", e)))?;
        elements.push((main_to_mon_id.clone(), main_to_mon));

        // Small queues in front of monitor_mixer to decouple the two source
        // chains and avoid backpressure across them.
        let solo_to_mon_queue_id = format!("{}:solo_to_mon_queue", instance_id);
        let solo_to_mon_queue = gst::ElementFactory::make("queue")
            .name(&solo_to_mon_queue_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("solo_to_mon_queue: {}", e)))?;
        elements.push((solo_to_mon_queue_id.clone(), solo_to_mon_queue));

        let main_to_mon_queue_id = format!("{}:main_to_mon_queue", instance_id);
        let main_to_mon_queue = gst::ElementFactory::make("queue")
            .name(&main_to_mon_queue_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("main_to_mon_queue: {}", e)))?;
        elements.push((main_to_mon_queue_id.clone(), main_to_mon_queue));

        // Monitor summing mixer
        let monitor_mixer_id = format!("{}:monitor_mixer", instance_id);
        let monitor_mixer = make_audiomixer(
            &monitor_mixer_id,
            force_live,
            internal_bus_latency_ms,
            min_upstream_latency_ms,
        )?;
        elements.push((monitor_mixer_id.clone(), monitor_mixer));
        let monitor_out_id = push_rate_pin(
            &monitor_mixer_id,
            sample_rate,
            &mut elements,
            &mut internal_links,
        )?;

        // Monitor master volume (driven by `monitor_fader` exposed property)
        let monitor_master_vol_id = format!("{}:monitor_master_vol", instance_id);
        let monitor_master_level = get_float_prop(properties, "monitor_fader", 1.0);
        let monitor_master_vol = gst::ElementFactory::make("volume")
            .name(&monitor_master_vol_id)
            .property("volume", monitor_master_level)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("monitor master vol: {}", e)))?;
        elements.push((monitor_master_vol_id.clone(), monitor_master_vol));

        // Monitor level meter (broadcast as `{instance}:meter:monitor`)
        let monitor_level_id = format!("{}:monitor_level", instance_id);
        let monitor_level = gst::ElementFactory::make("level")
            .name(&monitor_level_id)
            .property("interval", METER_INTERVAL_NS)
            .property("post-messages", true)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("monitor_level: {}", e)))?;
        elements.push((monitor_level_id.clone(), monitor_level));

        // Monitor output tee (allow-not-linked so unconnected monitor_out
        // doesn't stall the pipeline)
        let monitor_out_tee_id = format!("{}:monitor_out_tee", instance_id);
        let monitor_out_tee = gst::ElementFactory::make("tee")
            .name(&monitor_out_tee_id)
            .property("allow-not-linked", true)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("monitor_out_tee: {}", e)))?;
        elements.push((monitor_out_tee_id.clone(), monitor_out_tee));

        // Wiring:
        //   solo_mixer  → solo_to_mon  → solo_to_mon_queue ─┐
        //                                                   ├→ monitor_mixer → monitor_master_vol → monitor_level → monitor_out_tee
        //   main_out_tee→ main_to_mon  → main_to_mon_queue ─┘
        internal_links.push((
            ElementPadRef::pad(&solo_out_id, "src"),
            ElementPadRef::pad(&solo_to_mon_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&solo_to_mon_id, "src"),
            ElementPadRef::pad(&solo_to_mon_queue_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&solo_to_mon_queue_id, "src"),
            ElementPadRef::element(&monitor_mixer_id),
        ));
        internal_links.push((
            ElementPadRef::element(&main_out_tee_id),
            ElementPadRef::pad(&main_to_mon_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&main_to_mon_id, "src"),
            ElementPadRef::pad(&main_to_mon_queue_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&main_to_mon_queue_id, "src"),
            ElementPadRef::element(&monitor_mixer_id),
        ));
        internal_links.push((
            ElementPadRef::pad(&monitor_out_id, "src"),
            ElementPadRef::pad(&monitor_master_vol_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&monitor_master_vol_id, "src"),
            ElementPadRef::pad(&monitor_level_id, "sink"),
        ));
        internal_links.push((
            ElementPadRef::pad(&monitor_level_id, "src"),
            ElementPadRef::pad(&monitor_out_tee_id, "sink"),
        ));

        // ========================================================================
        // Create Aux buses
        // ========================================================================
        for aux in 0..num_aux_buses {
            let aux_mixer_id = format!("{}:aux{}_mixer", instance_id, aux);
            let aux_mixer = make_audiomixer(
                &aux_mixer_id,
                force_live,
                latency_ms,
                min_upstream_latency_ms,
            )?;
            elements.push((aux_mixer_id.clone(), aux_mixer));
            let aux_out_id = push_rate_pin(
                &aux_mixer_id,
                sample_rate,
                &mut elements,
                &mut internal_links,
            )?;

            let aux_fader = get_float_prop(properties, &format!("aux{}_fader", aux + 1), 1.0);
            let aux_mute = get_bool_prop(properties, &format!("aux{}_mute", aux + 1), false);

            let aux_volume_id = format!("{}:aux{}_volume", instance_id, aux);
            let aux_volume = gst::ElementFactory::make("volume")
                .name(&aux_volume_id)
                .property("volume", aux_fader)
                .property("mute", aux_mute)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("aux{}_volume: {}", aux, e))
                })?;
            elements.push((aux_volume_id.clone(), aux_volume));

            let aux_level_id = format!("{}:aux{}_level", instance_id, aux);
            let aux_level = gst::ElementFactory::make("level")
                .name(&aux_level_id)
                .property("interval", METER_INTERVAL_NS)
                .property("post-messages", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("aux{}_level: {}", aux, e))
                })?;
            elements.push((aux_level_id.clone(), aux_level));

            // Aux output tee (allow-not-linked so unconnected aux_out doesn't stall pipeline)
            let aux_out_tee_id = format!("{}:aux{}_out_tee", instance_id, aux);
            let aux_out_tee = gst::ElementFactory::make("tee")
                .name(&aux_out_tee_id)
                .property("allow-not-linked", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("aux{}_out_tee: {}", aux, e))
                })?;
            elements.push((aux_out_tee_id.clone(), aux_out_tee));

            // Link: aux_mixer → aux_volume → aux_level → aux_out_tee
            internal_links.push((
                ElementPadRef::pad(&aux_out_id, "src"),
                ElementPadRef::pad(&aux_volume_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&aux_volume_id, "src"),
                ElementPadRef::pad(&aux_level_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&aux_level_id, "src"),
                ElementPadRef::pad(&aux_out_tee_id, "sink"),
            ));

            // AFL tap on the aux master. Taps from `aux_out_tee` (post-master,
            // post-mute, post-meter) so the operator hears exactly what is
            // leaving the aux send. Like channel PFL/AFL, the gate volume is
            // either 0 or 1 — `bool_to_volume` transforms the public Bool
            // property to the underlying volume value.
            let aux_afl_enabled = get_bool_prop(properties, &format!("aux{}_afl", aux + 1), false);
            let aux_afl_volume_id = format!("{}:aux{}_afl_volume", instance_id, aux);
            let aux_afl_volume = gst::ElementFactory::make("volume")
                .name(&aux_afl_volume_id)
                .property("volume", if aux_afl_enabled { 1.0 } else { 0.0 })
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("aux{}_afl_volume: {}", aux, e))
                })?;
            elements.push((aux_afl_volume_id.clone(), aux_afl_volume));

            let aux_afl_queue_id = format!("{}:aux{}_afl_queue", instance_id, aux);
            let aux_afl_queue = gst::ElementFactory::make("queue")
                .name(&aux_afl_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("aux{}_afl_queue: {}", aux, e))
                })?;
            elements.push((aux_afl_queue_id.clone(), aux_afl_queue));

            // aux_out_tee → aux_afl_volume → aux_afl_queue → solo_mixer
            internal_links.push((
                ElementPadRef::element(&aux_out_tee_id),
                ElementPadRef::pad(&aux_afl_volume_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&aux_afl_volume_id, "src"),
                ElementPadRef::pad(&aux_afl_queue_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&aux_afl_queue_id, "src"),
                ElementPadRef::element(&solo_mixer_id),
            ));
        }

        // ========================================================================
        // Create Groups
        // ========================================================================
        for sg in 0..num_groups {
            let sg_mixer_id = format!("{}:group{}_mixer", instance_id, sg);
            let sg_mixer = make_audiomixer(
                &sg_mixer_id,
                force_live,
                latency_ms,
                min_upstream_latency_ms,
            )?;
            elements.push((sg_mixer_id.clone(), sg_mixer));
            let sg_out_id = push_rate_pin(
                &sg_mixer_id,
                sample_rate,
                &mut elements,
                &mut internal_links,
            )?;

            let sg_fader = get_float_prop(properties, &format!("group{}_fader", sg + 1), 1.0);
            let sg_mute = get_bool_prop(properties, &format!("group{}_mute", sg + 1), false);

            let sg_volume_id = format!("{}:group{}_volume", instance_id, sg);
            let sg_volume = gst::ElementFactory::make("volume")
                .name(&sg_volume_id)
                .property("volume", sg_fader)
                .property("mute", sg_mute)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("group{}_volume: {}", sg, e))
                })?;
            elements.push((sg_volume_id.clone(), sg_volume));

            let sg_level_id = format!("{}:group{}_level", instance_id, sg);
            let sg_level = gst::ElementFactory::make("level")
                .name(&sg_level_id)
                .property("interval", METER_INTERVAL_NS)
                .property("post-messages", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("group{}_level: {}", sg, e))
                })?;
            elements.push((sg_level_id.clone(), sg_level));

            // Group output tee - allows both external output AND feeding main mixer
            // Also prevents NOT_LINKED when group_out isn't connected externally.
            let sg_out_tee_id = format!("{}:group{}_out_tee", instance_id, sg);
            let sg_out_tee = gst::ElementFactory::make("tee")
                .name(&sg_out_tee_id)
                .property("allow-not-linked", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("group{}_out_tee: {}", sg, e))
                })?;
            elements.push((sg_out_tee_id.clone(), sg_out_tee));

            // Queue between group tee and main mixer (isolates scheduling)
            let sg_to_main_queue_id = format!("{}:group{}_to_main_queue", instance_id, sg);
            let sg_to_main_queue = gst::ElementFactory::make("queue")
                .name(&sg_to_main_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("group{}_to_main_queue: {}", sg, e))
                })?;
            elements.push((sg_to_main_queue_id.clone(), sg_to_main_queue));

            // Link: group_mixer → group_volume → group_level → group_out_tee
            //        group_out_tee → queue → main audiomixer
            internal_links.push((
                ElementPadRef::pad(&sg_out_id, "src"),
                ElementPadRef::pad(&sg_volume_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&sg_volume_id, "src"),
                ElementPadRef::pad(&sg_level_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&sg_level_id, "src"),
                ElementPadRef::pad(&sg_out_tee_id, "sink"),
            ));
            // One branch from tee feeds the main mixer
            internal_links.push((
                ElementPadRef::element(&sg_out_tee_id),
                ElementPadRef::pad(&sg_to_main_queue_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&sg_to_main_queue_id, "src"),
                ElementPadRef::element(&mixer_id), // Request pad from main audiomixer
            ));

            // AFL tap on the group master. Taps from `group_out_tee`
            // (post-master, post-mute, post-meter) so the operator hears the
            // summed group exactly as it leaves the bus. Gate volume is 0/1
            // via `bool_to_volume`.
            let sg_afl_enabled = get_bool_prop(properties, &format!("group{}_afl", sg + 1), false);
            let sg_afl_volume_id = format!("{}:group{}_afl_volume", instance_id, sg);
            let sg_afl_volume = gst::ElementFactory::make("volume")
                .name(&sg_afl_volume_id)
                .property("volume", if sg_afl_enabled { 1.0 } else { 0.0 })
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("group{}_afl_volume: {}", sg, e))
                })?;
            elements.push((sg_afl_volume_id.clone(), sg_afl_volume));

            let sg_afl_queue_id = format!("{}:group{}_afl_queue", instance_id, sg);
            let sg_afl_queue = gst::ElementFactory::make("queue")
                .name(&sg_afl_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("group{}_afl_queue: {}", sg, e))
                })?;
            elements.push((sg_afl_queue_id.clone(), sg_afl_queue));

            // group_out_tee → group_afl_volume → group_afl_queue → solo_mixer
            internal_links.push((
                ElementPadRef::element(&sg_out_tee_id),
                ElementPadRef::pad(&sg_afl_volume_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&sg_afl_volume_id, "src"),
                ElementPadRef::pad(&sg_afl_queue_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&sg_afl_queue_id, "src"),
                ElementPadRef::element(&solo_mixer_id),
            ));
        }

        // ========================================================================
        // Create per-channel processing
        // ========================================================================
        for ch in 0..num_channels {
            let ch_num = ch + 1; // 1-indexed for display

            // Get channel properties
            let gain_db = get_float_prop(properties, &format!("ch{}_gain", ch_num), 0.0);

            let pan = properties
                .get(&format!("ch{}_pan", ch_num))
                .and_then(|v| match v {
                    PropertyValue::Float(f) => Some(*f),
                    _ => None,
                })
                .unwrap_or(0.0);

            let fader = properties
                .get(&format!("ch{}_fader", ch_num))
                .and_then(|v| match v {
                    PropertyValue::Float(f) => Some(*f),
                    _ => None,
                })
                .unwrap_or(1.0); // Default 0 dB (unity)

            let mute = properties
                .get(&format!("ch{}_mute", ch_num))
                .and_then(|v| match v {
                    PropertyValue::Bool(b) => Some(*b),
                    _ => None,
                })
                .unwrap_or(false);

            // audioconvert (ensure proper format for processing)
            let convert_id = format!("{}:convert_{}", instance_id, ch);
            let convert = gst::ElementFactory::make("audioconvert")
                .name(&convert_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("audioconvert ch{}: {}", ch_num, e))
                })?;
            answer_latency_for_unfed_input(&convert);
            elements.push((convert_id.clone(), convert));

            // audioresample: the buses run at `sample_rate`, so a source at
            // another rate is converted here rather than refused.
            let resample_id = format!("{}:resample_{}", instance_id, ch);
            let resample = gst::ElementFactory::make("audioresample")
                .name(&resample_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("audioresample ch{}: {}", ch_num, e))
                })?;
            elements.push((resample_id.clone(), resample));

            // capsfilter to ensure F32LE stereo format for LV2 plugins, at the
            // buses' rate
            let caps_id = format!("{}:caps_{}", instance_id, ch);
            let caps = gst::Caps::builder("audio/x-raw")
                .field("format", "F32LE")
                .field("rate", sample_rate as i32)
                .field("channels", 2i32)
                .field("layout", "interleaved")
                .build();
            let capsfilter = gst::ElementFactory::make("capsfilter")
                .name(&caps_id)
                .property("caps", &caps)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("capsfilter ch{}: {}", ch_num, e))
                })?;
            elements.push((caps_id.clone(), capsfilter));

            // ----------------------------------------------------------------
            // Input gain stage
            // ----------------------------------------------------------------
            let gain_id = format!("{}:gain_{}", instance_id, ch);
            let gain_linear = db_to_linear(gain_db);
            let gain_elem = gst::ElementFactory::make("volume")
                .name(&gain_id)
                .property("volume", gain_linear)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("gain ch{}: {}", ch_num, e))
                })?;
            elements.push((gain_id.clone(), gain_elem));

            // ----------------------------------------------------------------
            // HPF (High-Pass Filter)
            // ----------------------------------------------------------------
            let hpf_enabled =
                get_bool_prop(properties, &format!("ch{}_hpf_enabled", ch_num), false);
            let hpf_freq = get_float_prop(properties, &format!("ch{}_hpf_freq", ch_num), 80.0);

            let hpf_id = format!("{}:hpf_{}", instance_id, ch);
            let hpf = make_hpf_element(&hpf_id, hpf_enabled, hpf_freq)?;
            elements.push((hpf_id.clone(), hpf));

            // ----------------------------------------------------------------
            // Gate (LSP Gate Stereo with fallback)
            // ----------------------------------------------------------------
            let gate_enabled =
                get_bool_prop(properties, &format!("ch{}_gate_enabled", ch_num), false);
            let gate_threshold =
                get_float_prop(properties, &format!("ch{}_gate_threshold", ch_num), -40.0);
            let gate_attack = get_float_prop(properties, &format!("ch{}_gate_attack", ch_num), 5.0);
            let gate_release =
                get_float_prop(properties, &format!("ch{}_gate_release", ch_num), 100.0);
            let gate_id = format!("{}:gate_{}", instance_id, ch);
            let gate = make_gate_element(
                &gate_id,
                gate_enabled,
                gate_threshold,
                gate_attack,
                gate_release,
                dsp_backend,
            )?;
            elements.push((gate_id.clone(), gate));

            // ----------------------------------------------------------------
            // Compressor (LSP Compressor Stereo with fallback)
            // ----------------------------------------------------------------
            let comp_enabled =
                get_bool_prop(properties, &format!("ch{}_comp_enabled", ch_num), false);
            let comp_threshold =
                get_float_prop(properties, &format!("ch{}_comp_threshold", ch_num), -20.0);
            let comp_ratio = get_float_prop(properties, &format!("ch{}_comp_ratio", ch_num), 4.0);
            let comp_attack =
                get_float_prop(properties, &format!("ch{}_comp_attack", ch_num), 10.0);
            let comp_release =
                get_float_prop(properties, &format!("ch{}_comp_release", ch_num), 100.0);
            let comp_makeup = get_float_prop(properties, &format!("ch{}_comp_makeup", ch_num), 0.0);
            let comp_knee = get_float_prop(properties, &format!("ch{}_comp_knee", ch_num), -6.0);

            let comp_id = format!("{}:comp_{}", instance_id, ch);
            let compressor = make_compressor_element(
                &comp_id,
                comp_enabled,
                comp_threshold,
                comp_ratio,
                comp_attack,
                comp_release,
                comp_makeup,
                dsp_backend,
            )?;
            // Set knee - Rust backend uses "knee" (linear), LV2 uses "kn" (linear)
            // kn range: 0.0631..1.0 (linear gain, default ~0.5 = -6dB)
            if compressor.find_property("knee").is_some() {
                let kn_val = db_to_linear(comp_knee).clamp(MIN_KNEE_LINEAR, 1.0) as f32;
                compressor.set_property("knee", kn_val);
            } else if compressor.find_property("kn").is_some() {
                let kn_val = db_to_linear(comp_knee).clamp(MIN_KNEE_LINEAR, 1.0) as f32;
                compressor.set_property("kn", kn_val);
            }
            elements.push((comp_id.clone(), compressor));

            // ----------------------------------------------------------------
            // EQ (LSP Parametric Equalizer x8 Stereo with fallback)
            // ----------------------------------------------------------------
            let eq_enabled = get_bool_prop(properties, &format!("ch{}_eq_enabled", ch_num), false);

            let eq_defaults: [(f64, f64); 4] =
                [(80.0, 1.0), (400.0, 1.0), (2000.0, 1.0), (8000.0, 1.0)];
            let eq_bands: [(f64, f64, f64); 4] = std::array::from_fn(|band| {
                let (def_freq, def_q) = eq_defaults[band];
                let freq = get_float_prop(
                    properties,
                    &format!("ch{}_eq{}_freq", ch_num, band + 1),
                    def_freq,
                );
                let gain = get_float_prop(
                    properties,
                    &format!("ch{}_eq{}_gain", ch_num, band + 1),
                    0.0,
                );
                let q =
                    get_float_prop(properties, &format!("ch{}_eq{}_q", ch_num, band + 1), def_q);
                (freq, gain, q)
            });

            let eq_id = format!("{}:eq_{}", instance_id, ch);
            let eq = make_eq_element(&eq_id, eq_enabled, &eq_bands, dsp_backend)?;
            elements.push((eq_id.clone(), eq));

            // ----------------------------------------------------------------
            // Pre-fader tee (for PFL tap and pre-fader aux sends)
            // ----------------------------------------------------------------
            let pre_fader_tee_id = format!("{}:pre_fader_tee_{}", instance_id, ch);
            let pre_fader_tee = gst::ElementFactory::make("tee")
                .name(&pre_fader_tee_id)
                .property("allow-not-linked", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("pre_fader_tee ch{}: {}", ch_num, e))
                })?;
            elements.push((pre_fader_tee_id.clone(), pre_fader_tee));

            // audiopanorama (pan control)
            let pan_id = format!("{}:pan_{}", instance_id, ch);
            let panorama = gst::ElementFactory::make("audiopanorama")
                .name(&pan_id)
                .property("panorama", pan as f32)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("audiopanorama ch{}: {}", ch_num, e))
                })?;
            elements.push((pan_id.clone(), panorama));

            // Channel volume + mute as independent properties on GstVolume.
            let volume_id = format!("{}:volume_{}", instance_id, ch);
            let volume = gst::ElementFactory::make("volume")
                .name(&volume_id)
                .property("volume", fader)
                .property("mute", mute)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("volume ch{}: {}", ch_num, e))
                })?;
            elements.push((volume_id.clone(), volume));

            // ----------------------------------------------------------------
            // Post-fader tee (for post-fader aux sends)
            // ----------------------------------------------------------------
            let post_fader_tee_id = format!("{}:post_fader_tee_{}", instance_id, ch);
            let post_fader_tee = gst::ElementFactory::make("tee")
                .name(&post_fader_tee_id)
                .property("allow-not-linked", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("post_fader_tee ch{}: {}", ch_num, e))
                })?;
            elements.push((post_fader_tee_id.clone(), post_fader_tee));

            // level (pre-fader metering — taps post-EQ/dynamics, pre-fader/pan/mute
            // so the meter reflects the input signal regardless of fader position).
            // Built here, but linked in-path between `eq` and `pre_fader_tee` below.
            let level_id = format!("{}:level_{}", instance_id, ch);
            let level = gst::ElementFactory::make("level")
                .name(&level_id)
                .property("interval", METER_INTERVAL_NS) // 100ms
                .property("post-messages", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("level ch{}: {}", ch_num, e))
                })?;
            elements.push((level_id.clone(), level));

            // ----------------------------------------------------------------
            // Routing tee (after post_fader_tee, for multi-destination routing)
            // ----------------------------------------------------------------
            let routing_tee_id = format!("{}:routing_tee_{}", instance_id, ch);
            let routing_tee = gst::ElementFactory::make("tee")
                .name(&routing_tee_id)
                .property("allow-not-linked", true)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("routing_tee ch{}: {}", ch_num, e))
                })?;
            elements.push((routing_tee_id.clone(), routing_tee));

            // ----------------------------------------------------------------
            // Solo bus sends: PFL taps pre-fader, AFL taps post-fader.
            // Each is an independent volume-gate that sums into solo_mixer.
            //
            // Every send from a channel to a bus (solo, aux, main, group) has
            // its own queue. Each bus is paced by its own consumer, and an
            // aggregator pad holds only about its latency: without the queue,
            // a bus held by a clock-synced consumer blocks the channel's
            // thread and the other buses time the channel out. The
            // `test_channel_keeps_feeding_*` tests cover these channel sends,
            // not the bus-to-bus queues.
            // ----------------------------------------------------------------
            let pfl_enabled = get_bool_prop(properties, &format!("ch{}_pfl", ch_num), false);
            let afl_enabled = get_bool_prop(properties, &format!("ch{}_afl", ch_num), false);

            let pfl_volume_id = format!("{}:pfl_volume_{}", instance_id, ch);
            let pfl_volume = gst::ElementFactory::make("volume")
                .name(&pfl_volume_id)
                .property("volume", if pfl_enabled { 1.0 } else { 0.0 })
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("pfl_volume ch{}: {}", ch_num, e))
                })?;
            elements.push((pfl_volume_id.clone(), pfl_volume));

            let pfl_queue_id = format!("{}:pfl_queue_{}", instance_id, ch);
            let pfl_queue = gst::ElementFactory::make("queue")
                .name(&pfl_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("pfl_queue ch{}: {}", ch_num, e))
                })?;
            elements.push((pfl_queue_id.clone(), pfl_queue));

            let afl_volume_id = format!("{}:afl_volume_{}", instance_id, ch);
            let afl_volume = gst::ElementFactory::make("volume")
                .name(&afl_volume_id)
                .property("volume", if afl_enabled { 1.0 } else { 0.0 })
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("afl_volume ch{}: {}", ch_num, e))
                })?;
            elements.push((afl_volume_id.clone(), afl_volume));

            let afl_queue_id = format!("{}:afl_queue_{}", instance_id, ch);
            let afl_queue = gst::ElementFactory::make("queue")
                .name(&afl_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("afl_queue ch{}: {}", ch_num, e))
                })?;
            elements.push((afl_queue_id.clone(), afl_queue));

            // ----------------------------------------------------------------
            // Aux send paths (pre or post fader)
            // ----------------------------------------------------------------
            for aux in 0..num_aux_buses {
                let aux_send_level = get_float_prop(
                    properties,
                    &format!("ch{}_aux{}_level", ch_num, aux + 1),
                    0.0,
                );
                let aux_pre = get_bool_prop(
                    properties,
                    &format!("ch{}_aux{}_pre", ch_num, aux + 1),
                    false, // All aux sends default post-fader (matches definition.rs)
                );

                let aux_send_id = format!("{}:aux_send_{}_{}", instance_id, ch, aux);
                let aux_send = gst::ElementFactory::make("volume")
                    .name(&aux_send_id)
                    .property("volume", aux_send_level)
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!(
                            "aux_send ch{} aux{}: {}",
                            ch_num,
                            aux + 1,
                            e
                        ))
                    })?;
                elements.push((aux_send_id.clone(), aux_send));

                let aux_queue_id = format!("{}:aux_queue_{}_{}", instance_id, ch, aux);
                // Leaky: a stalled aux consumer must not hold the channel's
                // thread, and with it Main (#1992).
                let aux_queue = bus_queue(
                    instance_id,
                    &format!("aux_out_{}", aux + 1),
                    ch_num,
                    aux_queue_id.clone(),
                )?;
                elements.push((aux_queue_id.clone(), aux_queue));

                // Source tee depends on pre/post setting
                let source_tee_id = if aux_pre {
                    &pre_fader_tee_id
                } else {
                    &post_fader_tee_id
                };

                // Link: (pre|post)_fader_tee → aux_send → aux_queue → aux_mixer
                let aux_mixer_id = format!("{}:aux{}_mixer", instance_id, aux);
                internal_links.push((
                    ElementPadRef::element(source_tee_id), // Request pad from tee
                    ElementPadRef::pad(&aux_send_id, "sink"),
                ));
                link_send(
                    &aux_send_id,
                    &aux_queue_id,
                    aux_send_level > 0.0,
                    force_live,
                    &mut elements,
                    &mut internal_links,
                )?;
                internal_links.push((
                    ElementPadRef::pad(&aux_queue_id, "src"),
                    ElementPadRef::element(&aux_mixer_id), // Request pad from aux_mixer
                ));
            }

            // ----------------------------------------------------------------
            // Main chain links
            // ----------------------------------------------------------------
            // Chain: convert → resample → caps → gain → hpf → gate → comp → eq → level → pre_fader_tee
            // The channel `level` element sits pre-fader (after EQ/dynamics, before
            // pan/fader/mute) so the meter reflects the signal hitting the fader.
            internal_links.push((
                ElementPadRef::pad(&convert_id, "src"),
                ElementPadRef::pad(&resample_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&resample_id, "src"),
                ElementPadRef::pad(&caps_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&caps_id, "src"),
                ElementPadRef::pad(&gain_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&gain_id, "src"),
                ElementPadRef::pad(&hpf_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&hpf_id, "src"),
                ElementPadRef::pad(&gate_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&gate_id, "src"),
                ElementPadRef::pad(&comp_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&comp_id, "src"),
                ElementPadRef::pad(&eq_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&eq_id, "src"),
                ElementPadRef::pad(&level_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&level_id, "src"),
                ElementPadRef::pad(&pre_fader_tee_id, "sink"),
            ));

            // pre_fader_tee → pan → volume → post_fader_tee → routing_tee
            internal_links.push((
                ElementPadRef::element(&pre_fader_tee_id), // Request pad from tee
                ElementPadRef::pad(&pan_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&pan_id, "src"),
                ElementPadRef::pad(&volume_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&volume_id, "src"),
                ElementPadRef::pad(&post_fader_tee_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::element(&post_fader_tee_id), // Request pad from tee
                ElementPadRef::pad(&routing_tee_id, "sink"),
            ));

            // PFL path: pre_fader_tee → pfl_volume → pfl_queue → solo_mixer
            internal_links.push((
                ElementPadRef::element(&pre_fader_tee_id),
                ElementPadRef::pad(&pfl_volume_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&pfl_volume_id, "src"),
                ElementPadRef::pad(&pfl_queue_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&pfl_queue_id, "src"),
                ElementPadRef::element(&solo_mixer_id),
            ));

            // AFL path: post_fader_tee → afl_volume → afl_queue → solo_mixer
            internal_links.push((
                ElementPadRef::element(&post_fader_tee_id),
                ElementPadRef::pad(&afl_volume_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&afl_volume_id, "src"),
                ElementPadRef::pad(&afl_queue_id, "sink"),
            ));
            internal_links.push((
                ElementPadRef::pad(&afl_queue_id, "src"),
                ElementPadRef::element(&solo_mixer_id),
            ));

            // ----------------------------------------------------------------
            // Multi-destination routing (Main + Groups)
            // Each destination has a volume element to enable/disable routing
            // ----------------------------------------------------------------

            // Route to main mixer
            let to_main_enabled = get_bool_prop(properties, &format!("ch{}_to_main", ch_num), true);
            let to_main_vol_id = format!("{}:to_main_vol_{}", instance_id, ch);
            let to_main_vol = gst::ElementFactory::make("volume")
                .name(&to_main_vol_id)
                .property("volume", if to_main_enabled { 1.0 } else { 0.0 })
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("to_main_vol ch{}: {}", ch_num, e))
                })?;
            elements.push((to_main_vol_id.clone(), to_main_vol));

            let to_main_queue_id = format!("{}:to_main_queue_{}", instance_id, ch);
            let to_main_queue = gst::ElementFactory::make("queue")
                .name(&to_main_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("to_main_queue ch{}: {}", ch_num, e))
                })?;
            elements.push((to_main_queue_id.clone(), to_main_queue));

            // Link: routing_tee → to_main_vol → to_main_queue → main_mixer
            internal_links.push((
                ElementPadRef::element(&routing_tee_id),
                ElementPadRef::pad(&to_main_vol_id, "sink"),
            ));
            if direct_outs {
                // Direct out: what this channel contributes to Main, with
                // fader, mute and the to-main switch applied, before the sum.
                //   to_main_vol → direct_tee → to_main_queue
                //                 direct_tee → direct_queue → direct_out_tee → direct_out_N
                let direct_tee_id = format!("{}:direct_tee_{}", instance_id, ch);
                let direct_tee = gst::ElementFactory::make("tee")
                    .name(&direct_tee_id)
                    .property("allow-not-linked", true)
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!("direct_tee ch{}: {}", ch_num, e))
                    })?;
                elements.push((direct_tee_id.clone(), direct_tee));

                // The tee pushes to both branches on the channel's streaming
                // thread, so a direct-out consumer that stops pulling would
                // block it and silence the channel on Main. The leaky queue
                // drops direct-out audio instead.
                //
                // A consumer that syncs to the clock holds each buffer for the
                // flow's latency, so the queue must hold that much audio or it
                // leaks nearly all of it. The default limits (1 s, 200
                // buffers) are below a 1-2 s flow latency, or below 400 ms
                // with 1 ms buffers. A consumer that stalls and resumes
                // first gets up to this much old audio.
                let direct_queue_id = format!("{}:direct_queue_{}", instance_id, ch);
                let direct_queue = gst::ElementFactory::make("queue")
                    .name(&direct_queue_id)
                    .property_from_str("leaky", "downstream")
                    .property("max-size-time", 3 * gst::ClockTime::SECOND.nseconds())
                    .property("max-size-buffers", 0u32)
                    .property("max-size-bytes", 0u32)
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!(
                            "direct_queue ch{}: {}",
                            ch_num, e
                        ))
                    })?;
                elements.push((direct_queue_id.clone(), direct_queue));

                let direct_out_tee_id = format!("{}:direct_out_tee_{}", instance_id, ch);
                let direct_out_tee = gst::ElementFactory::make("tee")
                    .name(&direct_out_tee_id)
                    .property("allow-not-linked", true)
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!(
                            "direct_out_tee ch{}: {}",
                            ch_num, e
                        ))
                    })?;
                elements.push((direct_out_tee_id.clone(), direct_out_tee));

                internal_links.push((
                    ElementPadRef::pad(&to_main_vol_id, "src"),
                    ElementPadRef::pad(&direct_tee_id, "sink"),
                ));
                internal_links.push((
                    ElementPadRef::element(&direct_tee_id),
                    ElementPadRef::pad(&to_main_queue_id, "sink"),
                ));
                internal_links.push((
                    ElementPadRef::element(&direct_tee_id),
                    ElementPadRef::pad(&direct_queue_id, "sink"),
                ));
                internal_links.push((
                    ElementPadRef::pad(&direct_queue_id, "src"),
                    ElementPadRef::pad(&direct_out_tee_id, "sink"),
                ));
            } else {
                internal_links.push((
                    ElementPadRef::pad(&to_main_vol_id, "src"),
                    ElementPadRef::pad(&to_main_queue_id, "sink"),
                ));
            }
            internal_links.push((
                ElementPadRef::pad(&to_main_queue_id, "src"),
                ElementPadRef::element(&mixer_id),
            ));

            // Route to groups
            for sg in 0..num_groups {
                let to_grp_enabled =
                    get_bool_prop(properties, &format!("ch{}_to_grp{}", ch_num, sg + 1), false);

                let to_grp_vol_id = format!("{}:to_grp{}_vol_{}", instance_id, sg, ch);
                let to_grp_vol = gst::ElementFactory::make("volume")
                    .name(&to_grp_vol_id)
                    .property("volume", if to_grp_enabled { 1.0 } else { 0.0 })
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!(
                            "to_grp{}_vol ch{}: {}",
                            sg + 1,
                            ch_num,
                            e
                        ))
                    })?;
                elements.push((to_grp_vol_id.clone(), to_grp_vol));

                let to_grp_queue_id = format!("{}:to_grp{}_queue_{}", instance_id, sg, ch);
                let to_grp_queue = gst::ElementFactory::make("queue")
                    .name(&to_grp_queue_id)
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!(
                            "to_grp{}_queue ch{}: {}",
                            sg + 1,
                            ch_num,
                            e
                        ))
                    })?;
                elements.push((to_grp_queue_id.clone(), to_grp_queue));

                // Link: routing_tee → to_grp_vol → to_grp_queue → group_mixer
                let sg_mixer_id = format!("{}:group{}_mixer", instance_id, sg);
                internal_links.push((
                    ElementPadRef::element(&routing_tee_id),
                    ElementPadRef::pad(&to_grp_vol_id, "sink"),
                ));
                link_send(
                    &to_grp_vol_id,
                    &to_grp_queue_id,
                    to_grp_enabled,
                    force_live,
                    &mut elements,
                    &mut internal_links,
                )?;
                internal_links.push((
                    ElementPadRef::pad(&to_grp_queue_id, "src"),
                    ElementPadRef::element(&sg_mixer_id),
                ));

                if to_grp_enabled {
                    debug!("Channel {} routed to group {}", ch_num, sg + 1);
                }
            }

            debug!(
                "Channel {} created: gain={:.1}dB, pan={}, fader={}, mute={}, pfl={}, afl={}, to_main={}",
                ch_num, gain_db, pan, fader, mute, pfl_enabled, afl_enabled, to_main_enabled
            );
        }

        build_returns(
            &ReturnSettings {
                instance_id,
                num_channels,
                num_groups,
                force_live,
                latency_ms,
                min_upstream_latency_ms,
                sample_rate,
                dsp_backend,
            },
            properties,
            &parse_returns(properties, num_channels),
            &mut elements,
            &mut internal_links,
        )?;

        info!("Mixer block created with {} channels", num_channels);

        // Create bus message handler for metering
        let handler_instance_id = instance_id.to_string();
        let bus_message_handler = Some(Box::new(
            move |bus: &gst::Bus, flow_id: FlowId, events: EventBroadcaster| {
                connect_mixer_meter_handler(bus, flow_id, events, handler_instance_id.clone())
            },
        ) as crate::blocks::BusMessageConnectFn);

        Ok(BlockBuildResult {
            elements,
            internal_links,
            bus_message_handler,
            pad_properties: HashMap::new(),
        })
    }
}
