use super::*;
use crate::blocks::{BlockBuildContext, BlockBuildResult, BlockBuilder};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom_types::block::ExposedProperty;
use strom_types::mixer::{
    DEFAULT_GATE_HOLD, DEFAULT_GATE_REDUCTION, DEFAULT_INTERNAL_BUS_LATENCY_MS,
    DEFAULT_LIMITER_ATTACK, DEFAULT_LIMITER_LOOKAHEAD, DEFAULT_LIMITER_RELEASE,
    DEFAULT_LIMITER_THRESHOLD,
};
use strom_types::PropertyValue;

fn init_gst() {
    gst::init().expect("GStreamer initialises");
    crate::gst::register_dsp_plugins();
}

/// GObject type name. `factory()` can SIGSEGV when static and LV2 plugins
/// coexist, so the tests identify elements the way `translate_property_for_element` does.
fn type_name(element: &gst::Element) -> &'static str {
    element.type_().name()
}

fn props(pairs: &[(&str, PropertyValue)]) -> HashMap<String, PropertyValue> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

// ---- Pure functions ----

#[test]
fn test_db_linear_conversions() {
    for (db, linear) in [
        (0.0, 1.0),
        (-6.0, 0.501_187),
        (-20.0, 0.1),
        (-60.0, 0.001),
        (6.0, 1.995_262),
    ] {
        assert!(
            (db_to_linear(db) - linear).abs() < 1e-6,
            "db_to_linear({db}) = {}, expected {linear}",
            db_to_linear(db)
        );
        assert!(
            (linear_to_db(linear) - db).abs() < 1e-4,
            "linear_to_db({linear}) = {}, expected {db}",
            linear_to_db(linear)
        );
    }
    assert_eq!(linear_to_db(0.0), -120.0, "silence floors at -120 dB");
    assert_eq!(
        linear_to_db(-1.0),
        -120.0,
        "negative gain floors at -120 dB"
    );
}

#[test]
fn test_parse_counts_default_and_clamp() {
    let string = |s: &str| PropertyValue::String(s.to_string());
    type Parse = fn(&HashMap<String, PropertyValue>) -> usize;
    let cases: &[(Parse, &str, Option<PropertyValue>, usize)] = &[
        (parse_num_channels, "num_channels", None, DEFAULT_CHANNELS),
        (parse_num_channels, "num_channels", Some(string("4")), 4),
        (
            parse_num_channels,
            "num_channels",
            Some(PropertyValue::UInt(3)),
            3,
        ),
        (
            parse_num_channels,
            "num_channels",
            Some(string("9999")),
            MAX_CHANNELS,
        ),
        (parse_num_channels, "num_channels", Some(string("0")), 1),
        (
            parse_num_channels,
            "num_channels",
            Some(string("abc")),
            DEFAULT_CHANNELS,
        ),
        (parse_num_aux_buses, "num_aux_buses", None, 0),
        (
            parse_num_aux_buses,
            "num_aux_buses",
            Some(string("999")),
            MAX_AUX_BUSES,
        ),
        (parse_num_groups, "num_groups", None, 0),
        (
            parse_num_groups,
            "num_groups",
            Some(string("999")),
            MAX_GROUPS,
        ),
    ];
    for (parse, key, value, expected) in cases {
        let map = match value {
            Some(v) => props(&[(key, v.clone())]),
            None => HashMap::new(),
        };
        assert_eq!(parse(&map), *expected, "{key} = {value:?}");
    }
}

#[test]
fn test_extract_level_values() {
    init_gst();
    // Read a real message from a real `level` element: a stereo sine at
    // amplitude 0.5 peaks at 20*log10(0.5) = -6.02 dB on both channels.
    let pipeline = gst::parse::launch(
        "audiotestsrc num-buffers=20 volume=0.5 ! \
         audio/x-raw,format=F32LE,channels=2 ! \
         level name=lvl interval=10000000 post-messages=true ! fakesink",
    )
    .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let bus = pipeline.bus().unwrap();
    let msg = bus
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(5),
            &[gst::MessageType::Element],
        )
        .expect("level posted a message");
    pipeline.set_state(gst::State::Null).unwrap();
    let structure = msg.structure().unwrap();
    assert_eq!(structure.name(), "level");

    let peak = extract_level_values(structure, "peak");
    assert_eq!(peak.len(), 2, "one value per channel: {peak:?}");
    for db in &peak {
        assert!((db - linear_to_db(0.5)).abs() < 0.1, "peak {db} dB");
    }
    assert_eq!(extract_level_values(structure, "rms").len(), 2);
    // A field that is missing, or is not a GValueArray, yields nothing.
    assert!(extract_level_values(structure, "missing").is_empty());
    assert!(extract_level_values(structure, "timestamp").is_empty());
}

// ---- Block definition ----

fn exposed<'a>(def: &'a strom_types::BlockDefinition, name: &str) -> &'a ExposedProperty {
    def.exposed_properties
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("missing property {name}"))
}

#[test]
fn test_mixer_definition_enabled_mappings() {
    let def = mixer_definition();
    for name in [
        "main_comp_enabled",
        "main_eq_enabled",
        "main_limiter_enabled",
        "ch1_gate_enabled",
        "ch1_comp_enabled",
        "ch1_eq_enabled",
    ] {
        let prop = exposed(&def, name);
        assert_eq!(prop.mapping.property_name, "enabled", "{name}");
        assert_eq!(prop.mapping.transform, None, "{name} needs no transform");
    }
}

#[test]
fn test_mixer_definition_db_to_linear_transforms() {
    let def = mixer_definition();
    for name in [
        "ch1_gate_threshold",
        "ch1_comp_threshold",
        "ch1_comp_makeup",
        "ch1_comp_knee",
        "main_comp_threshold",
        "main_comp_makeup",
    ] {
        assert_eq!(
            exposed(&def, name).mapping.transform.as_deref(),
            Some("db_to_linear"),
            "{name}"
        );
    }
}

#[test]
fn test_mixer_pfl_afl_are_transient() {
    // Solo state must not persist across pipeline restarts — see the
    // persist:false guard in state.rs::strip_transient_properties.
    let def = mixer_definition();

    let mut names: Vec<String> = Vec::new();
    for ch in 1..=4usize {
        for kind in ["pfl", "afl"] {
            names.push(format!("ch{}_{}", ch, kind));
        }
    }
    // Aux/group AFL are also pure solo state and follow the same rule.
    for aux in 1..=4usize {
        names.push(format!("aux{}_afl", aux));
    }
    for sg in 1..=4usize {
        names.push(format!("group{}_afl", sg));
    }

    for name in names {
        let prop = exposed(&def, &name);
        assert!(prop.live, "{} should be live", name);
        assert_eq!(
            prop.persist,
            Some(false),
            "{} must be marked persist: Some(false)",
            name
        );
    }
}

#[test]
fn test_is_solo_property_name_matches_pfl_and_afl() {
    use super::is_solo_property_name;
    // Channel PFL/AFL
    assert!(is_solo_property_name("ch1_pfl"));
    assert!(is_solo_property_name("ch12_afl"));
    // Aux/group AFL
    assert!(is_solo_property_name("aux1_afl"));
    assert!(is_solo_property_name("aux32_afl"));
    assert!(is_solo_property_name("group1_afl"));
    assert!(is_solo_property_name("group16_afl"));
    // Non-solo names must be rejected
    assert!(!is_solo_property_name("ch1_mute"));
    assert!(!is_solo_property_name("main_fader"));
    assert!(!is_solo_property_name("ch_pfl"));
    assert!(!is_solo_property_name("chA_pfl"));
    assert!(!is_solo_property_name("aux1_mute"));
    assert!(!is_solo_property_name("group1_mute"));
    // PFL only exists for channels today
    assert!(!is_solo_property_name("aux1_pfl"));
    assert!(!is_solo_property_name("group1_pfl"));
}

#[test]
fn test_mixer_mute_maps_to_gstvolume_mute_property() {
    // Mute is implemented via GstVolume's native `mute` property, not the
    // legacy "volume = 0 if muted" trick. The mapping must point at the
    // corresponding volume element with property_name == "mute" so the new
    // block-properties endpoint can write through.
    let def = mixer_definition();
    let cases: &[(&str, &str)] = &[
        ("main_mute", "main_volume"),
        ("ch1_mute", "volume_0"),
        ("ch3_mute", "volume_2"),
        ("group1_mute", "group0_volume"),
        ("aux1_mute", "aux0_volume"),
    ];
    for (name, expected_element) in cases {
        let prop = exposed(&def, name);
        assert_eq!(
            prop.mapping.element_id, *expected_element,
            "{} should map to {}",
            name, expected_element
        );
        assert_eq!(
            prop.mapping.property_name, "mute",
            "{} should target GstVolume.mute",
            name
        );
        assert!(
            prop.mapping.transform.is_none(),
            "{} needs no transform",
            name
        );
        assert!(prop.live, "{} must be live", name);
    }
}

#[test]
fn test_mixer_config_properties_not_live() {
    // Construction-time block parameters cannot be live-applied: they decide
    // how the builder wires up the pipeline. The block-property endpoint
    // depends on this flag to give a meaningful error message instead of
    // silently failing in the `_block` branch.
    let def = mixer_definition();
    for name in ["num_channels", "dsp_backend", "num_aux_buses", "num_groups"] {
        assert!(
            !exposed(&def, name).live,
            "{} must NOT be marked live: true",
            name
        );
    }
}

// ---- Element factories ----

#[test]
fn test_stromdsp_backend_elements_take_their_settings() {
    init_gst();
    // strom-dsp is statically registered, so the stromdsp backend never falls
    // back to identity. These asserts are unconditional on purpose.
    let gate = make_gate_element("t_gate_sd", true, -40.0, 5.0, 100.0, "stromdsp").unwrap();
    assert_eq!(type_name(&gate), "StromDspGate");
    assert!(gate.property::<bool>("enabled"));
    assert_eq!(gate.property::<f32>("open-threshold"), -40.0);
    assert_eq!(gate.property::<f32>("close-threshold"), -40.0);
    assert_eq!(gate.property::<f32>("attack"), 5.0);
    assert_eq!(gate.property::<f32>("release"), 100.0);

    let gate_off =
        make_gate_element("t_gate_sd_off", false, -40.0, 5.0, 100.0, "stromdsp").unwrap();
    assert!(!gate_off.property::<bool>("enabled"));

    let comp = make_compressor_element("t_comp_sd", true, -20.0, 4.0, 10.0, 100.0, 6.0, "stromdsp")
        .unwrap();
    assert_eq!(type_name(&comp), "StromDspCompressor");
    assert!(comp.property::<bool>("enabled"));
    assert_eq!(comp.property::<f32>("ratio"), 4.0);
    assert_eq!(comp.property::<f32>("attack"), 10.0);
    assert_eq!(comp.property::<f32>("release"), 100.0);

    let bands = [
        (1000.0, 3.0, 1.0),
        (2000.0, -3.0, 2.0),
        (4000.0, 0.0, 1.0),
        (8000.0, 6.0, 0.7),
    ];
    let eq = make_eq_element("t_eq_sd", true, &bands, "stromdsp").unwrap();
    assert_eq!(type_name(&eq), "StromDspEqualizer");
    assert!(eq.property::<bool>("enabled"));
    for (i, (freq, gain_db, q)) in bands.iter().enumerate() {
        assert_eq!(
            eq.property::<f32>(&format!("band{i}-frequency")),
            *freq as f32
        );
        // The strom-dsp EQ takes dB directly.
        assert_eq!(
            eq.property::<f32>(&format!("band{i}-gain")),
            *gain_db as f32
        );
        assert_eq!(eq.property::<f32>(&format!("band{i}-q")), *q as f32);
    }

    let lim = make_limiter_element("t_lim_sd", true, -3.0, "stromdsp").unwrap();
    assert_eq!(type_name(&lim), "StromDspLimiter");
    assert!(lim.property::<bool>("enabled"));
    assert_eq!(lim.property::<f32>("threshold"), -3.0);
}

