//! The GPU vision mixer takes 2D textures only (#2100).
//!
//! `glvideomixerelement` accepts `texture-target=external-oes`, what an Intel
//! VA DMABuf input uploads to, and draws it black. With `enable_fx=true` the
//! `glshader` slot behind each video input's `glcolorconvert` takes 2D
//! textures only, so the converter converts. With `enable_fx=false`, and on
//! every DSK input, a capsfilter does that.
//!
//! Software GL makes no external-oes textures. Rectangle textures stand in for
//! them: `gltestsrc ! glcolorconvert` makes those on desktop GL.
//!
//! These build the real block in a flow run by a real `PipelineManager`. They
//! run one at a time with the other GL tests (`serial(gl)`, #1095). Not built
//! on Windows: the Windows CI runner has no OpenGL driver GStreamer can use.

#![cfg(not(target_os = "windows"))]

use crate::common;
use crate::thumbnail_tap_gl_test::gl_api;
use crate::vision_mixer_input_format::{elem, link};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_gl as gst_gl;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom::gst::pipeline::PipelineManager;
use strom_types::{Flow, PropertyValue as PV};

const GL_ELEMENTS: &[&str] = &[
    "glvideomixerelement",
    "glupload",
    "glcolorconvert",
    "gldownload",
    "glshader",
    "gltestsrc",
    "videotestsrc",
];

const NUM_INPUTS: usize = 2;

const SIZE: &str = "width=320,height=240,framerate=30/1";

/// How long a test waits for something that must happen. A cold software-GL
/// runner can take many seconds to the first frame.
const DEADLINE: Duration = Duration::from_secs(30);

/// What feeds one input of the mixer.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// A red picture in system memory.
    System,
    /// GL memory in 2D textures.
    Gl2d,
    /// GL memory in rectangle textures.
    GlRectangle,
}

/// Add a source of kind `source`, its elements named after `name`, into the
/// block input `to`.
fn add_source(flow: &mut Flow, name: &str, source: Source, to: &str) {
    let src = format!("{name}_src");
    let caps = format!("{name}_caps");
    let live = vec![("is-live", PV::Bool(true))];
    let target = match source {
        Source::System => None,
        Source::Gl2d => Some("2D"),
        Source::GlRectangle => Some("rectangle"),
    };
    let caps_string = match target {
        None => {
            let mut red = live;
            red.push(("pattern", PV::String("red".into())));
            flow.elements.push(elem(&src, "videotestsrc", red));
            link(flow, &format!("{src}:src"), &format!("{caps}:sink"));
            format!("video/x-raw,{SIZE}")
        }
        Some(target) => {
            let convert = format!("{name}_convert");
            flow.elements.push(elem(&src, "gltestsrc", live));
            let converter = elem(&convert, "glcolorconvert", vec![]);
            flow.elements.push(converter);
            link(flow, &format!("{src}:src"), &format!("{convert}:sink"));
            link(flow, &format!("{convert}:src"), &format!("{caps}:sink"));
            format!("video/x-raw(memory:GLMemory),format=RGBA,{SIZE},texture-target={target}")
        }
    };
    let caps_property = vec![("caps", PV::String(caps_string))];
    let filter = elem(&caps, "capsfilter", caps_property);
    flow.elements.push(filter);
    link(flow, &format!("{caps}:src"), to);
}

