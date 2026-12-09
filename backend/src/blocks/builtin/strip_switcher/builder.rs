//! Pipeline construction for the Strip Switcher block (CPU backend).

use super::definition::{
    AUDIO_PROPERTY, DEFAULT_COLUMNS, DEFAULT_FRAMERATE, DEFAULT_INPUTS, DEFAULT_LATENCY_MS,
    DEFAULT_PGM_RESOLUTION, DEFAULT_TILE_HEIGHT, DEFAULT_TILE_WIDTH, MAX_INPUTS,
};
use super::layout::{self, StripLayout, StripParams};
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

/// The id of the audio selector (with `audio` on): `program` cuts it with
/// the video selector.
pub const AUDIO_SELECTOR_ID: &str = "audio_selector";

/// Audio of the inputs is converted to this before the selector, so program
/// audio is one continuous stream however the program is cut.
const AUDIO_CAPS: &str = "audio/x-raw,format=F32LE,rate=48000,channels=2,layout=interleaved";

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
    /// The block has audio pads: `audio_in_<i>` for each input and
    /// `audio_pgm_out`.
    pub audio: bool,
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
                tile_width: uint(properties, "tile_width", DEFAULT_TILE_WIDTH as u64) as u32,
                tile_height: uint(properties, "tile_height", DEFAULT_TILE_HEIGHT as u64) as u32,
            },
            program: (uint(properties, "program", 0) as usize).min(num_inputs - 1),
            audio: match properties.get(AUDIO_PROPERTY) {
                Some(PropertyValue::Bool(b)) => *b,
                Some(PropertyValue::String(s)) => s.trim() == "true",
                _ => false,
            },
        }
    }

    /// The strip's geometry.
    pub fn layout(&self) -> Result<StripLayout, String> {
        layout::compute(&self.strip)
    }
}

fn make(factory: &str, name: &str) -> Result<gst::Element, BlockBuildError> {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", name, e)))
}

