//! Strip Switcher with `backend` = `gpu` (#1333): the description of the block
//! the builder makes.
//!
//! The strip is composed by `glvideomixerelement`, each tile has a `glupload` and
//! a `glcolorconvert` in front of its mixer pad, the strip's output goes through
//! `gldownload`, and everything else (the gate in front of each input, the
//! converters, the selectors and their queues) is as with `cpu`. The elements are
//! built, so this runs where the GL elements exist: on software GL in CI (see
//! `common::gl_available`). The cuts themselves run on both backends in
//! `strip_switcher_hidden_inputs_test`.

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom::blocks::builtin::strip_switcher::{
    missing_on_this_host, resolve, Backend, Resolved, Settings, StripSwitcherBuilder,
};
use strom::blocks::{BlockBuildContext, BlockBuildResult, BlockBuilder};
use strom_types::PropertyValue as PV;

const GL_ELEMENTS: &[&str] = &[
    "glvideomixerelement",
    "glupload",
    "glcolorconvert",
    "gldownload",
    "glcolorscale",
];

const SELECTORS: [&str; 4] = [
    "t:selector",
    "t:selector_prv",
    "t:strip_sel_0",
    "t:strip_sel_1",
];

fn build(pairs: &[(&str, PV)]) -> (BlockBuildResult, HashMap<String, PV>) {
    let properties: HashMap<String, PV> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    let built = StripSwitcherBuilder
        .build(
            "t",
            &properties,
            &BlockBuildContext::new(vec![], "all".into()),
        )
        .unwrap();
    (built, properties)
}

fn gpu(pairs: &[(&str, PV)]) -> (BlockBuildResult, HashMap<String, PV>) {
    let mut all = vec![("backend", PV::String("gpu".to_string()))];
    all.extend(pairs.iter().cloned());
    build(&all)
}

fn element(r: &BlockBuildResult, id: &str) -> gst::Element {
    r.elements
        .iter()
        .find(|(i, _)| i == id)
        .map(|(_, e)| e.clone())
        .unwrap_or_else(|| panic!("no element {}", id))
}

fn factory(r: &BlockBuildResult, id: &str) -> String {
    element(r, id).factory().unwrap().name().to_string()
}

/// The links as `(from element, from pad, to element, to pad)`.
fn links(r: &BlockBuildResult) -> Vec<(String, String, String, String)> {
    r.internal_links
        .iter()
        .map(|(a, b)| {
            (
                a.element_id.clone(),
                a.pad_name.clone().unwrap_or_default(),
                b.element_id.clone(),
                b.pad_name.clone().unwrap_or_default(),
            )
        })
        .collect()
}

fn linked(r: &BlockBuildResult, from: &str, to: &str) -> bool {
    links(r).iter().any(|l| l.0 == from && l.2 == to)
}

/// Two buses and two strip sets: the strip's mixer is the GL mixer, each tile
/// is fed through `glupload` and `glcolorconvert` into its own mixer pad with the
/// tile's geometry, and the output is downloaded in front of `strip_caps`.
#[test]
#[serial_test::serial(gl)]
fn the_gpu_backend_composes_the_strip_on_gl() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let (r, properties) = gpu(&[
        ("num_inputs", PV::UInt(4)),
        ("strip_inputs", PV::UInt(2)),
        ("strip_sets", PV::UInt(2)),
        ("buses", PV::UInt(2)),
        ("tile_width", PV::UInt(64)),
        ("tile_height", PV::UInt(36)),
    ]);
    let layout = Settings::parse(&properties).layout().unwrap();
    assert_eq!(factory(&r, "t:strip_mixer"), "glvideomixerelement");
    let mixer = element(&r, "t:strip_mixer");
    for (t, tile) in layout.tiles.iter().enumerate() {
        let up = format!("t:strip_up_{}", t);
        let cc = format!("t:strip_cc_{}", t);
        assert_eq!(factory(&r, &up), "glupload");
        assert_eq!(factory(&r, &cc), "glcolorconvert");
        // Tile selector, its queue, then the upload, the conversion, the pad.
        assert!(linked(&r, &format!("t:strip_q_{}", t), &up));
        assert!(linked(&r, &up, &cc));
        let into_mixer: Vec<_> = links(&r)
            .into_iter()
            .filter(|l| l.0 == cc && l.2 == "t:strip_mixer")
            .collect();
        assert_eq!(into_mixer.len(), 1, "tile {}", t);
        let pad = mixer
            .pads()
            .into_iter()
            .find(|p| p.name().as_str() == into_mixer[0].3)
            .unwrap_or_else(|| panic!("no mixer pad {}", into_mixer[0].3));
        assert_eq!(pad.property::<i32>("xpos") as u32, tile.x);
        assert_eq!(pad.property::<i32>("ypos") as u32, tile.y);
        assert_eq!(pad.property::<i32>("width") as u32, tile.width);
        assert_eq!(pad.property::<i32>("height") as u32, tile.height);
    }
    assert_eq!(factory(&r, "t:strip_gldownload"), "gldownload");
    assert!(linked(&r, "t:strip_mixer", "t:strip_gldownload"));
    assert!(linked(&r, "t:strip_gldownload", "t:strip_caps"));
    assert!(
        !linked(&r, "t:strip_mixer", "t:strip_caps"),
        "the strip must be downloaded before strip_caps"
    );
    let caps = element(&r, "t:strip_caps").property::<gst::Caps>("caps");
    let s = caps.structure(0).unwrap();
    assert_eq!(s.get::<i32>("width").unwrap() as u32, layout.width);
    assert_eq!(s.get::<i32>("height").unwrap() as u32, layout.height);
    // No GL memory is asked for: the outputs are in system memory.
    assert!(!caps.to_string().contains("GLMemory"));
}