/// A GPU vision mixer with two video inputs, and one DSK input when `dsk` is
/// given. PGM is downloaded into the appsink `pgmsink`.
fn build_flow(
    block_id: &str,
    enable_fx: bool,
    inputs: [Source; NUM_INPUTS],
    dsk: Option<Source>,
) -> Flow {
    let mut flow = Flow::new(format!("vm_texture_target_{block_id}"));
    let properties: HashMap<String, PV> = [
        ("compositor_preference", PV::String("gpu".into())),
        ("enable_fx", PV::Bool(enable_fx)),
        ("num_inputs", PV::UInt(NUM_INPUTS as u64)),
        ("num_dsk_inputs", PV::UInt(u64::from(dsk.is_some()))),
        ("pgm_resolution", PV::String("320x240".into())),
        ("multiview_resolution", PV::String("640x360".into())),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let computed_external_pads = strom::blocks::builtin::get_builder("builtin.vision_mixer")
        .and_then(|builder| builder.get_external_pads(&properties));
    flow.blocks.push(strom_types::BlockInstance {
        id: block_id.to_string(),
        block_definition_id: "builtin.vision_mixer".to_string(),
        name: None,
        properties,
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    });
    for (i, source) in inputs.into_iter().enumerate() {
        let to = format!("{block_id}:video_in_{i}");
        add_source(&mut flow, &format!("in{i}"), source, &to);
    }
    if let Some(source) = dsk {
        let to = format!("{block_id}:dsk_in_0");
        add_source(&mut flow, "dsk0", source, &to);
    }
    flow.elements.push(elem(
        "pgmsink",
        "appsink",
        vec![
            ("sync", PV::Bool(false)),
            ("max-buffers", PV::UInt(1)),
            ("drop", PV::Bool(true)),
        ],
    ));
    common::download::link_through_download(
        &mut flow,
        "pgm",
        &format!("{block_id}:pgm_out"),
        "pgmsink:sink",
    );
    let fakesink = elem("mvsink", "fakesink", vec![("sync", PV::Bool(false))]);
    flow.elements.push(fakesink);
    link(
        &mut flow,
        &format!("{block_id}:multiview_out"),
        "mvsink:sink",
    );
    flow
}

/// The built flow. Stopped when dropped, also on a failed assertion.
struct Mixer {
    manager: PipelineManager,
    block_id: &'static str,
}

impl Mixer {
    fn build(block_id: &'static str, flow: &Flow) -> Self {
        // GL was proven to render: fail, do not skip.
        let manager = common::manager::build(flow).expect("GPU vision mixer pipeline builds");
        Mixer { manager, block_id }
    }

    fn start(&mut self) {
        self.manager
            .start()
            .expect("GPU vision mixer pipeline starts");
    }

    /// A pad of an element of the mixer block.
    fn pad(&self, element: &str, pad: &str) -> gst::Pad {
        let name = format!("{}:{element}", self.block_id);
        self.manager
            .pipeline()
            .by_name(&name)
            .unwrap_or_else(|| panic!("no element {name}"))
            .static_pad(pad)
            .unwrap_or_else(|| panic!("no pad {pad} on {name}"))
    }

    fn wait_for_caps(&self, element: &str, pad: &str) -> gst::Caps {
        let watched = self.pad(element, pad);
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(caps) = watched.current_caps() {
                return caps;
            }
            assert!(
                Instant::now() < deadline,
                "{element}:{pad} never negotiated, pipeline is {:?}",
                self.manager.pipeline().current_state()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Assert that what is behind `element` accepts its caps in 2D and
    /// refuses them as external-oes.
    fn assert_refuses_external_oes(&self, element: &str) {
        let negotiated = self.wait_for_caps(element, "src");
        let converter_src = self.pad(element, "src");
        let accepts = |target: &str| {
            let mut caps = negotiated.clone();
            caps.make_mut()
                .structure_mut(0)
                .expect("negotiated caps have a structure")
                .set("texture-target", target);
            let mut query = gst::query::AcceptCaps::new(&caps);
            converter_src.peer_query(&mut query) && query.result()
        };
        // Control: the same caps in 2D are taken, so a refusal is about the
        // target.
        assert!(
            accepts("2D"),
            "2D refused behind {}:{element}: {negotiated}",
            self.block_id
        );
        assert!(
            !accepts("external-oes"),
            "external-oes accepted behind {}:{element}: {negotiated}",
            self.block_id
        );
    }

    fn texture_target(&self, element: &str, pad: &str) -> String {
        let caps = self.wait_for_caps(element, pad);
        caps.structure(0)
            .and_then(|s| s.get::<String>("texture-target").ok())
            .unwrap_or_else(|| panic!("no texture-target on {element}:{pad}: {caps}"))
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        let _ = self.manager.stop();
    }
}

/// Whether the GL context has rectangle textures. Desktop GL does, GLES none.
fn has_rectangle_textures() -> bool {
    let api = gl_api();
    let desktop = api.intersects(gst_gl::GLAPI::OPENGL | gst_gl::GLAPI::OPENGL3);
    if !desktop {
        common::skip_notice(&format!(
            "SKIP: the GL context is {api:?}, which has no rectangle textures"
        ));
    }
    desktop
}

/// With `enable_fx=false` nothing behind a video input's `glcolorconvert`
/// takes external-oes textures.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn video_input_refuses_external_oes_without_fx() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let block_id = "vm2d_accept";
    let flow = build_flow(block_id, false, [Source::Gl2d, Source::Gl2d], None);
    let mut mixer = Mixer::build(block_id, &flow);
    mixer.start();

    mixer.assert_refuses_external_oes("glcolorconvert_0");
}

/// Nothing behind a DSK input's `glcolorconvert` takes external-oes textures,
/// with the FX slots off and on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn dsk_input_refuses_external_oes_with_and_without_fx() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    for (block_id, enable_fx) in [("vm2d_dsk_accept", false), ("vm2d_dsk_accept_fx", true)] {
        let inputs = [Source::Gl2d, Source::Gl2d];
        let flow = build_flow(block_id, enable_fx, inputs, Some(Source::Gl2d));
        let mut mixer = Mixer::build(block_id, &flow);
        mixer.start();

        mixer.assert_refuses_external_oes("glcolorconvert_dsk_0");
    }
}