fn caps_of(s: &str) -> Result<gst::Caps, BlockBuildError> {
    s.parse::<gst::Caps>()
        .map_err(|_| BlockBuildError::InvalidConfiguration(format!("Invalid caps: {}", s)))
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
        }
        Some(ExternalPads { inputs, outputs })
    }

    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        _ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        let settings = Settings::parse(properties);
        let layout = settings
            .layout()
            .map_err(BlockBuildError::InvalidConfiguration)?;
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

        // The strip: the CPU compositor. A pad that has not delivered a buffer
        // is not waited for, so an input that never starts does not hold the
        // strip back; a stalled one repeats its last frame.
        let strip_mixer_id = id("strip_mixer");
        let strip_mixer = gst::ElementFactory::make("compositor")
            .name(&strip_mixer_id)
            .property("force-live", true)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("compositor: {}", e)))?;
        strip_mixer.set_property_from_str("background", "black");
        if strip_mixer.has_property("latency") {
            strip_mixer.set_property_from_str("latency", &(latency_ms * 1_000_000).to_string());
        }
        if strip_mixer.has_property("ignore-inactive-pads") {
            strip_mixer.set_property("ignore-inactive-pads", true);
        }
        crate::gst::aggregator_start::disarm_start_time_selection(&strip_mixer);

        // The program: one input at a time.
        let selector_id = id(SELECTOR_ID);
        let selector = make("input-selector", &selector_id)?;
        selector.set_property("sync-streams", true);
        selector.set_property("cache-buffers", false);
        keep_program_stream_continuous(&selector);

        let mut selector_pads = Vec::with_capacity(settings.num_inputs);
        for i in 0..settings.num_inputs {
            let queue_id = id(&format!("queue_{}", i));
            let input_id = id(&format!("input_{}", i));
            let convert_id = id(&format!("videoconvert_{}", i));
            let pgm_queue_id = id(&format!("pgm_queue_{}", i));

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
            // A deselected input must never hold back the strip: its branch to
            // the selector drops the oldest frames when it is not read.
            let pgm_queue = gst::ElementFactory::make("queue")
                .name(&pgm_queue_id)
                .property("max-size-buffers", 3u32)
                .property("max-size-bytes", 0u32)
                .property("max-size-time", 0u64)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("pgm_queue_{}: {}", i, e)))?;
            pgm_queue.set_property_from_str("leaky", "downstream");

            links.push((
                ElementPadRef::pad(&queue_id, "src"),
                ElementPadRef::pad(&input_id, "sink"),
            ));
            links.push((
                ElementPadRef::pad(&input_id, "src"),
                ElementPadRef::pad(&convert_id, "sink"),
            ));

            let selector_pad = selector.request_pad_simple("sink_%u").ok_or_else(|| {
                BlockBuildError::ElementCreation(format!("selector sink pad {}", i))
            })?;
            links.push((
                ElementPadRef::pad(&pgm_queue_id, "src"),
                ElementPadRef::pad(&selector_id, selector_pad.name().as_str()),
            ));
            selector_pads.push(selector_pad);

            elements.push((queue_id, queue));
            elements.push((input_id, input));
            elements.push((convert_id.clone(), convert));
            elements.push((pgm_queue_id.clone(), pgm_queue));

            if let Some(tile) = layout.tiles.get(i) {
                let tee_id = id(&format!("tee_{}", i));
                let tee = gst::ElementFactory::make("tee")
                    .name(&tee_id)
                    .property("allow-not-linked", true)
                    .build()
                    .map_err(|e| BlockBuildError::ElementCreation(format!("tee_{}: {}", i, e)))?;
                let mixer_pad = strip_mixer.request_pad_simple("sink_%u").ok_or_else(|| {
                    BlockBuildError::ElementCreation(format!("strip mixer sink pad {}", i))
                })?;
                for (name, value) in [
                    ("xpos", tile.x),
                    ("ypos", tile.y),
                    ("width", tile.width),
                    ("height", tile.height),
                    ("zorder", i as u32),
                ] {
                    mixer_pad.set_property_from_str(name, &value.to_string());
                }
                if mixer_pad.has_property("sizing-policy") {
                    mixer_pad.set_property_from_str("sizing-policy", "keep-aspect-ratio");
                }
                links.push((
                    ElementPadRef::pad(&convert_id, "src"),
                    ElementPadRef::pad(&tee_id, "sink"),
                ));
                links.push((
                    ElementPadRef::pad(&tee_id, "src_0"),
                    ElementPadRef::pad(&strip_mixer_id, mixer_pad.name().as_str()),
                ));
                links.push((
                    ElementPadRef::pad(&tee_id, "src_1"),
                    ElementPadRef::pad(&pgm_queue_id, "sink"),
                ));
                elements.push((tee_id, tee));
            } else {
                links.push((
                    ElementPadRef::pad(&convert_id, "src"),
                    ElementPadRef::pad(&pgm_queue_id, "sink"),
                ));
            }
        }
        if let Some(pad) = selector_pads.get(settings.program) {
            selector.set_property("active-pad", pad);
        }

        // Program: the selected input, scaled with its aspect kept, at the
        // program's rate.
        let pgm_convert_id = id("pgm_convert");
        let pgm_scale_id = id("pgm_scale");
        let pgm_rate_id = id("pgm_rate");
        let pgm_caps_id = id("pgm_caps");
        let pgm_scale = make("videoscale", &pgm_scale_id)?;
        pgm_scale.set_property("add-borders", true);
        let pgm_caps = gst::ElementFactory::make("capsfilter")
            .name(&pgm_caps_id)
            .property(
                "caps",
                caps_of(&format!(
                    "video/x-raw,width={},height={},framerate={}/{},pixel-aspect-ratio=1/1",
                    pgm_w, pgm_h, pgm_n, pgm_d
                ))?,
            )
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("pgm_caps: {}", e)))?;
        for (from, to) in [
            (&selector_id, &pgm_convert_id),
            (&pgm_convert_id, &pgm_scale_id),
            (&pgm_scale_id, &pgm_rate_id),
            (&pgm_rate_id, &pgm_caps_id),
        ] {
            links.push((
                ElementPadRef::pad(from, "src"),
                ElementPadRef::pad(to, "sink"),
            ));
        }
        elements.push((selector_id, selector));
        elements.push((
            pgm_convert_id.clone(),
            make("videoconvert", &pgm_convert_id)?,
        ));
        elements.push((pgm_scale_id, pgm_scale));
        elements.push((pgm_rate_id.clone(), make("videorate", &pgm_rate_id)?));
        elements.push((pgm_caps_id, pgm_caps));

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
        links.push((
            ElementPadRef::pad(&strip_mixer_id, "src"),
            ElementPadRef::pad(&strip_caps_id, "sink"),
        ));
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