const LV2_FACTORIES: [&str; 4] = [
    "lsp-plug-in-plugins-lv2-gate-stereo",
    "lsp-plug-in-plugins-lv2-compressor-stereo",
    "lsp-plug-in-plugins-lv2-para-equalizer-x8-stereo",
    "lsp-plug-in-plugins-lv2-limiter-stereo",
];

fn lv2_elements() -> [gst::Element; 4] {
    let bands = [
        (1000.0, 0.0, 1.0),
        (2000.0, 3.0, 1.0),
        (4000.0, -3.0, 1.0),
        (8000.0, 0.0, 1.0),
    ];
    [
        make_gate_element("t_gate_lv2", true, -40.0, 5.0, 100.0, "lsp-lv2").unwrap(),
        make_compressor_element("t_comp_lv2", true, -20.0, 4.0, 10.0, 100.0, 0.0, "lsp-lv2")
            .unwrap(),
        make_eq_element("t_eq_lv2", true, &bands, "lsp-lv2").unwrap(),
        make_limiter_element("t_lim_lv2", true, -3.0, "lsp-lv2").unwrap(),
    ]
}

#[test]
fn test_lv2_backend_falls_back_to_identity() {
    init_gst();
    // Without lsp-plugins-lv2 every LV2 stage must still build, as a
    // passthrough identity. With the plugins installed, as in the Linux CI
    // image, it must be the plugin and not the fallback.
    for (factory, element) in LV2_FACTORIES.iter().zip(lv2_elements()) {
        let installed = gst::ElementFactory::find(factory).is_some();
        assert_eq!(
            type_name(&element) == "GstIdentity",
            !installed,
            "{factory}: installed={installed}, built a {}",
            type_name(&element)
        );
    }
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "needs lsp-plugins-lv2, which CI installs only on Linux (#1802)"
)]
fn test_lv2_backend_elements_take_their_settings() {
    init_gst();
    let [gate, comp, eq, _lim] = lv2_elements();
    assert!(gate.property::<bool>("enabled"));
    assert!(comp.property::<bool>("enabled"));
    // LV2 takes linear thresholds.
    let al: f32 = comp.property("al");
    assert!((al - db_to_linear(-20.0) as f32).abs() < 1e-3, "al = {al}");
    assert!(eq.property::<bool>("enabled"));
    assert!((eq.property::<f32>("f-0") - 1000.0).abs() < 1.0);
}

#[test]
fn test_make_hpf_element() {
    init_gst();
    // audiocheblimit is in gst-plugins-good, which CI installs.
    let on = make_hpf_element("t_hpf_on", true, 80.0).unwrap();
    assert_eq!(type_name(&on), "GstAudioChebLimit");
    assert_eq!(on.property::<f32>("cutoff"), 80.0);

    // Disabled leaves cutoff at 0, which puts the filter in passthrough.
    let off = make_hpf_element("t_hpf_off", false, 80.0).unwrap();
    assert_eq!(off.property::<f32>("cutoff"), 0.0);
}

// ---- Property translation (strom-dsp is statically registered) ----

fn stromdsp(factory: &str) -> gst::Element {
    init_gst();
    gst::ElementFactory::make(factory)
        .build()
        .unwrap_or_else(|e| panic!("{factory} is statically registered: {e}"))
}

fn float(value: &PropertyValue) -> f64 {
    match value {
        PropertyValue::Float(v) => *v,
        other => panic!("expected Float, got {other:?}"),
    }
}

#[test]
fn test_translate_gate_property() {
    let gate = stromdsp("stromdsp-gate");
    // gt (linear) -> open-threshold + close-threshold (dB): 0.1 linear = -20 dB
    let result = translate_property_for_element(&gate, "gt", &PropertyValue::Float(0.1));
    let names: Vec<&str> = result.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["open-threshold", "close-threshold"]);
    for (name, value) in &result {
        assert!((float(value) + 20.0).abs() < 1e-6, "{name}: {value:?}");
    }
}

#[test]
fn test_translate_compressor_property() {
    let comp = stromdsp("stromdsp-compressor");
    for (lv2, name) in [
        ("cr", "ratio"),
        ("at", "attack"),
        ("rt", "release"),
        ("mk", "makeup-gain"),
    ] {
        let result = translate_property_for_element(&comp, lv2, &PropertyValue::Float(0.5));
        assert_eq!(result.len(), 1, "{lv2}");
        assert_eq!(result[0].0, name, "{lv2}");
        assert_eq!(float(&result[0].1), 0.5, "{lv2} passes the value through");
    }
    let result = translate_property_for_element(&comp, "enabled", &PropertyValue::Bool(true));
    assert!(result.is_empty(), "enabled should not need translation");
}

#[test]
fn test_translate_eq_property() {
    let eq = stromdsp("stromdsp-equalizer");

    let result = translate_property_for_element(&eq, "f-2", &PropertyValue::Float(1000.0));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, "band2-frequency");
    assert_eq!(float(&result[0].1), 1000.0);

    // g-N (linear) -> bandN-gain (dB)
    let result = translate_property_for_element(&eq, "g-0", &PropertyValue::Float(0.1));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, "band0-gain");
    assert!((float(&result[0].1) + 20.0).abs() < 1e-6);

    let result = translate_property_for_element(&eq, "q-3", &PropertyValue::Float(0.7));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, "band3-q");
}

#[test]
fn test_translate_limiter_property() {
    let lim = stromdsp("stromdsp-limiter");
    // th (linear) -> threshold (dB)
    let result = translate_property_for_element(&lim, "th", &PropertyValue::Float(0.1));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, "threshold");
    assert!((float(&result[0].1) + 20.0).abs() < 1e-6);
}

#[test]
fn test_translate_no_translation_for_other_elements() {
    init_gst();
    let elem = gst::ElementFactory::make("identity").build().unwrap();
    let result = translate_property_for_element(&elem, "gt", &PropertyValue::Float(0.1));
    assert!(
        result.is_empty(),
        "Should not translate properties for non-strom-dsp elements"
    );
}

// ---- MixerBuilder::build ----

const INSTANCE: &str = "mx";

/// Two channels, one aux, one group: small enough to read, and it exercises
/// every kind of bus the builder wires.
fn small_mixer_props(extra: &[(&str, PropertyValue)]) -> HashMap<String, PropertyValue> {
    let mut p = props(&[
        ("num_channels", PropertyValue::UInt(2)),
        ("num_aux_buses", PropertyValue::UInt(1)),
        ("num_groups", PropertyValue::UInt(1)),
        ("dsp_backend", PropertyValue::String("stromdsp".to_string())),
    ]);
    p.extend(props(extra));
    p
}

struct Assembled {
    instance: &'static str,
    pipeline: gst::Pipeline,
    result: BlockBuildResult,
}

impl Assembled {
    fn element(&self, id: &str) -> &gst::Element {
        let full = format!("{}:{id}", self.instance);
        self.result
            .elements
            .iter()
            .find(|(k, _)| *k == full)
            .map(|(_, e)| e)
            .unwrap_or_else(|| panic!("builder produced no element {full}"))
    }

    fn has_element(&self, id: &str) -> bool {
        let full = format!("{}:{id}", self.instance);
        self.result.elements.iter().any(|(k, _)| *k == full)
    }

    /// Every element reachable downstream of `id` through linked pads.
    fn downstream(&self, id: &str) -> HashSet<String> {
        let prefix = format!("{}:", self.instance);
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([self.element(id).clone()]);
        while let Some(element) = queue.pop_front() {
            for pad in element.src_pads() {
                let Some(next) = pad.peer().and_then(|p| p.parent_element()) else {
                    continue;
                };
                let name = next.name().to_string();
                if seen.insert(name.trim_start_matches(&prefix).to_string()) {
                    queue.push_back(next);
                }
            }
        }
        seen
    }
}

impl Drop for Assembled {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn resolve_pad(element: &gst::Element, name: &str) -> gst::Pad {
    element
        .static_pad(name)
        .or_else(|| element.pads().into_iter().find(|p| p.name() == name))
        .or_else(|| element.request_pad_simple(name))
        .unwrap_or_else(|| panic!("{} has no pad {name}", element.name()))
}

/// Build through the real builder and link the result the way the pipeline
/// manager does: named pads pad-to-pad, element refs by `Element::link`.
fn assemble(properties: &HashMap<String, PropertyValue>) -> Assembled {
    assemble_as(INSTANCE, properties)
}

fn assemble_as(instance: &'static str, properties: &HashMap<String, PropertyValue>) -> Assembled {
    init_gst();
    let ctx = BlockBuildContext::new(Vec::new(), "all".to_string());
    let result = MixerBuilder
        .build(instance, properties, &ctx)
        .expect("mixer build");

    let pipeline = gst::Pipeline::new();
    let mut by_id: HashMap<&str, &gst::Element> = HashMap::new();
    for (id, element) in &result.elements {
        assert_eq!(element.name(), id.as_str(), "element name matches its id");
        pipeline.add(element).expect("add element");
        assert!(by_id.insert(id, element).is_none(), "duplicate id {id}");
    }
    for (from, to) in &result.internal_links {
        let src = by_id
            .get(from.element_id.as_str())
            .unwrap_or_else(|| panic!("link source {} was never built", from.element_id));
        let dst = by_id
            .get(to.element_id.as_str())
            .unwrap_or_else(|| panic!("link sink {} was never built", to.element_id));
        match (&from.pad_name, &to.pad_name) {
            (Some(sp), Some(dp)) => {
                resolve_pad(src, sp)
                    .link(&resolve_pad(dst, dp))
                    .unwrap_or_else(|e| panic!("link {from:?} -> {to:?}: {e:?}"));
            }
            (None, Some(dp)) => src
                .link_pads(None, *dst, Some(dp.as_str()))
                .unwrap_or_else(|e| panic!("link {from:?} -> {to:?}: {e}")),
            (Some(sp), None) => src
                .link_pads(Some(sp.as_str()), *dst, None)
                .unwrap_or_else(|e| panic!("link {from:?} -> {to:?}: {e}")),
            (None, None) => src
                .link(*dst)
                .unwrap_or_else(|e| panic!("link {from:?} -> {to:?}: {e}")),
        };
    }
    Assembled {
        instance,
        pipeline,
        result,
    }
}

#[test]
fn test_build_wires_channels_aux_group_and_monitor() {
    let m = assemble(&small_mixer_props(&[]));

    // Every channel feeds main, the aux, the group and the solo bus; and main
    // and solo both reach the monitor output.
    for ch in 0..2 {
        let reach = m.downstream(&format!("convert_{ch}"));
        for bus in [
            "audiomixer",
            "main_out_tee",
            "aux0_mixer",
            "aux0_out_tee",
            "group0_mixer",
            "group0_out_tee",
            "solo_mixer",
            "monitor_out_tee",
        ] {
            assert!(reach.contains(bus), "convert_{ch} does not reach {bus}");
        }
        assert!(
            !reach.contains(&format!("convert_{}", 1 - ch)),
            "channels must not feed each other"
        );
    }

    // A group sums back into main and has its own AFL tap. An aux is a
    // separate send: it must not leak into main.
    let group = m.downstream("group0_out_tee");
    assert!(group.contains("audiomixer") && group.contains("solo_mixer"));
    let aux = m.downstream("aux0_out_tee");
    assert!(
        aux.contains("solo_mixer"),
        "aux AFL tap reaches the solo bus"
    );
    assert!(!aux.contains("main_out_tee"), "aux must not feed main");

    // Main feeds the monitor through its gate, never the other way round.
    assert!(m.downstream("main_out_tee").contains("monitor_out_tee"));
    assert!(!m.downstream("monitor_out_tee").contains("main_out_tee"));

    // Nothing was built past the configured counts.
    for absent in ["convert_2", "aux1_mixer", "group1_mixer"] {
        assert!(!m.has_element(absent), "{absent} should not exist");
    }

    // Every external pad points at an element and a pad the builder made.
    let pads = MixerBuilder
        .get_external_pads(&small_mixer_props(&[]))
        .unwrap();
    let outputs: Vec<&str> = pads.outputs.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        outputs,
        ["main_out", "monitor_out", "aux_out_1", "group_out_1"]
    );
    assert_eq!(pads.inputs.len(), 2);
    for pad in pads.inputs.iter().chain(pads.outputs.iter()) {
        let element = m.element(&pad.internal_element_id);
        assert!(
            element.static_pad(&pad.internal_pad_name).is_some()
                || element.pad_template(&pad.internal_pad_name).is_some(),
            "{}: {} has no pad {}",
            pad.name,
            pad.internal_element_id,
            pad.internal_pad_name
        );
    }
}