/// A GL input that is not 2D reaches both compositors as 2D when
/// `enable_fx=false`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn rectangle_video_input_reaches_the_mixer_as_2d_without_fx() {
    if !common::gl_available(GL_ELEMENTS) || !has_rectangle_textures() {
        return;
    }
    let block_id = "vm2d_video";
    let inputs = [Source::GlRectangle, Source::Gl2d];
    let flow = build_flow(block_id, false, inputs, None);
    let mut mixer = Mixer::build(block_id, &flow);
    mixer.start();

    assert_eq!(
        mixer.texture_target("glcolorconvert_0", "sink"),
        "rectangle",
        "the input is not the rectangle texture this test needs"
    );
    assert_eq!(mixer.texture_target("mixer", "sink_0"), "2D");
    assert_eq!(mixer.texture_target("mv_comp", "sink_0"), "2D");
}

/// The same for a DSK input, with the FX slots on and off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn rectangle_dsk_input_reaches_the_mixer_as_2d() {
    if !common::gl_available(GL_ELEMENTS) || !has_rectangle_textures() {
        return;
    }
    for (block_id, enable_fx) in [("vm2d_dsk", false), ("vm2d_dsk_fx", true)] {
        let inputs = [Source::Gl2d, Source::Gl2d];
        let flow = build_flow(block_id, enable_fx, inputs, Some(Source::GlRectangle));
        let mut mixer = Mixer::build(block_id, &flow);
        mixer.start();

        assert_eq!(
            mixer.texture_target("glcolorconvert_dsk_0", "sink"),
            "rectangle",
            "enable_fx={enable_fx}: the DSK input is not a rectangle texture"
        );
        // The DSK pads follow the video inputs on the program mixer.
        let dsk_pad = format!("sink_{NUM_INPUTS}");
        assert_eq!(
            mixer.texture_target("mixer", &dsk_pad),
            "2D",
            "enable_fx={enable_fx}"
        );
    }
}

/// A 2D input costs no conversion with `enable_fx=false`: `glcolorconvert`
/// hands every input buffer on. Passes without the capsfilter too: it guards
/// the cost of the fix, not the bug.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_2d_input_passes_through_the_converter_without_fx() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let block_id = "vm2d_passthrough";
    let flow = build_flow(block_id, false, [Source::Gl2d, Source::Gl2d], None);
    let mut mixer = Mixer::build(block_id, &flow);

    // Test-only probes: a passthrough converter pushes the buffer it was given.
    let last_in = Arc::new(AtomicUsize::new(0));
    let passed = Arc::new(AtomicU64::new(0));
    let converted = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&last_in);
    mixer
        .pad("glcolorconvert_0", "sink")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                seen.store(buffer.as_ptr() as usize, Ordering::SeqCst);
            }
            gst::PadProbeReturn::Ok
        });
    let (same, new) = (Arc::clone(&passed), Arc::clone(&converted));
    mixer
        .pad("glcolorconvert_0", "src")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                if buffer.as_ptr() as usize == last_in.load(Ordering::SeqCst) {
                    same.fetch_add(1, Ordering::SeqCst);
                } else {
                    new.fetch_add(1, Ordering::SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        });
    mixer.start();

    assert_eq!(mixer.texture_target("glcolorconvert_0", "sink"), "2D");
    let deadline = Instant::now() + DEADLINE;
    while passed.load(Ordering::SeqCst) + converted.load(Ordering::SeqCst) < 10 {
        assert!(
            Instant::now() < deadline,
            "fewer than 10 buffers left glcolorconvert_0"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        converted.load(Ordering::SeqCst),
        0,
        "glcolorconvert_0 converted a 2D input"
    );
}

/// Whether nearly every pixel of `sample` is red.
fn is_red(sample: &gst::Sample) -> bool {
    let caps = sample.caps().expect("PGM caps");
    let format = caps
        .structure(0)
        .and_then(|s| s.get::<&str>("format").ok())
        .expect("PGM format");
    assert_eq!(format, "RGBA", "unexpected PGM format");
    let map = sample
        .buffer()
        .expect("PGM buffer")
        .map_readable()
        .expect("readable PGM");
    let pixels = map.as_chunks::<4>().0;
    let red = pixels
        .iter()
        .filter(|px| px[0] > 200 && px[1] < 80 && px[2] < 80)
        .count();
    red * 10 > pixels.len() * 9
}

/// The program still shows its input with `enable_fx=false`. A demonstration
/// that the capsfilter breaks nothing: it passes without it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn the_program_shows_its_input_without_fx() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let block_id = "vm2d_picture";
    let flow = build_flow(block_id, false, [Source::System, Source::System], None);
    let mut mixer = Mixer::build(block_id, &flow);
    mixer.start();

    let appsink = mixer
        .manager
        .pipeline()
        .by_name("pgmsink")
        .expect("appsink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink type");
    // The program may start with a few black frames (#1805).
    let deadline = Instant::now() + DEADLINE;
    loop {
        let sample = appsink.try_pull_sample(gst::ClockTime::from_mseconds(500));
        if sample.is_some_and(|sample| is_red(&sample)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "PGM never showed the red input 0"
        );
    }
}
