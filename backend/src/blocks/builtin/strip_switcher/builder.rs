//! Pipeline construction for the Strip Switcher block. The strip is composed by
//! the CPU `compositor` or, with `backend` = `gpu` (or `auto` on a host with
//! hardware GL), by the GL mixer (see `backend`).

use super::backend::{self, Backend};
use super::definition::{
    AUDIO_PROPERTY, AUDIO_RATES, AUDIO_RATE_PROPERTY, DEFAULT_AUDIO_RATE, DEFAULT_COLUMNS,
    DEFAULT_FRAMERATE, DEFAULT_INPUTS, DEFAULT_LATENCY_MS, DEFAULT_PGM_RESOLUTION,
    DEFAULT_TILE_HEIGHT, DEFAULT_TILE_WIDTH, MAX_BUSES, MAX_INPUTS,
};
use super::input_gate::{self, Change, InputGates};
use super::layout::{self, StripLayout, StripParams};
use super::spike::{self, BuildVariant};
use crate::blocks::builtin::vision_mixer::properties::{parse_framerate, parse_resolution};
use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use crate::gst::download_front;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom_types::{
    block::{ExternalPad, ExternalPads},
    element::ElementPadRef,
    MediaType, PropertyValue,
};
use tracing::info;

/// The id of the program selector inside the block (the live `program`
/// property maps to it).
pub const SELECTOR_ID: &str = "selector";

/// The id of the second bus's selector (with `buses` = 2): the live
/// `preview` property maps to it.
pub const PREVIEW_SELECTOR_ID: &str = "selector_prv";

/// The id of the audio selector (with `audio` on): `program` cuts it with
/// the video selector.
pub const AUDIO_SELECTOR_ID: &str = "audio_selector";

/// The id of the second bus's audio selector (`buses` = 2 and `audio`):
/// `preview` cuts it with the second video selector.
pub const AUDIO_PREVIEW_SELECTOR_ID: &str = "audio_selector_prv";

/// The id of the strip's compositor. The live `strip_set` property maps to
/// it (it is not a GStreamer property: [`set_program`] handles it).
pub const STRIP_MIXER_ID: &str = "strip_mixer";

/// Name of the live property that picks the strip's set of sources.
pub const STRIP_SET_PROPERTY: &str = "strip_set";

/// Quark under which a selector (or the strip's compositor) remembers the
/// value last asked for. The selector commits its pad when the next buffer
/// arrives, so the answer to a PATCH is read from here and not from
/// `active-pad`, which still shows the old pad for up to one frame.
const REQUESTED: &str = "strom-strip-switcher-requested";

fn remember(element: &gst::Element, value: usize) {
    // SAFETY: the key is only ever used with `usize` values (see `recall`).
    unsafe { element.set_data(REQUESTED, value) }
}

fn recall(element: &gst::Element) -> Option<usize> {
    // SAFETY: only `remember` stores under this key, always a `usize`.
    unsafe { element.data::<usize>(REQUESTED).map(|p| *p.as_ref()) }
}

/// The order in which the live properties of one PATCH are applied, so the
/// result does not depend on the order of a JSON object: `program`, then
/// `preview`, then `strip_set`, the rest after. Used as a sort key.
pub fn apply_rank(property: &str) -> u8 {
    match property {
        "program" => 0,
        "preview" => 1,
        STRIP_SET_PROPERTY => 2,
        _ => 3,
    }
}

/// Put the properties of one PATCH in the order they are applied (see
/// [`apply_rank`]); equal ranks keep a stable order by name.
pub fn order_patch<V>(properties: &mut [(String, V)]) {
    properties.sort_by(|a, b| (apply_rank(&a.0), &a.0).cmp(&(apply_rank(&b.0), &b.0)));
}

/// Audio of the inputs is converted to this before the selector, so program
/// audio is one continuous stream however the program is cut. The rate is the
/// `audio_rate` property (BLOCK_GUIDELINES: a rate is a property); the format
/// and the two channels are fixed, as the block selects and does not mix.
fn audio_caps(rate: u32) -> String {
    format!(
        "audio/x-raw,format=F32LE,rate={},channels=2,layout=interleaved",
        rate
    )
}

/// The name `program` has on the selector: not a GStreamer property (the
/// selector takes a pad), so the pipeline's live-property path hands it to
/// [`set_program`].
pub const ACTIVE_INPUT_PROPERTY: &str = "active_input";

pub struct StripSwitcherBuilder;

fn uint(properties: &HashMap<String, PropertyValue>, key: &str, default: u64) -> u64 {
    match properties.get(key) {
        Some(PropertyValue::UInt(u)) => *u,
        Some(PropertyValue::Int(i)) if *i >= 0 => *i as u64,
        _ => default,
    }
}

/// The block's settings, read from its properties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub num_inputs: usize,
    pub strip: StripParams,
    pub program: usize,
    /// Buses as asked for (1 or 2; [`Settings::validate`] refuses others).
    pub buses: usize,
    /// The input on the second bus.
    pub preview: usize,
    /// Strip sets as asked for (at least 1).
    pub strip_sets: usize,
    /// The set the strip shows.
    pub strip_set: usize,
    /// The block has audio pads: `audio_in_<i>` for each input and
    /// `audio_pgm_out` (and `audio_prv_out` with two buses).
    pub audio: bool,
    /// The sample rate of the audio, Hz (checked by [`Settings::validate`]).
    pub audio_rate: u32,
    /// What composes the strip (`Unknown` is refused by [`Settings::validate`]).
    pub backend: Backend,
}

impl Settings {
    pub fn parse(properties: &HashMap<String, PropertyValue>) -> Self {
        let num_inputs =
            (uint(properties, "num_inputs", DEFAULT_INPUTS as u64) as usize).clamp(1, MAX_INPUTS);
        let strip_inputs = match uint(properties, "strip_inputs", 0) as usize {
            0 => num_inputs,
            n => n.min(num_inputs),
        };
        Settings {
            num_inputs,
            strip: StripParams {
                strip_inputs,
                columns: uint(properties, "columns", DEFAULT_COLUMNS as u64) as usize,
                tile_width: u32::try_from(uint(
                    properties,
                    "tile_width",
                    DEFAULT_TILE_WIDTH as u64,
                ))
                .unwrap_or(u32::MAX),
                tile_height: u32::try_from(uint(
                    properties,
                    "tile_height",
                    DEFAULT_TILE_HEIGHT as u64,
                ))
                .unwrap_or(u32::MAX),
            },
            program: (uint(properties, "program", 0) as usize).min(num_inputs - 1),
            buses: uint(properties, "buses", 1) as usize,
            preview: (uint(properties, "preview", 0) as usize).min(num_inputs - 1),
            strip_sets: uint(properties, "strip_sets", 1) as usize,
            strip_set: uint(properties, STRIP_SET_PROPERTY, 0) as usize,
            audio: match properties.get(AUDIO_PROPERTY) {
                Some(PropertyValue::Bool(b)) => *b,
                Some(PropertyValue::String(s)) => s.trim() == "true",
                _ => false,
            },
            audio_rate: u32::try_from(uint(
                properties,
                AUDIO_RATE_PROPERTY,
                DEFAULT_AUDIO_RATE as u64,
            ))
            .unwrap_or(u32::MAX),
            backend: Backend::parse(properties),
        }
    }

    /// Refuse settings that cannot be built: a backend that is not `auto`,
    /// `cpu` or `gpu`, a bus count outside
    /// 1 ..= [`MAX_BUSES`], no strip sets, or strip sets that need more inputs
    /// than the block has.
    pub fn validate(&self, raw_num_inputs: u64) -> Result<(), String> {
        if raw_num_inputs as usize > MAX_INPUTS {
            return Err(format!(
                "num_inputs: {} is above the limit of {}",
                raw_num_inputs, MAX_INPUTS
            ));
        }
        if self.backend == Backend::Unknown {
            return Err(format!(
                "backend: must be one of {}",
                backend::BACKENDS.join(", ")
            ));
        }
        if !(1..=MAX_BUSES).contains(&self.buses) {
            return Err(format!(
                "buses: {} is outside 1 .. {}",
                self.buses, MAX_BUSES
            ));
        }
        if self.audio && !AUDIO_RATES.contains(&self.audio_rate) {
            return Err(format!(
                "audio_rate: {} is outside {} .. {}",
                self.audio_rate,
                AUDIO_RATES.start(),
                AUDIO_RATES.end()
            ));
        }
        if self.strip_sets == 0 {
            return Err("strip_sets: must be at least 1".to_string());
        }
        if self.strip_sets > MAX_INPUTS {
            return Err(format!(
                "strip_sets: {} is above the limit of {} (every set needs at least one input)",
                self.strip_sets, MAX_INPUTS
            ));
        }
        let needed = self.strip_sets.saturating_mul(self.strip.strip_inputs);
        if needed > self.num_inputs {
            return Err(format!(
                "strip_sets: {} sets of {} tiles need {} inputs; the block has {} (set strip_inputs, which is 0 = all inputs, to the tiles of one set)",
                self.strip_sets,
                self.strip.strip_inputs,
                if needed == usize::MAX {
                    "more than usize::MAX".to_string()
                } else {
                    needed.to_string()
                },
                self.num_inputs
            ));
        }
        if self.strip_set >= self.strip_sets {
            return Err(format!(
                "strip_set: {} is not a set of 0 .. {}",
                self.strip_set,
                self.strip_sets - 1
            ));
        }
        Ok(())
    }

    /// The strip's geometry.
    pub fn layout(&self) -> Result<StripLayout, String> {
        layout::compute(&self.strip)
    }

    /// The strip layout of a block's properties, only if the block would be
    /// built with them: the settings are validated as `build` does.
    pub fn layout_of(properties: &HashMap<String, PropertyValue>) -> Result<StripLayout, String> {
        let settings = Self::parse(properties);
        settings.validate(uint(properties, "num_inputs", DEFAULT_INPUTS as u64))?;
        settings.layout()
    }
}