/// Whether every `chN` / `auxN` / `groupN` / `grpN` index in a property name
/// is within the build's counts. The definition is generated for the largest
/// mixer, so this filters it down to the properties a small build has
/// elements for.
fn in_config(name: &str, channels: usize, aux: usize, groups: usize) -> bool {
    name.split('_').all(|token| {
        for (prefix, max) in [
            ("ch", channels),
            ("aux", aux),
            ("group", groups),
            ("grp", groups),
        ] {
            if let Some(n) = token
                .strip_prefix(prefix)
                .and_then(|n| n.parse::<usize>().ok())
            {
                return n >= 1 && n <= max;
            }
        }
        true
    })
}

#[test]
fn test_every_live_property_targets_a_built_element() {
    // The definition names element ids and property names as strings; the
    // builder names elements separately. A rename on either side silently
    // breaks live control, so resolve every in-range live property the way
    // update_element_property does: translation first, then the raw name.
    let m = assemble(&small_mixer_props(&[
        ("ch1_return", PropertyValue::Bool(true)),
        ("ch2_return", PropertyValue::Bool(true)),
    ]));
    let def = mixer_definition();
    let mut checked = 0;
    for prop in &def.exposed_properties {
        if !prop.live || prop.mapping.element_id == "_block" || !in_config(&prop.name, 2, 1, 1) {
            continue;
        }
        assert!(
            m.has_element(&prop.mapping.element_id),
            "{} maps to {}, which the builder did not create",
            prop.name,
            prop.mapping.element_id
        );
        let element = m.element(&prop.mapping.element_id);
        let value = prop
            .default_value
            .clone()
            .unwrap_or(PropertyValue::Float(0.0));
        let translated =
            translate_property_for_element(element, &prop.mapping.property_name, &value);
        let targets: Vec<String> = if translated.is_empty() {
            vec![prop.mapping.property_name.clone()]
        } else {
            translated.into_iter().map(|(n, _)| n).collect()
        };
        for target in targets {
            assert!(
                element.find_property(&target).is_some(),
                "{} -> {}.{}: no such property on {}",
                prop.name,
                prop.mapping.element_id,
                target,
                type_name(element)
            );
        }
        checked += 1;
    }
    // Guard the filter itself: a broken in_config would check nothing.
    assert!(checked > 50, "only {checked} properties checked");
}

#[test]
fn test_build_applies_properties_to_elements() {
    let m = assemble(&small_mixer_props(&[
        ("ch1_gain", PropertyValue::Int(-20)),
        ("ch2_mute", PropertyValue::Bool(true)),
        ("group1_fader", PropertyValue::Float(0.5)),
        ("ch1_comp_knee", PropertyValue::Float(-30.0)),
        ("main_comp_knee", PropertyValue::Float(6.0)),
        ("ch1_to_grp1", PropertyValue::Bool(true)),
        ("ch1_pfl", PropertyValue::Bool(true)),
    ]));

    // An Int gain is accepted as dB and converted to linear.
    let gain = m.element("gain_0").property::<f64>("volume");
    assert!((gain - 0.1).abs() < 1e-6, "gain_0 volume {gain}");
    assert!(m.element("volume_1").property::<bool>("mute"));
    assert!(!m.element("volume_0").property::<bool>("mute"));
    assert_eq!(m.element("group0_volume").property::<f64>("volume"), 0.5);
    // The knee is clamped into the compressor's usable range at build time.
    assert_eq!(
        m.element("comp_0").property::<f32>("knee"),
        MIN_KNEE_LINEAR as f32
    );
    assert_eq!(m.element("main_comp").property::<f32>("knee"), 1.0);
    // Routing and solo gates are volume elements switched 0/1.
    assert_eq!(m.element("to_grp0_vol_0").property::<f64>("volume"), 1.0);
    assert_eq!(m.element("to_grp0_vol_1").property::<f64>("volume"), 0.0);
    assert_eq!(m.element("pfl_volume_0").property::<f64>("volume"), 1.0);
    assert_eq!(m.element("pfl_volume_1").property::<f64>("volume"), 0.0);
}

#[test]
fn test_built_mixer_passes_audio_to_main_out() {
    let m = assemble(&small_mixer_props(&[]));

    let src = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    m.pipeline.add_many([&src, &sink]).unwrap();
    src.link_pads(None, m.element("convert_0"), Some("sink"))
        .unwrap();
    m.element("main_out_tee")
        .link_pads(Some("src_%u"), &sink, None)
        .unwrap();

    let buffers = Arc::new(AtomicUsize::new(0));
    let counter = buffers.clone();
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });

    m.pipeline.set_state(gst::State::Playing).unwrap();
    let bus = m.pipeline.bus().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while buffers.load(Ordering::Relaxed) < 5 {
        assert!(Instant::now() < deadline, "no audio reached main_out");
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Error],
        ) {
            panic!("pipeline error: {msg:?}");
        }
    }
}

/// Hang `caps → level → fakesink` off `tee`. The level element is named
/// `level_name` so its messages can be told apart on the bus.
fn tap(m: &Assembled, tee: &str, caps: &str, level_name: &str) {
    let filter = gst::ElementFactory::make("capsfilter")
        .property("caps", caps.parse::<gst::Caps>().unwrap())
        .build()
        .unwrap();
    let level = gst::ElementFactory::make("level")
        .name(level_name)
        .property("interval", 50_000_000u64)
        .property("post-messages", true)
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    m.pipeline.add_many([&filter, &level, &sink]).unwrap();
    m.element(tee)
        .link_pads(Some("src_%u"), &filter, None)
        .unwrap_or_else(|e| panic!("{tee} cannot feed a {caps} consumer: {e}"));
    gst::Element::link_many([&filter, &level, &sink]).unwrap();
}

/// A mixer with return feeds: aux buses and the solo bus start with no input
/// and nothing downstream that fixes a rate, while main feeds a consumer that
/// needs the mixer's rate (an encoder, the vision mixer). An input at
/// `input_rate` that arrives after startup, as every WHIP input does, must
/// link and be heard on main and on an aux bus.
///
/// `mixer_rate` is the block's `sample_rate` property; `None` leaves it unset,
/// and the buses must then run at `DEFAULT_AUDIO_SAMPLE_RATE`.
fn assert_late_input_is_heard(input_rate: i32, mixer_rate: Option<u32>) {
    let mut properties = props(&[
        ("num_channels", PropertyValue::UInt(2)),
        ("num_aux_buses", PropertyValue::UInt(2)),
        ("num_groups", PropertyValue::UInt(1)),
        ("dsp_backend", PropertyValue::String("stromdsp".to_string())),
        // Aux sends default to 0: open channel 1's send to aux 2.
        ("ch1_aux2_level", PropertyValue::Float(1.0)),
    ]);
    if let Some(rate) = mixer_rate {
        properties.insert(
            "sample_rate".to_string(),
            PropertyValue::String(rate.to_string()),
        );
    }
    let bus_rate = mixer_rate.unwrap_or(strom_types::DEFAULT_AUDIO_SAMPLE_RATE) as i32;
    let m = assemble(&properties);
    tap(
        &m,
        "main_out_tee",
        &format!("audio/x-raw,rate={bus_rate}"),
        "tap_main",
    );
    tap(&m, "aux1_out_tee", "audio/x-raw", "tap_aux1");
    tap(&m, "aux0_out_tee", "audio/x-raw", "tap_aux0");
    tap(&m, "monitor_out_tee", "audio/x-raw", "tap_monitor");
    tap(&m, "group0_out_tee", "audio/x-raw", "tap_group0");

    m.pipeline.set_state(gst::State::Playing).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    // An idle bus left to fixate on its own picks 44100; check the rate
    // before the late link, which would otherwise fail and hide the cause.
    for bus in [
        "audiomixer",
        "aux0_mixer",
        "aux1_mixer",
        "group0_mixer",
        "solo_mixer",
        "monitor_mixer",
    ] {
        let pad = m.element(bus).static_pad("src").unwrap();
        let caps = loop {
            if let Some(caps) = pad.current_caps() {
                break caps;
            }
            assert!(Instant::now() < deadline, "{bus} never negotiated");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            caps.structure(0).unwrap().get::<i32>("rate").unwrap(),
            bus_rate,
            "{bus} negotiated {caps}"
        );
    }

    let src = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let decoded = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("rate", input_rate)
                .field("channels", 2i32)
                .field("layout", "interleaved")
                .build(),
        )
        .build()
        .unwrap();
    // Locked until fully linked, then started downstream first: a running
    // pipeline can start a newly added element itself, and a source started
    // before its capsfilter has a peer fails the flow with not-linked.
    src.set_locked_state(true);
    decoded.set_locked_state(true);
    m.pipeline.add_many([&src, &decoded]).unwrap();
    src.link(&decoded).unwrap();
    decoded
        .static_pad("src")
        .unwrap()
        .link(&m.element("convert_0").static_pad("sink").unwrap())
        .expect("a late input must link into a running mixer");
    src.set_locked_state(false);
    decoded.set_locked_state(false);
    decoded.sync_state_with_parent().unwrap();
    src.sync_state_with_parent().unwrap();

    // The buses are live and emit silence with no input, so buffers alone
    // prove nothing: wait for the tone's level on main and on aux1.
    let bus = m.pipeline.bus().unwrap();
    let mut heard = HashSet::new();
    while heard.len() < 2 {
        assert!(
            Instant::now() < deadline,
            "the input was not heard on {:?}",
            ["tap_main", "tap_aux1"]
                .iter()
                .filter(|n| !heard.contains(**n))
                .collect::<Vec<_>>()
        );
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Error, gst::MessageType::Element],
        ) else {
            continue;
        };
        if let gst::MessageView::Error(err) = msg.view() {
            panic!("pipeline error: {err:?}");
        }
        let (Some(from), Some(structure)) = (msg.src(), msg.structure()) else {
            continue;
        };
        let name = from.name();
        if structure.name() == "level"
            && (name == "tap_main" || name == "tap_aux1")
            && extract_level_values(structure, "peak")
                .iter()
                .any(|db| *db > -40.0)
        {
            heard.insert(name.to_string());
        }
    }
}

