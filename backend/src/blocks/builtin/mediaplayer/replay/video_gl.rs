//! Blending of pictures in GL, for frames the player keeps in GL or CUDA
//! memory: `glvideomixerelement` puts the incoming picture over the outgoing
//! one (its share is the pad's alpha, a wipe's edge a shader's), and a
//! `glshader` behind it takes the result towards a colour. The output is in
//! the memory the input was in. CUDA frames enter GL through `cudadownload !
//! glupload` and leave it through `cudaupload`.
//!
//! One pipeline for the length of an export or a playing player, fed one pair
//! of pictures at a time and drained of one picture for each.
//!
//! [`GlFitter`] is a second such pipeline, fed one picture at a time: it fits
//! a picture of another size into the blend's, before the blend.

use super::decode::{FrameMemory, PipelineThreads};
use super::video_blend;
use super::video_transition::{Blend, Composite};
use crate::gst::gl_context_threads::GlWatch;
use crate::gst::{shaders, thread_priority};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use strom_types::replay::ReplayWipeDirection;

/// How long one blended picture may take.
const TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(20);
/// The blend pipeline's own frame period; the player restamps the pictures.
const PERIOD_NS: u64 = 40_000_000;
const GL: &str = "video/x-raw(memory:GLMemory)";

type Entries = Arc<Mutex<Vec<(u64, String)>>>;

/// The blenders and fitters alive that were listed here, each with its caps,
/// for a player's log (#1939).
#[derive(Clone, Default)]
pub struct GlList(Entries);

/// One entry of a [`GlList`], until dropped.
struct Listed(Entries, u64);

impl GlList {
    fn add(&self, line: String) -> Listed {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.0.lock().unwrap_or_else(|p| p.into_inner());
        entries.push((id, line));
        Listed(Arc::clone(&self.0), id)
    }

    /// A line for each one alive.
    pub fn lines(&self) -> Vec<String> {
        let entries = self.0.lock().unwrap_or_else(|p| p.into_inner());
        entries.iter().map(|(_, line)| line.clone()).collect()
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        let mut entries = self.0.lock().unwrap_or_else(|p| p.into_inner());
        entries.retain(|(id, _)| *id != self.1);
    }
}

/// The launch elements that take pictures in `memory` into GL, and back.
fn transfer(memory: FrameMemory) -> (&'static str, &'static str) {
    match memory {
        FrameMemory::System => ("glupload", "gldownload ! video/x-raw,format=NV12"),
        FrameMemory::Gl => ("glupload", "identity"),
        // What `cudadownload` puts out need not be GL memory, whatever the
        // caps say, and a GL filter takes nothing else (#1846). `glupload`
        // goes between, as on a flow's GL inputs (`gst::gl_input_front`).
        FrameMemory::Cuda => (
            "cudadownload ! glupload",
            "cudaupload ! video/x-raw(memory:CUDAMemory),format=NV12",
        ),
    }
}

/// The caps field that gives an output the colorimetry of `caps`.
fn colorimetry_field(caps: &gst::Caps) -> String {
    caps.structure(0)
        .and_then(|s| s.get::<&str>("colorimetry").ok())
        .map(|c| format!(",colorimetry=(string){c}"))
        .unwrap_or_default()
}

/// The blend pipeline for pictures in `memory`. `colorimetry` is the output's,
/// from [`colorimetry_field`].
fn blend_launch(memory: FrameMemory, colorimetry: &str) -> String {
    let (upload, download) = transfer(memory);
    format!(
        "appsrc name=a format=time ! {upload} ! glcolorconvert name=convert_a ! \
         {GL},format=RGBA ! mix.sink_0 \
         appsrc name=b format=time ! {upload} ! glcolorconvert name=convert_b ! \
         {GL},format=RGBA ! \
         glshader name=wipe ! mix.sink_1 \
         glvideomixerelement name=mix ! {GL},format=RGBA ! glshader name=tint ! \
         glcolorconvert name=convert_out ! {GL},format=NV12{colorimetry} ! {download} ! \
         appsink name=out sync=false"
    )
}

