//! Strip Switcher with `backend` = `gpu` (#1333): the description of the block
//! the builder makes.
//!
//! The strip is composed by `glvideomixerelement`, each input is uploaded once,
//! in front of its tee (#1625), the strip's output goes through `gldownload`,
//! and the gate, the selectors and their queues are as with `cpu`. The elements
//! are built, so this runs where the GL elements exist: on software GL in CI
//! (see `common::gl_available`). The cuts themselves run on both backends in
//! `strip_switcher_hidden_inputs_test`.
//!
//! CUDA input is not covered: CI has no `cudadownload`.

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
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

/// Two buses and two strip sets: the strip's mixer is the GL mixer, each tile's
/// queue feeds its own mixer pad with the tile's geometry, and the output is
/// downloaded in front of `strip_caps`.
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
        // Tile selector, its queue, then the mixer pad: the frames are
        // already in GL memory.
        let queue = format!("t:strip_q_{}", t);
        let into_mixer: Vec<_> = links(&r)
            .into_iter()
            .filter(|l| l.0 == queue && l.2 == "t:strip_mixer")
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
/// behind them. Each input is gated, then uploaded once in front of its tee,
/// and nothing between `queue_<i>` and the selectors or the strip mixer
/// converts or downloads in system memory (#1625).
#[test]
#[serial_test::serial(gl)]
fn the_gpu_backend_uploads_each_input_once_and_stays_on_the_gpu_to_the_selectors() {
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
        let chain = [
            format!("t:queue_{}", i),
            format!("t:input_{}", i),
            format!("t:upload_{}", i),
            format!("t:glconvert_{}", i),
            format!("t:glcaps_{}", i),
            format!("t:tee_{}", i),
        ];
        for w in chain.windows(2) {
            assert!(linked(&r, &w[0], &w[1]), "{} -> {}", w[0], w[1]);
        }
        for (bus, sel) in [("pgm", "t:selector"), ("prv", "t:selector_prv")] {
            let queue = format!("t:{}_queue_{}", bus, i);
            assert!(linked(&r, &chain[5], &queue), "{}", queue);
            assert!(linked(&r, &queue, sel), "{}", queue);
        }
    }
    // Walk everything from the inputs up to the selectors and the mixer.
    let ends = ["t:selector", "t:selector_prv", "t:strip_mixer"];
    let mut todo: Vec<String> = (0..4).map(|i| format!("t:queue_{}", i)).collect();
    let mut uploads = std::collections::HashSet::new();
    while let Some(id) = todo.pop() {
        if ends.contains(&id.as_str()) {
            continue;
        }
        let f = factory(&r, &id);
        assert!(
            !["videoconvert", "videoscale", "gldownload", "cudadownload"].contains(&f.as_str()),
            "{} is {}",
            id,
            f
        );
        if f == "glupload" {
            uploads.insert(id.clone());
        }
        todo.extend(links(&r).into_iter().filter(|l| l.0 == id).map(|l| l.2));
    }
    assert_eq!(uploads.len(), 4, "{:?}", uploads);
}

/// An input that arrives in GL memory reaches the selector's queue in GL
/// memory: it is not taken through system memory on the way (#1625).
#[test]
#[serial_test::serial(gl)]
fn a_gl_memory_input_stays_in_gl_memory_up_to_the_selector() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let (r, _) = gpu(&[("num_inputs", PV::UInt(1))]);
    let pipeline = gst::Pipeline::new();
    for (_, e) in &r.elements {
        pipeline.add(e).unwrap();
    }
    let pad = |id: &str, name: &str| {
        let e = pipeline.by_name(id).unwrap();
        e.static_pad(name)
            .or_else(|| e.request_pad_simple(name))
            .unwrap_or_else(|| panic!("no pad {}.{}", id, name))
    };
    for (from, to) in &r.internal_links {
        pad(&from.element_id, from.pad_name.as_deref().unwrap())
            .link(&pad(&to.element_id, to.pad_name.as_deref().unwrap()))
            .unwrap_or_else(|e| panic!("{:?} -> {:?}: {:?}", from, to, e));
    }
    let make = |f: &str| gst::ElementFactory::make(f).build().unwrap();
    let src = make("videotestsrc");
    src.set_property("is-live", true);
    let upload = make("glupload");
    let caps = make("capsfilter");
    caps.set_property(
        "caps",
        "video/x-raw(memory:GLMemory),format=RGBA,width=320,height=180,framerate=25/1"
            .parse::<gst::Caps>()
            .unwrap(),
    );
    pipeline.add_many([&src, &upload, &caps]).unwrap();
    gst::Element::link_many([&src, &upload, &caps]).unwrap();
    caps.static_pad("src")
        .unwrap()
        .link(&pad("t:queue_0", "sink"))
        .unwrap();
    for id in ["t:pgm_caps", "t:strip_caps"] {
        let sink = make("fakesink");
        sink.set_property("async", false);
        pipeline.add(&sink).unwrap();
        pad(id, "src")
            .link(&sink.static_pad("sink").unwrap())
            .unwrap();
    }
    pipeline.set_state(gst::State::Playing).unwrap();
    let at_selector = pad("t:selector", "sink_0");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while at_selector.current_caps().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let seen = at_selector.current_caps();
    let into_queue = pad("t:pgm_queue_0", "sink").current_caps();
    let _ = pipeline.set_state(gst::State::Null);
    for caps in [into_queue, seen] {
        let caps = caps.expect("no caps reached the selector");
        assert!(caps.to_string().contains("memory:GLMemory"), "{}", caps);
    }
}