#[test]
fn test_input_links_late_when_main_consumer_pins_rate() {
    assert_late_input_is_heard(48_000, None);
}

#[test]
fn test_late_input_at_another_rate_is_resampled() {
    assert_late_input_is_heard(44_100, None);
}

/// With `sample_rate=44100` every bus runs at 44.1 kHz, and a 48 kHz input
/// that links late is resampled down and heard.
#[test]
fn test_sample_rate_property_sets_every_bus_rate() {
    assert_late_input_is_heard(48_000, Some(44_100));
}

#[test]
fn test_sample_rate_property_parsing() {
    assert_eq!(parse_sample_rate(&props(&[])), 48_000);
    assert_eq!(
        parse_sample_rate(&props(&[(
            "sample_rate",
            PropertyValue::String("96000".into())
        )])),
        96_000
    );
    assert_eq!(
        parse_sample_rate(&props(&[("sample_rate", PropertyValue::Int(44_100))])),
        44_100
    );
    assert_eq!(
        parse_sample_rate(&props(&[(
            "sample_rate",
            PropertyValue::String("12345".into())
        )])),
        48_000,
        "a rate outside the common list falls back to the default"
    );
    let def = mixer_definition();
    let prop = def
        .exposed_properties
        .iter()
        .find(|p| p.name == "sample_rate")
        .expect("mixer exposes sample_rate");
    assert!(
        matches!(&prop.default_value, Some(PropertyValue::String(s)) if s == "48000"),
        "default is {:?}",
        prop.default_value
    );
}

/// Link an `audiotestsrc` into `channel`.
fn feed(m: &Assembled, channel: usize, live: bool) {
    let src = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", live)
        .build()
        .unwrap();
    m.pipeline.add(&src).unwrap();
    src.link_pads(None, m.element(&format!("convert_{channel}")), Some("sink"))
        .unwrap();
}

/// Minimum latency reported upstream of each named output tee, with live audio
/// playing into both channels.
fn reported_latency(properties: &HashMap<String, PropertyValue>, tees: &[&str]) -> Vec<u64> {
    reported_latency_with(properties, tees, &[0, 1], &[], true)
        .into_iter()
        .zip(tees)
        .map(|((live, min), tee)| {
            assert!(live, "{tee} is live");
            min
        })
        .collect()
}

/// The (live, minimum latency) reported upstream of each named output tee,
/// with an `audiotestsrc` (live or not, per `live`) on the `fed` channels, a
/// producer that cannot answer on the `silent` channels, and the others left
/// unlinked.
fn reported_latency_with(
    properties: &HashMap<String, PropertyValue>,
    tees: &[&str],
    fed: &[usize],
    silent: &[usize],
    live: bool,
) -> Vec<(bool, u64)> {
    let m = assemble(properties);
    for &ch in silent {
        link_silent_producer(&m, ch);
    }
    for &ch in fed {
        feed(&m, ch, live);
    }
    m.pipeline.set_state(gst::State::Playing).unwrap();
    // The query fails until every element upstream has reached PLAYING, and
    // the first answers after that can still change while the sources start:
    // take an answer once two in a row agree.
    let deadline = Instant::now() + Duration::from_secs(10);
    tees.iter()
        .map(|tee| {
            let pad = m.element(tee).static_pad("sink").unwrap();
            let mut last = None;
            loop {
                let mut q = gst::query::Latency::new();
                if pad.peer_query(&mut q) {
                    let (live, min, _) = q.result();
                    let answer = (live, min.mseconds());
                    if last == Some(answer) {
                        break answer;
                    }
                    last = Some(answer);
                }
                assert!(Instant::now() < deadline, "latency query upstream of {tee}");
                std::thread::sleep(Duration::from_millis(20));
            }
        })
        .collect()
}

#[test]
fn test_monitor_bus_does_not_stack_block_latency() {
    // Monitor sums Main and Solo, and Solo sums the aux and group buses. Each
    // of those already waits the block latency, so Monitor must add only a
    // little on top of Main, or a linked monitor_out holds every sink in the
    // flow a further block latency.
    let latency = 100;
    let [main, aux, monitor] = reported_latency(
        &small_mixer_props(&[("latency", PropertyValue::UInt(latency))]),
        &["main_out_tee", "aux0_out_tee", "monitor_out_tee"],
    )[..] else {
        unreachable!()
    };
    assert!(aux >= latency, "aux waits the block latency: {aux} ms");
    assert!(
        monitor <= main + 3 * DEFAULT_INTERNAL_BUS_LATENCY_MS,
        "monitor {monitor} ms stacks latency on main {main} ms"
    );
}

#[test]
fn test_solo_keeps_block_latency_without_aux_or_group() {
    // With no aux or group bus, Solo's only inputs are the channels' PFL/AFL
    // taps, which need the same slack Main gives the channels.
    let latency = 100;
    let props = props(&[
        ("num_channels", PropertyValue::UInt(2)),
        ("num_aux_buses", PropertyValue::UInt(0)),
        ("num_groups", PropertyValue::UInt(0)),
        ("dsp_backend", PropertyValue::String("stromdsp".to_string())),
        ("latency", PropertyValue::UInt(latency)),
    ]);
    let m = assemble(&props);
    let solo = m.element("solo_mixer").property::<u64>("latency");
    assert_eq!(solo, latency * 1_000_000);
    drop(m);
    let [main, monitor] = reported_latency(&props, &["main_out_tee", "monitor_out_tee"])[..] else {
        unreachable!()
    };
    assert!(
        monitor <= main + 3 * DEFAULT_INTERNAL_BUS_LATENCY_MS,
        "monitor {monitor} ms stacks latency on main {main} ms"
    );
}

#[test]
fn test_internal_bus_latency_property_sets_internal_buses() {
    // The operator's override reaches every internal bus, and is capped at
    // the block latency so it can never stack more than the block itself.
    let latency = 100;
    for (requested, expected) in [(60, 60), (250, latency)] {
        let props = small_mixer_props(&[
            ("latency", PropertyValue::UInt(latency)),
            ("internal_bus_latency", PropertyValue::UInt(requested)),
        ]);
        let m = assemble(&props);
        // `small_mixer_props` has a group, so Main sums it and takes the
        // internal latency too.
        for bus in ["solo_mixer", "monitor_mixer", "audiomixer"] {
            let got = m.element(bus).property::<u64>("latency");
            assert_eq!(
                got,
                expected * 1_000_000,
                "{bus} latency with internal_bus_latency={requested}"
            );
        }
    }
}

#[test]
fn test_solo_does_not_stack_block_latency_with_aux_buses() {
    // Open Live's shape: aux buses and no group, so Main takes only channels
    // and does not hide what Solo adds. Solo sums the aux buses, which already
    // wait the block latency; Monitor sums Solo.
    let latency = 100;
    let [main, aux, monitor] = reported_latency(
        &small_mixer_props(&[
            ("num_groups", PropertyValue::UInt(0)),
            ("latency", PropertyValue::UInt(latency)),
        ]),
        &["main_out_tee", "aux0_out_tee", "monitor_out_tee"],
    )[..] else {
        unreachable!()
    };
    assert!(
        monitor <= main.max(aux) + 3 * DEFAULT_INTERNAL_BUS_LATENCY_MS,
        "monitor {monitor} ms stacks latency on main {main} ms / aux {aux} ms"
    );
}

#[test]
fn test_group_does_not_stack_block_latency_on_main() {
    // Every channel feeds Main and the group, and the group feeds Main. The
    // group already waits the block latency, so Main must add only a little
    // on top of it, or adding a group holds main_out, and every sink in the
    // flow, a further block latency.
    let latency = 100;
    // Without a group Main sums only channels, so it keeps the block latency.
    let m = assemble(&small_mixer_props(&[
        ("num_groups", PropertyValue::UInt(0)),
        ("latency", PropertyValue::UInt(latency)),
    ]));
    let main = m.element("audiomixer").property::<u64>("latency");
    assert_eq!(main, latency * 1_000_000, "main latency without a group");
    drop(m);
    let [without_group] = reported_latency(
        &small_mixer_props(&[
            ("num_groups", PropertyValue::UInt(0)),
            ("latency", PropertyValue::UInt(latency)),
        ]),
        &["main_out_tee"],
    )[..] else {
        unreachable!()
    };
    let [with_group, group] = reported_latency(
        &small_mixer_props(&[("latency", PropertyValue::UInt(latency))]),
        &["main_out_tee", "group0_out_tee"],
    )[..] else {
        unreachable!()
    };
    assert!(
        group >= latency,
        "group waits the block latency: {group} ms"
    );
    // The extra hop through Main may add Main's own latency and one output
    // buffer (audioaggregator's default `output-buffer-duration`, 10 ms).
    let hop_ms = DEFAULT_INTERNAL_BUS_LATENCY_MS + 10;
    assert!(
        with_group <= without_group + hop_ms,
        "main {with_group} ms with a group stacks latency on main {without_group} ms without"
    );
}

/// A live mixer bus that starts with no input outputs silence on its own
/// timeouts. When the first input buffer arrives it must not move the output
/// back to 0: one buffer stamped 0 makes `opusenc` fail and ends every WHEP
/// viewer session, and a WHIP guest's first join is exactly that arrival.
#[test]
fn test_make_audiomixer_late_first_input_does_not_rewind() {
    use crate::gst::aggregator_start::test_support::*;
    init_gst();
    let mixer = make_audiomixer("test_mixer_late_first_input", true, 30, 30).unwrap();
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("layout", "interleaved")
        .field("rate", 48000i32)
        .field("channels", 2i32)
        .build();
    // 10 ms of 48 kHz stereo S16
    let (pushed, pts) = output_pts_around_late_first_input(
        &mixer,
        &caps,
        480 * 4,
        gst::ClockTime::from_mseconds(10),
        std::time::Duration::from_millis(500),
    );
    assert_no_rewind(pushed, &pts);
}

/// Link a producer that cannot answer a LATENCY query yet into `channel`: an
/// `audioconvert` with nothing on its input, the shape of a WHIP Input slot
/// with no publisher, whose decodebin has not exposed a pad.
fn link_silent_producer(m: &Assembled, channel: usize) {
    let producer = gst::ElementFactory::make("audioconvert").build().unwrap();
    m.pipeline.add(&producer).unwrap();
    producer
        .link_pads(None, m.element(&format!("convert_{channel}")), Some("sink"))
        .unwrap();
}

