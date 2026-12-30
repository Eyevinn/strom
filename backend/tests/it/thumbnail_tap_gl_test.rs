//! A Thumbnail block on GL memory produces a thumbnail, whatever the format
//! or texture target (#1130).
//!
//! The thumbnail tap used to build `glcolorscale ! gldownload` for any GL
//! memory on the tee, assuming RGBA 2D textures, which is what `glcolorscale`
//! takes. GL memory in another format or texture target, such as NV12 or a
//! rectangle texture from VideoToolbox, did not negotiate, and the block gave
//! no thumbnail. The tap now asks `video_adapt::decide()` with
//! `Consumer::ScaleConvert`, which converts with `glcolorconvert` before
//! `glcolorscale`, or downloads first when the GPU scaler cannot take it.
//!
//! These tests build the real Thumbnail block and attach the real
//! `ThumbnailTap` to its tee, as the server does on a thumbnail request.
//! `gltestsrc ! glcolorconvert` makes GL memory in the format and texture
//! target under test.
//!
//! They need a GL context. On a Linux host with no display, which is CI,
//! `common::init_gl` asks for a surfaceless EGL context. Not built on
//! Windows: the Windows CI runner has no OpenGL driver GStreamer can use.
//! They run one at a time (`serial(gl)`, #1095).

#![cfg(not(target_os = "windows"))]

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_gl as gst_gl;
use gstreamer_gl::prelude::*;
#[cfg(target_os = "linux")]
use gstreamer_video as gst_video;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use strom::blocks::builtin::thumbnail::ThumbnailBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
#[cfg(target_os = "linux")]
use strom::gst::thumbnail::ThumbnailError;
use strom::gst::{ThumbnailTap, ThumbnailTapConfig};

const GL_REQUIRED: &[&str] = &["gltestsrc", "glcolorconvert", "glcolorscale", "gldownload"];
const REQUIRED: &[&str] = &["tee", "queue", "fakesink", "videoscale", "videoconvert"];

/// A running flow: GL frames in `caps` into the real Thumbnail block's tee,
/// whose main output goes to a fakesink.
struct Flow {
    pipeline: gst::Pipeline,
    tee: gst::Element,
    /// Errors taken off the bus so far.
    errors: Mutex<Vec<String>>,
}

impl Flow {
    fn start(caps: &str) -> Self {
        let built = ThumbnailBuilder
            .build(
                "blk",
                &HashMap::new(),
                &BlockBuildContext::new(Vec::new(), "all".to_string()),
            )
            .expect("Thumbnail block builds");
        let pipeline = gst::Pipeline::new();
        let (_, tee) = built
            .elements
            .iter()
            .find(|(id, _)| id == "blk:tee")
            .cloned()
            .expect("the block's tee");
        pipeline.add(&tee).unwrap();
        let source = gst::parse::bin_from_description(
            &format!("gltestsrc is-live=true ! glcolorconvert ! {caps} ! identity"),
            true,
        )
        .expect("GL source");
        let main = gst::parse::bin_from_description("queue ! fakesink sync=false", true)
            .expect("main chain");
        pipeline.add_many([&source, &main]).unwrap();
        gst::Element::link_many([source.upcast_ref(), &tee, main.upcast_ref()])
            .expect("link the flow");
        pipeline.set_state(gst::State::Playing).unwrap();
        Flow {
            pipeline,
            tee,
            errors: Mutex::default(),
        }
    }