pub(super) fn make(factory: &str, name: &str) -> Result<gst::Element, BlockBuildError> {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", name, e)))
}

/// A leaky queue behind a selector's source pad. This is the exception `CLAUDE.md` allows
/// to its rule on queue defaults: it breaks a lock cycle, it is not a latency
/// setting (docs/UPSTREAM_NOTES.md, Switching).
///
/// GStreamer's input-selector holds a reader lock across its downstream push
/// (the whole chain call), and an upstream event (a keyframe request from the
/// muxer, a QoS event from the compositor) takes the same lock. A cut waiting
/// for the writer lock then blocks every new reader, so the event waits for
/// the pending writer, the writer for the push, and the push, held up by a
/// muxer or compositor that is itself sending that event, never returns.
/// Measured on 2026-12-10 (see docs/UPSTREAM_NOTES.md). A queue that never
/// blocks the push (it drops the oldest buffer when full) cannot be part of
/// that cycle.
///
/// The selectors also run with `sync-streams` off: an
/// inactive pad's buffers are dropped at once instead of the pad's thread
/// waiting for the active pad's running time. With sync on and an active input
/// that has no data (a paused or empty player), the waiting pad's queue never
/// drains, and a serialized query (the allocation query) sent through the
/// input's tee waits for that queue, which stalls the input's whole upstream
/// chain; measured as program audio that stopped for good after the first cut
/// to a paused player.
fn decoupling_queue(name: &str) -> Result<gst::Element, BlockBuildError> {
    let queue = make("queue", name)?;
    queue.set_property_from_str("leaky", "downstream");
    Ok(queue)
}

fn caps_of(s: &str) -> Result<gst::Caps, BlockBuildError> {
    s.parse::<gst::Caps>()
        .map_err(|_| BlockBuildError::InvalidConfiguration(format!("Invalid caps: {}", s)))
}

/// The strip's CPU compositor. A pad that has not delivered a buffer is not
/// waited for, so an input that never starts does not hold the strip back; a
/// stalled one repeats its last frame.
fn cpu_strip_mixer(mixer_id: &str, latency_ms: u64) -> Result<gst::Element, BlockBuildError> {
    let strip_mixer = gst::ElementFactory::make("compositor")
        .name(mixer_id)
        .property("force-live", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("compositor: {}", e)))?;
    strip_mixer.set_property_from_str("background", "black");
    if strip_mixer.has_property("latency") {
        strip_mixer
            .set_property_from_str("latency", &latency_ms.saturating_mul(1_000_000).to_string());
    }
    if strip_mixer.has_property("ignore-inactive-pads") {
        strip_mixer.set_property("ignore-inactive-pads", true);
    }
    crate::gst::aggregator_start::disarm_start_time_selection(&strip_mixer);
    Ok(strip_mixer)
}

impl BlockBuilder for StripSwitcherBuilder {
    fn get_external_pads(
        &self,
        properties: &HashMap<String, PropertyValue>,
    ) -> Option<ExternalPads> {
        let settings = Settings::parse(properties);
        let n = settings.num_inputs;
        let mut inputs: Vec<ExternalPad> = (0..n)
            .map(|i| ExternalPad {
                label: Some(format!("V{}", i)),
                name: format!("video_in_{}", i),
                media_type: MediaType::Video,
                internal_element_id: format!("queue_{}", i),
                internal_pad_name: "sink".to_string(),
            })
            .collect();
        let mut outputs = vec![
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
        ];
        if settings.buses == 2 {
            outputs.push(ExternalPad {
                label: Some("PRV".to_string()),
                name: "prv_out".to_string(),
                media_type: MediaType::Video,
                internal_element_id: "prv_caps".to_string(),
                internal_pad_name: "src".to_string(),
            });
        }
        if settings.audio {
            inputs.extend((0..n).map(|i| ExternalPad {
                label: Some(format!("A{}", i)),
                name: format!("audio_in_{}", i),
                media_type: MediaType::Audio,
                internal_element_id: format!("audio_queue_{}", i),
                internal_pad_name: "sink".to_string(),
            }));
            outputs.push(ExternalPad {
                label: Some("PGM Audio".to_string()),
                name: "audio_pgm_out".to_string(),
                media_type: MediaType::Audio,
                internal_element_id: "audio_pgm_out".to_string(),
                internal_pad_name: "src".to_string(),
            });
            if settings.buses == 2 {
                outputs.push(ExternalPad {
                    label: Some("PRV Audio".to_string()),
                    name: "audio_prv_out".to_string(),
                    media_type: MediaType::Audio,
                    internal_element_id: "audio_prv_out".to_string(),
                    internal_pad_name: "src".to_string(),
                });
            }
        }
        Some(ExternalPads { inputs, outputs })
    }

    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        self.build_with(instance_id, properties, ctx, BuildVariant::default())
    }
}