/// Run the built mixer with live audio on the `fed` channels, a producer that
/// cannot answer on the `silent` channels, and every other channel unlinked.
/// Returns the LATENCY queries the bus mixers send upstream per second over
/// `window`, after a warm-up.
fn latency_query_rate(
    properties: &HashMap<String, PropertyValue>,
    fed: &[usize],
    silent: &[usize],
    window: Duration,
) -> f64 {
    let m = assemble(properties);
    for &ch in fed {
        feed(&m, ch, true);
    }
    for &ch in silent {
        link_silent_producer(&m, ch);
    }
    // Every LATENCY query an aggregator sends upstream passes its sink pads.
    let queries = Arc::new(AtomicUsize::new(0));
    for (_, element) in &m.result.elements {
        if type_name(element) != "GstAudioMixer" {
            continue;
        }
        for pad in element.sink_pads() {
            let counter = queries.clone();
            // PUSH only: each query passes once on the way up.
            let probe = gst::PadProbeType::QUERY_UPSTREAM | gst::PadProbeType::PUSH;
            pad.add_probe(probe, move |_, info| {
                if let Some(gst::QueryView::Latency(_)) = info.query().map(|q| q.view()) {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            });
        }
    }
    m.pipeline.set_state(gst::State::Playing).unwrap();
    let bus = m.pipeline.bus().unwrap();
    let pump = |until: Instant| {
        while Instant::now() < until {
            if let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(50),
                &[gst::MessageType::Error],
            ) {
                panic!("pipeline error: {msg:?}");
            }
        }
    };
    pump(Instant::now() + Duration::from_millis(500));
    queries.store(0, Ordering::Relaxed);
    let start = Instant::now();
    pump(start + window);
    queries.load(Ordering::Relaxed) as f64 / start.elapsed().as_secs_f64()
}

/// Three channels: one live, one unlinked, one behind a producer that cannot
/// answer yet. Small enough to read, and it has every kind of bus.
fn partly_fed_mixer_props() -> HashMap<String, PropertyValue> {
    small_mixer_props(&[("num_channels", PropertyValue::UInt(3))])
}

/// An unfed channel must not make the bus mixers re-query upstream latency
/// on every aggregate cycle. With `force-live`, an aggregator caches its
/// upstream latency only once a query succeeds; a channel with nothing
/// linked, or linked to a producer that cannot answer, failed every query,
/// so each bus walked every channel chain upstream thousands of times a
/// second for as long as the channel stayed empty.
#[test]
fn test_unfed_channel_does_not_requery_latency() {
    let rate = latency_query_rate(
        &partly_fed_mixer_props(),
        &[0],
        &[2],
        Duration::from_secs(1),
    );
    // A cached latency is re-queried only on events (the first buffer on a
    // pad, a pipeline latency recalculation): a handful per second at most.
    assert!(
        rate < 50.0,
        "{rate:.0} LATENCY queries/s upstream of the bus mixers"
    );
}

/// An unfed channel contributes nothing to the latency the buses report: they
/// report what they report with every channel fed, live flag included, and
/// the query no longer fails. Without `force_live` and with non-live sources
/// an unfed channel must not make a bus claim to be live.
#[test]
fn test_unfed_channel_does_not_change_reported_latency() {
    let tees = [
        "main_out_tee",
        "aux0_out_tee",
        "group0_out_tee",
        "monitor_out_tee",
    ];
    for (force_live, live_sources) in [(true, true), (false, false)] {
        let mut props = partly_fed_mixer_props();
        props.insert("force_live".to_string(), PropertyValue::Bool(force_live));
        let all_fed = reported_latency_with(&props, &tees, &[0, 1, 2], &[], live_sources);
        let partly_fed = reported_latency_with(&props, &tees, &[0], &[2], live_sources);
        assert_eq!(
            partly_fed, all_fed,
            "(live, min ms) upstream of {tees:?}, force_live={force_live}"
        );
    }
}