/// Caps with no pixel aspect ratio mean square pixels, and that is what
/// reaches the selector's queue and the strip mixer; a stated ratio is kept.
/// Without the block stating it, the GL converter picks the lowest ratio
/// downstream offers, and the strip and the buses show no picture.
#[test]
#[serial_test::serial(gl)]
fn an_input_without_a_pixel_aspect_ratio_has_square_pixels_on_the_gpu() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let square = gst::Fraction::new(1, 1);
    let wide = gst::Fraction::new(4, 3);
    for (stated, expected) in [(None, square), (Some(wide), wide)] {
        let (r, _) = gpu(&[("num_inputs", PV::UInt(1))]);
        let pipeline = gst::Pipeline::new();
        for (_, e) in &r.elements {
            pipeline.add(e).unwrap();
        }
        let pad = |id: &str, name: &str| {
            let e = pipeline.by_name(id).unwrap();
            e.static_pad(name)
                .or_else(|| e.request_pad_simple(name))
                .unwrap_or_else(|| panic!("no pad {}.{}", id, name))
        };
        for (from, to) in &r.internal_links {
            pad(&from.element_id, from.pad_name.as_deref().unwrap())
                .link(&pad(&to.element_id, to.pad_name.as_deref().unwrap()))
                .unwrap_or_else(|e| panic!("{:?} -> {:?}: {:?}", from, to, e));
        }
        let mut caps = gst::Caps::builder("video/x-raw")
            .field("format", "GRAY8")
            .field("width", 320i32)
            .field("height", 180i32)
            .field("framerate", gst::Fraction::new(25, 1));
        if let Some(par) = stated {
            caps = caps.field("pixel-aspect-ratio", par);
        }
        let src = gst_app::AppSrc::builder()
            .is_live(true)
            .format(gst::Format::Time)
            .do_timestamp(true)
            .caps(&caps.build())
            .build();
        pipeline.add(&src).unwrap();
        src.static_pad("src")
            .unwrap()
            .link(&pad("t:queue_0", "sink"))
            .unwrap();
        for id in ["t:pgm_caps", "t:strip_caps"] {
            let sink = gst::ElementFactory::make("fakesink").build().unwrap();
            sink.set_property("async", false);
            pipeline.add(&sink).unwrap();
            pad(id, "src")
                .link(&sink.static_pad("sink").unwrap())
                .unwrap();
        }
        pipeline.set_state(gst::State::Playing).unwrap();
        src.push_buffer(gst::Buffer::from_slice(vec![0u8; 320 * 180]))
            .unwrap();
        // The bus queue behind the tee, and the strip mixer's tile pad.
        let mixer_pad = links(&r)
            .into_iter()
            .find(|l| l.2 == "t:strip_mixer")
            .map(|l| pad(&l.2, &l.3))
            .expect("a link into the strip mixer");
        let ends = [pad("t:pgm_queue_0", "sink"), mixer_pad];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while ends.iter().any(|p| p.current_caps().is_none())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let seen: Vec<_> = ends.iter().map(|p| p.current_caps()).collect();
        let _ = pipeline.set_state(gst::State::Null);
        for caps in seen {
            let caps = caps.expect("no caps reached the end of the input's chain");
            let par = caps
                .structure(0)
                .unwrap()
                .get::<gst::Fraction>("pixel-aspect-ratio")
                .unwrap_or(square);
            assert_eq!(par, expected, "{}", caps);
        }
    }
}

/// One strip set: each input's tee feeds its tile's mixer pad directly.
#[test]
#[serial_test::serial(gl)]
fn the_gpu_backend_feeds_a_one_set_strip_from_each_inputs_tee() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let (r, _) = gpu(&[("num_inputs", PV::UInt(3)), ("strip_inputs", PV::UInt(2))]);
    for i in 0..2 {
        assert!(
            linked(&r, &format!("t:tee_{}", i), "t:strip_mixer"),
            "tile {}",
            i
        );
    }
    // Input 2 is bus-only: no tile.
    assert!(!linked(&r, "t:tee_2", "t:strip_mixer"));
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