/// The fit pipeline for pictures in `memory`, into `width` x `height`.
/// `colorimetry` is as for [`blend_launch`].
fn fit_launch(memory: FrameMemory, colorimetry: &str, width: u32, height: u32) -> String {
    let (upload, download) = transfer(memory);
    // Square pixels inside: the fitted area already counts the pixel aspect
    // ratios, and the mixer would apply them again.
    format!(
        "appsrc name=a format=time ! {upload} ! glcolorconvert name=convert_in ! \
         {GL},format=RGBA ! mix.sink_0 \
         glvideomixerelement name=mix background=black ! \
         {GL},format=RGBA,width={width},height={height},pixel-aspect-ratio=1/1 ! \
         glcolorconvert name=convert_out ! {GL},format=NV12{colorimetry} ! {download} ! \
         appsink name=out sync=false"
    )
}

fn parse(launch: &str) -> Result<gst::Pipeline, String> {
    gst::parse::launch(launch)
        .map_err(|e| format!("GL blend: {e}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "GL blend: not a pipeline".to_string())
}

fn element(pipeline: &gst::Pipeline, name: &str) -> Result<gst::Element, String> {
    pipeline
        .by_name(name)
        .ok_or_else(|| format!("GL blend: no element {name}"))
}

fn source(pipeline: &gst::Pipeline, name: &str) -> Result<gst_app::AppSrc, String> {
    element(pipeline, name)?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| "GL blend: not an appsrc".to_string())
}

fn sink(pipeline: &gst::Pipeline) -> Result<gst_app::AppSink, String> {
    element(pipeline, "out")?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| "GL blend: not an appsink".to_string())
}

/// Share the GL context of `flow_element` with `pipeline`, give its
/// streaming threads what `threads` says, and watch its GL context threads.
fn attach(
    pipeline: &gst::Pipeline,
    flow_element: Option<&gst::Element>,
    threads: &PipelineThreads,
) -> Option<GlWatch> {
    if let Some(anchor) = flow_element {
        crate::gst::context_forward::install(pipeline, anchor);
    }
    match threads {
        PipelineThreads::Outside => {
            thread_priority::reset_streaming_threads(pipeline);
            None
        }
        PipelineThreads::Block { config, block_id } => {
            config.install_on_internal_pipeline(pipeline, block_id);
            config.watch_gl_threads(pipeline, block_id)
        }
    }
}

/// Push `picture` as frame number `frame` of the pipeline's own.
fn push(
    pipeline: &gst::Pipeline,
    source: &gst_app::AppSrc,
    picture: &gst::Buffer,
    frame: u64,
) -> Result<(), String> {
    let mut b = picture.copy();
    let b_mut = b.make_mut();
    b_mut.set_pts(gst::ClockTime::from_nseconds(frame * PERIOD_NS));
    b_mut.set_dts(gst::ClockTime::NONE);
    b_mut.set_duration(gst::ClockTime::from_nseconds(PERIOD_NS));
    source
        .push_buffer(b)
        .map(|_| ())
        .map_err(|e| format!("GL blend: push: {e:?}{}", error(pipeline)))
}

/// The next picture out of the pipeline.
fn pull(pipeline: &gst::Pipeline, sink: &gst_app::AppSink) -> Result<gst::Buffer, String> {
    let sample = sink
        .try_pull_sample(TIMEOUT)
        .ok_or_else(|| format!("GL blend: no picture{}", error(pipeline)))?;
    sample
        .buffer_owned()
        .ok_or_else(|| "GL blend: an empty sample".to_string())
}

/// The pipeline's error, if it posted one, to end a message with: the element
/// that posted it, its text and its debug text.
fn error(pipeline: &gst::Pipeline) -> String {
    pipeline
        .bus()
        .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
        .map(|m| match m.view() {
            gst::MessageView::Error(e) => {
                let from = e.src().map(|s| s.path_string());
                let from = from.as_deref().unwrap_or("unknown element");
                let debug = e.debug().map(|d| format!(" ({d})")).unwrap_or_default();
                format!(": {from}: {}{debug}", e.error())
            }
            _ => String::new(),
        })
        .unwrap_or_default()
}