impl StripSwitcherBuilder {
    /// [`BlockBuilder::build`] with a build variant. The variant is crate-internal
    /// test machinery (see [`BuildVariant`]): it is not a block property, so it
    /// is not in the block definition, the API or a stored flow.
    #[doc(hidden)]
    pub fn build_with(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        _ctx: &BlockBuildContext,
        variant: BuildVariant,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        let settings = Settings::parse(properties);
        settings
            .validate(uint(properties, "num_inputs", DEFAULT_INPUTS as u64))
            .map_err(BlockBuildError::InvalidConfiguration)?;
        let layout = settings
            .layout()
            .map_err(BlockBuildError::InvalidConfiguration)?;
        let gpu = backend::choose(settings.backend, instance_id)?;
        if variant.selectors_on_gl && !gpu {
            return Err(BlockBuildError::InvalidConfiguration(
                "selectors_on_gl needs the GPU backend".to_string(),
            ));
        }
        let (pgm_w, pgm_h) = parse_resolution(properties, "pgm_resolution", DEFAULT_PGM_RESOLUTION);
        let (pgm_n, pgm_d) = parse_framerate(properties, "pgm_framerate", DEFAULT_FRAMERATE);
        let (strip_n, strip_d) = parse_framerate(properties, "strip_framerate", DEFAULT_FRAMERATE);
        let latency_ms = uint(properties, "latency", DEFAULT_LATENCY_MS);
        info!(
            "Building Strip Switcher {}: {} inputs, strip {}x{} ({} rows), program {}x{}@{}/{}",
            instance_id,
            settings.num_inputs,
            layout.width,
            layout.height,
            layout.rows,
            pgm_w,
            pgm_h,
            pgm_n,
            pgm_d
        );

        let id = |name: &str| format!("{}:{}", instance_id, name);
        let mut elements: Vec<(String, gst::Element)> = Vec::new();
        let mut links: Vec<(ElementPadRef, ElementPadRef)> = Vec::new();

        // The strip: the CPU compositor, or with `backend` = `gpu` the GL mixer.
        let strip_mixer_id = id(STRIP_MIXER_ID);
        let strip_mixer = if gpu {
            backend::gl_strip_mixer(&strip_mixer_id, latency_ms)?
        } else {
            cpu_strip_mixer(&strip_mixer_id, latency_ms)?
        };

        // One selector per bus. Each takes its input from the input's own
        // queue after the tee, never from another selector: selectors in
        // series deadlocked in GStreamer's input-selector.
        let bus_ids = [SELECTOR_ID, PREVIEW_SELECTOR_ID];
        let bus_prefixes = ["pgm", "prv"];
        let bus_active = [settings.program, settings.preview];
        let mut bus_selectors: Vec<(String, gst::Element, Vec<gst::Pad>)> = Vec::new();
        for bus_id in bus_ids.iter().take(settings.buses) {
            let selector_id = id(bus_id);
            let selector = make("input-selector", &selector_id)?;
            // Always off (see `decoupling_queue`).
            selector.set_property("sync-streams", false);
            selector.set_property("cache-buffers", false);
            keep_program_stream_continuous(&selector);
            bus_selectors.push((
                selector_id,
                selector,
                Vec::with_capacity(settings.num_inputs),
            ));
        }

        // The strip's tiles: one compositor pad per tile. With several strip
        // sets each tile has a small selector in front of its pad that picks
        // the input of the current set; with one set the input goes straight
        // to the pad.
        let strip_inputs = layout.tiles.len();
        let sets = settings.strip_sets;
        let mut tile_pads: Vec<ElementPadRef> = Vec::with_capacity(strip_inputs);
        let mut tile_selectors: Vec<(String, gst::Element, Vec<gst::Pad>)> = Vec::new();
        for (t, tile) in layout.tiles.iter().enumerate() {
            let mixer_pad = strip_mixer.request_pad_simple("sink_%u").ok_or_else(|| {
                BlockBuildError::ElementCreation(format!("strip mixer sink pad {}", t))
            })?;
            for (name, value) in [
                ("xpos", tile.x),
                ("ypos", tile.y),
                ("width", tile.width),
                ("height", tile.height),
                ("zorder", t as u32),
            ] {
                mixer_pad.set_property_from_str(name, &value.to_string());
            }
            if mixer_pad.has_property("sizing-policy") {
                mixer_pad.set_property_from_str("sizing-policy", "keep-aspect-ratio");
            }
            let mixer_pad_ref = ElementPadRef::pad(&strip_mixer_id, mixer_pad.name().as_str());
            // On the GPU the tile's feed ends at `glupload` and the mixer pad
            // is behind `glcolorconvert`. The input's gate is further up, in
            // front of everything.
            let mixer_pad_ref = if gpu {
                backend::tile_feed(instance_id, t, mixer_pad_ref, &mut elements, &mut links)?
            } else {
                mixer_pad_ref
            };
            if sets > 1 {
                // Inactive pads are dropped at once: a deselected set must
                // never hold back the tee that feeds the tile's other uses.
                let sel_id = id(&format!("strip_sel_{}", t));
                let sel = make("input-selector", &sel_id)?;
                sel.set_property("sync-streams", false);
                sel.set_property("cache-buffers", false);
                let q_id = id(&format!("strip_q_{}", t));
                links.push((
                    ElementPadRef::pad(&sel_id, "src"),
                    ElementPadRef::pad(&q_id, "sink"),
                ));
                links.push((ElementPadRef::pad(&q_id, "src"), mixer_pad_ref));
                elements.push((q_id.clone(), decoupling_queue(&q_id)?));
                tile_selectors.push((sel_id, sel, Vec::with_capacity(sets)));
            } else {
                tile_pads.push(mixer_pad_ref);
            }
        }

        // Which inputs are shown (see `input_gate`): the gate in front of each
        // `input_<i>` drops the buffers of an input nothing shows.
        let gates = InputGates::new(
            settings.num_inputs,
            strip_inputs,
            sets,
            settings.program,
            (settings.buses == 2).then_some(settings.preview),
            settings.strip_set,
        );
        input_gate::attach(&strip_mixer, &gates);
        for (_, selector, _) in &bus_selectors {
            input_gate::attach(selector, &gates);
        }

        for i in 0..settings.num_inputs {
            let queue_id = id(&format!("queue_{}", i));
            let input_id = id(&format!("input_{}", i));
            let convert_id = id(&format!("videoconvert_{}", i));

            // `flush-on-eos`: the CLAUDE.md exception for an input queue, as in
            // the compositor block.
            let queue = gst::ElementFactory::make("queue")
                .name(&queue_id)
                .property("flush-on-eos", true)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("queue_{}: {}", i, e)))?;
            // GPU memory is downloaded in front of the converter: the CPU
            // compositor and selector path take system memory.
            let input = gst::ElementFactory::make("identity")
                .name(&input_id)
                .property("silent", true)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("input_{}: {}", i, e)))?;
            if let Some(sink) = input.static_pad("sink") {
                gates.install(&sink, i);
            }
            let convert = make("videoconvert", &convert_id)?;
            let convert_sink = convert.static_pad("sink").ok_or_else(|| {
                BlockBuildError::ElementCreation(format!("videoconvert_{} has no sink pad", i))
            })?;
            download_front::install(
                &input,
                &convert_sink,
                &input_id,
                &format!("Strip Switcher input {}", i),
            );
            links.push((
                ElementPadRef::pad(&queue_id, "src"),
                ElementPadRef::pad(&input_id, "sink"),
            ));
            links.push((
                ElementPadRef::pad(&input_id, "src"),
                ElementPadRef::pad(&convert_id, "sink"),
            ));
            elements.push((queue_id, queue));
            elements.push((input_id, input));
            elements.push((convert_id.clone(), convert));

            // Where this input goes, in this order: its strip tile, the
            // bus branches.
            let mut branches: Vec<ElementPadRef> = Vec::new();
            if sets > 1 {
                let (set, tile) = (i / strip_inputs, i % strip_inputs);
                if set < sets {
                    let (sel_id, sel, pads) = &mut tile_selectors[tile];
                    let pad = sel.request_pad_simple("sink_%u").ok_or_else(|| {
                        BlockBuildError::ElementCreation(format!("strip selector pad {}", i))
                    })?;
                    debug_assert_eq!(pad.name().as_str(), format!("sink_{}", set));
                    branches.push(ElementPadRef::pad(sel_id.as_str(), pad.name().as_str()));
                    pads.push(pad);
                }
            } else if let Some(pad) = tile_pads.get(i) {
                branches.push(pad.clone());
            }
            // A deselected input must never hold back the strip or the other
            // bus: each bus branch drops the oldest frames when it is not read.
            // The CLAUDE.md exception for a leaky queue in front of a selector
            // sink pad (and for its three-buffer size: it is only here to be
            // dropped from, so it is short); the cycle it also helps with is
            // in docs/UPSTREAM_NOTES.md, Switching.
            for (bus, (selector_id, selector, pads)) in bus_selectors.iter_mut().enumerate() {
                let bus_queue_id = id(&format!("{}_queue_{}", bus_prefixes[bus], i));
                let bus_queue = gst::ElementFactory::make("queue")
                    .name(&bus_queue_id)
                    .property("max-size-buffers", 3u32)
                    .property("max-size-bytes", 0u32)
                    .property("max-size-time", 0u64)
                    .build()
                    .map_err(|e| {
                        BlockBuildError::ElementCreation(format!(
                            "{}_queue_{}: {}",
                            bus_prefixes[bus], i, e
                        ))
                    })?;
                bus_queue.set_property_from_str("leaky", "downstream");
                let selector_pad = selector.request_pad_simple("sink_%u").ok_or_else(|| {
                    BlockBuildError::ElementCreation(format!("selector sink pad {}", i))
                })?;
                let selector_pad_ref =
                    ElementPadRef::pad(selector_id.as_str(), selector_pad.name().as_str());
                if variant.selectors_on_gl {
                    // Test variant (#1388): the selector carries GL memory.
                    let (up_sink, cc_src) = spike::selector_feed(
                        instance_id,
                        bus_prefixes[bus],
                        i,
                        &mut elements,
                        &mut links,
                    )?;
                    links.push((ElementPadRef::pad(&bus_queue_id, "src"), up_sink));
                    links.push((cc_src, selector_pad_ref));
                } else {
                    links.push((ElementPadRef::pad(&bus_queue_id, "src"), selector_pad_ref));
                }
                pads.push(selector_pad);
                branches.push(ElementPadRef::pad(&bus_queue_id, "sink"));
                elements.push((bus_queue_id, bus_queue));
            }

            if branches.len() == 1 {
                links.push((ElementPadRef::pad(&convert_id, "src"), branches.remove(0)));
            } else {
                let tee_id = id(&format!("tee_{}", i));
                let tee = gst::ElementFactory::make("tee")
                    .name(&tee_id)
                    .property("allow-not-linked", true)
                    .build()
                    .map_err(|e| BlockBuildError::ElementCreation(format!("tee_{}: {}", i, e)))?;
                links.push((
                    ElementPadRef::pad(&convert_id, "src"),
                    ElementPadRef::pad(&tee_id, "sink"),
                ));
                for (k, to) in branches.into_iter().enumerate() {
                    links.push((ElementPadRef::pad(&tee_id, format!("src_{}", k)), to));
                }
                elements.push((tee_id, tee));
            }
        }
        for (bus, (_, selector, pads)) in bus_selectors.iter().enumerate() {
            if let Some(pad) = pads.get(bus_active[bus]) {
                selector.set_property("active-pad", pad);
                remember(selector, bus_active[bus]);
            }
        }
        remember(&strip_mixer, settings.strip_set);
        for (_, sel, pads) in &tile_selectors {
            if let Some(pad) = pads.get(settings.strip_set) {
                sel.set_property("active-pad", pad);
            }
        }

        // Each bus's output: the selected input, scaled with its aspect kept,
        // at the bus's rate.
        for (bus, (selector_id, selector, _)) in bus_selectors.into_iter().enumerate() {
            let prefix = bus_prefixes[bus];
            let convert_id = id(&format!("{}_convert", prefix));
            let scale_id = id(&format!("{}_scale", prefix));
            let rate_id = id(&format!("{}_rate", prefix));
            let caps_id = id(&format!("{}_caps", prefix));
            let scale = make("videoscale", &scale_id)?;
            scale.set_property("add-borders", true);
            let caps = gst::ElementFactory::make("capsfilter")
                .name(&caps_id)
                .property(
                    "caps",
                    caps_of(&format!(
                        "video/x-raw,width={},height={},framerate={}/{},pixel-aspect-ratio=1/1",
                        pgm_w, pgm_h, pgm_n, pgm_d
                    ))?,
                )
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("{}_caps: {}", prefix, e)))?;
            let mut chain = vec![&selector_id, &convert_id, &scale_id, &rate_id, &caps_id];
            let q_id = id(&format!("{}_q", bus_ids[bus]));
            let download_id = id(&format!("{}_gldownload", prefix));
            // A queue behind every selector, whatever the buses and sets (see
            // `decoupling_queue`).
            chain.insert(1, &q_id);
            elements.push((q_id.clone(), decoupling_queue(&q_id)?));
            if variant.selectors_on_gl {
                // Test variant (#1388): the selector's GL memory is downloaded
                // behind its queue, in front of the converter.
                chain.insert(2, &download_id);
                elements.push((download_id.clone(), make("gldownload", &download_id)?));
            }
            for w in chain.windows(2) {
                links.push((
                    ElementPadRef::pad(w[0], "src"),
                    ElementPadRef::pad(w[1], "sink"),
                ));
            }
            elements.push((selector_id, selector));
            elements.push((convert_id.clone(), make("videoconvert", &convert_id)?));
            elements.push((scale_id, scale));
            elements.push((rate_id.clone(), make("videorate", &rate_id)?));
            elements.push((caps_id, caps));
        }
        for (sel_id, sel, _) in tile_selectors {
            elements.push((sel_id, sel));
        }

        // Strip: the compositor's canvas.
        let strip_caps_id = id("strip_caps");
        let strip_caps = gst::ElementFactory::make("capsfilter")
            .name(&strip_caps_id)
            .property(
                "caps",
                caps_of(&format!(
                    "video/x-raw,width={},height={},framerate={}/{}",
                    layout.width, layout.height, strip_n, strip_d
                ))?,
            )
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("strip_caps: {}", e)))?;
        if gpu {
            backend::download(
                instance_id,
                &strip_mixer_id,
                &strip_caps_id,
                &mut elements,
                &mut links,
            )?;
        } else {
            links.push((
                ElementPadRef::pad(&strip_mixer_id, "src"),
                ElementPadRef::pad(&strip_caps_id, "sink"),
            ));
        }
        elements.push((strip_mixer_id, strip_mixer));
        elements.push((strip_caps_id, strip_caps));

        if settings.audio {
            build_audio(instance_id, &settings, &mut elements, &mut links)?;
        }

        Ok(BlockBuildResult {
            elements,
            internal_links: links,
            bus_message_handler: None,
            pad_properties: HashMap::new(),
        })
    }
}