/// One channel feeds several buses, and each bus is paced by its own
/// consumer. A consumer that syncs to the clock holds its bus for the flow's
/// latency, which can be far above the mixer's own (a video branch, an
/// encoder). The channel must keep feeding the other buses on time while one
/// bus waits; otherwise they time the channel out and play silence.
///
/// `synced` is the output whose consumer syncs to the clock, `free` the one
/// whose consumer does not; `flow_latency_ms` is the flow's latency.
///
/// The run is repeated `repetitions` times, each on a fresh pipeline, and every
/// repetition has to pass. The Monitor case was quiet on Linux in some runs
/// and not in others, for a cause that is not known (#1798).
fn assert_free_bus_keeps_input(
    extra: &[(&str, PropertyValue)],
    synced: &str,
    free: &str,
    flow_latency_ms: u64,
    run: Duration,
    repetitions: usize,
) {
    let mut failures = Vec::new();
    for repetition in 1..=repetitions {
        let label = format!("{repetition}/{repetitions}");
        let outcome = run_free_bus(extra, synced, free, flow_latency_ms, run, &label);
        if let Err(failure) = outcome {
            failures.push(format!("repetition {label}: {failure}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {repetitions} repetitions failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The built elements of one GObject type, by id without the instance prefix.
fn elements_of_type<'a>(m: &'a Assembled, wanted: &str) -> Vec<(&'a str, &'a gst::Element)> {
    m.result
        .elements
        .iter()
        .filter(|(_, e)| type_name(e) == wanted)
        .map(|(id, e)| (id.trim_start_matches("mx:"), e))
        .collect()
}

/// One run of `assert_free_bus_keeps_input` on a pipeline of its own.
///
/// Writes a summary line to stderr, also when it passes, and one line per level
/// interval of the free bus when any interval was quiet. To tell what holds
/// the channel (#2155), each line has what every queue holds, how far every
/// `volume` element's output has come (one is on each channel send and after
/// each bus mixer, so a thread that is held or a mixer that does not produce
/// stands still) and whether each send gate drops. The latency upstream of
/// each bus mixer follows, as it is at the end of the run.
fn run_free_bus(
    extra: &[(&str, PropertyValue)],
    synced: &str,
    free: &str,
    flow_latency_ms: u64,
    run: Duration,
    label: &str,
) -> Result<(), String> {
    let mut properties = small_mixer_props(&[
        ("ch1_aux1_level", PropertyValue::Float(1.0)),
        // Only channel 1 carries the tone: a timed-out channel then leaves
        // silence on the free bus, not just a quieter mix.
        ("ch2_to_main", PropertyValue::Bool(false)),
    ]);
    properties.extend(props(extra));
    let m = assemble(&properties);
    // The state layer switches Monitor to the solo bus once a PFL or AFL is
    // on; every case does it, so Monitor never listens to Main here.
    m.element("solo_to_mon").set_property("volume", 1.0f64);
    m.element("main_to_mon").set_property("volume", 0.0f64);

    for ch in 0..2 {
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("volume", if ch == 0 { 0.5f64 } else { 0.0 })
            .build()
            .unwrap();
        m.pipeline.add(&src).unwrap();
        src.link_pads(None, m.element(&format!("convert_{ch}")), Some("sink"))
            .unwrap();
    }
    let synced_sink = gst::ElementFactory::make("fakesink")
        .property("sync", true)
        .property("async", false)
        .build()
        .unwrap();
    m.pipeline.add(&synced_sink).unwrap();
    m.element(synced)
        .link_pads(Some("src_%u"), &synced_sink, None)
        .unwrap();
    tap(&m, free, "audio/x-raw", "tap_free");
    m.pipeline
        .set_latency(gst::ClockTime::from_mseconds(flow_latency_ms));
    let queues = elements_of_type(&m, "GstQueue");
    let volumes = elements_of_type(&m, "GstVolume");
    let valves = elements_of_type(&m, "GstValve");
    let mut report = Vec::new();

    m.pipeline.set_state(gst::State::Playing).unwrap();
    let bus = m.pipeline.bus().unwrap();
    let start = Instant::now();
    // Count from the free bus's first audible interval, and for `run` past
    // it: how long startup takes depends on the machine (a busy runner, the
    // whole suite in parallel), and its silence is not the channel blocking.
    // A channel that is blocked from the start never gets that far.
    let onset_deadline = start + Duration::from_secs(10);
    let mut onset: Option<Instant> = None;
    let mut checked = 0;
    let mut quiet = 0;
    let mut quiet_at = Vec::new();
    while onset.map_or(Instant::now() < onset_deadline, |t| t.elapsed() < run) {
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Error, gst::MessageType::Element],
        ) else {
            continue;
        };
        if let gst::MessageView::Error(err) = msg.view() {
            panic!("pipeline error: {err:?}");
        }
        let (Some(from), Some(structure)) = (msg.src(), msg.structure()) else {
            continue;
        };
        if structure.name() != "level" || from.name() != "tap_free" {
            continue;
        }
        let peak = extract_level_values(structure, "peak")
            .into_iter()
            .fold(f64::NEG_INFINITY, f64::max);
        let audible = peak > -30.0;
        // Running time of the interval against the pipeline clock, and what
        // every queue holds (time/buffers), every volume's output position
        // and every gate's `drop` as the message is read.
        let interval = if onset.is_some() || audible {
            format!("{checked}")
        } else {
            "pre".to_string()
        };
        let interval_ms = structure
            .get::<u64>("running-time")
            .ok()
            .map(|t| t / 1_000_000);
        let clock_ms = m.pipeline.current_running_time().map(|t| t.mseconds());
        let levels: Vec<String> = queues
            .iter()
            .map(|(name, queue)| {
                let ms = queue.property::<u64>("current-level-time") / 1_000_000;
                let buffers = queue.property::<u32>("current-level-buffers");
                format!("{name}={ms}ms/{buffers}")
            })
            .collect();
        let positions: Vec<String> = volumes
            .iter()
            .map(|(name, volume)| {
                let ms = volume
                    .query_position::<gst::ClockTime>()
                    .map(|t| t.mseconds());
                format!("{name}={ms:?}")
            })
            .collect();
        let drops: Vec<String> = valves
            .iter()
            .map(|(name, valve)| {
                let drop = valve.property::<bool>("drop");
                format!("{name}={drop}")
            })
            .collect();
        report.push(format!(
            "interval={interval} peak={peak:.1} quiet={} running_ms={interval_ms:?} \
             clock_ms={clock_ms:?} {} pos_ms[{}] drop[{}]",
            !audible,
            levels.join(" "),
            positions.join(" "),
            drops.join(" ")
        ));
        if onset.is_none() {
            if !audible {
                continue;
            }
            onset = Some(Instant::now());
        }
        if !audible {
            quiet += 1;
            quiet_at.push(checked);
        }
        checked += 1;
    }
    // Written straight to stderr, past libtest's capture, in one piece so that
    // tests running beside this one do not split it.
    let mut diag = format!(
        "DIAG #1798 free={free} synced={synced} flow_latency_ms={flow_latency_ms} \
         repetition={label}: {quiet} quiet of {checked} intervals"
    );
    if onset.is_none() || quiet > 0 {
        diag.push('\n');
        diag.push_str(&report.join("\n"));
        for (name, mixer) in elements_of_type(&m, "GstAudioMixer") {
            let mut query = gst::query::Latency::new();
            let answer = mixer.query(&mut query).then(|| query.result());
            diag.push_str(&format!("\nlatency upstream of {name}: {answer:?}"));
        }
    }
    {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{diag}");
    }
    if onset.is_none() {
        return Err(format!(
            "{free} never carried the channel's tone while {synced} waited {flow_latency_ms} ms \
             for a clock-synced consumer"
        ));
    }
    if checked < 10 {
        return Err(format!("only {checked} level messages from {free}"));
    }
    // A blocked channel silences nearly every interval; allow a few quiet
    // ones for a scheduling stall on a busy machine.
    if quiet * 5 >= checked {
        return Err(format!(
            "{free} lost its input in {quiet} of {checked} intervals (at {quiet_at:?}) while \
             {synced} waited {flow_latency_ms} ms for a clock-synced consumer"
        ));
    }
    Ok(())
}

#[test]
fn test_channel_keeps_feeding_aux_while_main_waits_for_its_consumer() {
    assert_free_bus_keeps_input(
        &[("ch1_pfl", PropertyValue::Bool(true))],
        "main_out_tee",
        "aux0_out_tee",
        600,
        Duration::from_millis(2500),
        1,
    );
}

#[test]
fn test_channel_keeps_feeding_main_while_aux_waits_for_its_consumer() {
    assert_free_bus_keeps_input(
        &[("ch1_pfl", PropertyValue::Bool(true))],
        "aux0_out_tee",
        "main_out_tee",
        600,
        Duration::from_millis(2500),
        1,
    );
}

#[test]
fn test_channel_keeps_feeding_aux_while_group_waits_for_its_consumer() {
    assert_free_bus_keeps_input(
        &[
            ("ch1_pfl", PropertyValue::Bool(true)),
            ("ch1_to_grp1", PropertyValue::Bool(true)),
        ],
        "group0_out_tee",
        "aux0_out_tee",
        600,
        Duration::from_millis(2500),
        1,
    );
}

#[test]
fn test_channel_keeps_feeding_aux_while_monitor_waits_for_its_consumer() {
    // Monitor listens to the solo bus, which takes the channel's PFL and AFL
    // taps. Both taps carry audio whether or not they are switched on (the
    // switch is a volume gate), so this covers the PFL and the AFL send.
    // 2.5 s of flow latency holds the solo bus behind Monitor for longer than
    // the queue between them holds (1 s), so the solo bus itself falls behind.
    // Repeated because one green run did not show this case to be stable
    // (#1012); one repetition takes about 7 s.
    assert_free_bus_keeps_input(
        &[("ch1_pfl", PropertyValue::Bool(true))],
        "monitor_out_tee",
        "aux0_out_tee",
        2500,
        Duration::from_millis(4500),
        25,
    );
}

/// Run the mixer with channel 1 fed through `bridge` and channel 0 through an
/// input that holds 2 s, as an SRT input at `latency: 2000` does. Returns how
/// many "Impossible to configure latency" warnings the mixer posted.
fn latency_warnings_next_to_a_two_second_input(bridge: gstreamer_app::AppSrc) -> usize {
    let m = assemble(&small_mixer_props(&[
        ("latency", PropertyValue::UInt(100)),
        ("min_upstream_latency", PropertyValue::UInt(2000)),
    ]));

    let slow = gst::parse::bin_from_description(
        "audiotestsrc is-live=true ! audioconvert ! rtpL16pay ! rtpjitterbuffer latency=2000 \
         ! rtpL16depay",
        true,
    )
    .unwrap();
    bridge.set_caps(Some(
        &"audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved"
            .parse::<gst::Caps>()
            .unwrap(),
    ));
    bridge.set_do_timestamp(true);
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", true)
        .build()
        .unwrap();
    m.pipeline
        .add_many([slow.upcast_ref(), bridge.upcast_ref(), &sink])
        .unwrap();
    slow.link_pads(None, m.element("convert_0"), Some("sink"))
        .unwrap();
    bridge
        .link_pads(None, m.element("convert_1"), Some("sink"))
        .unwrap();
    m.element("main_out_tee")
        .link_pads(Some("src_%u"), &sink, None)
        .unwrap();

    let feeding = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let feeder = {
        let feeding = feeding.clone();
        let bridge = bridge.clone();
        std::thread::spawn(move || {
            // 10 ms of silence at a time, the way a bridge forwards media.
            while feeding.load(Ordering::Relaxed) {
                let _ = bridge.push_buffer(gst::Buffer::from_slice(vec![0u8; 480 * 4]));
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };

    m.pipeline.set_state(gst::State::Playing).unwrap();
    let bus = m.pipeline.bus().unwrap();
    let mut warnings = 0;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Error, gst::MessageType::Warning],
        ) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Error(e) => panic!("pipeline error: {e:?}"),
            gst::MessageView::Warning(w)
                if format!("{:?}", w.debug()).contains("Impossible to configure latency") =>
            {
                warnings += 1;
            }
            _ => {}
        }
    }
    feeding.store(false, Ordering::Relaxed);
    let _ = m.pipeline.set_state(gst::State::Null);
    feeder.join().unwrap();
    warnings
}

/// A WHIP Input or a Media Player hands its media into the flow through a
/// live appsrc. Next to an input that holds 2 s, the mixer has to hold the
/// bridge's media for 2 s too, which the appsrc's queue can. A live appsrc at
/// its defaults reports that it can hold nothing, and the mixer then fails its
/// latency configuration on every cycle, as it did on a production flow with
/// an SRT input at 2000 ms and a WHIP guest.
#[test]
fn test_a_bridge_input_next_to_a_two_second_input_configures_latency() {
    init_gst();
    let bridge = crate::blocks::live_bridge_appsrc(crate::blocks::APPSRC_MAX_BYTES_AUDIO).build();
    assert_eq!(latency_warnings_next_to_a_two_second_input(bridge), 0);

    // The same input from an appsrc at its defaults, to show the setup above
    // is one where the reported maximum decides.
    let default = gstreamer_app::AppSrc::builder()
        .format(gst::Format::Time)
        .is_live(true)
        .build();
    assert!(
        latency_warnings_next_to_a_two_second_input(default) > 0,
        "a live appsrc at its defaults no longer fails the mixer's latency; \
         this test no longer shows what it guards"
    );
}

// ---- strom-dsp backend ----

#[test]
fn test_stromdsp_backend_builds_stromdsp_elements() {
    let m = assemble(&small_mixer_props(&[
        ("dsp_backend", PropertyValue::String("stromdsp".to_string())),
        ("main_limiter_enabled", PropertyValue::Bool(true)),
    ]));
    assert_eq!(type_name(m.element("gate_0")), "StromDspGate");
    assert_eq!(type_name(m.element("comp_0")), "StromDspCompressor");
    assert_eq!(type_name(m.element("eq_0")), "StromDspEqualizer");
    assert_eq!(type_name(m.element("main_limiter")), "StromDspLimiter");
}

fn assert_stromdsp_elements(m: &Assembled, what: &str) {
    assert_eq!(type_name(m.element("gate_0")), "StromDspGate", "{what}");
    assert_eq!(
        type_name(m.element("comp_0")),
        "StromDspCompressor",
        "{what}"
    );
    assert_eq!(type_name(m.element("eq_0")), "StromDspEqualizer", "{what}");
    assert_eq!(
        type_name(m.element("main_comp")),
        "StromDspCompressor",
        "{what}"
    );
    assert_eq!(
        type_name(m.element("main_eq")),
        "StromDspEqualizer",
        "{what}"
    );
    assert_eq!(
        type_name(m.element("main_limiter")),
        "StromDspLimiter",
        "{what}"
    );
}

#[test]
fn test_mixer_without_dsp_backend_builds_stromdsp_elements() {
    // strom-dsp is the default: a mixer saved without dsp_backend, or with a
    // value this version does not know, gets strom-dsp elements.
    let mut missing = small_mixer_props(&[("main_limiter_enabled", PropertyValue::Bool(true))]);
    missing.remove("dsp_backend");
    assert_stromdsp_elements(&assemble(&missing), "dsp_backend missing");

    let unknown = small_mixer_props(&[
        (
            "dsp_backend",
            PropertyValue::String("no-such-backend".to_string()),
        ),
        ("main_limiter_enabled", PropertyValue::Bool(true)),
    ]);
    assert_stromdsp_elements(&assemble(&unknown), "dsp_backend unknown");

    // `rust` (lsp-plugins-rs) was removed; flows saved with it get strom-dsp.
    let removed = small_mixer_props(&[
        ("dsp_backend", PropertyValue::String("rust".to_string())),
        ("main_limiter_enabled", PropertyValue::Bool(true)),
    ]);
    assert_stromdsp_elements(&assemble(&removed), "dsp_backend rust");
}

#[test]
fn test_mixer_builds_lsp_lv2_for_the_old_lv2_value() {
    // `lv2` is the old name of `lsp-lv2`. Without the alias it would be an
    // unknown value and build strom-dsp.
    let m = assemble(&small_mixer_props(&[(
        "dsp_backend",
        PropertyValue::String("lv2".to_string()),
    )]));
    for id in ["gate_0", "comp_0", "eq_0", "main_limiter"] {
        assert!(
            !type_name(m.element(id)).starts_with("StromDsp"),
            "{id}: built {} for dsp_backend lv2",
            type_name(m.element(id))
        );
    }
}

#[test]
fn test_migrate_dsp_backend_rewrites_old_values() {
    use super::migrate_dsp_backend;
    for (old, new) in [("lv2", "lsp-lv2"), ("rust", "stromdsp")] {
        let mut p = props(&[("dsp_backend", PropertyValue::String(old.to_string()))]);
        assert!(migrate_dsp_backend(&mut p), "{old}");
        assert!(
            matches!(p.get("dsp_backend"), Some(PropertyValue::String(v)) if v == new),
            "{old} should become {new}, got {:?}",
            p.get("dsp_backend")
        );
        // Idempotent: a second pass changes nothing.
        assert!(!migrate_dsp_backend(&mut p), "{old}");
    }
    for current in ["stromdsp", "lsp-lv2", "no-such-backend"] {
        let mut p = props(&[("dsp_backend", PropertyValue::String(current.to_string()))]);
        assert!(!migrate_dsp_backend(&mut p), "{current}");
    }
    assert!(!migrate_dsp_backend(&mut HashMap::new()));
}

#[test]
fn test_mixer_definition_defaults_to_stromdsp() {
    let def = mixer_definition();
    let prop = exposed(&def, "dsp_backend");
    assert!(
        matches!(&prop.default_value, Some(PropertyValue::String(v)) if v == "stromdsp"),
        "dsp_backend should default to stromdsp, got {:?}",
        prop.default_value
    );
    let strom_types::block::PropertyType::Enum { values } = &prop.property_type else {
        panic!("dsp_backend should be an enum");
    };
    let values: Vec<&str> = values.iter().map(|v| v.value.as_str()).collect();
    assert_eq!(values, ["stromdsp", "lsp-lv2"]);
}

#[test]
fn test_stromdsp_backend_sets_gate_and_limiter_timing_explicitly() {
    // The mixer sets hold/reduction and attack/release/lookahead itself, so its
    // sound does not follow whatever defaults a DSP element ships with.
    let m = assemble(&small_mixer_props(&[(
        "main_limiter_enabled",
        PropertyValue::Bool(true),
    )]));
    let gate = m.element("gate_0");
    assert_eq!(gate.property::<f32>("hold"), DEFAULT_GATE_HOLD);
    assert_eq!(gate.property::<f32>("reduction"), DEFAULT_GATE_REDUCTION);
    let lim = m.element("main_limiter");
    assert_eq!(lim.property::<f32>("attack"), DEFAULT_LIMITER_ATTACK);
    assert_eq!(lim.property::<f32>("release"), DEFAULT_LIMITER_RELEASE);
    assert_eq!(lim.property::<f32>("lookahead"), DEFAULT_LIMITER_LOOKAHEAD);
}

#[test]
fn test_stromdsp_compressor_gets_detector_and_auto_makeup() {
    let m = assemble(&small_mixer_props(&[(
        "dsp_backend",
        PropertyValue::String("stromdsp".to_string()),
    )]));
    for id in ["comp_0", "main_comp"] {
        let comp = m.element(id);
        let detector = comp.property_value("detector");
        let nick = gst::glib::EnumValue::from_value(&detector)
            .map(|(_, v)| v.nick().to_string())
            .unwrap();
        assert_eq!(nick, strom_types::mixer::DEFAULT_COMP_DETECTOR, "{id}");
        assert_eq!(
            comp.property::<bool>("auto-makeup"),
            strom_types::mixer::DEFAULT_COMP_AUTO_MAKEUP,
            "{id}"
        );
    }
}

#[test]
fn test_stromdsp_compressor_threshold_offset() {
    use strom_types::mixer::STROMDSP_COMP_THRESHOLD_OFFSET_DB;
    // Build path: -20 dB reaches a strom-dsp compressor as -14 dB.
    let m = assemble(&small_mixer_props(&[(
        "ch1_comp_threshold",
        PropertyValue::Float(-20.0),
    )]));
    let threshold = m.element("comp_0").property::<f32>("threshold") as f64;
    let expected = db_to_linear(-20.0 + STROMDSP_COMP_THRESHOLD_OFFSET_DB);
    assert!((threshold - expected).abs() < 1e-5);

    // Live path: the same offset, and 0 dB clamps to the element's maximum.
    init_gst();
    let comp = gst::ElementFactory::make("stromdsp-compressor")
        .build()
        .unwrap();
    let live = |db: f64| {
        let r =
            translate_property_for_element(&comp, "al", &PropertyValue::Float(db_to_linear(db)));
        float(&r[0].1)
    };
    assert!((live(-20.0) - expected).abs() < 1e-9);
    assert_eq!(live(0.0), 1.0);
}

#[test]
fn test_translate_stromdsp_properties() {
    init_gst();
    let make = |f: &str| gst::ElementFactory::make(f).build().unwrap();
    let gate = make("stromdsp-gate");
    let names: Vec<String> =
        translate_property_for_element(&gate, "gt", &PropertyValue::Float(0.1))
            .into_iter()
            .map(|(n, _)| n)
            .collect();
    assert_eq!(names, ["open-threshold", "close-threshold"]);
    let comp = make("stromdsp-compressor");
    let r = translate_property_for_element(&comp, "cr", &PropertyValue::Float(4.0));
    assert_eq!(r[0].0, "ratio");
    let eq = make("stromdsp-equalizer");
    let r = translate_property_for_element(&eq, "f-1", &PropertyValue::Float(400.0));
    assert_eq!(r[0].0, "band1-frequency");
    let lim = make("stromdsp-limiter");
    let r = translate_property_for_element(&lim, "th", &PropertyValue::Float(0.1));
    assert_eq!(r[0].0, "threshold");
    assert!((float(&r[0].1) + 20.0).abs() < 1e-6);
}

// ---- Main limiter: after the master fader, on by default (#1023) ----

/// The element a pad of `id` is linked to, without the instance prefix.
fn main_bus_next(m: &Assembled, id: &str) -> String {
    let peer = m
        .element(id)
        .static_pad("src")
        .unwrap_or_else(|| panic!("{id} has no src pad"))
        .peer()
        .unwrap_or_else(|| panic!("{id} src is not linked"))
        .parent_element()
        .expect("peer pad has a parent element");
    peer.name()
        .trim_start_matches(&format!("{INSTANCE}:"))
        .to_string()
}

#[test]
fn test_main_bus_limiter_is_after_the_fader_and_before_the_meter() {
    // Guards #1023: the limiter was linked before main_volume, so a master
    // fader above unity pushed the output past the ceiling. Reverting the link
    // order makes main_volume feed main_level and main_eq feed main_limiter.
    let m = assemble(&small_mixer_props(&[]));
    let chain = [
        ("main_comp", "main_eq"),
        ("main_eq", "main_volume"),
        ("main_volume", "main_limiter"),
        ("main_limiter", "main_level"),
        ("main_level", "main_out_tee"),
    ];
    for (from, to) in chain {
        assert_eq!(main_bus_next(&m, from), to, "{from} should feed {to}");
    }
}

#[test]
fn test_main_limiter_defaults_to_on_at_the_shared_threshold() {
    // Guards #1023: the builder, the block definition and the GUI default to
    // an enabled limiter. Reverting the builder default to `false` or the
    // threshold literal to another value fails here.
    let def = mixer_definition();
    assert!(
        matches!(
            exposed(&def, "main_limiter_enabled").default_value,
            Some(PropertyValue::Bool(true))
        ),
        "definition default is {:?}",
        exposed(&def, "main_limiter_enabled").default_value
    );
    assert!(
        matches!(
            exposed(&def, "main_limiter_threshold").default_value,
            Some(PropertyValue::Float(t)) if t == DEFAULT_LIMITER_THRESHOLD as f64
        ),
        "definition threshold default is {:?}",
        exposed(&def, "main_limiter_threshold").default_value
    );

    // Neither property set: the builder's own defaults apply.
    let m = assemble(&small_mixer_props(&[]));
    let lim = m.element("main_limiter");
    assert_eq!(type_name(lim), "StromDspLimiter");
    assert!(lim.property::<bool>("enabled"), "limiter is off by default");
    assert_eq!(lim.property::<f32>("threshold"), DEFAULT_LIMITER_THRESHOLD);

    // An explicit choice still wins.
    let off = assemble(&small_mixer_props(&[(
        "main_limiter_enabled",
        PropertyValue::Bool(false),
    )]));
    assert!(!off.element("main_limiter").property::<bool>("enabled"));
}

/// Loudest main output peak in dB, measured at `main_out_tee` while a full
/// scale 440 Hz tone plays into channel 1. Measuring starts once the tone has
/// arrived and half a second has passed, so the limiter has settled.
fn main_peak_db(properties: &HashMap<String, PropertyValue>) -> f64 {
    let m = assemble(properties);
    tap(&m, "main_out_tee", "audio/x-raw", "tap_main");
    let src = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .property("volume", 1.0f64)
        .build()
        .unwrap();
    m.pipeline.add(&src).unwrap();
    src.link_pads(None, m.element("convert_0"), Some("sink"))
        .unwrap();
    m.pipeline.set_state(gst::State::Playing).unwrap();

    let bus = m.pipeline.bus().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut heard = false;
    let mut settle = 0;
    let mut peaks = Vec::new();
    while peaks.len() < 10 {
        assert!(Instant::now() < deadline, "no main level in time");
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Error, gst::MessageType::Element],
        ) else {
            continue;
        };
        if let gst::MessageView::Error(err) = msg.view() {
            panic!("pipeline error: {err:?}");
        }
        let (Some(from), Some(structure)) = (msg.src(), msg.structure()) else {
            continue;
        };
        if structure.name() != "level" || from.name() != "tap_main" {
            continue;
        }
        let peak = extract_level_values(structure, "peak")
            .into_iter()
            .fold(f64::NEG_INFINITY, f64::max);
        if !heard {
            heard = peak > -40.0;
        } else if settle < 10 {
            settle += 1;
        } else {
            peaks.push(peak);
        }
    }
    peaks.into_iter().fold(f64::NEG_INFINITY, f64::max)
}