    /// Every error posted so far.
    fn errors(&self) -> Vec<String> {
        let bus = self.pipeline.bus().unwrap();
        let mut errors = self.errors.lock().unwrap();
        while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(err) = msg.view() {
                errors.push(format!(
                    "{}: {} ({:?})",
                    msg.src().map(|s| s.name().to_string()).unwrap_or_default(),
                    err.error(),
                    err.debug()
                ));
            }
        }
        errors.clone()
    }

    /// Wait until the tee has negotiated what the source sends.
    fn wait_for_caps(&self) -> gst::Caps {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(caps) = self.tee.static_pad("sink").unwrap().current_caps() {
                return caps;
            }
            assert!(
                Instant::now() < deadline,
                "the tee never negotiated: {:?}",
                self.errors()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The size of the frames entering the tap's `gldownload`, if it has one.
    fn downloaded_size(&self) -> Option<(i32, i32)> {
        let download = self.pipeline.children().into_iter().find(|e| {
            e.name().contains("thumb") && e.factory().is_some_and(|f| f.name() == "gldownload")
        })?;
        let caps = download.static_pad("sink")?.current_caps()?;
        let s = caps.structure(0)?;
        Some((s.get("width").ok()?, s.get("height").ok()?))
    }

    /// Factory names of every element the tap added.
    fn branch_factories(&self) -> Vec<String> {
        self.pipeline
            .children()
            .into_iter()
            .filter(|e| e.name().contains("thumb"))
            .filter_map(|e| e.factory().map(|f| f.name().to_string()))
            .collect()
    }

    /// A thumbnail from the block's tee, as the server asks for one: the
    /// first request attaches the branch, later ones return its frame.
    fn thumbnail(&self) -> (Option<Vec<u8>>, Vec<String>) {
        let tap = ThumbnailTap::new_with_tee(
            &self.pipeline,
            "blk:thumb_0",
            self.tee.clone(),
            ThumbnailTapConfig {
                update_interval: Duration::from_millis(100),
                ..ThumbnailTapConfig::default()
            },
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let jpeg = loop {
            if let Ok(jpeg) = tap.get_thumbnail() {
                break Some(jpeg);
            }
            if Instant::now() >= deadline || !self.errors().is_empty() {
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        (jpeg, self.branch_factories())
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// The thumbnail's size for the 4:3 sources below: they keep their shape
/// inside the tap's default 320x180 box (#1160).
const THUMBNAIL: (i32, i32) = (240, 180);

/// Run the block on GL memory in `caps` and expect a JPEG thumbnail, scaled
/// on the GPU: what enters the tap's `gldownload` is already thumbnail-sized.
/// Returns the factories of the tap's branch.
fn expect_thumbnail(caps: &str) -> Vec<String> {
    let flow = Flow::start(caps);
    let negotiated = flow.wait_for_caps();
    let (jpeg, factories) = flow.thumbnail();
    assert_eq!(
        flow.downloaded_size(),
        Some(THUMBNAIL),
        "{negotiated}: not downloaded at the thumbnail's size (branch: {factories:?})"
    );
    let errors = flow.errors();
    assert!(
        errors.is_empty(),
        "{negotiated}: the flow failed: {errors:?}"
    );
    let jpeg = jpeg
        .unwrap_or_else(|| panic!("{negotiated}: no thumbnail arrived (branch: {factories:?})"));
    assert!(
        jpeg.starts_with(&[0xFF, 0xD8]),
        "the thumbnail is not a JPEG"
    );
    factories
}

/// RGBA 2D textures, what the tap always handled: still scaled on the GPU,
/// then downloaded small.
#[test]
#[serial_test::serial(gl)]
fn gl_rgba_is_scaled_on_the_gpu() {
    if !common::gl_available(GL_REQUIRED) || !common::plugins_available(REQUIRED) {
        return;
    }
    let factories = expect_thumbnail(
        "video/x-raw(memory:GLMemory),format=RGBA,width=640,height=480,framerate=30/1",
    );
    assert!(
        factories.iter().any(|f| f == "glcolorscale"),
        "not scaled on the GPU: {factories:?}"
    );
    assert!(
        !factories.iter().any(|f| f == "videoscale"),
        "scaled on the CPU: {factories:?}"
    );
}

/// The defect: GL NV12 on the tee gave no thumbnail.
#[test]
#[serial_test::serial(gl)]
fn gl_nv12_gives_a_thumbnail() {
    if !common::gl_available(GL_REQUIRED) || !common::plugins_available(REQUIRED) {
        return;
    }
    expect_thumbnail(
        "video/x-raw(memory:GLMemory),format=NV12,width=640,height=480,framerate=30/1",
    );
}

/// The API of the GL context `gltestsrc` renders with here. Rectangle
/// textures are desktop GL (`OPENGL`, `OPENGL3`); GLES has none. Read from a
/// frame's memory, without the tap.
pub fn gl_api() -> gst_gl::GLAPI {
    let probe = gst::parse::launch(
        "gltestsrc num-buffers=1 ! video/x-raw(memory:GLMemory),format=RGBA,width=64,height=64 ! \
         appsink name=out sync=false",
    )
    .expect("GL probe")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = probe
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    probe.set_state(gst::State::Playing).unwrap();
    let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(10));
    let _ = probe.set_state(gst::State::Null);
    let sample = sample.expect("the GL probe made no frame");
    let memory = sample
        .buffer()
        .expect("a frame")
        .peek_memory(0)
        .downcast_memory_ref::<gst_gl::GLBaseMemory>()
        .expect("GL memory")
        .to_owned();
    memory.context().gl_api()
}

/// A rectangle texture, what VideoToolbox outputs on macOS, gave no
/// thumbnail either. Skips only on a GLES context, which has no rectangle
/// textures, so nothing there produces them for the tap to meet. On desktop
/// GL it runs, and a failing rectangle conversion fails it.
#[test]
#[serial_test::serial(gl)]
fn gl_rectangle_texture_gives_a_thumbnail() {
    if !common::gl_available(GL_REQUIRED) || !common::plugins_available(REQUIRED) {
        return;
    }
    let api = gl_api();
    if !api.intersects(gst_gl::GLAPI::OPENGL | gst_gl::GLAPI::OPENGL3) {
        eprintln!("SKIP: the GL context is {api:?}, which has no rectangle textures");
        return;
    }
    expect_thumbnail(
        "video/x-raw(memory:GLMemory),format=RGBA,width=640,height=480,framerate=30/1,\
         texture-target=rectangle",
    );
}

/// Guard for #1160: a portrait source gave a 320x180 landscape thumbnail
/// (stretched on the GPU path). It keeps its shape, 9:16 within rounding, and
/// the JPEG has the size of the frame the GPU scaled.
#[test]
#[serial_test::serial(gl)]
fn gl_portrait_source_gives_a_portrait_thumbnail() {
    if !common::gl_available(GL_REQUIRED) || !common::plugins_available(REQUIRED) {
        return;
    }
    let flow = Flow::start(
        "video/x-raw(memory:GLMemory),format=RGBA,width=1080,height=1920,framerate=30/1",
    );
    let negotiated = flow.wait_for_caps();
    let (jpeg, factories) = flow.thumbnail();
    let errors = flow.errors();
    assert!(
        errors.is_empty(),
        "{negotiated}: the flow failed: {errors:?}"
    );
    let (w, h) = flow
        .downloaded_size()
        .unwrap_or_else(|| panic!("{negotiated}: not downloaded (branch: {factories:?})"));
    assert!(h > w, "not portrait on the GPU: {w}x{h}");
    assert!(
        (w as f64 / h as f64 - 9.0 / 16.0).abs() < 0.02,
        "{w}x{h} is not 9:16 within rounding"
    );
    let jpeg = jpeg
        .unwrap_or_else(|| panic!("{negotiated}: no thumbnail arrived (branch: {factories:?})"));
    let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
        .expect("the thumbnail is a JPEG");
    assert_eq!(
        (img.width() as i32, img.height() as i32),
        (w, h),
        "the JPEG is not the size of the frame"
    );
}

/// Answer ALLOCATION queries on `pad` with `GstVideoMeta`, as the GPU mixer's
/// `glupload` on the programme branch does.
#[cfg(target_os = "linux")]
fn answer_video_meta(pad: &gst::Pad) {
    pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_, info| {
        if info.mask.contains(gst::PadProbeType::PULL) {
            return gst::PadProbeReturn::Ok;
        }
        let Some(gst::PadProbeData::Query(ref mut query)) = info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::QueryViewMut::Allocation(allocation) = query.view_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        allocation.add_allocation_meta::<gst_video::VideoMeta>(None);
        gst::PadProbeReturn::Handled
    });
}

/// Make each `glupload` added to `pipeline` answer CAPS queries on its sink pad
/// with `caps`, as one on a display that imports them does. CI's surfaceless
/// EGL (llvmpipe) does not import an Intel tiled modifier, so without this the
/// tee cannot link to the branch at all. Only the caps answer is stood in for.
#[cfg(target_os = "linux")]
fn stand_in_dmabuf_import(pipeline: &gst::Pipeline, caps: gst::Caps) {
    pipeline.connect_element_added(move |_, element| {
        if element
            .factory()
            .is_none_or(|factory| factory.name() != "glupload")
        {
            return;
        }
        let Some(sink) = element.static_pad("sink") else {
            return;
        };
        let caps = caps.clone();
        sink.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
            if info.mask.contains(gst::PadProbeType::PULL) {
                return gst::PadProbeReturn::Ok;
            }
            let Some(gst::PadProbeData::Query(ref mut query)) = info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let gst::QueryViewMut::Caps(caps_query) = query.view_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            caps_query.set_result(&caps);
            gst::PadProbeReturn::Handled
        });
    });
}

/// With the thumbnail branch attached to a tee that carries DMABuf, an
/// ALLOCATION query through the tee still says `GstVideoMeta`: without it
/// `vah264dec` stops its source (#1972, #2036). CI has no real DMABuf: one
/// system-memory buffer under DMABuf caps gives the tee its caps, before the
/// branch is attached, and nothing is pushed after. The branch's `glupload`
/// cannot import those caps here, so it never negotiates and cannot answer
/// ALLOCATION itself.
#[cfg(target_os = "linux")]
#[test]
#[serial_test::serial(gl)]
fn a_dmabuf_tee_keeps_video_meta_with_the_thumbnail_attached() {
    if !common::gl_available(&["glupload", "glcolorconvert", "glcolorscale", "gldownload"]) {
        return;
    }
    let caps: gst::Caps = "video/x-raw(memory:DMABuf), format=DMA_DRM, \
         drm-format=NV12:0x0100000000000009, width=64, height=36, framerate=30/1"
        .parse()
        .unwrap();
    let taken = gst::ElementFactory::find("glupload").is_some_and(|factory| {
        factory.static_pad_templates().iter().any(|template| {
            template.direction() == gst::PadDirection::Sink && caps.can_intersect(&template.caps())
        })
    });
    if !taken {
        common::skip_notice("SKIP: glupload takes no DMA_DRM DMABuf here, nothing is checked");
        return;
    }
    let pipeline = gst::parse::launch(
        "appsrc name=src is-live=true format=time do-timestamp=true ! \
         tee name=t allow-not-linked=true ! queue ! fakesink name=out sync=false",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let src = pipeline
        .by_name("src")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    src.set_caps(Some(&caps));
    let programme = pipeline.by_name("out").unwrap();
    answer_video_meta(&programme.static_pad("sink").unwrap());
    stand_in_dmabuf_import(&pipeline, caps.clone());
    let tee = pipeline.by_name("t").unwrap();
    let tee_sink = tee.static_pad("sink").unwrap();
    let tap = ThumbnailTap::new_with_tee(&pipeline, "dmabuf", tee.clone(), Default::default());
    pipeline.set_state(gst::State::Playing).unwrap();
    src.push_buffer(gst::Buffer::with_size(64 * 36 * 3 / 2).unwrap())
        .unwrap();
    let (res, _, _) = pipeline.state(gst::ClockTime::from_seconds(5));
    assert!(res.is_ok());
    let deadline = Instant::now() + Duration::from_secs(5);
    while tee_sink.current_caps().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }

    let first = tap.get_thumbnail();
    assert!(
        matches!(first, Err(ThumbnailError::Timeout)),
        "the branch was not attached: {:?}",
        first.map(|jpeg| jpeg.len())
    );
    assert!(
        tee.static_pad("src_999").is_some_and(|pad| pad.is_linked()),
        "no branch on the tee"
    );

    // Bounded: the query waits for the queues' streaming threads.
    let (send, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut query = gst::query::Allocation::new(Some(&caps), true);
        let answered = tee_sink.query(&mut query);
        let video_meta = query
            .find_allocation_meta::<gst_video::VideoMeta>()
            .is_some();
        let _ = send.send((answered, video_meta));
    });
    let answer = answer
        .recv_timeout(Duration::from_secs(5))
        .expect("the ALLOCATION query through the tee hung");
    pipeline.set_state(gst::State::Null).unwrap();
    assert_eq!(answer, (true, true), "(answered, GstVideoMeta)");
}