/// Bus audio: each input's audio (`audio_in_<i>`) is converted to
/// `audio_rate` stereo F32 and goes to an audio input-selector per bus, which
/// `program` (and `preview`) cut together with the video selectors. Outputs
/// `audio_pgm_out` and, with two buses, `audio_prv_out`. With two buses the
/// converted audio of an input is split by a tee into one queue per bus, so
/// both selectors are fed directly from the input and neither selector is in
/// front of the other. An input whose audio is not connected sends no audio:
/// while it is on a bus, that bus's audio output has a gap (an
/// `input-selector` emits nothing when its active pad has no data), so connect
/// every input's audio, or leave `audio` off.
fn build_audio(
    instance_id: &str,
    settings: &Settings,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(), BlockBuildError> {
    let id = |name: &str| format!("{}:{}", instance_id, name);
    let ids = [AUDIO_SELECTOR_ID, AUDIO_PREVIEW_SELECTOR_ID];
    let outs = ["audio_pgm_out", "audio_prv_out"];
    let prefixes = ["pgm", "prv"];
    let active = [settings.program, settings.preview];
    let buses = settings.buses;
    let mut selectors: Vec<(String, gst::Element, Vec<gst::Pad>)> = Vec::new();
    for bus_id in ids.iter().take(buses) {
        let selector_id = id(bus_id);
        let selector = make("input-selector", &selector_id)?;
        // Always off, as for the video selectors of a block with two buses: with
        // it on, an active input that has no data holds the other pads' queues,
        // and a query through the input's tee waits for them.
        selector.set_property("sync-streams", false);
        selector.set_property("cache-buffers", false);
        keep_program_stream_continuous(&selector);
        selectors.push((
            selector_id,
            selector,
            Vec::with_capacity(settings.num_inputs),
        ));
    }
    for i in 0..settings.num_inputs {
        let queue_id = id(&format!("audio_queue_{}", i));
        let convert_id = id(&format!("audio_convert_{}", i));
        let resample_id = id(&format!("audio_resample_{}", i));
        let caps_id = id(&format!("audio_caps_{}", i));
        let caps = gst::ElementFactory::make("capsfilter")
            .name(&caps_id)
            .property("caps", caps_of(&audio_caps(settings.audio_rate))?)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("audio_caps_{}: {}", i, e)))?;
        for (from, to) in [
            (&queue_id, &convert_id),
            (&convert_id, &resample_id),
            (&resample_id, &caps_id),
        ] {
            links.push((
                ElementPadRef::pad(from, "src"),
                ElementPadRef::pad(to, "sink"),
            ));
        }
        let mut targets: Vec<ElementPadRef> = Vec::new();
        for (bus, (selector_id, selector, pads)) in selectors.iter_mut().enumerate() {
            let pad = selector.request_pad_simple("sink_%u").ok_or_else(|| {
                BlockBuildError::ElementCreation(format!("audio selector sink pad {}", i))
            })?;
            let to = ElementPadRef::pad(selector_id.as_str(), pad.name().as_str());
            pads.push(pad);
            // An input's audio is paced by the selector: a deselected input's
            // audio (or an input with none connected, while it is the active
            // one) must not hold back the tee that feeds the other bus, or the
            // input's other consumers. The leaky queue in front of the sink pad
            // does that, with one bus as with two (the CLAUDE.md exception for a
            // leaky queue in front of a selector sink pad;
            // docs/UPSTREAM_NOTES.md, Switching). It keeps the queue's default
            // size: audio dropped on the active path would be heard.
            let bus_queue_id = id(&format!("audio_{}_queue_{}", prefixes[bus], i));
            let bus_queue = gst::ElementFactory::make("queue")
                .name(&bus_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("{}: {}", bus_queue_id, e))
                })?;
            bus_queue.set_property_from_str("leaky", "downstream");
            links.push((ElementPadRef::pad(&bus_queue_id, "src"), to));
            targets.push(ElementPadRef::pad(&bus_queue_id, "sink"));
            elements.push((bus_queue_id, bus_queue));
        }
        if buses == 1 {
            links.push((ElementPadRef::pad(&caps_id, "src"), targets.remove(0)));
        } else {
            let tee_id = id(&format!("audio_tee_{}", i));
            let tee = gst::ElementFactory::make("tee")
                .name(&tee_id)
                .property("allow-not-linked", true)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", tee_id, e)))?;
            links.push((
                ElementPadRef::pad(&caps_id, "src"),
                ElementPadRef::pad(&tee_id, "sink"),
            ));
            for (k, to) in targets.into_iter().enumerate() {
                links.push((ElementPadRef::pad(&tee_id, format!("src_{}", k)), to));
            }
            elements.push((tee_id, tee));
        }
        elements.push((queue_id.clone(), make("queue", &queue_id)?));
        elements.push((convert_id.clone(), make("audioconvert", &convert_id)?));
        elements.push((resample_id.clone(), make("audioresample", &resample_id)?));
        elements.push((caps_id, caps));
    }
    for (bus, (selector_id, selector, pads)) in selectors.into_iter().enumerate() {
        if let Some(pad) = pads.get(active[bus]) {
            selector.set_property("active-pad", pad);
        }
        let out_id = id(outs[bus]);
        // A queue behind the selector, with one bus as with two.
        {
            let q_id = id(&format!("{}_q", ids[bus]));
            links.push((
                ElementPadRef::pad(&selector_id, "src"),
                ElementPadRef::pad(&q_id, "sink"),
            ));
            links.push((
                ElementPadRef::pad(&q_id, "src"),
                ElementPadRef::pad(&out_id, "sink"),
            ));
            elements.push((q_id.clone(), decoupling_queue(&q_id)?));
        }
        elements.push((selector_id, selector));
        elements.push((out_id.clone(), make("identity", &out_id)?));
    }
    Ok(())
}

/// Whether an element of this factory is the strip's mixer: the CPU
/// `compositor` or the GL `glvideomixerelement` (`backend` = `gpu`).
pub(super) fn is_strip_mixer(factory: &str) -> bool {
    factory == "compositor" || factory == "glvideomixerelement"
}

fn input_of(value: &PropertyValue) -> Option<usize> {
    match value {
        PropertyValue::UInt(u) => Some(*u as usize),
        PropertyValue::Int(i) if *i >= 0 => Some(*i as usize),
        _ => None,
    }
}

/// Apply a live property of this block that is not a GStreamer property: for
/// the live path of `update_element_property`, which has `element` and the
/// property name the block's property maps to. `None` when it is not one of
/// this block's: the `program` and `preview` selectors (`active_input`) and
/// the strip's compositor (`strip_set`).
pub fn set_program(
    element: &gst::Element,
    property_name: &str,
    value: &PropertyValue,
) -> Option<Result<(), String>> {
    let factory = element.factory().map(|f| f.name())?;
    if property_name == STRIP_SET_PROPERTY && is_strip_mixer(&factory) {
        return Some(set_strip_set(element, value));
    }
    if property_name != ACTIVE_INPUT_PROPERTY || factory != "input-selector" {
        return None;
    }
    let name = element.name();
    let label = if name.ends_with(PREVIEW_SELECTOR_ID) {
        "preview"
    } else {
        "program"
    };
    let Some(input) = input_of(value) else {
        return Some(Err(format!("{}: must be an input number", label)));
    };
    let pad = element.static_pad(&format!("sink_{}", input));
    Some(match pad {
        Some(pad) => {
            // The input's gate opens before the selector switches to it, and
            // the old input's gate shuts after, if nothing else shows it.
            let change = if label == "preview" {
                Change::Preview(input)
            } else {
                Change::Program(input)
            };
            let apply = || {
                element.set_property("active-pad", &pad);
                remember(element, input);
                // The audio follows the video cut.
                if let Some(audio) = audio_selector_of(element) {
                    if let Some(pad) = audio.static_pad(&format!("sink_{}", input)) {
                        audio.set_property("active-pad", &pad);
                    }
                }
            };
            // One cut at a time per block (#1566).
            match input_gate::of(element) {
                Some(gates) => gates.cut(change, apply),
                None => apply(),
            }
            Ok(())
        }
        None => Err(format!("{}: the block has no input {}", label, input)),
    })
}

/// The block's bin and the instance prefix (`<instance>:`) of an element of it.
fn block_of(element: &gst::Element, own_id: &str) -> Option<(gst::Bin, String)> {
    let name = element.name();
    let base = name.strip_suffix(own_id)?.to_string();
    let bin = element.parent()?.downcast::<gst::Bin>().ok()?;
    Some((bin, base))
}

/// The strip's tile selectors, in tile order. Empty with one strip set.
fn tile_selectors_of(strip_mixer: &gst::Element) -> Vec<gst::Element> {
    let Some((bin, base)) = block_of(strip_mixer, STRIP_MIXER_ID) else {
        return Vec::new();
    };
    (0..)
        .map_while(|t| bin.by_name(&format!("{}strip_sel_{}", base, t)))
        .collect()
}

fn selector_sets(selector: &gst::Element) -> usize {
    selector.sink_pads().len()
}

/// Move every strip tile to set `value`: one call, every tile selector.
fn set_strip_set(strip_mixer: &gst::Element, value: &PropertyValue) -> Result<(), String> {
    let Some(set) = input_of(value) else {
        return Err("strip_set: must be a set number".to_string());
    };
    let selectors = tile_selectors_of(strip_mixer);
    let sets = selectors.first().map(selector_sets).unwrap_or(1);
    if set >= sets {
        return Err(format!(
            "strip_set: the block has {} strip set(s), 0 .. {}",
            sets,
            sets - 1
        ));
    }
    let apply = || {
        for selector in &selectors {
            if let Some(pad) = selector.static_pad(&format!("sink_{}", set)) {
                selector.set_property("active-pad", &pad);
            }
        }
        remember(strip_mixer, set);
    };
    // One cut at a time per block (#1566).
    match input_gate::of(strip_mixer) {
        Some(gates) => gates.cut(Change::StripSet(set), apply),
        None => apply(),
    }
    Ok(())
}