#[test]
fn test_main_fader_above_unity_stays_under_the_limiter_ceiling() {
    // Guards #1023: a hot tone at +6 dB of master fader. With the limiter
    // after the fader and on by default the main peak stays at the ceiling;
    // before the change it was about +6 dB, or +3 dB with the limiter before
    // the fader. The limiter is left at its defaults on purpose, so this also
    // covers the default.
    let tolerance_db = 1.0;
    let ceiling = DEFAULT_LIMITER_THRESHOLD as f64;

    let hot = small_mixer_props(&[("main_fader", PropertyValue::Float(2.0))]);
    {
        // StromDspLimiter, not the identity fallback, which would pass audio
        // through and make the peak check below meaningless.
        let m = assemble(&hot);
        assert_eq!(type_name(m.element("main_limiter")), "StromDspLimiter");
    }
    let limited = main_peak_db(&hot);
    assert!(
        limited <= ceiling + tolerance_db,
        "main peak {limited} dB is over the {ceiling} dB ceiling (+{tolerance_db} dB tolerance)"
    );

    // Control: the same signal is over the ceiling with the limiter off, so
    // the check above is measuring the limiter and not a quiet input.
    let mut unlimited = hot.clone();
    unlimited.insert(
        "main_limiter_enabled".to_string(),
        PropertyValue::Bool(false),
    );
    let raw = main_peak_db(&unlimited);
    assert!(
        raw > ceiling + tolerance_db,
        "control: main peak {raw} dB with the limiter off is not over the ceiling"
    );
}

// ---- Direct outs ----

/// Feed `convert_{ch}` from a live tone at the buses' default rate in 10 ms
/// buffers, so the channel's resampler passes it through unchanged. `wave` is
/// an audiotestsrc wave nick: "sine" (0.5 peak) or "silence".
fn feed_wave(m: &Assembled, ch: usize, wave: &str) {
    let rate = strom_types::DEFAULT_AUDIO_SAMPLE_RATE as i32;
    let src = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .property("samplesperbuffer", rate / 100)
        .property("volume", 0.5f64)
        .property_from_str("wave", wave)
        .build()
        .unwrap();
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("rate", rate)
                .build(),
        )
        .build()
        .unwrap();
    m.pipeline.add_many([&src, &caps]).unwrap();
    src.link(&caps).unwrap();
    caps.link_pads(None, m.element(&format!("convert_{ch}")), Some("sink"))
        .unwrap();
}

/// Peak absolute sample per 10 ms of running time, keyed by the time of each
/// sample (buffer PTS plus its offset), so two outputs carrying the same
/// audio in differently sized buffers produce the same buckets.
type Envelope = Arc<std::sync::Mutex<std::collections::BTreeMap<u64, f32>>>;

const BUCKET_NS: u64 = 10_000_000;

