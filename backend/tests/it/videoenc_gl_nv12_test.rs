//! `builtin.videoenc` fed 8-bit RGB in GL memory, as a GPU Vision Mixer
//! delivers it, in front of an encoder that takes system memory (#1718).
//!
//! With an 8-bit 4:2:0 profile the frame is made NV12 on the GPU before it is
//! downloaded; with another profile it is downloaded as it is. The blocks are
//! the real ones with the software encoder (`x264enc`).
//!
//! GStreamer before 1.24 keeps the plain download: its `glcolorconvert` uses
//! the wrong matrix for HD (docs/UPSTREAM_NOTES.md).

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::VideoFrameExt;
use std::collections::HashMap;
use strom::blocks::builtin::videoenc::VideoEncBuilder;
use strom::blocks::BlockBuilder;
use strom::gst::video_adapt::{self, Adapter};
use strom_types::PropertyValue;

const GL_REQUIRED: &[&str] = &["gltestsrc", "gldownload", "glcolorconvert"];
const REQUIRED: &[&str] = &[
    "identity",
    "capsfilter",
    "videoconvert",
    "x264enc",
    "h264parse",
    "fakesink",
    "appsink",
    "tee",
    "queue",
];

fn gl_rgba(width: i32, height: i32) -> gst::Caps {
    format!("video/x-raw(memory:GLMemory),format=RGBA,width={width},height={height},framerate=30/1")
        .parse()
        .expect("caps")
}

fn converts_on_this_gstreamer() -> bool {
    let (major, minor, _, _) = gst::version();
    video_adapt::gl_rgb_to_yuv_is_correct(major, minor)
}

