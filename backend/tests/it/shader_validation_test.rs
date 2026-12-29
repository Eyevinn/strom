//! Compile-validation for every fragment the shader FX library can produce.
//!
//! A fragment that fails to compile posts a GST element error and kills the
//! production pipeline — this test is the gate that keeps that from ever
//! happening. Each fragment runs through a real GL pipeline
//! (`gltestsrc ! glshader ! fakesink`), which works on software GL
//! (llvmpipe) so it runs in CI and on dev boxes without a GPU.
//!
//! The whole test skips when the environment cannot create a GL context at
//! all (probed without a `glshader`, see `common::gl_available`), unless
//! `STROM_REQUIRE_GL` is set.

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// The tests running in this process, for a failure line (#2080): the names of
/// the threads that called `init_static_plugins` and have not ended.
fn running_tests() -> String {
    // The list is locked only while a thread joins or leaves it.
    for _ in 0..100 {
        if let Some(names) = common::abort_trace::running_names() {
            return format!("tests running: {}", names.join(", "));
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    "tests running: unknown, the list is locked".to_string()
}

/// The failure line of an error from the bus. A GL context that fails to
/// activate has not been explained yet (#2080), so the line says which error it
/// is and what ran beside it.
fn failure_line(error: &gst::glib::Error, debug: &str) -> String {
    format!(
        "{error} ({debug}) [domain {}, code {}; {}]",
        error.domain().as_str(),
        error.code(),
        running_tests()
    )
}

/// Run a launch line until EOS. With `fragment`, the `glshader` element named
/// `fx` is set up exactly like production (`make_glshader`): fragment property
/// plus `attach_create_shader_handler`. The handler degrades a failed compile
/// to passthrough and posts a WARNING on the bus — the test treats that
/// warning as a failure, so broken fragments cannot hide behind the fallback.
fn run_gl_pipeline(launch: &str, fragment: Option<&str>) -> Result<(), String> {
    let pipeline = gst::parse::launch(launch)
        .map_err(|e| format!("parse: {}", e))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;

    if let Some(fragment) = fragment {
        let fx = pipeline
            .by_name("fx")
            .ok_or_else(|| "glshader element not found".to_string())?;
        fx.set_property("fragment", fragment);
        strom::gst::shaders::attach_create_shader_handler(&fx);
    }

    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| format!("set_state: {} [{}]", e, running_tests()))?;

    let bus = pipeline.bus().expect("pipeline has a bus");
    // 20 s budget: software GL context creation can be slow on loaded CI.
    let timeout = gst::ClockTime::from_seconds(20);
    let result = loop {
        match bus.timed_pop_filtered(
            timeout,
            &[
                gst::MessageType::Eos,
                gst::MessageType::Error,
                gst::MessageType::Warning,
            ],
        ) {
            None => break Err(format!("timeout waiting for EOS [{}]", running_tests())),
            Some(msg) => match msg.view() {
                gst::MessageView::Eos(_) => break Ok(()),
                gst::MessageView::Error(e) => {
                    break Err(failure_line(&e.error(), &e.debug().unwrap_or_default()))
                }
                gst::MessageView::Warning(w) => {
                    let text = w.error().to_string();
                    if text.contains("shader compile failed") {
                        break Err(format!(
                            "compile fell back to passthrough: {} ({})",
                            text,
                            w.debug().unwrap_or_default()
                        ));
                    }
                    // Unrelated warning — keep waiting.
                }
                _ => unreachable!("filtered"),
            },
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// Run one fragment through a short GL pipeline with the production shader
/// setup. Returns `Err(message)` on compile failure or pipeline error.
fn run_fragment(fragment: &str) -> Result<(), String> {
    run_gl_pipeline(
        "gltestsrc num-buffers=3 ! video/x-raw(memory:GLMemory),format=RGBA,width=64,height=64,framerate=30/1 ! glshader name=fx ! fakesink sync=false",
        Some(fragment),
    )
}

/// The GL elements this test needs. Every CI job installs them, so a missing
/// one is a broken install and must not skip silently.
const GL_ELEMENTS: &[&str] = &["glshader", "gltestsrc"];

#[test]
#[serial_test::serial(gl)]
fn all_shader_fragments_compile() {
    // Skips only when no GL context can be created at all (the probe has no
    // `glshader`), never on a shader compile failure.
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }

    let mut failures = Vec::new();
    for (name, fragment) in strom::gst::shaders::all_fragments() {
        match run_fragment(&fragment) {
            Ok(()) => eprintln!("shader '{}' OK", name),
            Err(e) => {
                eprintln!("shader '{}' FAILED: {}", name, e);
                failures.push((name, e));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "{} shader(s) failed to compile/run: {:?}\n{}",
        failures.len(),
        failures.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        failures
            .iter()
            .map(|(n, e)| format!("{n}: {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// The failure line says which error it was and which tests were running. No GL
/// context: the error is built here.
#[test]
fn gl_failure_line_names_the_error_and_the_running_tests() {
    common::init_static_plugins();
    let error = gst::glib::Error::new(
        gst::ResourceError::NotFound,
        "Failed to activate the GL Context",
    );

    let line = failure_line(&error, "debug text");

    for part in [
        "Failed to activate the GL Context (debug text)",
        "domain gst-resource-error-quark, code 3;",
        "shader_validation_test::gl_failure_line_names_the_error_and_the_running_tests",
    ] {
        assert!(line.contains(part), "no {part:?} in: {line}");
    }
}

/// Runtime fragment swaps must actually change the rendered output.
///
/// `glshader` ignores `fragment` property writes once a shader exists; the
/// swap only works through the `create-shader` signal answered by
/// `attach_create_shader_handler`. This test renders black through an
/// identity shader, swaps to a solid-red fragment at runtime, and asserts
/// the output pixels turn red — the regression test for the silent-no-op
/// swap bug found in production.
#[test]
#[serial_test::serial(gl)]
fn runtime_fragment_swap_takes_effect() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }

    let pipeline = gst::parse::launch(
        "gltestsrc pattern=black ! video/x-raw(memory:GLMemory),format=RGBA,width=32,height=32,framerate=30/1 \
         ! glshader name=fx ! gldownload ! video/x-raw,format=RGBA ! appsink name=out sync=false max-buffers=2 drop=true",
    )
    .expect("parse")
    .downcast::<gst::Pipeline>()
    .expect("pipeline");

    let fx = pipeline.by_name("fx").expect("fx element");
    fx.set_property("fragment", strom::gst::shaders::identity_fragment());
    strom::gst::shaders::attach_create_shader_handler(&fx);

    let appsink = pipeline
        .by_name("out")
        .expect("appsink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink type");

    pipeline.set_state(gst::State::Playing).expect("playing");

    let first_pixel = |sample: &gst::Sample| -> (u8, u8, u8) {
        let buffer = sample.buffer().expect("buffer");
        let map = buffer.map_readable().expect("map");
        (map[0], map[1], map[2])
    };

    // Identity on black source: first pixel must be black.
    let sample = appsink
        .pull_sample()
        .expect("sample before swap (GL pipeline did not produce frames)");
    let (r, g, b) = first_pixel(&sample);
    assert!(
        r < 16 && g < 16 && b < 16,
        "expected black, got {:?}",
        (r, g, b)
    );

    // Swap to a solid-red fragment at runtime.
    let red = "\
#ifdef GL_ES\n\
precision highp float;\n\
#endif\n\
varying vec2 v_texcoord;\n\
uniform sampler2D tex;\n\
void main() { gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0); }\n";
    fx.set_property("fragment", red);
    fx.set_property("update-shader", true);

    // The swap lands on the next rendered frame; allow a few frames of slack.
    let mut swapped = false;
    for _ in 0..30 {
        let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_seconds(5)) else {
            break;
        };
        let (r, g, b) = first_pixel(&sample);
        if r > 200 && g < 16 && b < 16 {
            swapped = true;
            break;
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    assert!(
        swapped,
        "runtime fragment swap never took effect — create-shader handler broken"
    );
}