pub struct GlBlender {
    pipeline: gst::Pipeline,
    sources: [gst_app::AppSrc; 2],
    incoming_pad: gst::Pad,
    wipe: gst::Element,
    tint: gst::Element,
    sink: gst_app::AppSink,
    caps: gst::Caps,
    frames: u64,
    /// Gone after the pipeline: fields drop after [`Drop::drop`].
    listed: Option<Listed>,
    _gl_watch: Option<GlWatch>,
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
        // The output keeps the input's colorimetry.
        let launch = blend_launch(memory, &colorimetry_field(caps));
        let pipeline = parse(&launch)?;
        let sources = [source(&pipeline, "a")?, source(&pipeline, "b")?];
        let mut caps_in = caps.clone();
        caps_in
            .make_mut()
            .set("framerate", gst::Fraction::new(25, 1));
        for s in &sources {
            s.set_caps(Some(&caps_in));
        }
        let wipe = element(&pipeline, "wipe")?;
        let tint = element(&pipeline, "tint")?;
        wipe.set_property("fragment", shaders::replay_wipe_fragment());
        wipe.set_property("uniforms", shaders::replay_wipe_uniforms(1.0, false));
        tint.set_property("fragment", shaders::replay_tint_fragment());
        tint.set_property("uniforms", shaders::replay_tint_uniforms(&[None, None]));
        shaders::attach_create_shader_handler(&wipe);
        shaders::attach_create_shader_handler(&tint);
        let incoming_pad = element(&pipeline, "mix")?
            .static_pad("sink_1")
            .ok_or("GL blend: no mixer pad")?;
        let sink = sink(&pipeline)?;
        let gl_watch = attach(&pipeline, flow_element, threads);
        let blender = Self {
            pipeline,
            sources,
            incoming_pad,
            wipe,
            tint,
            sink,
            caps: caps.clone(),
            frames: 0,
            listed: None,
            _gl_watch: gl_watch,
        };
        blender
            .pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| format!("GL blend: {e}"))?;
        Ok(blender)
    }

    /// Show this blender in `list` for as long as it is alive.
    pub fn list_in(&mut self, list: &GlList) {
        self.listed = Some(list.add(format!("blender {}", self.caps)));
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
            push(&self.pipeline, source, picture, self.frames)?;
        }
        self.frames += 1;
        pull(&self.pipeline, &self.sink)
    }
}

impl Drop for GlBlender {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Fits pictures of one size into another in GL, as
/// [`video_blend::fit`] does on the CPU: scaled into
/// [`video_blend::fitted_rect`] of a black picture. The output is in the
/// memory the input was in.
pub struct GlFitter {
    pipeline: gst::Pipeline,
    source: gst_app::AppSrc,
    sink: gst_app::AppSink,
    from: gst::Caps,
    to: gst::Caps,
    frames: u64,
    /// As [`GlBlender`]'s.
    listed: Option<Listed>,
    _gl_watch: Option<GlWatch>,
}

impl GlFitter {
    /// A fitter of pictures in `from` into the size and colorimetry of `to`,
    /// both in `memory`. `flow_element` and `threads` are as for
    /// [`GlBlender::new`].
    pub fn new(
        from: &gst::Caps,
        to: &gst::Caps,
        memory: FrameMemory,
        flow_element: Option<&gst::Element>,
        threads: &PipelineThreads,
    ) -> Result<Self, String> {
        let info = |caps: &gst::Caps| {
            gst_video::VideoInfo::from_caps(caps).map_err(|e| format!("GL fit: {e}"))
        };
        let (from_info, to_info) = (info(from)?, info(to)?);
        let rect = video_blend::fitted_rect(&from_info, &to_info);
        let launch = fit_launch(
            memory,
            &colorimetry_field(to),
            to_info.width(),
            to_info.height(),
        );
        let pipeline = parse(&launch)?;
        let appsrc = source(&pipeline, "a")?;
        let mut caps_in = from.clone();
        {
            let caps = caps_in.make_mut();
            caps.set("framerate", gst::Fraction::new(25, 1));
            caps.set("pixel-aspect-ratio", gst::Fraction::new(1, 1));
        }
        appsrc.set_caps(Some(&caps_in));
        let pad = element(&pipeline, "mix")?
            .static_pad("sink_0")
            .ok_or("GL fit: no mixer pad")?;
        pad.set_property("xpos", rect.x as i32);
        pad.set_property("ypos", rect.y as i32);
        pad.set_property("width", rect.width as i32);
        pad.set_property("height", rect.height as i32);
        let sink = sink(&pipeline)?;
        let gl_watch = attach(&pipeline, flow_element, threads);
        let fitter = Self {
            pipeline,
            source: appsrc,
            sink,
            from: from.clone(),
            to: to.clone(),
            frames: 0,
            listed: None,
            _gl_watch: gl_watch,
        };
        fitter
            .pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| format!("GL fit: {e}"))?;
        Ok(fitter)
    }