/// The audio selector beside the video selector `element` (program or
/// preview), when the block has audio.
fn audio_selector_of(element: &gst::Element) -> Option<gst::Element> {
    let name = element.name();
    let (base, audio_id) = match name.strip_suffix(PREVIEW_SELECTOR_ID) {
        Some(base) => (base, AUDIO_PREVIEW_SELECTOR_ID),
        None => (name.strip_suffix(SELECTOR_ID)?, AUDIO_SELECTOR_ID),
    };
    let bin = element.parent()?.downcast::<gst::Bin>().ok()?;
    bin.by_name(&format!("{}{}", base, audio_id))
}

/// A live property of this block read back: the input on a bus, read from its
/// selector (`None` until the selector has committed a pad, which it does
/// when data reaches it), or the strip's set.
pub fn program_of(element: &gst::Element, property_name: &str) -> Option<PropertyValue> {
    let factory = element.factory().map(|f| f.name())?;
    if property_name == STRIP_SET_PROPERTY && is_strip_mixer(&factory) {
        if let Some(set) = recall(element) {
            return Some(PropertyValue::UInt(set as u64));
        }
        let selectors = tile_selectors_of(element);
        let Some(first) = selectors.first() else {
            return Some(PropertyValue::UInt(0));
        };
        let pad = first.property::<Option<gst::Pad>>("active-pad")?;
        let n = pad.name().strip_prefix("sink_")?.parse::<u64>().ok()?;
        return Some(PropertyValue::UInt(n));
    }
    if property_name != ACTIVE_INPUT_PROPERTY || factory != "input-selector" {
        return None;
    }
    if let Some(input) = recall(element) {
        return Some(PropertyValue::UInt(input as u64));
    }
    let pad = element.property::<Option<gst::Pad>>("active-pad")?;
    let n = pad.name().strip_prefix("sink_")?.parse::<u64>().ok()?;
    Some(PropertyValue::UInt(n))
}

/// Program downstream sees one continuous stream, however often the program
/// changes input.
///
/// A cut makes the selector forward the new input's sticky `stream-start` and
/// `segment` events. They say nothing new (every input is a stream of the same
/// kind on the same clock), but a WebRTC viewer's sink (webrtcsink's
/// StreamProducer) takes them as a restart and re-bases its timestamps: the
/// RTP timestamps jump forward by the pipeline latency (about 300 ms) while
/// frames keep arriving, and the browser holds its picture until they catch
/// up. Measured at the player on a cut: a frame gap of 300-440 ms with the
/// events, 50 ms (one frame) without. A probe on the selector's source pad
/// passes the first `stream-start` and drops the rest, and passes a `segment`
/// only when it differs from the one before it (position and duration do not
/// count).
fn keep_program_stream_continuous(selector: &gst::Element) {
    let Some(src) = selector.static_pad("src") else {
        return;
    };
    let state = std::sync::Mutex::new(Continuity::default());
    // Flush events are not in `EVENT_DOWNSTREAM`: asked for on their own, so
    // the memory of the last segment goes with a flush.
    src.add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH,
        move |_pad, info| {
            let Some(gst::PadProbeData::Event(event)) = &info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
            if state.drops(event) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        },
    );
}

/// What the selector's source pad has passed on: whether a `stream-start`, and
/// the last `segment`.
#[derive(Default)]
struct Continuity {
    stream_started: bool,
    last_segment: Option<gst::FormattedSegment<gst::ClockTime>>,
}

impl Continuity {
    /// Whether `event` is a restart that says nothing new, and is dropped.
    /// A flush clears what is remembered: the pad's segment is gone after it,
    /// so the next `segment` must go through even when it is the same.
    fn drops(&mut self, event: &gst::Event) -> bool {
        match event.view() {
            gst::EventView::StreamStart(_) => std::mem::replace(&mut self.stream_started, true),
            gst::EventView::Segment(e) => {
                let Ok(segment) = e.segment().clone().downcast::<gst::ClockTime>() else {
                    return false;
                };
                if self
                    .last_segment
                    .as_ref()
                    .is_some_and(|l| same_timeline(l, &segment))
                {
                    return true;
                }
                self.last_segment = Some(segment);
                false
            }
            gst::EventView::FlushStop(_) => {
                self.last_segment = None;
                false
            }
            _ => false,
        }
    }
}