/// `gltestsrc ! capsfilter(GL RGBA) ! [videoenc] ! fakesink` to EOS. Returns
/// the pixel format that reached the block's converter, after the download.
fn downloaded_format(profile: &str) -> String {
    let pipeline = gst::Pipeline::new();
    let props = HashMap::from([
        ("codec".to_string(), PropertyValue::String("h264".into())),
        (
            "encoder_preference".to_string(),
            PropertyValue::String("software".into()),
        ),
        ("profile".to_string(), PropertyValue::String(profile.into())),
    ]);
    let built = VideoEncBuilder
        .build("venc", &props, &common::block::context())
        .expect("videoenc block builds");
    let by_id = common::block::install(&pipeline, &built);
    let definition = strom::blocks::builtin::videoenc::get_blocks()
        .into_iter()
        .next()
        .expect("videoenc definition");
    let pad = |p: &strom_types::block::ExternalPad| {
        by_id[&format!("venc:{}", p.internal_element_id)]
            .static_pad(&p.internal_pad_name)
            .expect("block pad")
    };

    let src = gst::ElementFactory::make("gltestsrc")
        .property("num-buffers", 10i32)
        .build()
        .expect("gltestsrc");
    let filter = gst::ElementFactory::make("capsfilter")
        .property("caps", gl_rgba(320, 240))
        .build()
        .expect("capsfilter");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .expect("fakesink");
    pipeline.add_many([&src, &filter, &sink]).expect("add");
    src.link(&filter).expect("link source");
    filter
        .static_pad("src")
        .expect("src pad")
        .link(&pad(&definition.external_pads.inputs[0]))
        .expect("link into the block");
    pad(&definition.external_pads.outputs[0])
        .link(&sink.static_pad("sink").expect("sink pad"))
        .expect("link out of the block");

    pipeline.set_state(gst::State::Playing).expect("start");
    let message = pipeline.bus().expect("bus").timed_pop_filtered(
        gst::ClockTime::from_seconds(20),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    let format = by_id["venc:videoconvert"]
        .static_pad("sink")
        .and_then(|p| p.current_caps())
        .and_then(|c| c.structure(0).and_then(|s| s.get::<String>("format").ok()));
    pipeline.set_state(gst::State::Null).expect("stop");
    match message.expect("EOS or an error").view() {
        gst::MessageView::Error(e) => panic!("pipeline error: {} ({:?})", e.error(), e.debug()),
        _ => format.expect("the converter negotiated"),
    }
}

#[test]
#[serial_test::serial(gl)]
fn gl_rgba_is_made_nv12_before_the_download_for_a_420_profile() {
    gst::init().expect("gst");
    if !common::gl_available(GL_REQUIRED) || !common::plugins_available(REQUIRED) {
        return;
    }
    let expected = if converts_on_this_gstreamer() {
        "NV12"
    } else {
        "RGBA"
    };
    for profile in ["auto", "main"] {
        assert_eq!(downloaded_format(profile), expected, "profile {profile}");
    }
}

#[test]
#[serial_test::serial(gl)]
fn gl_rgba_is_downloaded_as_it_is_for_other_profiles() {
    gst::init().expect("gst");
    if !common::gl_available(GL_REQUIRED) || !common::plugins_available(REQUIRED) {
        return;
    }
    for profile in ["none", "high-4:4:4"] {
        assert_eq!(downloaded_format(profile), "RGBA", "profile {profile}");
    }
}

/// One frame of colour bars converted both ways: by the adapters in front of a
/// download, and by `videoconvert` behind a plain one. Returns the mean
/// difference per byte of the two NV12 frames.
fn gpu_against_cpu(width: i32, height: i32) -> f64 {
    let pipeline = gst::Pipeline::new();
    let make = |factory: &str| {
        gst::ElementFactory::make(factory)
            .build()
            .unwrap_or_else(|e| panic!("{factory}: {e}"))
    };
    let src = make("gltestsrc");
    src.set_property("num-buffers", 1i32);
    src.set_property_from_str("pattern", "smpte");
    let filter = make("capsfilter");
    filter.set_property("caps", gl_rgba(width, height));
    let tee = make("tee");
    pipeline.add_many([&src, &filter, &tee]).expect("add");
    gst::Element::link_many([&src, &filter, &tee]).expect("link source");

    let branch = |mut chain: Vec<gst::Element>| {
        let sink = gst_app::AppSink::builder().sync(false).build();
        chain.insert(0, make("queue"));
        chain.push(sink.clone().upcast());
        pipeline.add_many(&chain).expect("add branch");
        tee.link(&chain[0]).expect("link tee");
        gst::Element::link_many(&chain).expect("link branch");
        sink
    };
    let gpu = branch(
        video_adapt::build_elements(
            &[
                Adapter::GlToNv12,
                Adapter::GlDownload,
                Adapter::SystemMemoryPin,
            ],
            "gpu",
        )
        .expect("adapters"),
    );
    let nv12 = make("capsfilter");
    nv12.set_property(
        "caps",
        "video/x-raw,format=NV12"
            .parse::<gst::Caps>()
            .expect("caps"),
    );
    let mut chain =
        video_adapt::build_elements(&[Adapter::GlDownload, Adapter::SystemMemoryPin], "cpu")
            .expect("adapters");
    chain.push(make("videoconvert"));
    chain.push(nv12);
    let cpu = branch(chain);

    pipeline.set_state(gst::State::Playing).expect("start");
    let pull = |sink: &gst_app::AppSink| {
        sink.try_pull_sample(gst::ClockTime::from_seconds(20))
            .expect("a frame")
    };
    let (gpu, cpu) = (pull(&gpu), pull(&cpu));
    pipeline.set_state(gst::State::Null).expect("stop");

    let info = |sample: &gst::Sample| {
        gst_video::VideoInfo::from_caps(sample.caps().expect("caps")).expect("raw video caps")
    };
    let (gpu_info, cpu_info) = (info(&gpu), info(&cpu));
    assert_eq!(
        gpu_info.colorimetry().matrix(),
        cpu_info.colorimetry().matrix()
    );
    assert_eq!(
        gpu_info.colorimetry().range(),
        cpu_info.colorimetry().range()
    );
    let frame = |sample: &gst::Sample, info: &gst_video::VideoInfo| {
        let frame = gst_video::VideoFrame::from_buffer_readable(
            sample.buffer_owned().expect("buffer"),
            info,
        )
        .expect("video frame");
        // Luma, then interleaved chroma at half the height; both rows are
        // `width` bytes, without the stride's padding.
        let mut bytes = Vec::new();
        for (plane, rows) in [(0u32, height), (1, height / 2)] {
            let stride = frame.plane_stride()[plane as usize] as usize;
            let data = frame.plane_data(plane).expect("plane");
            for row in data.chunks(stride).take(rows as usize) {
                bytes.extend_from_slice(&row[..width as usize]);
            }
        }
        bytes
    };
    let (gpu, cpu) = (frame(&gpu, &gpu_info), frame(&cpu, &cpu_info));
    assert_eq!(gpu.len(), cpu.len());
    let off: u64 = gpu
        .iter()
        .zip(&cpu)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    off as f64 / gpu.len() as f64
}

/// Converting on the GPU gives the colours converting on the CPU does, in SD
/// (BT.601) and HD (BT.709): the same matrix and range in the caps, and planes
/// that differ by less than 2 of 255 on average. A wrong matrix differs by
/// more on colour bars.
#[test]
#[serial_test::serial(gl)]
fn nv12_made_on_the_gpu_matches_nv12_made_on_the_cpu() {
    gst::init().expect("gst");
    if !common::gl_available(GL_REQUIRED) || !common::plugins_available(REQUIRED) {
        return;
    }
    if !converts_on_this_gstreamer() {
        common::skip_notice("SKIP: GStreamer before 1.24 does not convert in GL here");
        return;
    }
    for (width, height) in [(320, 240), (1280, 720)] {
        let mean = gpu_against_cpu(width, height);
        assert!(
            mean < 2.0,
            "{width}x{height}: planes differ by {mean:.2} on average"
        );
    }
}
