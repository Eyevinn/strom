//! Blending of pictures in GL, for frames the player keeps in GL or CUDA
//! memory: `glvideomixerelement` puts the incoming picture over the outgoing
//! one (its share is the pad's alpha, a wipe's edge a shader's), and a
//! `glshader` behind it takes the result towards a colour. The output is in
//! the memory the input was in. CUDA frames enter GL through `cudadownload`
//! and leave it through `cudaupload`, both CUDA-GL interop.
//!
//! One pipeline for the length of an export or a playing player, fed one pair
//! of pictures at a time and drained of one picture for each.

use super::decode::{FrameMemory, PipelineThreads};
use super::video_transition::{Blend, Composite};
use crate::gst::{shaders, thread_priority};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom_types::replay::ReplayWipeDirection;

/// How long one blended picture may take.
const TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(20);
/// The blend pipeline's own frame period; the player restamps the pictures.
const PERIOD_NS: u64 = 40_000_000;

pub struct GlBlender {
    pipeline: gst::Pipeline,
    sources: [gst_app::AppSrc; 2],
    incoming_pad: gst::Pad,
    wipe: gst::Element,
    tint: gst::Element,
    sink: gst_app::AppSink,
    caps: gst::Caps,
    frames: u64,
}

impl GlBlender {
    /// A blender for pictures in `caps`, in `memory`. `flow_element` is one
    /// of the flow's, whose GL context the pipeline shares. Its streaming
    /// threads are `threads`.
    pub fn new(
        caps: &gst::Caps,
        memory: FrameMemory,
        flow_element: Option<&gst::Element>,
        threads: &PipelineThreads,
    ) -> Result<Self, String> {
        const GL: &str = "video/x-raw(memory:GLMemory)";
        let (upload, download) = match memory {
            FrameMemory::System => ("glupload", "gldownload ! video/x-raw,format=NV12"),
            FrameMemory::Gl => ("glupload", "identity"),
            FrameMemory::Cuda => (
                "cudadownload ! video/x-raw(memory:GLMemory)",
                "cudaupload ! video/x-raw(memory:CUDAMemory),format=NV12",
            ),
        };
        // The output keeps the input's colorimetry.
        let colorimetry = caps
            .structure(0)
            .and_then(|s| s.get::<&str>("colorimetry").ok())
            .map(|c| format!(",colorimetry=(string){c}"))
            .unwrap_or_default();
        let launch = format!(
            "appsrc name=a format=time ! {upload} ! glcolorconvert ! {GL},format=RGBA ! mix.sink_0 \
             appsrc name=b format=time ! {upload} ! glcolorconvert ! {GL},format=RGBA ! \
             glshader name=wipe ! mix.sink_1 \
             glvideomixerelement name=mix ! {GL},format=RGBA ! glshader name=tint ! \
             glcolorconvert ! {GL},format=NV12{colorimetry} ! {download} ! appsink name=out sync=false"
        );
        let pipeline = gst::parse::launch(&launch)
            .map_err(|e| format!("GL blend: {e}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| "GL blend: not a pipeline".to_string())?;
        let element = |name: &str| {
            pipeline
                .by_name(name)
                .ok_or_else(|| format!("GL blend: no element {name}"))
        };
        let source = |name: &str| {
            element(name)?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| "GL blend: not an appsrc".to_string())
        };
        let sources = [source("a")?, source("b")?];
        let mut caps_in = caps.clone();
        caps_in
            .make_mut()
            .set("framerate", gst::Fraction::new(25, 1));
        for s in &sources {
            s.set_caps(Some(&caps_in));
        }
        let wipe = element("wipe")?;
        let tint = element("tint")?;
        wipe.set_property("fragment", shaders::replay_wipe_fragment());
        wipe.set_property("uniforms", shaders::replay_wipe_uniforms(1.0, false));
        tint.set_property("fragment", shaders::replay_tint_fragment());
        tint.set_property("uniforms", shaders::replay_tint_uniforms(&[None, None]));
        shaders::attach_create_shader_handler(&wipe);
        shaders::attach_create_shader_handler(&tint);
        let incoming_pad = element("mix")?
            .static_pad("sink_1")
            .ok_or("GL blend: no mixer pad")?;
        let sink = element("out")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| "GL blend: not an appsink".to_string())?;
        if let Some(anchor) = flow_element {
            crate::gst::context_forward::install(&pipeline, anchor);
        }
        match threads {
            PipelineThreads::Outside => thread_priority::reset_streaming_threads(&pipeline),
            PipelineThreads::Block { config, block_id } => {
                config.install_on_internal_pipeline(&pipeline, block_id)
            }
        }
        let blender = Self {
            pipeline,
            sources,
            incoming_pad,
            wipe,
            tint,
            sink,
            caps: caps.clone(),
            frames: 0,
        };
        blender
            .pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| format!("GL blend: {e}"))?;
        Ok(blender)
    }

    /// Whether this blender takes pictures in `caps`.
    pub fn takes(&self, caps: &gst::Caps) -> bool {
        &self.caps == caps
    }

    /// The picture `op` makes of `first` and `second`.
    pub fn blend(
        &mut self,
        first: &gst::Buffer,
        second: &gst::Buffer,
        op: &Composite,
    ) -> Result<gst::Buffer, String> {
        let (alpha, edge, from_right) = match op.blend {
            None => (0.0, 1.0, false),
            Some(Blend::Mix(t)) => (t as f64, 1.0, false),
            Some(Blend::Wipe(t, d)) => (1.0, t, d == ReplayWipeDirection::RightToLeft),
        };
        self.incoming_pad.set_property("alpha", alpha);
        let uniforms = shaders::replay_wipe_uniforms(edge, from_right);
        self.wipe.set_property("uniforms", uniforms);
        let uniforms = shaders::replay_tint_uniforms(&op.tints);
        self.tint.set_property("uniforms", uniforms);
        for (source, picture) in self.sources.iter().zip([first, second]) {
            let mut b = picture.copy();
            let b_mut = b.make_mut();
            b_mut.set_pts(gst::ClockTime::from_nseconds(self.frames * PERIOD_NS));
            b_mut.set_dts(gst::ClockTime::NONE);
            b_mut.set_duration(gst::ClockTime::from_nseconds(PERIOD_NS));
            source
                .push_buffer(b)
                .map_err(|e| format!("GL blend: push: {e:?}{}", self.error()))?;
        }
        self.frames += 1;
        let sample = self
            .sink
            .try_pull_sample(TIMEOUT)
            .ok_or_else(|| format!("GL blend: no picture{}", self.error()))?;
        sample
            .buffer_owned()
            .ok_or_else(|| "GL blend: an empty sample".to_string())
    }

    /// The pipeline's error, if it posted one, to end a message with.
    fn error(&self) -> String {
        self.pipeline
            .bus()
            .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
            .map(|m| match m.view() {
                gst::MessageView::Error(e) => format!(": {}", e.error()),
                _ => String::new(),
            })
            .unwrap_or_default()
    }
}