/// Link a fakesink to an output tee and record its envelope.
fn capture(m: &Assembled, tee: &str, sync: bool) -> Envelope {
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", sync)
        .build()
        .unwrap();
    m.pipeline.add(&sink).unwrap();
    m.element(tee)
        .link_pads(Some("src_%u"), &sink, None)
        .unwrap();
    let env: Envelope = Default::default();
    let out = env.clone();
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let Some(buffer) = info.buffer() else {
                return gst::PadProbeReturn::Ok;
            };
            let (Some(pts), Some(caps)) = (buffer.pts(), pad.current_caps()) else {
                return gst::PadProbeReturn::Ok;
            };
            let s = caps.structure(0).unwrap();
            assert_eq!(s.get::<&str>("format").unwrap(), "F32LE");
            let rate = s.get::<i32>("rate").unwrap() as u64;
            let channels = s.get::<i32>("channels").unwrap() as usize;
            let map = buffer.map_readable().unwrap();
            let mut env = out.lock().unwrap();
            for (frame, samples) in map.chunks_exact(4 * channels).enumerate() {
                let t = pts.nseconds() + frame as u64 * 1_000_000_000 / rate;
                let peak = samples
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b).abs())
                    .fold(0.0f32, f32::max);
                let slot = env.entry(t / BUCKET_NS).or_insert(0.0);
                *slot = slot.max(peak);
            }
            gst::PadProbeReturn::Ok
        });
    env
}

fn snapshot(env: &Envelope) -> std::collections::BTreeMap<u64, f32> {
    env.lock().unwrap().clone()
}

fn play_until_flowing(m: &Assembled, envs: &[&Envelope]) {
    m.pipeline.set_state(gst::State::Playing).unwrap();
    let bus = m.pipeline.bus().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while envs.iter().any(|e| e.lock().unwrap().len() < 20) {
        assert!(
            Instant::now() < deadline,
            "audio did not reach every output: {:?} buckets",
            envs.iter()
                .map(|e| e.lock().unwrap().len())
                .collect::<Vec<_>>()
        );
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(20),
            &[gst::MessageType::Error],
        ) {
            panic!("pipeline error: {msg:?}");
        }
    }
}

fn direct_props(extra: &[(&str, PropertyValue)]) -> HashMap<String, PropertyValue> {
    let mut p = small_mixer_props(&[("direct_outs", PropertyValue::Bool(true))]);
    p.extend(props(extra));
    p
}

#[test]
fn test_direct_outs_exist_only_when_enabled() {
    let names = |p: &HashMap<String, PropertyValue>| -> Vec<(String, Option<String>)> {
        MixerBuilder
            .get_external_pads(p)
            .unwrap()
            .outputs
            .into_iter()
            .filter(|o| o.name.starts_with("direct_out"))
            .map(|o| (o.name, o.label))
            .collect()
    };
    assert!(names(&small_mixer_props(&[])).is_empty());
    assert!(names(&small_mixer_props(&[(
        "direct_outs",
        PropertyValue::Bool(false)
    )]))
    .is_empty());
    assert_eq!(
        names(&direct_props(&[])),
        [
            ("direct_out_1".to_string(), Some("D1".to_string())),
            ("direct_out_2".to_string(), Some("D2".to_string())),
        ]
    );

    // Off builds nothing extra; on builds the branch and every pad resolves.
    let off = assemble_as("mx_direct_off", &small_mixer_props(&[]));
    assert!(!off.has_element("direct_tee_0") && !off.has_element("direct_out_tee_0"));

    let on = assemble_as("mx_direct_on", &direct_props(&[]));
    for pad in MixerBuilder
        .get_external_pads(&direct_props(&[]))
        .unwrap()
        .outputs
    {
        let element = on.element(&pad.internal_element_id);
        assert!(
            element.pad_template(&pad.internal_pad_name).is_some(),
            "{}: {} has no pad {}",
            pad.name,
            pad.internal_element_id,
            pad.internal_pad_name
        );
    }
    // The tap is after the to-Main switch and still feeds Main.
    let after_switch = on.downstream("to_main_vol_0");
    assert!(after_switch.contains("direct_out_tee_0"));
    assert!(after_switch.contains("main_out_tee"));
    assert!(!on.downstream("convert_1").contains("direct_out_tee_0"));
}

/// A tone on input 1 and silence on input 2: each direct out carries only its
/// own channel, and carries it at the level it reaches Main with.
#[test]
fn test_direct_out_carries_only_its_channel() {
    let m = assemble_as("mx_direct_split", &direct_props(&[]));
    feed_wave(&m, 0, "sine");
    feed_wave(&m, 1, "silence");
    // Resolve each output the way a flow link does, through the external pad.
    let pads = MixerBuilder.get_external_pads(&direct_props(&[])).unwrap();
    let tee_of = |name: &str| {
        pads.outputs
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.internal_element_id.clone())
            .unwrap()
    };
    let d1 = capture(&m, &tee_of("direct_out_1"), false);
    let d2 = capture(&m, &tee_of("direct_out_2"), false);
    play_until_flowing(&m, &[&d1, &d2]);

    let d1 = snapshot(&d1);
    let d2 = snapshot(&d2);
    let loud = d1.values().filter(|&&p| p > 0.4).count();
    assert!(loud * 10 >= d1.len() * 9, "tone missing on D1: {d1:?}");
    assert!(d2.values().all(|&p| p < 1e-6), "D2 is not silent: {d2:?}");
}

/// Mute (fader strip) and the to-Main switch, changed on a running mixer
/// through the ramp manager the property API uses, shape the direct out
/// exactly as they shape this channel on Main.
#[tokio::test(flavor = "multi_thread")]
async fn test_direct_out_follows_mute_and_to_main_ramps() {
    use crate::gst::volume_ramp::VolumeRampManager;

    let m = assemble_as("mx_direct_ramp", &direct_props(&[]));
    feed_wave(&m, 0, "sine");
    feed_wave(&m, 1, "silence");
    let direct = capture(&m, "direct_out_tee_0", false);
    let main = capture(&m, "main_out_tee", false);
    play_until_flowing(&m, &[&direct, &main]);

    const RAMP_MS: u32 = 300;
    let settle = Duration::from_millis(RAMP_MS as u64 + 300);
    let ramps = VolumeRampManager::new();
    let fader = m.element("volume_0");
    let to_main = m.element("to_main_vol_0");

    assert!(ramps.apply_mute(fader, "volume_0", true, RAMP_MS));
    tokio::time::sleep(settle).await;
    assert!(fader.property::<bool>("mute"));
    let muted_at = snapshot(&direct).keys().last().copied().unwrap();

    assert!(ramps.apply_mute(fader, "volume_0", false, RAMP_MS));
    tokio::time::sleep(settle).await;
    let unmuted_at = snapshot(&direct).keys().last().copied().unwrap();

    assert!(ramps.apply_volume_ramp(to_main, "to_main_vol_0", 0.0, RAMP_MS));
    tokio::time::sleep(settle).await;

    let direct = snapshot(&direct);
    let main = snapshot(&main);
    // Main runs behind the direct out by its aggregator latency; compare the
    // buckets both have.
    let shared: Vec<u64> = direct
        .keys()
        .filter(|k| main.contains_key(k))
        .copied()
        .collect();
    assert!(shared.len() > 100, "too little overlap: {}", shared.len());
    // A loaded host makes Main's aggregator miss a deadline now and then,
    // which drops this channel from a bucket or two. A tap in the wrong place
    // differs for the whole length of a mute or a to-Main change.
    let mut run = 0;
    let mut longest = 0;
    for k in &shared {
        run = if (direct[k] - main[k]).abs() > 0.05 {
            run + 1
        } else {
            0
        };
        longest = longest.max(run);
    }
    assert!(
        longest < 20,
        "direct out differs from Main for {} ms in a row",
        longest * 10
    );

    // Each change is a ramp, not a step, and the ramp is in the shared range.
    let fading = |from: u64, to: u64| {
        shared
            .iter()
            .filter(|&&k| k > from && k <= to)
            .filter(|&&k| direct[&k] > 0.02 && direct[&k] < 0.4)
            .count()
    };
    assert!(
        fading(0, muted_at) >= 5,
        "mute did not fade on the direct out"
    );
    assert!(
        fading(muted_at, unmuted_at) >= 5,
        "unmute did not fade on the direct out"
    );
    assert!(
        fading(unmuted_at, u64::MAX) >= 5,
        "to-Main off did not fade on the direct out"
    );
    // Silent while muted, and after the to-Main switch went off.
    let tail: Vec<f32> = direct.values().rev().take(20).copied().collect();
    assert!(tail.iter().all(|&p| p < 1e-4), "still audible: {tail:?}");
    let mut run = 0;
    let mut silent = 0;
    for (_, &peak) in direct.range(..unmuted_at) {
        run = if peak < 1e-4 { run + 1 } else { 0 };
        silent = silent.max(run);
    }
    assert!(silent >= 10, "never silent while muted");
}

/// A direct-out consumer that stops pulling must not cost this channel any
/// audio on Main.
#[test]
fn test_stalled_direct_out_consumer_does_not_starve_main() {
    let m = assemble_as("mx_direct_blocked", &direct_props(&[]));
    feed_wave(&m, 0, "sine");
    feed_wave(&m, 1, "silence");
    let main = capture(&m, "main_out_tee", false);
    let consumer = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    m.pipeline.add(&consumer).unwrap();
    m.element("direct_out_tee_0")
        .link_pads(Some("src_%u"), &consumer, None)
        .unwrap();
    play_until_flowing(&m, &[&main]);
    // Stop pulling once running: the consumer's streaming thread parks in the
    // probe and never returns.
    let consumer_pad = consumer.static_pad("sink").unwrap();
    let block = consumer_pad
        .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    // Long enough to fill the direct queue (3 s) and then some.
    std::thread::sleep(Duration::from_millis(4500));
    let main = snapshot(&main);
    consumer_pad.remove_probe(block);

    // Skip the start-up buckets. A blocked tee silences the channel on Main
    // for good; a loaded host only drops scattered buckets, so judge by the
    // longest run without the tone.
    let steady: Vec<f32> = main.values().skip(30).copied().collect();
    assert!(steady.len() > 150, "Main stopped: {} buckets", steady.len());
    let mut run = 0;
    let mut longest = 0;
    for &peak in &steady {
        run = if peak < 0.4 { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    assert!(
        longest < 30,
        "Main lost the tone for {} ms in a row",
        longest * 10
    );
}

/// A consumer that syncs to the clock (the Inter Output block's default)
/// holds each buffer for the flow's latency. At 1.5 s the direct out must
/// still deliver every buffer, not leak them while the consumer waits.
#[test]
fn test_direct_out_feeds_a_synced_consumer_at_high_latency() {
    let m = assemble_as("mx_direct_synced", &direct_props(&[]));
    feed_wave(&m, 0, "sine");
    feed_wave(&m, 1, "silence");
    let direct = capture(&m, "direct_out_tee_0", true);
    m.pipeline
        .set_latency(Some(gst::ClockTime::from_mseconds(1500)));
    play_until_flowing(&m, &[&direct]);
    std::thread::sleep(Duration::from_millis(4000));

    // The envelope is keyed by sample time, so a dropped buffer is a missing
    // bucket between the first and the last.
    let keys: Vec<u64> = snapshot(&direct).keys().copied().skip(20).collect();
    let span = (keys[keys.len() - 1] - keys[0] + 1) as usize;
    assert!(span > 200, "direct out barely ran: {span} buckets");
    let missing = span - keys.len();
    assert!(
        missing * 100 <= span,
        "direct out lost {missing} of {span} 10 ms buckets"
    );
}