/// Program audio: each input's audio (`audio_in_<i>`) is converted to
/// 48 kHz stereo F32 and goes to a second input-selector, which `program`
/// cuts together with the video selector. Output `audio_pgm_out`. An input
/// whose audio is not connected is silent when it is on program.
fn build_audio(
    instance_id: &str,
    settings: &Settings,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(), BlockBuildError> {
    let id = |name: &str| format!("{}:{}", instance_id, name);
    let selector_id = id(AUDIO_SELECTOR_ID);
    let selector = make("input-selector", &selector_id)?;
    selector.set_property("sync-streams", true);
    selector.set_property("cache-buffers", false);
    keep_program_stream_continuous(&selector);
    let mut pads = Vec::with_capacity(settings.num_inputs);
    for i in 0..settings.num_inputs {
        let queue_id = id(&format!("audio_queue_{}", i));
        let convert_id = id(&format!("audio_convert_{}", i));
        let resample_id = id(&format!("audio_resample_{}", i));
        let caps_id = id(&format!("audio_caps_{}", i));
        let caps = gst::ElementFactory::make("capsfilter")
            .name(&caps_id)
            .property("caps", caps_of(AUDIO_CAPS)?)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("audio_caps_{}: {}", i, e)))?;
        let pad = selector.request_pad_simple("sink_%u").ok_or_else(|| {
            BlockBuildError::ElementCreation(format!("audio selector sink pad {}", i))
        })?;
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
        links.push((
            ElementPadRef::pad(&caps_id, "src"),
            ElementPadRef::pad(&selector_id, pad.name().as_str()),
        ));
        pads.push(pad);
        elements.push((queue_id.clone(), make("queue", &queue_id)?));
        elements.push((convert_id.clone(), make("audioconvert", &convert_id)?));
        elements.push((resample_id.clone(), make("audioresample", &resample_id)?));
        elements.push((caps_id, caps));
    }
    if let Some(pad) = pads.get(settings.program) {
        selector.set_property("active-pad", pad);
    }
    let out_id = id("audio_pgm_out");
    links.push((
        ElementPadRef::pad(&selector_id, "src"),
        ElementPadRef::pad(&out_id, "sink"),
    ));
    elements.push((selector_id, selector));
    elements.push((out_id.clone(), make("identity", &out_id)?));
    Ok(())
}

fn input_of(value: &PropertyValue) -> Option<usize> {
    match value {
        PropertyValue::UInt(u) => Some(*u as usize),
        PropertyValue::Int(i) if *i >= 0 => Some(*i as usize),
        _ => None,
    }
}

/// Cut the program to input `value`: for the live path of
/// `update_element_property`, which has `element` and the property name the
/// block's `program` maps to. `None` when it is not this block's selector.
pub fn set_program(
    element: &gst::Element,
    property_name: &str,
    value: &PropertyValue,
) -> Option<Result<(), String>> {
    if property_name != ACTIVE_INPUT_PROPERTY
        || element
            .factory()
            .is_none_or(|f| f.name() != "input-selector")
    {
        return None;
    }
    let Some(input) = input_of(value) else {
        return Some(Err("program: must be an input number".to_string()));
    };
    let pad = element.static_pad(&format!("sink_{}", input));
    Some(match pad {
        Some(pad) => {
            element.set_property("active-pad", &pad);
            // The audio follows the video cut.
            if let Some(audio) = audio_selector_of(element) {
                if let Some(pad) = audio.static_pad(&format!("sink_{}", input)) {
                    audio.set_property("active-pad", &pad);
                }
            }
            Ok(())
        }
        None => Err(format!("program: the block has no input {}", input)),
    })
}

/// The audio selector beside the program (video) selector `element`, when
/// the block has audio.
fn audio_selector_of(element: &gst::Element) -> Option<gst::Element> {
    let name = element.name();
    let base = name.strip_suffix(SELECTOR_ID)?;
    let bin = element.parent()?.downcast::<gst::Bin>().ok()?;
    bin.by_name(&format!("{}{}", base, AUDIO_SELECTOR_ID))
}

/// The input on program, read from the selector. `None` until the selector has committed a pad (it does so when data reaches it).
pub fn program_of(element: &gst::Element, property_name: &str) -> Option<PropertyValue> {
    if property_name != ACTIVE_INPUT_PROPERTY
        || element
            .factory()
            .is_none_or(|f| f.name() != "input-selector")
    {
        return None;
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
    let stream_started = std::sync::atomic::AtomicBool::new(false);
    let last_segment = std::sync::Mutex::new(None::<gst::FormattedSegment<gst::ClockTime>>);
    src.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        match event.view() {
            gst::EventView::StreamStart(_) => {
                if stream_started.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return gst::PadProbeReturn::Drop;
                }
            }
            gst::EventView::Segment(e) => {
                if let Ok(segment) = e.segment().clone().downcast::<gst::ClockTime>() {
                    let mut last = last_segment.lock().unwrap_or_else(|p| p.into_inner());
                    if last.as_ref().is_some_and(|l| same_timeline(l, &segment)) {
                        return gst::PadProbeReturn::Drop;
                    }
                    *last = Some(segment);
                }
            }
            _ => {}
        }
        gst::PadProbeReturn::Ok
    });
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
        // runs (see the integration test).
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
                let caps = s.caps().unwrap().structure(0).unwrap().clone();
                assert_eq!(caps.get::<i32>("rate").unwrap(), 48000);
                assert_eq!(caps.get::<i32>("channels").unwrap(), 2);
                assert_eq!(caps.get::<&str>("format").unwrap(), "F32LE");
                let m = s.buffer().unwrap().map_readable().unwrap();
                for c in m.chunks_exact(4) {
                    peak = peak.max(f32::from_le_bytes([c[0], c[1], c[2], c[3]]).abs());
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
}