/// The selectors are `input-selector`s with `sync-streams` off and a queue
/// behind them, the bus selectors are fed from the leaky queue through an
/// upload and a conversion (GL memory, #1601), nothing GL sits between an input
/// and its tee, and the gate (`input_<i>`) is in front of the converter
/// and of every upload, so a hidden input is never uploaded.
#[test]
#[serial_test::serial(gl)]
fn the_gpu_backend_keeps_the_gate_in_system_memory_and_the_cut_on_gl_memory() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let (r, _) = gpu(&[
        ("num_inputs", PV::UInt(4)),
        ("strip_inputs", PV::UInt(2)),
        ("strip_sets", PV::UInt(2)),
        ("buses", PV::UInt(2)),
    ]);
    for id in SELECTORS {
        assert_eq!(factory(&r, id), "input-selector", "{}", id);
        let sync = element(&r, id).property::<bool>("sync-streams");
        assert!(!sync, "{} syncs its streams", id);
    }
    assert!(linked(&r, "t:selector", "t:selector_q"));
    assert!(linked(&r, "t:selector_prv", "t:selector_prv_q"));
    for i in 0..4 {
        let (queue, input, convert) = (
            format!("t:queue_{}", i),
            format!("t:input_{}", i),
            format!("t:videoconvert_{}", i),
        );
        assert!(linked(&r, &queue, &input));
        assert!(linked(&r, &input, &convert));
        // Everything the gate feeds is the converter, and nothing GL is
        // linked to the queue or the gate.
        for l in links(&r) {
            if l.0 == input {
                assert_eq!(l.2, convert, "input_{} feeds {}", i, l.2);
            }
            if l.0 == queue {
                assert_eq!(l.2, input, "queue_{} feeds {}", i, l.2);
            }
        }
    }
    // The tile selectors' sink pads are fed in system memory: no GL element is
    // linked into one. The bus selectors are fed in GL memory since #1601: the
    // leaky queue, an upload and a conversion, in that order.
    for l in links(&r) {
        if l.2.contains("strip_sel") {
            assert!(!l.0.contains("gl"), "{} -> {}", l.0, l.2);
            assert!(!l.0.contains("strip_up"), "{} -> {}", l.0, l.2);
            assert!(!l.0.contains("strip_cc"), "{} -> {}", l.0, l.2);
        }
    }
    for (bus, sel) in [("pgm", "t:selector"), ("prv", "t:selector_prv")] {
        for i in 0..4 {
            let (queue, up, cc) = (
                format!("t:{}_queue_{}", bus, i),
                format!("t:{}_up_{}", bus, i),
                format!("t:{}_cc_{}", bus, i),
            );
            assert!(linked(&r, &queue, &up), "{}", queue);
            assert!(linked(&r, &up, &cc), "{}", up);
            assert!(linked(&r, &cc, sel), "{}", cc);
            assert!(
                !linked(&r, &queue, sel),
                "{} must not feed the selector",
                queue
            );
        }
    }
}

/// One strip set: each input's tee feeds its tile's `glupload` directly.
#[test]
#[serial_test::serial(gl)]
fn the_gpu_backend_feeds_a_one_set_strip_from_each_inputs_converter() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let (r, _) = gpu(&[("num_inputs", PV::UInt(3)), ("strip_inputs", PV::UInt(2))]);
    for i in 0..2 {
        assert!(
            linked(&r, &format!("t:tee_{}", i), &format!("t:strip_up_{}", i)),
            "tile {}",
            i
        );
    }
    // Input 2 is bus-only: no tile, no upload.
    assert!(r.elements.iter().all(|(id, _)| id != "t:strip_up_2"));
    assert_eq!(factory(&r, "t:strip_mixer"), "glvideomixerelement");
}

/// An explicit `cpu` is the CPU block on every platform: a `compositor` and no
/// GL element, whatever the host's GL.
#[test]
fn the_cpu_backend_has_no_gl_element() {
    gst::init().unwrap();
    let (cpu, _) = build(&[("backend", PV::String("cpu".to_string()))]);
    assert_eq!(factory(&cpu, "t:strip_mixer"), "compositor");
    for (id, e) in &cpu.elements {
        let f = e.factory().unwrap().name().to_string();
        assert!(!f.starts_with("gl"), "{} is {}", id, f);
    }
}

/// `auto` is the default (#1567): an unset `backend` builds what the block's own
/// resolver gives on this host, the GPU chain with the GL elements and hardware
/// GL (macOS), the CPU one otherwise (software GL in Linux CI). Serial with the
/// GL tests because the GPU case builds GL elements.
#[test]
#[serial_test::serial(gl)]
fn an_unset_backend_builds_what_auto_resolves_to_on_this_host() {
    gst::init().unwrap();
    let expected = resolve(
        Backend::Auto,
        missing_on_this_host(),
        strom::gpu::has_hardware_gl(),
    );
    let (unset, _) = build(&[]);
    match expected {
        Resolved::Gpu => assert_eq!(factory(&unset, "t:strip_mixer"), "glvideomixerelement"),
        Resolved::Cpu => {
            assert_eq!(factory(&unset, "t:strip_mixer"), "compositor");
            for (id, e) in &unset.elements {
                let f = e.factory().unwrap().name().to_string();
                assert!(!f.starts_with("gl"), "{} is {}", id, f);
            }
        }
    }
}