    /// Show this fitter in `list` for as long as it is alive.
    pub fn list_in(&mut self, list: &GlList) {
        self.listed = Some(list.add(format!("fitter {} -> {}", self.from, self.to)));
    }

    /// Whether this fitter takes pictures in `from` into `to`.
    pub fn takes(&self, from: &gst::Caps, to: &gst::Caps) -> bool {
        &self.from == from && &self.to == to
    }

    /// The caps this fitter takes pictures from and into.
    pub fn caps(&self) -> (gst::Caps, gst::Caps) {
        (self.from.clone(), self.to.clone())
    }

    /// `picture` fitted.
    pub fn fit(&mut self, picture: &gst::Buffer) -> Result<gst::Buffer, String> {
        push(&self.pipeline, &self.source, picture, self.frames)?;
        self.frames += 1;
        pull(&self.pipeline, &self.sink)
    }
}

impl Drop for GlFitter {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Set up GL, and say whether a test can use it.
    fn gl_ready() -> bool {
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
            return false;
        }
        true
    }

    /// CUDA frames reach the first GL converter of each input, of the blend
    /// and of the fit, through `glupload` (#1846). Reads the descriptions
    /// only: CI has no nvcodec.
    #[test]
    fn cuda_frames_enter_gl_through_glupload() {
        let blend = blend_launch(FrameMemory::Cuda, "");
        let fit = fit_launch(FrameMemory::Cuda, "", 64, 64);
        for (launch, inputs) in [(blend, 2), (fit, 1)] {
            let chains: Vec<&str> = launch.split("appsrc ").skip(1).collect();
            assert_eq!(chains.len(), inputs, "{launch}");
            for chain in chains {
                let route: Vec<&str> = chain.split(" ! ").skip(1).take(3).collect();
                assert_eq!(route[..2], ["cudadownload", "glupload"], "{launch}");
                assert!(route[2].starts_with("glcolorconvert "), "{launch}");
            }
        }
    }

    /// A blender or fitter is in the list for as long as it is alive (#1939).
    #[test]
    fn a_listed_entry_goes_when_it_is_dropped() {
        let list = GlList::default();
        let first = list.add("blender a".into());
        let second = list.add("fitter b".into());
        assert_eq!(list.lines(), ["blender a", "fitter b"]);
        drop(first);
        assert_eq!(list.lines(), ["fitter b"]);
        drop(second);
        assert!(list.lines().is_empty());
    }

    /// A failure names the element that posted the error and keeps its debug
    /// text (#1846).
    #[test]
    fn a_pipeline_error_names_its_element() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::with_name("blend");
        let element = gst::ElementFactory::make("identity")
            .name("convert_a")
            .build()
            .unwrap();
        pipeline.add(&element).unwrap();
        let message = gst::message::Error::builder(gst::CoreError::Failed, "no conversion")
            .debug("the debug text")
            .src(&element)
            .build();
        element.post_message(message).unwrap();

        let text = error(&pipeline);
        assert!(
            text.contains("/GstPipeline:blend/GstIdentity:convert_a"),
            "{text}"
        );
        assert!(text.contains("no conversion"), "{text}");
        assert!(text.contains("the debug text"), "{text}");
    }

    /// The GL fit gives the CPU fit's picture, borders and picture, within
    /// rounding, for a wider and a narrower one. Through system memory, as
    /// the blend's test below.
    #[test]
    #[serial_test::serial(gl)]
    fn gl_fits_as_the_cpu_does() {
        if !gl_ready() {
            return;
        }
        let sized = |width, height| {
            gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, width, height)
                .fps(gst::Fraction::new(25, 1))
                .build()
                .unwrap()
        };
        let to = sized(64, 64);
        for (width, height) in [(128u32, 64u32), (32, 64)] {
            let from = sized(width, height);
            let pixels = (width * height) as usize;
            let mut data = vec![120u8; from.size()];
            data[pixels..].as_chunks_mut::<2>().0.fill([110, 170]);
            let picture = gst::Buffer::from_mut_slice(data);
            let mut gl = GlFitter::new(
                &from.to_caps().unwrap(),
                &to.to_caps().unwrap(),
                FrameMemory::System,
                None,
                &PipelineThreads::Outside,
            )
            .unwrap();
            let got = gl.fit(&picture).unwrap();
            let want = video_blend::fit(&picture, &from, &to).unwrap();
            let (got, want) = (got.map_readable().unwrap(), want.map_readable().unwrap());
            // Points clear of the edges between picture and border.
            for (x, y) in [(4usize, 32usize), (32, 4), (32, 32), (60, 32), (32, 60)] {
                let pair = 64 * 64 + (y / 2) * 64 + (x & !1);
                for (plane, at) in [("Y", y * 64 + x), ("U", pair), ("V", pair + 1)] {
                    assert!(
                        got[at].abs_diff(want[at]) <= 4,
                        "{width}x{height} {plane} at {x},{y}: GL {}, CPU {}",
                        got[at],
                        want[at]
                    );
                }
            }
        }
    }

    /// The GL blend gives the CPU blend's picture, luma and chroma, within
    /// rounding, for a mix, both wipes and the tints. Through system memory: the GL and CUDA
    /// inputs of an export need a decoder CI does not have.
    #[test]
    #[serial_test::serial(gl)]
    fn gl_blends_as_the_cpu_does() {
        if !gl_ready() {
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

    /// The GL context thread of a block's own blend pipeline is filed under
    /// the flow and the block, for as long as the blender lives (#1978).
    #[test]
    #[serial_test::serial(gl)]
    fn a_blenders_gl_thread_is_filed_under_its_block() {
        if !gl_ready() {
            return;
        }
        let flow_id = uuid::Uuid::new_v4();
        let registry = crate::thread_registry::ThreadRegistry::new();
        let flow = gst::Pipeline::new();
        let state = thread_priority::setup_thread_priority_handler(
            &flow,
            Default::default(),
            None,
            flow_id,
            Some(registry.clone()),
        );
        let config = crate::gst::SessionThreadConfig::new();
        config.populate(&state, None, flow_id, Some(registry.clone()));
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, 64, 32)
            .fps(gst::Fraction::new(25, 1))
            .build()
            .unwrap();
        let mut blender = GlBlender::new(
            &info.to_caps().unwrap(),
            FrameMemory::System,
            None,
            &PipelineThreads::block(config, "replay_gl"),
        )
        .unwrap();
        let picture = gst::Buffer::from_mut_slice(vec![120u8; info.size()]);
        blender
            .blend(&picture, &picture, &Composite::default())
            .unwrap();

        let filed = || {
            registry.get_all().into_iter().any(|t| {
                t.flow_id == flow_id
                    && t.block_id.as_deref() == Some("replay_gl")
                    && is_gl_thread(t.thread_id())
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !filed() {
            assert!(
                std::time::Instant::now() < deadline,
                "no GL context thread filed: {:?}",
                registry.labels()
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        drop(blender);
        assert!(!filed(), "the entry outlived the blender");
    }

    /// Whether thread `id` is a GL context thread. Only Linux can tell.
    fn is_gl_thread(id: u64) -> bool {
        !cfg!(target_os = "linux")
            || std::fs::read_to_string(format!("/proc/self/task/{id}/comm"))
                .is_ok_and(|name| name.trim() == "gstglcontext")
    }
}