/// Two segments map buffer timestamps to running time the same way.
fn same_timeline(
    a: &gst::FormattedSegment<gst::ClockTime>,
    b: &gst::FormattedSegment<gst::ClockTime>,
) -> bool {
    a.start() == b.start()
        && a.stop() == b.stop()
        && a.time() == b.time()
        && a.base() == b.base()
        && a.offset() == b.offset()
        && a.rate() == b.rate()
        && a.applied_rate() == b.applied_rate()
        && a.flags() == b.flags()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(pairs: &[(&str, PropertyValue)]) -> HashMap<String, PropertyValue> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn defaults_make_a_one_row_strip_of_every_input() {
        let s = Settings::parse(&HashMap::new());
        assert_eq!(s.num_inputs, 4);
        assert_eq!(s.strip.strip_inputs, 4);
        assert_eq!(s.layout().unwrap().width, 1280);
    }

    #[test]
    fn strip_inputs_limits_the_strip_and_zero_means_all() {
        let s = Settings::parse(&props(&[
            ("num_inputs", PropertyValue::UInt(6)),
            ("strip_inputs", PropertyValue::UInt(4)),
        ]));
        assert_eq!((s.num_inputs, s.strip.strip_inputs), (6, 4));
        let s = Settings::parse(&props(&[
            ("num_inputs", PropertyValue::UInt(3)),
            ("strip_inputs", PropertyValue::UInt(9)),
        ]));
        assert_eq!(s.strip.strip_inputs, 3);
        let s = Settings::parse(&props(&[("num_inputs", PropertyValue::UInt(99))]));
        assert_eq!(s.num_inputs, MAX_INPUTS);
    }

    #[test]
    fn the_program_is_kept_inside_the_inputs() {
        let s = Settings::parse(&props(&[
            ("num_inputs", PropertyValue::UInt(3)),
            ("program", PropertyValue::UInt(7)),
        ]));
        assert_eq!(s.program, 2);
    }

    fn built(pairs: &[(&str, PropertyValue)]) -> Result<BlockBuildResult, BlockBuildError> {
        gst::init().unwrap();
        StripSwitcherBuilder.build(
            "t",
            &props(pairs),
            &BlockBuildContext::new(vec![], "all".into()),
        )
    }

    #[test]
    fn the_block_builds_with_cameras_in_the_strip_and_clips_program_only() {
        let r = built(&[
            ("num_inputs", PropertyValue::UInt(6)),
            ("strip_inputs", PropertyValue::UInt(4)),
        ])
        .unwrap();
        let ids: Vec<&str> = r.elements.iter().map(|(i, _)| i.as_str()).collect();
        for i in 0..4 {
            assert!(ids.contains(&format!("t:tee_{}", i).as_str()), "tee {}", i);
        }
        for i in 4..6 {
            assert!(!ids.contains(&format!("t:tee_{}", i).as_str()), "tee {}", i);
            assert!(ids.contains(&format!("t:pgm_queue_{}", i).as_str()));
        }
        assert!(ids.contains(&"t:selector"));
        assert!(ids.contains(&"t:strip_caps"));
        assert!(ids.contains(&"t:pgm_caps"));
    }

    #[test]
    fn nine_tiles_in_four_columns_is_refused() {
        let err = built(&[("num_inputs", PropertyValue::UInt(9))])
            .err()
            .unwrap();
        assert!(err.to_string().contains("rows"), "{}", err);
    }

    #[test]
    fn program_accepts_known_inputs_and_refuses_others() {
        let r = built(&[("num_inputs", PropertyValue::UInt(3))]).unwrap();
        let (_, selector) = r.elements.iter().find(|(i, _)| i == "t:selector").unwrap();
        set_program(selector, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(2))
            .unwrap()
            .unwrap();
        // The selector commits `active-pad` when the next buffer or stream
        // start reaches it, so the readback is only meaningful once the flow
        // runs (a unit test cannot see it; it needs a running flow).
        assert!(program_of(selector, "other").is_none());
        assert!(
            set_program(selector, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(3))
                .unwrap()
                .is_err()
        );
        assert!(set_program(selector, "other", &PropertyValue::UInt(1)).is_none());
    }
    /// A cut does not send the sink a second `stream-start` or `segment`:
    /// webrtcsink re-bases its RTP timestamps on them, which froze a viewer's
    /// picture for about 300 ms on every cut.
    #[test]
    fn a_cut_sends_no_new_stream_start_or_segment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let selector = gst::ElementFactory::make("input-selector").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline.add_many([&selector, &sink]).unwrap();
        selector.link(&sink).unwrap();
        let mut pads = Vec::new();
        for _ in 0..2 {
            let src = gst::ElementFactory::make("videotestsrc")
                .property("is-live", true)
                .build()
                .unwrap();
            pipeline.add(&src).unwrap();
            let pad = selector.request_pad_simple("sink_%u").unwrap();
            src.static_pad("src").unwrap().link(&pad).unwrap();
            pads.push(pad);
        }
        keep_program_stream_continuous(&selector);
        let starts = Arc::new(AtomicUsize::new(0));
        let segments = Arc::new(AtomicUsize::new(0));
        let buffers = Arc::new(AtomicUsize::new(0));
        {
            let (starts, segments, buffers) = (starts.clone(), segments.clone(), buffers.clone());
            sink.static_pad("sink").unwrap().add_probe(
                gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER,
                move |_, info| {
                    match &info.data {
                        Some(gst::PadProbeData::Event(e)) => match e.type_() {
                            gst::EventType::StreamStart => {
                                starts.fetch_add(1, Ordering::SeqCst);
                            }
                            gst::EventType::Segment => {
                                segments.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => {}
                        },
                        Some(gst::PadProbeData::Buffer(_)) => {
                            buffers.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                    gst::PadProbeReturn::Ok
                },
            );
        }
        selector.set_property("active-pad", &pads[0]);
        pipeline.set_state(gst::State::Playing).unwrap();
        let wait_for = |n: usize| {
            for _ in 0..100 {
                if buffers.load(Ordering::SeqCst) >= n {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("no buffers after the cut");
        };
        wait_for(3);
        for pad in pads.iter().cycle().skip(1).take(3) {
            selector.set_property("active-pad", pad);
            let n = buffers.load(Ordering::SeqCst) + 3;
            wait_for(n);
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1, "one stream-start");
        assert_eq!(segments.load(Ordering::SeqCst), 1, "one segment");
    }

    /// After a flush the pad's segment is gone, so the segment that follows must
    /// reach downstream even when it equals the one before; without a segment
    /// the next buffer is a data-flow error.
    #[test]
    fn a_segment_after_a_flush_is_passed_on() {
        gst::init().unwrap();
        let segment_event = || {
            let mut seg = gst::FormattedSegment::<gst::ClockTime>::new();
            seg.set_start(gst::ClockTime::ZERO);
            gst::event::Segment::new(&seg)
        };
        let mut c = Continuity::default();
        assert!(!c.drops(&gst::event::StreamStart::new("s")));
        assert!(!c.drops(&segment_event()), "the first segment goes through");
        assert!(
            c.drops(&segment_event()),
            "the same segment again is dropped"
        );
        assert!(
            c.drops(&gst::event::StreamStart::new("t")),
            "a second stream-start is dropped"
        );
        assert!(!c.drops(&gst::event::FlushStart::new()));
        assert!(!c.drops(&gst::event::FlushStop::new(true)));
        assert!(
            !c.drops(&segment_event()),
            "the segment after the flush goes through"
        );
        assert!(
            c.drops(&segment_event()),
            "and the one after it is again the same"
        );
    }

    fn pad_names(pairs: &[(&str, PropertyValue)]) -> (Vec<String>, Vec<String>) {
        let pads = StripSwitcherBuilder
            .get_external_pads(&props(pairs))
            .unwrap();
        (
            pads.inputs.into_iter().map(|p| p.name).collect(),
            pads.outputs.into_iter().map(|p| p.name).collect(),
        )
    }

    #[test]
    fn audio_pads_exist_only_when_asked_for() {
        let (ins, outs) = pad_names(&[("num_inputs", PropertyValue::UInt(2))]);
        assert_eq!(ins, ["video_in_0", "video_in_1"]);
        assert_eq!(outs, ["pgm_out", "strip_out"]);
        let (ins, outs) = pad_names(&[
            ("num_inputs", PropertyValue::UInt(2)),
            ("audio", PropertyValue::Bool(true)),
        ]);
        assert_eq!(
            ins,
            ["video_in_0", "video_in_1", "audio_in_0", "audio_in_1"]
        );
        assert_eq!(outs, ["pgm_out", "strip_out", "audio_pgm_out"]);
        // The elements are the ones the pads point at.
        let r = built(&[
            ("num_inputs", PropertyValue::UInt(2)),
            ("audio", PropertyValue::Bool(true)),
        ])
        .unwrap();
        let ids: Vec<&str> = r.elements.iter().map(|(i, _)| i.as_str()).collect();
        for want in [
            "t:audio_queue_0",
            "t:audio_queue_1",
            "t:audio_selector",
            "t:audio_pgm_out",
        ] {
            assert!(ids.contains(&want), "{}", want);
        }
        let r = built(&[("num_inputs", PropertyValue::UInt(2))]).unwrap();
        assert!(r.elements.iter().all(|(i, _)| !i.contains("audio")));
    }

    /// The audio rate is a property: the default is 48 kHz, another value is
    /// the caps' rate, and a rate outside the range is refused.
    #[test]
    fn the_audio_rate_is_a_property() {
        let rate_of = |pairs: &[(&str, PropertyValue)]| {
            let r = built(pairs).unwrap();
            let (_, caps) = r
                .elements
                .iter()
                .find(|(i, _)| i == "t:audio_caps_0")
                .unwrap();
            caps.property::<gst::Caps>("caps")
                .structure(0)
                .unwrap()
                .get::<i32>("rate")
                .unwrap()
        };
        let base = [
            ("num_inputs", PropertyValue::UInt(2)),
            ("audio", PropertyValue::Bool(true)),
        ];
        assert_eq!(rate_of(&base), 48000);
        let mut with = base.to_vec();
        with.push(("audio_rate", PropertyValue::UInt(44100)));
        assert_eq!(rate_of(&with), 44100);
        // With audio off the rate is not used, and not checked.
        assert!(built(&[
            ("num_inputs", PropertyValue::UInt(2)),
            ("audio_rate", PropertyValue::UInt(0)),
        ])
        .is_ok());
        for bad in [0u64, 7999, 192_001, u64::MAX] {
            let mut with = base.to_vec();
            with.push(("audio_rate", PropertyValue::UInt(bad)));
            assert!(
                matches!(built(&with), Err(BlockBuildError::InvalidConfiguration(_))),
                "{}",
                bad
            );
        }
    }

    /// The audio follows the video cut: two sine sources of different
    /// level on `audio_in_0` and `audio_in_1`, and `program` (the same call
    /// the live property path makes) moves `audio_pgm_out` from one to the
    /// other. Without a program change the audio is the first input's.
    #[test]
    fn the_audio_is_cut_with_the_video() {
        use gstreamer_app as gst_app;
        let r = built(&[
            ("num_inputs", PropertyValue::UInt(2)),
            ("audio", PropertyValue::Bool(true)),
        ])
        .unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &r.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &r.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        for (i, volume) in [(0, 0.2f64), (1, 0.8f64)] {
            // One source in S16 stereo and one in mono 44.1 kHz: the block
            // adapts each input.
            let caps = if i == 0 {
                "audio/x-raw,format=S16LE,rate=48000,channels=2"
            } else {
                "audio/x-raw,format=F32LE,rate=44100,channels=1"
            };
            let src = gst::parse::bin_from_description(
                &format!(
                    "audiotestsrc is-live=true wave=sine freq=440 volume={} ! {} ! identity",
                    volume, caps
                ),
                true,
            )
            .unwrap();
            pipeline.add(&src).unwrap();
            src.link(&elements[&format!("t:audio_queue_{}", i)])
                .unwrap();
        }
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline.add(&sink).unwrap();
        elements["t:audio_pgm_out"].link(&sink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let level = |sink: &gst_app::AppSink| -> f32 {
            // The loudest sample of the next buffers that are not silence.
            let mut peak = 0.0f32;
            for _ in 0..6 {
                let s = sink
                    .try_pull_sample(gst::ClockTime::from_seconds(5))
                    .expect("no program audio");
                let caps = s.caps().unwrap().structure(0).unwrap();
                assert_eq!(caps.get::<i32>("rate").unwrap(), 48000);
                assert_eq!(caps.get::<i32>("channels").unwrap(), 2);
                assert_eq!(caps.get::<&str>("format").unwrap(), "F32LE");
                let m = s.buffer().unwrap().map_readable().unwrap();
                for c in m.as_slice().as_chunks::<4>().0 {
                    peak = peak.max(f32::from_le_bytes(*c).abs());
                }
            }
            peak
        };
        // Program 0 by default: the quiet input.
        let first = level(&sink);
        assert!(
            (first - 0.2).abs() < 0.05,
            "input 0 on program: peak {}",
            first
        );
        let selector = &elements["t:selector"];
        set_program(selector, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(1))
            .unwrap()
            .unwrap();
        // Drain what was in flight, then the loud input.
        let t0 = std::time::Instant::now();
        let mut peak = 0.0;
        while t0.elapsed().as_secs() < 5 && peak < 0.5 {
            peak = level(&sink);
        }
        assert!(
            (peak - 0.8).abs() < 0.1,
            "input 1 on program: peak {}",
            peak
        );
        set_program(selector, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(0))
            .unwrap()
            .unwrap();
        let t0 = std::time::Instant::now();
        while t0.elapsed().as_secs() < 5 && peak > 0.5 {
            peak = level(&sink);
        }
        assert!((peak - 0.2).abs() < 0.05, "back to input 0: peak {}", peak);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    fn ids_of(r: &BlockBuildResult) -> Vec<String> {
        r.elements.iter().map(|(i, _)| i.clone()).collect()
    }

    fn u(n: u64) -> PropertyValue {
        PropertyValue::UInt(n)
    }

    /// With one bus and one strip set (the defaults) the block is what it was:
    /// no second bus, no tile selectors, a tee only on strip inputs.
    #[test]
    fn one_bus_and_one_set_is_the_block_it_was() {
        let r = built(&[("num_inputs", u(6)), ("strip_inputs", u(4))]).unwrap();
        let ids = ids_of(&r);
        // The selector has a queue behind it and syncs no streams, as with two
        // buses (the deadlock mechanism does not need a second selector).
        assert!(ids.contains(&"t:selector_q".to_string()));
        let sel = r
            .elements
            .iter()
            .find(|(i, _)| i == "t:selector")
            .map(|(_, e)| e.clone())
            .unwrap();
        assert!(!sel.property::<bool>("sync-streams"));
        assert!(ids
            .iter()
            .all(|i| !i.contains("prv") && !i.contains("strip_sel")));
        assert_eq!(ids.iter().filter(|i| i.starts_with("t:tee_")).count(), 4);
        assert_eq!(
            ids.iter().filter(|i| i.starts_with("t:pgm_queue_")).count(),
            6
        );
        let s = Settings::parse(&HashMap::new());
        assert_eq!(
            (s.buses, s.strip_sets, s.preview, s.strip_set),
            (1, 1, 0, 0)
        );
        let (ins, outs) = pad_names(&[("num_inputs", u(2)), ("audio", PropertyValue::Bool(true))]);
        assert_eq!(
            ins,
            ["video_in_0", "video_in_1", "audio_in_0", "audio_in_1"]
        );
        assert_eq!(outs, ["pgm_out", "strip_out", "audio_pgm_out"]);
    }

    /// The audio of a block with one bus is built like that of two: a leaky
    /// queue in front of each selector sink pad, a queue behind the selector,
    /// and `sync-streams` off, so an input with no audio cannot stall the
    /// upstream of the others.
    #[test]
    fn one_bus_audio_is_decoupled_too() {
        let r = built(&[("num_inputs", u(2)), ("audio", PropertyValue::Bool(true))]).unwrap();
        let ids = ids_of(&r);
        for want in [
            "t:audio_pgm_queue_0",
            "t:audio_pgm_queue_1",
            "t:audio_selector_q",
        ] {
            assert!(ids.contains(&want.to_string()), "{}", want);
        }
        let get = |name: &str| {
            r.elements
                .iter()
                .find(|(i, _)| i == name)
                .map(|(_, e)| e.clone())
                .unwrap()
        };
        assert!(!get("t:audio_selector").property::<bool>("sync-streams"));
        let leaky = get("t:audio_pgm_queue_0").property_value("leaky");
        let (_, nick) = gst::glib::EnumValue::from_value(&leaky).unwrap();
        assert_eq!(nick.nick(), "downstream");
        // No tee: one bus, one consumer of each input's audio.
        assert!(!ids.iter().any(|i| i.starts_with("t:audio_tee_")));
    }

    #[test]
    fn two_buses_add_prv_out_and_audio_prv_out() {
        let want = [("num_inputs", u(3)), ("buses", u(2))];
        let (_, outs) = pad_names(&want);
        assert_eq!(outs, ["pgm_out", "strip_out", "prv_out"]);
        let (ins, outs) = pad_names(&[
            ("num_inputs", u(2)),
            ("buses", u(2)),
            ("audio", PropertyValue::Bool(true)),
        ]);
        assert_eq!(ins.len(), 4);
        assert_eq!(
            outs,
            [
                "pgm_out",
                "strip_out",
                "prv_out",
                "audio_pgm_out",
                "audio_prv_out"
            ]
        );
        let r = built(&[
            ("num_inputs", u(2)),
            ("buses", u(2)),
            ("audio", PropertyValue::Bool(true)),
        ])
        .unwrap();
        let ids = ids_of(&r);
        for want in [
            "t:selector",
            "t:selector_prv",
            "t:prv_queue_0",
            "t:prv_queue_1",
            "t:prv_caps",
            "t:audio_selector",
            "t:audio_selector_prv",
            "t:audio_prv_out",
            "t:audio_tee_0",
            "t:audio_pgm_queue_1",
            "t:audio_prv_queue_1",
            "t:selector_q",
            "t:selector_prv_q",
            "t:audio_selector_q",
            "t:audio_selector_prv_q",
        ] {
            assert!(ids.contains(&want.to_string()), "{}", want);
        }
        // Every input's tee feeds its strip tile and both buses; no selector
        // feeds another.
        let tee_links = r
            .internal_links
            .iter()
            .filter(|(a, _)| a.element_id == "t:tee_1")
            .count();
        assert_eq!(tee_links, 3, "tile, pgm, prv");
        for (a, b) in &r.internal_links {
            let is_sel = |id: &str| id.contains("selector") && !id.ends_with("_q");
            assert!(
                !(is_sel(&a.element_id) && is_sel(&b.element_id)),
                "selectors in series: {} -> {}",
                a.element_id,
                b.element_id
            );
        }
    }

    #[test]
    fn strip_sets_put_a_selector_in_front_of_each_tile() {
        let r = built(&[
            ("num_inputs", u(7)),
            ("strip_inputs", u(3)),
            ("strip_sets", u(2)),
            ("buses", u(2)),
        ])
        .unwrap();
        let ids = ids_of(&r);
        for t in 0..3 {
            let id = format!("t:strip_sel_{}", t);
            assert!(ids.contains(&id), "{}", id);
            // Two inputs feed tile t: t and 3 + t.
            let feeding = r
                .internal_links
                .iter()
                .filter(|(_, b)| b.element_id == id)
                .count();
            assert_eq!(feeding, 2);
        }
        assert!(!ids.contains(&"t:strip_sel_3".to_string()));
        // Input 6 is in no set: bus-only, but still on both buses.
        let tee6 = r
            .internal_links
            .iter()
            .filter(|(a, _)| a.element_id == "t:tee_6")
            .count();
        assert_eq!(tee6, 2);
        // All inputs have a tee (strip + two buses, or two buses).
        assert_eq!(ids.iter().filter(|i| i.starts_with("t:tee_")).count(), 7);
    }

    #[test]
    fn forty_inputs_in_four_sets_of_ten_build() {
        let r = built(&[
            ("num_inputs", u(40)),
            ("strip_inputs", u(10)),
            ("columns", u(5)),
            ("strip_sets", u(4)),
            ("buses", u(2)),
        ])
        .unwrap();
        let ids = ids_of(&r);
        assert_eq!(
            ids.iter().filter(|i| i.starts_with("t:strip_sel_")).count(),
            10
        );
        assert_eq!(ids.iter().filter(|i| i.starts_with("t:tee_")).count(), 40);
    }

    fn settings_of(pairs: &[(&str, PropertyValue)]) -> Settings {
        let props: HashMap<String, PropertyValue> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        Settings::parse(&props)
    }

    /// The strip-layout API offers a layout only for settings the block builds
    /// with: the same validation as `build`.
    #[test]
    fn layout_of_refuses_settings_the_block_will_not_build() {
        let props = |pairs: &[(&str, PropertyValue)]| -> HashMap<String, PropertyValue> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect()
        };
        assert!(Settings::layout_of(&props(&[])).is_ok());
        // Four sets of ten tiles need 40 inputs; the block has 8.
        let e = Settings::layout_of(&props(&[
            ("num_inputs", u(8)),
            ("strip_inputs", u(10)),
            ("strip_sets", u(4)),
        ]))
        .unwrap_err();
        assert!(!e.is_empty(), "{}", e);
        assert!(Settings::layout_of(&props(&[("num_inputs", u(41))]))
            .unwrap_err()
            .contains("above the limit"));
    }

    #[test]
    fn validate_refuses_huge_and_boundary_values_without_wrapping() {
        // strip_sets: 0, the limit, one above, and values that would wrap
        // `strip_sets * strip_inputs` in usize.
        let v = |sets: u64| settings_of(&[("strip_sets", u(sets))]).validate(0);
        assert!(v(0).unwrap_err().contains("strip_sets"));
        for huge in [MAX_INPUTS as u64 + 1, 1 << 32, 1 << 63, u64::MAX] {
            let e = v(huge).unwrap_err();
            assert!(e.contains("above the limit"), "{}: {}", huge, e);
        }
        // Boundary: 40 sets of 1 tile in 40 inputs is fine, 40 of 2 is not.
        let ok = settings_of(&[
            ("num_inputs", u(40)),
            ("strip_inputs", u(1)),
            ("strip_sets", u(40)),
        ]);
        assert_eq!(ok.validate(40), Ok(()));
        let e = settings_of(&[
            ("num_inputs", u(40)),
            ("strip_inputs", u(2)),
            ("strip_sets", u(40)),
        ])
        .validate(40)
        .unwrap_err();
        assert!(e.contains("need 80 inputs"), "{}", e);
        // A hand-built Settings whose product wraps.
        let mut wrap = ok;
        wrap.strip_sets = MAX_INPUTS;
        wrap.strip.strip_inputs = usize::MAX / 2 + 1;
        assert!(wrap.validate(40).unwrap_err().contains("need"));
        // strip_inputs huge is clamped to num_inputs by parse.
        let s = settings_of(&[("strip_inputs", u(u64::MAX)), ("num_inputs", u(6))]);
        assert_eq!(s.strip.strip_inputs, 6);
        assert_eq!(s.validate(6), Ok(()));
        // num_inputs huge is refused with the limit.
        for huge in [41u64, u64::MAX] {
            let s = settings_of(&[("num_inputs", u(huge))]);
            assert_eq!(s.num_inputs, MAX_INPUTS);
            assert!(s.validate(huge).unwrap_err().contains("40"));
        }
    }

    #[test]
    fn invalid_combinations_are_refused_with_a_reason() {
        let err = |pairs: &[(&str, PropertyValue)]| built(pairs).err().unwrap().to_string();
        assert!(err(&[("buses", u(3))]).contains("buses"));
        assert!(err(&[("buses", u(0))]).contains("buses"));
        assert!(err(&[("strip_sets", u(0))]).contains("strip_sets"));
        let e = err(&[("num_inputs", u(6)), ("strip_sets", u(2))]);
        assert!(e.contains("need 12 inputs") && e.contains("has 6"), "{}", e);
        let e = err(&[
            ("num_inputs", u(6)),
            ("strip_inputs", u(3)),
            ("strip_sets", u(2)),
            ("strip_set", u(2)),
        ]);
        assert!(e.contains("strip_set"), "{}", e);
        let e = err(&[("num_inputs", u(41))]);
        assert!(e.contains("40"), "{}", e);
    }

    /// The same live path `PATCH .../properties` takes: preview and strip_set
    /// have bounds like program, and the tile selectors all move together.
    #[test]
    fn preview_and_strip_set_have_bounds() {
        let r = built(&[
            ("num_inputs", u(6)),
            ("strip_inputs", u(3)),
            ("strip_sets", u(2)),
            ("buses", u(2)),
            ("audio", PropertyValue::Bool(true)),
        ])
        .unwrap();
        let pipeline = gst::Pipeline::new();
        let mut el = HashMap::new();
        for (id, e) in &r.elements {
            pipeline.add(e).unwrap();
            el.insert(id.clone(), e.clone());
        }
        let prv = &el["t:selector_prv"];
        assert!(set_program(prv, ACTIVE_INPUT_PROPERTY, &u(5))
            .unwrap()
            .is_ok());
        let e = set_program(prv, ACTIVE_INPUT_PROPERTY, &u(6))
            .unwrap()
            .unwrap_err();
        assert!(e.starts_with("preview:"), "{}", e);
        let pgm = &el["t:selector"];
        let e = set_program(pgm, ACTIVE_INPUT_PROPERTY, &u(6))
            .unwrap()
            .unwrap_err();
        assert!(e.starts_with("program:"), "{}", e);
        let mixer = &el["t:strip_mixer"];
        assert!(set_program(mixer, STRIP_SET_PROPERTY, &u(1))
            .unwrap()
            .is_ok());
        assert!(matches!(
            program_of(mixer, STRIP_SET_PROPERTY),
            Some(PropertyValue::UInt(1))
        ));
        assert!(matches!(
            program_of(prv, ACTIVE_INPUT_PROPERTY),
            Some(PropertyValue::UInt(5))
        ));
        assert!(set_program(mixer, STRIP_SET_PROPERTY, &u(2))
            .unwrap()
            .is_err());
        assert!(
            set_program(mixer, STRIP_SET_PROPERTY, &PropertyValue::Bool(true))
                .unwrap()
                .is_err()
        );
        // One strip set: only 0.
        let r = built(&[("num_inputs", u(3))]).unwrap();
        let pipeline = gst::Pipeline::new();
        for (_, e) in &r.elements {
            pipeline.add(e).unwrap();
        }
        let (_, mixer) = r
            .elements
            .iter()
            .find(|(i, _)| i == "t:strip_mixer")
            .unwrap();
        assert!(set_program(mixer, STRIP_SET_PROPERTY, &u(0))
            .unwrap()
            .is_ok());
        assert!(set_program(mixer, STRIP_SET_PROPERTY, &u(1))
            .unwrap()
            .is_err());
        assert!(matches!(
            program_of(mixer, STRIP_SET_PROPERTY),
            Some(PropertyValue::UInt(0))
        ));
    }

    /// Stops a test pipeline when the test ends, also when it panics.
    struct StopOnDrop(gst::Pipeline);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = self.0.set_state(gst::State::Null);
        }
    }

    /// Two threads cut the program bus of a built block at once, 200 pairs, to
    /// two different inputs (#1566). After each pair the input the block
    /// reports is one of the two, and its gate is open and no other gate of
    /// the program bus is. With `play` the pipeline runs on live test sources
    /// and the real `input-selector`'s `active-pad` must also be the reported
    /// input's pad (polled for up to 5 s, since the selector commits its pad
    /// when the next buffer reaches it). Without `play` the elements are not
    /// linked or run, and `active-pad` is not read.
    fn concurrent_cuts_on(backend: &str, play: bool) {
        let r = built(&[
            ("num_inputs", PropertyValue::UInt(6)),
            ("strip_inputs", PropertyValue::UInt(2)),
            ("backend", PropertyValue::String(backend.to_string())),
            (
                "pgm_resolution",
                PropertyValue::String("160x90".to_string()),
            ),
        ])
        .unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &r.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        let _stop = StopOnDrop(pipeline.clone());
        if play {
            for (a, b) in &r.internal_links {
                elements[&a.element_id]
                    .link_pads(
                        a.pad_name.as_deref(),
                        &elements[&b.element_id],
                        b.pad_name.as_deref(),
                    )
                    .unwrap();
            }
            // Both outputs are read, so nothing backs up or ends not-linked.
            for out in ["t:pgm_caps", "t:strip_caps"] {
                let sink = gst::ElementFactory::make("fakesink")
                    .property("sync", false)
                    .build()
                    .unwrap();
                pipeline.add(&sink).unwrap();
                elements[out].link(&sink).unwrap();
            }
            for i in 0..6 {
                let src = gst::parse::bin_from_description(
                    "videotestsrc is-live=true ! \
                     video/x-raw,width=160,height=90,framerate=100/1 ! identity",
                    true,
                )
                .unwrap();
                pipeline.add(&src).unwrap();
                src.link(&elements[&format!("t:queue_{}", i)]).unwrap();
            }
            pipeline.set_state(gst::State::Playing).unwrap();
        }
        let pgm = elements["t:selector"].clone();
        let gates = input_gate::of(&pgm).unwrap();
        for round in 0..200usize {
            // Different pairs each round, never the input already on air.
            let pair = [2 + round % 4, 2 + (round + 1 + round / 4 % 3) % 4];
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                for input in pair {
                    let (pgm, barrier) = (&pgm, &barrier);
                    s.spawn(move || {
                        barrier.wait();
                        set_program(
                            pgm,
                            ACTIVE_INPUT_PROPERTY,
                            &PropertyValue::UInt(input as u64),
                        )
                        .unwrap()
                        .unwrap();
                    });
                }
            });
            // What the block reports is its own record of the cut (`remember`,
            // written under the cut lock in the same step as the selector's
            // `set_property`).
            let reported = program_of(&pgm, ACTIVE_INPUT_PROPERTY);
            let Some(PropertyValue::UInt(on_pad)) = reported else {
                panic!(
                    "round {}: the block reports no input: {:?}",
                    round, reported
                );
            };
            let on_pad = on_pad as usize;
            assert!(
                pair.contains(&on_pad),
                "round {}: the block reports input {}, neither of the cuts {:?}",
                round,
                on_pad,
                pair
            );
            assert!(
                gates.is_open(on_pad),
                "round {}: program is on input {} and its gate is shut",
                round,
                on_pad
            );
            // The strip's inputs 0 and 1, and the one on air, nothing else.
            let open: Vec<usize> = (0..6).filter(|i| gates.is_open(*i)).collect();
            let mut want = vec![0, 1, on_pad];
            want.sort_unstable();
            assert_eq!(open, want, "round {}", round);
            if play {
                // The selector itself ends on the reported input's pad.
                let want_pad = format!("sink_{}", on_pad);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let active = pgm
                        .property::<Option<gst::Pad>>("active-pad")
                        .map(|p| p.name().to_string());
                    if active.as_deref() == Some(want_pad.as_str()) {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "round {}: reported input {}, selector's active pad {:?}",
                        round,
                        on_pad,
                        active
                    );
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }
    }

    #[test]
    fn two_cuts_at_once_on_one_bus_keep_program_open_on_the_cpu_backend() {
        concurrent_cuts_on("cpu", true);
    }

    #[test]
    #[serial_test::serial(gl)]
    fn two_cuts_at_once_on_one_bus_keep_program_open_on_the_gpu_backend() {
        gst::init().unwrap();
        let gl = [
            "glvideomixerelement",
            "glupload",
            "glcolorconvert",
            "gldownload",
        ];
        if gl.iter().any(|f| gst::ElementFactory::find(f).is_none()) {
            eprintln!("skipped: the GL elements are not installed");
            return;
        }
        // Not run: building the GL strip needs a GL context the unit-test
        // process may not have. The program selector is the same element on
        // both backends and the CPU test reads its `active-pad`; this one
        // checks the gates and the reported input of the GL build.
        concurrent_cuts_on("gpu", false);
    }

    #[test]
    fn the_gates_follow_program_preview_and_strip_set() {
        let r = built(&[
            ("num_inputs", PropertyValue::UInt(6)),
            ("strip_inputs", PropertyValue::UInt(2)),
            ("strip_sets", PropertyValue::UInt(3)),
            ("buses", PropertyValue::UInt(2)),
            ("preview", PropertyValue::UInt(1)),
        ])
        .unwrap();
        // The tile selectors are found through the block's bin.
        let pipeline = gst::Pipeline::new();
        for (_, e) in &r.elements {
            pipeline.add(e).unwrap();
        }
        let find = |id: &str| pipeline.by_name(id).unwrap();
        let pgm = find("t:selector");
        let prv = find("t:selector_prv");
        let mixer = find("t:strip_mixer");
        let gates = input_gate::of(&pgm).unwrap();
        let open = || -> Vec<usize> { (0..6).filter(|i| gates.is_open(*i)).collect() };
        assert_eq!(open(), [0, 1], "as built: program 0, preview 1, set 0");
        set_program(&pgm, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(4))
            .unwrap()
            .unwrap();
        assert_eq!(open(), [0, 1, 4]);
        set_program(&mixer, STRIP_SET_PROPERTY, &PropertyValue::UInt(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            open(),
            [1, 2, 3, 4],
            "set 1 shows 2 and 3; 0 is shown by nothing"
        );
        set_program(&prv, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(5))
            .unwrap()
            .unwrap();
        assert_eq!(open(), [2, 3, 4, 5]);
        // A refused cut changes no gate.
        assert!(
            set_program(&pgm, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(6))
                .unwrap()
                .is_err()
        );
        assert_eq!(open(), [2, 3, 4, 5]);
    }

    /// One PATCH with program, preview and strip_set applies them in a fixed
    /// order whatever the order of the request's keys.
    #[test]
    fn a_patch_applies_program_then_preview_then_strip_set() {
        // The function the state's PATCH path calls; a demonstration of the
        // order, not of that call site (see the PR).
        let mut patch: Vec<(String, u8)> = ["strip_set", "other", "preview", "program"]
            .iter()
            .enumerate()
            .map(|(i, n)| (n.to_string(), i as u8))
            .collect();
        order_patch(&mut patch);
        let names: Vec<&str> = patch.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["program", "preview", "strip_set", "other"]);
    }
}