impl Drop for GlBlender {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::video_blend;
    use gstreamer_video as gst_video;

    /// Whether the GL elements are here and a context can be made.
    fn gl_works() -> bool {
        let Ok(pipeline) = gst::parse::launch(
            "gltestsrc num-buffers=1 ! glvideomixerelement ! glshader ! gldownload ! fakesink",
        ) else {
            return false;
        };
        let Some(bus) = pipeline.bus() else {
            return false;
        };
        let played = pipeline.set_state(gst::State::Playing).is_ok();
        let message = bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        let _ = pipeline.set_state(gst::State::Null);
        played && message.is_some_and(|m| m.type_() == gst::MessageType::Eos)
    }

    /// The GL blend gives the CPU blend's picture, luma and chroma, within
    /// rounding, for a mix, both wipes and the tints. Through system memory: the GL and CUDA
    /// inputs of an export need a decoder CI does not have.
    #[test]
    #[serial_test::serial(gl)]
    fn gl_blends_as_the_cpu_does() {
        if cfg!(target_os = "linux")
            && std::env::var_os("DISPLAY").is_none()
            && std::env::var_os("GST_GL_WINDOW").is_none()
        {
            std::env::set_var("GST_GL_PLATFORM", "egl");
            std::env::set_var("GST_GL_WINDOW", "surfaceless");
        }
        gst::init().unwrap();
        if !gl_works() {
            assert!(std::env::var_os("STROM_REQUIRE_GL").is_none(), "no GL here");
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "SKIP: GL environment unavailable");
            return;
        }
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, 64, 32)
            .fps(gst::Fraction::new(25, 1))
            .build()
            .unwrap();
        let caps = info.to_caps().unwrap();
        // Colours inside the RGB gamut, which GL blends in.
        let flat = |y: u8, u: u8, v: u8| {
            let mut data = vec![y; info.size()];
            data[64 * 32..].as_chunks_mut::<2>().0.fill([u, v]);
            gst::Buffer::from_mut_slice(data)
        };
        let (a, b) = (flat(60, 110, 170), flat(180, 150, 100));
        let threads = PipelineThreads::Outside;
        let gl = GlBlender::new(&caps, FrameMemory::System, None, &threads);
        let mut gl = gl.unwrap();
        let wipe = |d| Composite {
            blend: Some(Blend::Wipe(0.25, d)),
            ..Default::default()
        };
        let ops = [
            Composite {
                blend: Some(Blend::Mix(0.25)),
                ..Default::default()
            },
            wipe(ReplayWipeDirection::LeftToRight),
            wipe(ReplayWipeDirection::RightToLeft),
            Composite {
                tints: [Some(([255, 255, 255], 0.5)), Some(([0, 0, 0], 0.5))],
                ..Default::default()
            },
            Composite {
                tints: [Some(([0, 255, 0], 0.75)), None],
                ..Default::default()
            },
            Composite::default(),
        ];
        for op in ops {
            let got = gl.blend(&a, &b, &op).unwrap();
            let want = video_blend::blend(&a, &b, &info, &op).unwrap();
            let (got, want) = (got.map_readable().unwrap(), want.map_readable().unwrap());
            for x in [2usize, 32, 61] {
                // Luma on row 16, then U and V of the pair there.
                let pair = 64 * 32 + 8 * 64 + (x & !1);
                for (plane, at) in [("Y", 16 * 64 + x), ("U", pair), ("V", pair + 1)] {
                    assert!(
                        got[at].abs_diff(want[at]) <= 4,
                        "{op:?} {plane} at column {x}: GL {}, CPU {}",
                        got[at],
                        want[at]
                    );
                }
            }
        }
    }
}
