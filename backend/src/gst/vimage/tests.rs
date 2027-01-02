//! Correctness and negotiation tests for `stromvimageconvert`.
//!
//! The load-bearing test is [`vimage_output_matches_videoconvert`]: it pushes
//! the same frame through this element and through stock `videoconvert` and
//! compares the two outputs pixel for pixel. Everything about the vImage path
//! — permute maps, plane dimensions, colour matrices, pixel ranges — is only
//! as good as that comparison, and nothing else in the tree would catch a
//! channel swap or a half-height chroma plane.
//!
//! These tests need no element beyond `gst-plugins-base`, so they run in CI on
//! macOS runners without extra packages. They are macOS-only because the module
//! they test is.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use gstreamer_video::{VideoFormat, VideoInfo};

use super::imp::{PATH_FALLBACK, PATH_PASSTHROUGH, PATH_VIMAGE};
use super::plan::Plan;

fn init() {
    gst::init().expect("gst init");
    assert!(super::register(), "the vImage plugin must register");
}

/// Chroma is averaged over a 2x2 block, so `videoconvert` and vImage can
/// legitimately disagree by a rounding step; anything larger is a real bug.
/// Luma is a per-pixel matrix multiply, so it agrees far more tightly.
const MAX_DELTA: i32 = 2;

/// A deterministic, chroma-heavy test frame. Flat colour would hide a
/// red/blue swap against a bad permute map, and a smooth ramp would hide a
/// chroma plane written at the wrong stride, so this does both: hard vertical
/// colour bars over a diagonal luminance gradient.
fn fill_test_pattern(data: &mut [u8], width: usize, height: usize, stride: usize) {
    const BARS: [[u8; 3]; 8] = [
        [255, 255, 255],
        [255, 255, 0],
        [0, 255, 255],
        [0, 255, 0],
        [255, 0, 255],
        [255, 0, 0],
        [0, 0, 255],
        [16, 16, 16],
    ];
    for y in 0..height {
        for x in 0..width {
            let bar = BARS[(x * BARS.len()) / width];
            let shade = ((x + y) % 64) as u16;
            let px = y * stride + x * 4;
            for c in 0..3 {
                data[px + c] = ((bar[c] as u16 * (192 + shade)) / 255).min(255) as u8;
            }
            // A varying alpha would be dropped by every YUV target anyway;
            // keeping it varied still exercises the RGB permute path.
            data[px + 3] = (x % 256) as u8;
        }
    }
}

/// What one run of [`convert_one`] produced.
struct Converted {
    buffer: gst::Buffer,
    info: VideoInfo,
    /// The converter's `conversion-path` property, read while the caps were
    /// still negotiated. `None` for elements that do not have the property.
    path: Option<String>,
}

/// Run one buffer of `in_caps` through `element` and return the output buffer
/// together with the negotiated output info.
fn convert_one(
    element_name: &str,
    in_caps: &gst::Caps,
    out_caps: &gst::Caps,
    input: &gst::Buffer,
) -> Converted {
    let pipeline = gst::Pipeline::new();
    let src = gst_app::AppSrc::builder()
        .caps(in_caps)
        .format(gst::Format::Time)
        .build();
    let convert = gst::ElementFactory::make(element_name)
        .build()
        .unwrap_or_else(|e| panic!("{element_name} must be present: {e}"));
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", out_caps)
        .build()
        .expect("capsfilter");
    let sink = gst_app::AppSink::builder().sync(false).build();

    pipeline
        .add_many([
            src.upcast_ref::<gst::Element>(),
            &convert,
            &capsfilter,
            sink.upcast_ref(),
        ])
        .expect("add elements");
    gst::Element::link_many([
        src.upcast_ref::<gst::Element>(),
        &convert,
        &capsfilter,
        sink.upcast_ref(),
    ])
    .expect("link elements");

    pipeline.set_state(gst::State::Playing).expect("play");
    src.push_buffer(input.clone()).expect("push");
    src.end_of_stream().expect("eos");

    let sample = sink
        .try_pull_sample(gst::ClockTime::from_seconds(10))
        .unwrap_or_else(|| panic!("{element_name} produced no output"));
    let buffer = sample.buffer().expect("sample buffer").copy();
    let info = VideoInfo::from_caps(sample.caps().expect("sample caps")).expect("output info");
    // Read before NULL: `stop()` drops the negotiated state.
    let path = convert
        .has_property("conversion-path")
        .then(|| convert.property::<String>("conversion-path"));

    pipeline.set_state(gst::State::Null).expect("null");
    Converted { buffer, info, path }
}

/// Compare every plane of two frames of the same format, reporting where and
/// by how much they first diverge.
fn assert_frames_match(
    label: &str,
    info: &VideoInfo,
    mine: &gst::Buffer,
    reference: &gst::Buffer,
    max_delta: i32,
) {
    let mine =
        gst_video::VideoFrameRef::from_buffer_ref_readable(mine.as_ref(), info).expect("map ours");
    let theirs = gst_video::VideoFrameRef::from_buffer_ref_readable(reference.as_ref(), info)
        .expect("map reference");

    let mut worst = 0i32;
    let mut worst_at = (0u32, 0usize, 0usize);
    for plane in 0..info.n_planes() {
        let a = mine.plane_data(plane).expect("our plane");
        let b = theirs.plane_data(plane).expect("reference plane");
        let stride = mine.plane_stride()[plane as usize] as usize;
        let rows = mine.plane_height(plane) as usize;
        // Compare only the active bytes of each row; padding is undefined.
        let row_bytes = (info.width() as usize
            * info.format_info().pixel_stride()[plane as usize] as usize)
            .min(stride);
        for row in 0..rows {
            for col in 0..row_bytes {
                let idx = row * stride + col;
                if idx >= a.len() || idx >= b.len() {
                    continue;
                }
                let delta = (a[idx] as i32 - b[idx] as i32).abs();
                if delta > worst {
                    worst = delta;
                    worst_at = (plane, row, col);
                }
            }
        }
    }

    assert!(
        worst <= max_delta,
        "{label}: vImage and videoconvert differ by {worst} \
         (plane {}, row {}, byte {}), which is more than the {max_delta} a \
         chroma rounding difference can explain",
        worst_at.0,
        worst_at.1,
        worst_at.2
    );
}

fn packed_rgb_buffer(info: &VideoInfo) -> gst::Buffer {
    let mut buffer = gst::Buffer::with_size(info.size()).expect("allocate");
    {
        let buffer = buffer.get_mut().unwrap();
        let mut map = buffer.map_writable().expect("map writable");
        let stride = info.stride()[0] as usize;
        fill_test_pattern(
            map.as_mut_slice(),
            info.width() as usize,
            info.height() as usize,
            stride,
        );
    }
    gst_video::VideoMeta::add(
        buffer.get_mut().unwrap(),
        gst_video::VideoFrameFlags::empty(),
        info.format(),
        info.width(),
        info.height(),
    )
    .ok();
    buffer
}

/// Every format pair the vImage path claims must produce what `videoconvert`
/// produces. A wrong permute map, a chroma plane described at the wrong size,
/// or the wrong colour matrix all show up here and nowhere else.
#[test]
fn vimage_output_matches_videoconvert() {
    init();

    // Second half of each pair is what a real flow asks for; the RGB source
    // formats are the ones Strom's HTML and compositor paths produce.
    let pairs: &[(VideoFormat, VideoFormat)] = &[
        (VideoFormat::Rgba, VideoFormat::Nv12),
        (VideoFormat::Rgba, VideoFormat::I420),
        (VideoFormat::Bgra, VideoFormat::Nv12),
        (VideoFormat::Bgra, VideoFormat::I420),
        (VideoFormat::Bgra, VideoFormat::Yv12),
        (VideoFormat::Rgba, VideoFormat::Uyvy),
        (VideoFormat::Rgba, VideoFormat::Yuy2),
        (VideoFormat::Rgba, VideoFormat::Bgra),
        (VideoFormat::Bgrx, VideoFormat::Rgbx),
        (VideoFormat::I420, VideoFormat::Nv12),
        (VideoFormat::Nv12, VideoFormat::I420),
    ];

    // 4:2:0 needs even dimensions, and a non-square frame catches width and
    // height being transposed in a plane descriptor.
    let (width, height) = (128, 64);

    for &(src, dst) in pairs {
        let in_info = VideoInfo::builder(src, width, height)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("input info");
        let out_info = VideoInfo::builder(dst, width, height)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("output info");
        // Through caps, as the element receives them: that fills in the
        // default chroma siting, which the builder leaves unknown.
        let in_info = VideoInfo::from_caps(&in_info.to_caps().expect("in caps")).expect("in info");
        let out_info =
            VideoInfo::from_caps(&out_info.to_caps().expect("out caps")).expect("out info");

        assert!(
            Plan::build(&in_info, &out_info).is_some(),
            "{src:?} -> {dst:?} is listed here as a vImage pair but Plan::build declined it"
        );

        let in_caps = in_info.to_caps().expect("input caps");
        let out_caps = out_info.to_caps().expect("output caps");
        let input = source_buffer(&in_info);

        let ours = convert_one(super::ELEMENT_NAME, &in_caps, &out_caps, &input);
        let reference = convert_one("videoconvert", &in_caps, &out_caps, &input);

        // Without this the comparison is vacuous: if negotiation quietly chose
        // the fallback, both sides would be running GstVideoConverter and the
        // pixels would match no matter how wrong the vImage code was.
        assert_eq!(
            ours.path.as_deref(),
            Some(PATH_VIMAGE),
            "{src:?} -> {dst:?} did not take the vImage path"
        );

        assert_frames_match(
            &format!("{src:?} -> {dst:?}"),
            &ours.info,
            &ours.buffer,
            &reference.buffer,
            MAX_DELTA,
        );
    }
}

/// Build the input frame for a pair, generating the non-RGB sources by letting
/// `videoconvert` produce them from the RGBA pattern.
fn source_buffer(info: &VideoInfo) -> gst::Buffer {
    if info.format_info().is_rgb() {
        return packed_rgb_buffer(info);
    }

    let rgba = VideoInfo::builder(VideoFormat::Rgba, info.width(), info.height())
        .fps(gst::Fraction::new(30, 1))
        .build()
        .expect("rgba info");
    convert_one(
        "videoconvert",
        &rgba.to_caps().expect("rgba caps"),
        &info.to_caps().expect("caps"),
        &packed_rgb_buffer(&rgba),
    )
    .buffer
}

/// A pair with no vImage path must still convert, through the fallback. If
/// this ever fails the element has stopped being a drop-in replacement.
#[test]
fn unsupported_pair_falls_back_and_still_converts() {
    init();

    // 10-bit 4:2:2 has no vImage entry point in this module, and GRAY8 has no
    // colour at all — both must land on GstVideoConverter.
    for target in [VideoFormat::V210, VideoFormat::Gray8] {
        let in_info = VideoInfo::builder(VideoFormat::Rgba, 128, 64)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("input info");
        let out_info = VideoInfo::builder(target, 128, 64)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("output info");

        assert!(
            Plan::build(&in_info, &out_info).is_none(),
            "{target:?} is not a vImage path and must not claim to be one"
        );

        let ours = convert_one(
            super::ELEMENT_NAME,
            &in_info.to_caps().expect("in caps"),
            &out_info.to_caps().expect("out caps"),
            &packed_rgb_buffer(&in_info),
        );
        let reference = convert_one(
            "videoconvert",
            &in_info.to_caps().expect("in caps"),
            &out_info.to_caps().expect("out caps"),
            &packed_rgb_buffer(&in_info),
        );

        assert_eq!(ours.path.as_deref(), Some(PATH_FALLBACK));

        // The fallback *is* GstVideoConverter, so this should be exact.
        assert_frames_match(
            &format!("fallback RGBA -> {target:?}"),
            &ours.info,
            &ours.buffer,
            &reference.buffer,
            0,
        );
    }
}

/// The reverse direction, decoded Y'CbCr into RGB, checked against the colours
/// the frame was made from rather than against `videoconvert`: vImage repeats
/// each chroma sample and ignores the siting, `videoconvert` interpolates, so
/// the two part by tens of levels at every hard colour edge. Flat colours have
/// no edges, and a wrong permute map or chroma plane still misses by far more
/// than rounding. [`cosited_yuv_input_stays_close_to_videoconvert`] bounds the
/// edge difference.
#[test]
fn yuv_to_rgb_recovers_the_source_colours() {
    init();

    const COLOURS: [[u8; 3]; 5] = [
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [200, 150, 40],
        [128, 128, 128],
    ];
    const MAX_ERROR: i32 = 3;
    let (width, height) = (128, 64);

    let pairs: &[(VideoFormat, VideoFormat)] = &[
        (VideoFormat::Nv12, VideoFormat::Rgba),
        (VideoFormat::Nv12, VideoFormat::Bgra),
        (VideoFormat::I420, VideoFormat::Argb),
        (VideoFormat::Yv12, VideoFormat::Abgr),
        (VideoFormat::Uyvy, VideoFormat::Bgrx),
        (VideoFormat::Yuy2, VideoFormat::Rgba),
    ];

    for &(src, dst) in pairs {
        let in_info = VideoInfo::builder(src, width, height)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("input info");
        let out_info = VideoInfo::builder(dst, width, height)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("output info");

        for colour in COLOURS {
            let ours = convert_one(
                super::ELEMENT_NAME,
                &in_info.to_caps().expect("input caps"),
                &out_info.to_caps().expect("output caps"),
                &flat_source(&in_info, colour),
            );
            assert_eq!(
                ours.path.as_deref(),
                Some(PATH_VIMAGE),
                "{src:?} -> {dst:?} did not take the vImage path"
            );

            let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(
                ours.buffer.as_ref(),
                &ours.info,
            )
            .expect("map output");
            let data = frame.plane_data(0).expect("packed plane");
            let stride = frame.plane_stride()[0] as usize;
            let format_info = ours.info.format_info();
            let offsets = format_info.poffset();
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let px = y * stride + x * 4;
                    for (c, &want) in colour.iter().enumerate() {
                        let got = data[px + offsets[c] as usize];
                        assert!(
                            (got as i32 - want as i32).abs() <= MAX_ERROR,
                            "{src:?} -> {dst:?}: {colour:?} came back with component {c} \
                             = {got} at ({x}, {y})"
                        );
                    }
                }
            }
        }
    }
}

/// A flat frame of one RGB colour in `info`'s format, made by `videoconvert`.
fn flat_source(info: &VideoInfo, colour: [u8; 3]) -> gst::Buffer {
    let rgba = VideoInfo::builder(VideoFormat::Rgba, info.width(), info.height())
        .fps(gst::Fraction::new(30, 1))
        .build()
        .expect("rgba info");
    let mut buffer = gst::Buffer::with_size(rgba.size()).expect("allocate");
    {
        let mut map = buffer.get_mut().unwrap().map_writable().expect("map");
        for px in map.as_mut_slice().as_chunks_mut::<4>().0 {
            px[..3].copy_from_slice(&colour);
            px[3] = 255;
        }
    }
    convert_one(
        "videoconvert",
        &rgba.to_caps().expect("rgba caps"),
        &info.to_caps().expect("caps"),
        &buffer,
    )
    .buffer
}

/// A steep horizontal colour ramp, so that chroma sited half a pixel off is
/// further from `videoconvert` than [`MAX_DELTA`]. The two columns at each
/// edge are flat, where the two filters treat the frame border differently.
fn ramp_buffer(info: &VideoInfo) -> gst::Buffer {
    let mut buffer = gst::Buffer::with_size(info.size()).expect("allocate");
    {
        let mut map = buffer
            .get_mut()
            .unwrap()
            .map_writable()
            .expect("map writable");
        let stride = info.stride()[0] as usize;
        for row in map.as_mut_slice().chunks_mut(stride) {
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let level = 8 * x.clamp(2, 29) as u8;
                pixel.copy_from_slice(&[level, 248 - level, 128, 255]);
            }
        }
    }
    buffer
}

/// Encoders that write no chroma location leave a player assuming left-sited
/// chroma, so RGB to Y'CbCr output must be labelled `mpeg2` and sampled there.
/// RGB has no chroma, so a `chroma-site` on the input caps changes nothing.
#[test]
fn rgb_to_yuv_output_is_left_sited() {
    init();

    // 32 wide: the ramp must not wrap.
    let in_info = VideoInfo::builder(VideoFormat::Rgba, 32, 64)
        .fps(gst::Fraction::new(30, 1))
        .build()
        .expect("input info");
    let unlabelled = in_info.to_caps().expect("input caps");
    let mut labelled = unlabelled.clone();
    labelled.make_mut().set("chroma-site", "jpeg");
    let input = ramp_buffer(&in_info);

    for (in_caps, dst) in [&unlabelled, &labelled].into_iter().flat_map(|caps| {
        [
            VideoFormat::Nv12,
            VideoFormat::I420,
            VideoFormat::Yv12,
            VideoFormat::Uyvy,
            VideoFormat::Yuy2,
        ]
        .map(|dst| (caps, dst))
    }) {
        let ours = convert_one(
            super::ELEMENT_NAME,
            in_caps,
            &gst::Caps::builder("video/x-raw")
                .field("format", dst.to_str())
                .build(),
            &input,
        );
        assert_eq!(
            ours.info.chroma_site(),
            gst_video::VideoChromaSite::MPEG2,
            "RGBA -> {dst:?} from {in_caps} was not labelled left-sited"
        );
        assert_eq!(ours.path.as_deref(), Some(PATH_VIMAGE), "from {in_caps}");

        let out_caps = ours.info.to_caps().expect("output caps");
        let reference = convert_one("videoconvert", in_caps, &out_caps, &input);
        assert_frames_match(
            &format!("Rgba -> {dst:?}, left-sited"),
            &ours.info,
            &ours.buffer,
            &reference.buffer,
            MAX_DELTA,
        );
    }
}

/// A siting vImage's output cannot be filtered to has to go to the fallback,
/// which resamples to it.
#[test]
fn a_siting_vimage_does_not_write_takes_the_fallback() {
    init();

    let in_info = VideoInfo::builder(VideoFormat::Rgba, 1920, 1080)
        .fps(gst::Fraction::new(30, 1))
        .build()
        .expect("input info");
    let ours = convert_one(
        super::ELEMENT_NAME,
        &in_info.to_caps().expect("input caps"),
        &gst::Caps::builder("video/x-raw")
            .field("format", "NV12")
            .field("chroma-site", "dv")
            .build(),
        &packed_rgb_buffer(&in_info),
    );
    assert_eq!(ours.info.chroma_site(), gst_video::VideoChromaSite::DV);
    assert_eq!(ours.path.as_deref(), Some(PATH_FALLBACK));
}

/// The 4:2:0 shuffles copy chroma bytes as they are, so the output must keep
/// the input's siting, and a peer that insists on another one has to get the
/// fallback. Centred input at 1080p, where the default is cosited, so keeping
/// the input's siting and taking the default cannot be confused.
#[test]
fn a_chroma_copy_keeps_the_input_siting() {
    init();

    let in_info = VideoInfo::builder(VideoFormat::I420, 1920, 1080)
        .fps(gst::Fraction::new(30, 1))
        .chroma_site(gst_video::VideoChromaSite::JPEG)
        .build()
        .expect("input info");
    let in_caps = in_info.to_caps().expect("input caps");
    let input = source_buffer(&in_info);

    let unconstrained = gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .build();
    let ours = convert_one(super::ELEMENT_NAME, &in_caps, &unconstrained, &input);
    assert_eq!(ours.info.chroma_site(), gst_video::VideoChromaSite::JPEG);
    assert_eq!(ours.path.as_deref(), Some(PATH_VIMAGE));

    let cosited = gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .field("chroma-site", "mpeg2")
        .build();
    let ours = convert_one(super::ELEMENT_NAME, &in_caps, &cosited, &input);
    assert_eq!(ours.info.chroma_site(), gst_video::VideoChromaSite::MPEG2);
    assert_eq!(ours.path.as_deref(), Some(PATH_FALLBACK));
}

/// `Plan::build` declines when a generate call returns an error, and the
/// element then converts on the fallback without a word. So ask for every
/// combination it claims. This does not check the type constants: the generate
/// calls accept values that name no layout.
#[test]
fn every_claimed_colour_conversion_is_generated() {
    use gst_video::{VideoColorMatrix, VideoColorRange, VideoColorimetry};

    init();

    for yuv in [
        VideoFormat::Nv12,
        VideoFormat::I420,
        VideoFormat::Yv12,
        VideoFormat::Uyvy,
        VideoFormat::Yuy2,
    ] {
        for matrix in [VideoColorMatrix::Bt601, VideoColorMatrix::Bt709] {
            for range in [VideoColorRange::Range16_235, VideoColorRange::Range0_255] {
                let colorimetry = VideoColorimetry::new(
                    range,
                    matrix,
                    gst_video::VideoTransferFunction::Bt709,
                    gst_video::VideoColorPrimaries::Bt709,
                );
                let yuv_info = VideoInfo::builder(yuv, 128, 64)
                    .colorimetry(&colorimetry)
                    .chroma_site(gst_video::VideoChromaSite::JPEG)
                    .build()
                    .expect("yuv info");
                let rgb_info = VideoInfo::builder(VideoFormat::Rgba, 128, 64)
                    .build()
                    .expect("rgb info");
                assert!(
                    Plan::build(&rgb_info, &yuv_info).is_some(),
                    "RGBA -> {yuv:?} {matrix:?} {range:?} was not generated"
                );
                assert!(
                    Plan::build(&yuv_info, &rgb_info).is_some(),
                    "{yuv:?} {matrix:?} {range:?} -> RGBA was not generated"
                );
            }
        }
    }
}

/// vImage sizes a subsampled chroma plane as half the frame, so an odd width or
/// height would leave a column or row unaccounted for. Such frames must take
/// the fallback, in every direction, and convert as `videoconvert` does.
#[test]
fn odd_sized_subsampled_frames_take_the_fallback() {
    init();

    // 4:2:0 needs both dimensions even; packed 4:2:2 only the width.
    let cases: &[(VideoFormat, VideoFormat, u32, u32)] = &[
        (VideoFormat::Rgba, VideoFormat::Nv12, 127, 64),
        (VideoFormat::Rgba, VideoFormat::Nv12, 128, 63),
        (VideoFormat::Rgba, VideoFormat::I420, 127, 63),
        (VideoFormat::Rgba, VideoFormat::Uyvy, 127, 64),
        (VideoFormat::Nv12, VideoFormat::Rgba, 127, 64),
        (VideoFormat::I420, VideoFormat::Rgba, 128, 63),
        (VideoFormat::Yuy2, VideoFormat::Rgba, 127, 64),
        (VideoFormat::I420, VideoFormat::Nv12, 127, 64),
        (VideoFormat::Nv12, VideoFormat::I420, 128, 63),
    ];

    for &(src, dst, width, height) in cases {
        let label = format!("{width}x{height} {src:?} -> {dst:?}");
        let in_info = VideoInfo::builder(src, width, height)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("input info");
        let out_caps = gst::Caps::builder("video/x-raw")
            .field("format", dst.to_str())
            .build();
        let in_caps = in_info.to_caps().expect("input caps");
        let input = source_buffer(&in_info);

        let ours = convert_one(super::ELEMENT_NAME, &in_caps, &out_caps, &input);
        assert_eq!(ours.path.as_deref(), Some(PATH_FALLBACK), "{label}");

        let exact_caps = ours.info.to_caps().expect("output caps");
        let theirs = convert_one("videoconvert", &in_caps, &exact_caps, &input);
        assert_frames_match(&label, &ours.info, &ours.buffer, &theirs.buffer, 0);
    }
}

/// An odd height is no obstacle to packed 4:2:2, which only shares chroma
/// horizontally.
#[test]
fn an_odd_height_is_fine_for_packed_422() {
    init();

    let rgba = VideoInfo::builder(VideoFormat::Rgba, 128, 63)
        .build()
        .expect("rgb info");
    for yuv in [VideoFormat::Uyvy, VideoFormat::Yuy2] {
        let yuv = VideoInfo::builder(yuv, 128, 63)
            .chroma_site(gst_video::VideoChromaSite::JPEG)
            .build()
            .expect("yuv info");
        let yuv = VideoInfo::from_caps(&yuv.to_caps().expect("caps")).expect("info");
        assert!(Plan::build(&rgba, &yuv).is_some(), "{:?}", yuv.format());
    }
}

/// A failed vImage call has to reach the bus with the conversion, the formats
/// and the code, not as a bare flow error.
#[test]
fn a_vimage_failure_is_posted_on_the_bus() {
    use gst::subclass::prelude::*;
    use std::sync::atomic::Ordering;

    init();

    let pipeline = gst::parse::launch(&format!(
        "videotestsrc num-buffers=1 ! video/x-raw,format=RGBA,width=128,height=64 \
         ! {} name=convert ! video/x-raw,format=NV12 ! fakesink",
        super::ELEMENT_NAME
    ))
    .expect("pipeline")
    .downcast::<gst::Pipeline>()
    .expect("a pipeline");
    pipeline
        .by_name("convert")
        .expect("converter")
        .downcast::<super::VImageConvert>()
        .expect("our type")
        .imp()
        .inject_error
        .store(-21773, Ordering::Relaxed);

    pipeline.set_state(gst::State::Playing).expect("play");
    let message = pipeline.bus().expect("bus").timed_pop_filtered(
        gst::ClockTime::from_seconds(10),
        &[gst::MessageType::Error, gst::MessageType::Eos],
    );
    pipeline.set_state(gst::State::Null).expect("null");

    let message = message.expect("neither an error nor EOS");
    let gst::MessageView::Error(error) = message.view() else {
        panic!("the failure was swallowed: {message:?}");
    };
    // The streaming thread posts its own error after ours; ours comes first.
    assert_eq!(
        error.error().message(),
        "vImage RGB to Y'CbCr from RGBA to NV12 failed: vImage error -21773"
    );
}

/// `gpu::configure_video_convert` reaches the element only through
/// `has_property("n-threads")`. Losing that property would silently drop the
/// fallback back to single-threaded conversion.
#[test]
fn element_exposes_n_threads_for_configure_video_convert() {
    init();

    let element = gst::ElementFactory::make(super::ELEMENT_NAME)
        .build()
        .expect("element must be registered");
    assert!(element.has_property("n-threads"));
    assert_eq!(
        element.property::<u32>("n-threads"),
        1,
        "the default must match videoconvert's, or configure_video_convert \
         would be raising it from a different baseline"
    );

    crate::gpu::configure_video_convert(&element);
    assert_eq!(
        element.property::<u32>("n-threads"),
        crate::gpu::video_convert_threads()
    );
}

/// Same caps on both sides must go straight through, whatever the input
/// carries. If this regresses, an element asked only to pass frames through
/// starts converting them, and `conversion-path` names an engine that is doing
/// nothing.
#[test]
fn identical_caps_pass_straight_through() {
    init();

    let progressive = |format, width, height| {
        VideoInfo::builder(format, width, height)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("info")
    };
    let cases = [
        (progressive(VideoFormat::Nv12, 128, 64), None),
        (progressive(VideoFormat::I420, 1920, 1080), None),
        // RGB caps naming a siting: the label must not force a conversion.
        (
            progressive(VideoFormat::Rgba, 1920, 1080),
            Some(("chroma-site", "mpeg2")),
        ),
        (
            progressive(VideoFormat::Uyvy, 1920, 1080),
            Some(("interlace-mode", "interleaved")),
        ),
    ];
    for (info, extra) in cases {
        let mut caps = info.to_caps().expect("caps");
        if let Some((field, value)) = extra {
            caps.make_mut()
                .structure_mut(0)
                .expect("structure")
                .set(field, value);
        }
        let ours = convert_one(
            super::ELEMENT_NAME,
            &caps,
            &gst::Caps::builder("video/x-raw").build(),
            &source_buffer(&info),
        );
        assert_eq!(ours.info.format(), info.format(), "{caps}");
        assert_eq!(
            ours.path.as_deref(),
            Some(PATH_PASSTHROUGH),
            "{caps} was converted instead of passed through"
        );
    }
}

/// Run a `gst::parse::launch` description with `CONVERT` standing for the
/// element under test, named `convert`, and an appsink named `sink`. Returns
/// the first sample, its caps, and the conversion path.
fn launch_one(label: &str, launch: &str) -> (Option<gst::Sample>, String) {
    let pipeline = gst::parse::launch(&launch.replace("CONVERT", super::ELEMENT_NAME))
        .unwrap_or_else(|e| panic!("{label}: {e}"))
        .downcast::<gst::Pipeline>()
        .expect("pipeline");
    let convert = pipeline.by_name("convert").expect("convert");
    let sink = pipeline
        .by_name("sink")
        .expect("sink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink");

    pipeline.set_state(gst::State::Playing).expect("play");
    let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(10));
    // Read before NULL: `stop()` drops the negotiated state.
    let path = convert.property::<String>("conversion-path");
    pipeline.set_state(gst::State::Null).expect("null");
    (sample, path)
}

/// What an AVFoundation camera sends: format, size and rate, with no pixel
/// aspect ratio, interlace mode or colorimetry. `capssetter` strips the caps
/// to that.
const CAMERA: &str =
    "videotestsrc num-buffers=1 ! video/x-raw,format=NV12,width=1920,height=1080 ! \
     capssetter replace=true \
       caps=\"video/x-raw,format=NV12,width=1920,height=1080,framerate=30/1\"";

/// Caps a source leaves incomplete must still pass straight through.
/// Filling in a field on the output side makes the caps differ, and a copy of
/// every frame, in system memory, or through the CPU for GL memory, would
/// follow unless the frames are recognised as the same.
#[test]
fn input_without_pixel_aspect_ratio_passes_through() {
    init();

    for (label, launch) in [
        (
            "system memory",
            format!("{CAMERA} ! CONVERT name=convert ! video/x-raw ! appsink name=sink sync=false"),
        ),
        (
            "GL memory",
            "videotestsrc num-buffers=1 ! video/x-raw,format=RGBA,width=64,height=64 ! glupload ! \
             capssetter replace=true caps=\"video/x-raw(memory:GLMemory),format=RGBA,\
               width=64,height=64,framerate=30/1,texture-target=2D\" ! \
             CONVERT name=convert ! \
             video/x-raw(memory:GLMemory),pixel-aspect-ratio=[1/2,2/1] ! \
             gldownload ! video/x-raw,format=RGBA ! appsink name=sink sync=false"
                .to_string(),
        ),
    ] {
        let (sample, path) = launch_one(label, &launch);
        assert!(sample.is_some(), "{label}: no output");
        assert_eq!(
            path, PATH_PASSTHROUGH,
            "{label} without a pixel aspect ratio was converted"
        );
    }
}

/// A consumer that requires a field the input left out must receive it,
/// written into the output caps, as `videoconvert` does. Where the field's
/// value is the input's default the frames still pass through; where it
/// differs they are converted.
#[test]
fn a_field_the_peer_requires_is_written_into_the_output() {
    init();

    for (field, value, expected_path) in [
        ("pixel-aspect-ratio", "1/1", PATH_PASSTHROUGH),
        ("interlace-mode", "progressive", PATH_PASSTHROUGH),
        // 1080p without colorimetry means bt709.
        ("colorimetry", "bt709", PATH_PASSTHROUGH),
        ("colorimetry", "bt601", PATH_FALLBACK),
    ] {
        let label = format!("{field}={value}");
        let (sample, path) = launch_one(
            &label,
            &format!(
                "{CAMERA} ! CONVERT name=convert ! \
                 appsink name=sink sync=false caps=\"video/x-raw,{field}={value}\""
            ),
        );
        let sample = sample.unwrap_or_else(|| panic!("{label}: no output"));
        let caps = sample.caps().expect("caps");
        let written = caps
            .structure(0)
            .and_then(|s| s.value(field).ok())
            .map(|v| v.serialize().expect("serialize").to_string());
        assert_eq!(written.as_deref(), Some(value), "{label}: output {caps}");
        assert_eq!(path, expected_path, "{label}");
    }
}

/// Interlaced frames need field-aware chroma handling that vImage's
/// frame-at-a-time calls lack, so every pair, including those vImage has a
/// path for when progressive, must run on the fallback and match
/// `videoconvert` exactly.
#[test]
fn interlaced_input_takes_the_fallback() {
    init();

    for (src, dst) in [
        (VideoFormat::I420, VideoFormat::Nv12),
        (VideoFormat::Nv12, VideoFormat::Rgba),
        (VideoFormat::Uyvy, VideoFormat::Bgra),
        (VideoFormat::Rgba, VideoFormat::I420),
    ] {
        let progressive = VideoInfo::builder(src, 1920, 1080)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("info");
        let mut in_caps = progressive.to_caps().expect("caps");
        in_caps
            .make_mut()
            .structure_mut(0)
            .expect("structure")
            .set("interlace-mode", "interleaved");
        let input = source_buffer(&progressive);
        let out_caps = gst::Caps::builder("video/x-raw")
            .field("format", dst.to_str())
            .build();

        let ours = convert_one(super::ELEMENT_NAME, &in_caps, &out_caps, &input);
        let label = format!("interlaced {src:?} -> {dst:?}");
        assert_eq!(ours.path.as_deref(), Some(PATH_FALLBACK), "{label}");
        assert!(
            ours.info.is_interlaced(),
            "{label}: output lost interlacing"
        );

        let exact_caps = ours.info.to_caps().expect("output caps");
        let theirs = convert_one("videoconvert", &in_caps, &exact_caps, &input);
        assert_frames_match(&label, &ours.info, &ours.buffer, &theirs.buffer, 0);
    }
}

/// Caps features must link wherever `videoconvert` links them. Field-per-buffer
/// interlacing (`format:Interlaced`) is system memory and converts; GL memory
/// cannot be mapped here and may only pass through.
#[test]
fn caps_features_link_like_videoconvert() {
    init();

    let with_features = |caps: gst::Caps, features: &[&str]| {
        let mut caps = caps;
        caps.make_mut()
            .set_features(0, Some(gst::CapsFeatures::new(features.iter().copied())));
        caps
    };

    let fields = VideoInfo::builder(VideoFormat::Uyvy, 1920, 1080)
        .fps(gst::Fraction::new(30, 1))
        .interlace_mode(gst_video::VideoInterlaceMode::Alternate)
        .build()
        .expect("alternate info");
    let in_caps = with_features(
        fields.to_caps().expect("caps"),
        &[gst_video::CAPS_FEATURE_FORMAT_INTERLACED],
    );
    let out_caps = with_features(
        gst::Caps::builder("video/x-raw")
            .field("format", "NV12")
            .build(),
        &[gst_video::CAPS_FEATURE_FORMAT_INTERLACED],
    );
    let input = gst::Buffer::with_size(fields.size()).expect("field buffer");
    let ours = convert_one(super::ELEMENT_NAME, &in_caps, &out_caps, &input);
    assert_eq!(ours.info.format(), VideoFormat::Nv12, "field-per-buffer");
    assert_eq!(
        ours.path.as_deref(),
        Some(PATH_FALLBACK),
        "field-per-buffer"
    );

    let gl = VideoInfo::builder(VideoFormat::Rgba, 1920, 1080)
        .fps(gst::Fraction::new(30, 1))
        .build()
        .expect("gl info");
    let gl_caps = with_features(gl.to_caps().expect("caps"), &["memory:GLMemory"]);
    let input = gst::Buffer::with_size(gl.size()).expect("gl buffer");
    let ours = convert_one(super::ELEMENT_NAME, &gl_caps, &gl_caps, &input);
    assert_eq!(ours.path.as_deref(), Some(PATH_PASSTHROUGH), "GL memory");

    // What the element offers downstream for each input: any format other
    // than the input's means it is willing to convert.
    let offers_conversion = |caps: &gst::Caps| {
        let input_format = caps
            .structure(0)
            .and_then(|s| s.get::<&str>("format").ok())
            .expect("input format");
        let element = gst::ElementFactory::make(super::ELEMENT_NAME)
            .build()
            .expect("element");
        // A capsfilter answers a caps query with its caps even when stopped;
        // an appsrc does not.
        let upstream = gst::ElementFactory::make("capsfilter")
            .property("caps", caps)
            .build()
            .expect("capsfilter");
        let bin = gst::Pipeline::new();
        bin.add_many([&upstream, &element]).expect("add");
        upstream.link(&element).expect("link");
        element
            .static_pad("src")
            .expect("src pad")
            .query_caps(None)
            .iter()
            .any(|s| s.get::<&str>("format").ok() != Some(input_format))
    };
    assert!(offers_conversion(&in_caps), "field-per-buffer must convert");
    assert!(
        !offers_conversion(&gl_caps),
        "GL memory cannot be mapped here and must only pass through"
    );
}

/// Peak signal-to-noise ratio of two RGBA frames over the colour channels, in
/// dB. Higher is closer; identical frames give 99.
fn psnr_rgb(info: &VideoInfo, a: &gst::Buffer, b: &gst::Buffer) -> f64 {
    let a = gst_video::VideoFrameRef::from_buffer_ref_readable(a.as_ref(), info).expect("map a");
    let b = gst_video::VideoFrameRef::from_buffer_ref_readable(b.as_ref(), info).expect("map b");
    let (a_data, b_data) = (
        a.plane_data(0).expect("plane a"),
        b.plane_data(0).expect("plane b"),
    );
    let stride = a.plane_stride()[0] as usize;
    let (mut squared, mut samples) = (0f64, 0f64);
    for y in 0..info.height() as usize {
        for x in 0..info.width() as usize {
            for c in 0..3 {
                let idx = y * stride + x * 4 + c;
                let delta = a_data[idx] as f64 - b_data[idx] as f64;
                squared += delta * delta;
                samples += 1.0;
            }
        }
    }
    if squared == 0.0 {
        99.0
    } else {
        10.0 * (255.0f64 * 255.0 * samples / squared).log10()
    }
}

/// Decoded HD video is left-cosited (`mpeg2`), and vImage treats it as
/// centred. On hard colour edges that costs up to about 1.3 dB against
/// `videoconvert`, measured on colour bars at 1080p; this bounds it at 2 dB so
/// a real regression (a swapped chroma plane, a half-height chroma) still
/// fails by a wide margin. On smooth content vImage is the closer of the two,
/// so only the bars are checked.
#[test]
fn cosited_yuv_input_stays_close_to_videoconvert() {
    init();

    const MAX_LOSS_DB: f64 = 2.0;
    let (width, height) = (1920, 1080);

    let rgba = VideoInfo::builder(VideoFormat::Rgba, width, height)
        .fps(gst::Fraction::new(30, 1))
        .build()
        .expect("rgba info");
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc num-buffers=1 pattern=smpte ! \
         video/x-raw,format=RGBA,width={width},height={height},framerate=30/1 ! \
         appsink name=sink sync=false"
    ))
    .expect("source pipeline")
    .downcast::<gst::Pipeline>()
    .expect("pipeline");
    let sink = pipeline
        .by_name("sink")
        .expect("sink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink");
    pipeline.set_state(gst::State::Playing).expect("play");
    let truth = sink
        .try_pull_sample(gst::ClockTime::from_seconds(10))
        .expect("bars frame")
        .buffer()
        .expect("bars buffer")
        .copy();
    pipeline.set_state(gst::State::Null).expect("null");

    for format in [VideoFormat::Nv12, VideoFormat::Yuy2] {
        let mut yuv_caps = VideoInfo::builder(format, width, height)
            .fps(gst::Fraction::new(30, 1))
            .build()
            .expect("yuv info")
            .to_caps()
            .expect("yuv caps");
        yuv_caps.make_mut().set("chroma-site", "mpeg2");
        let rgba_caps = rgba.to_caps().expect("rgba caps");

        // Encoded by `videoconvert` with the same siting it is decoded with,
        // so the reference decoder starts from a matched source.
        let yuv = convert_one("videoconvert", &rgba_caps, &yuv_caps, &truth).buffer;
        let ours = convert_one(super::ELEMENT_NAME, &yuv_caps, &rgba_caps, &yuv);
        let reference = convert_one("videoconvert", &yuv_caps, &rgba_caps, &yuv);

        assert_eq!(
            ours.path.as_deref(),
            Some(PATH_VIMAGE),
            "{format:?} did not take the vImage path"
        );

        let ours_db = psnr_rgb(&rgba, &ours.buffer, &truth);
        let reference_db = psnr_rgb(&rgba, &reference.buffer, &truth);
        assert!(
            ours_db >= reference_db - MAX_LOSS_DB,
            "{format:?}: vImage is {ours_db:.2} dB from the source, videoconvert \
             {reference_db:.2} dB; the gap is more than the {MAX_LOSS_DB} dB that \
             unsited chroma upsampling explains"
        );
    }
}

/// A convert front asks the converter's sink pad what it takes, and the pad
/// answers from the converter's own caps transform. The planner must reach the
/// same decision from either converter, whatever memory is on either side.
#[test]
fn the_planner_decides_the_same_for_either_converter() {
    use crate::gst::video_adapt::{self, Adapter, Consumer, VIDEO_CONVERT_FACTORY};
    use std::str::FromStr;

    init();
    let caps = |s: &str| gst::Caps::from_str(s).expect("valid caps");
    let decide = |factory: &str, downstream: &str, producer: &str, subsampled: bool| {
        let convert = gst::ElementFactory::make(factory)
            .build()
            .expect("converter");
        let filter = gst::ElementFactory::make("capsfilter")
            .property("caps", caps(downstream))
            .build()
            .expect("capsfilter");
        convert.link(&filter).expect("link");
        let takes = convert.static_pad("sink").expect("sink").query_caps(None);
        let consumer = if subsampled {
            Consumer::ExactlySubsampled(&takes)
        } else {
            Consumer::Exactly(&takes)
        };
        video_adapt::decide(&caps(producer), consumer, |_| true)
    };

    let downstream = [
        "video/x-raw",
        "video/x-raw, format=NV12",
        "video/x-raw(memory:GLMemory), format=NV12",
        "video/x-raw(memory:GLMemory), format=NV12; video/x-raw, format=NV12",
    ];
    let producers = [
        "video/x-raw, format=RGBA",
        "video/x-raw, format=NV12",
        "video/x-raw(memory:GLMemory), format=NV12",
        "video/x-raw(memory:GLMemory), format=RGBA, width=64, height=64",
        "video/x-raw(memory:CUDAMemory), format=NV12",
        "video/x-raw(memory:D3D11Memory), format=NV12",
    ];
    let mut downloads = 0;
    let mut gpu_nv12 = 0;
    for subsampled in [false, true] {
        for downstream in downstream {
            for producer in producers {
                let ours = decide(super::ELEMENT_NAME, downstream, producer, subsampled);
                assert_eq!(
                    ours,
                    decide(VIDEO_CONVERT_FACTORY, downstream, producer, subsampled),
                    "{producer} into a converter feeding {downstream}, subsampled {subsampled}"
                );
                downloads +=
                    usize::from(matches!(&ours, Ok(chain) if chain.contains(&Adapter::GlDownload)));
                gpu_nv12 +=
                    usize::from(matches!(&ours, Ok(chain) if chain.contains(&Adapter::GlToNv12)));
            }
        }
    }
    assert!(downloads > 0, "no case called for a download");
    assert!(gpu_nv12 > 0, "no case called for NV12 on the GPU");
}

/// The output `factory` negotiates for `in_caps` with a peer that accepts
/// `peer`, or `None` if they do not agree. Caps only; no frame is converted.
fn negotiated_output(factory: &str, in_caps: &gst::Caps, peer: &gst::Caps) -> Option<VideoInfo> {
    let make = |name: &str| gst::ElementFactory::make(name).build().expect(name);
    let (convert, filter, sink) = (make(factory), make("capsfilter"), make("fakesink"));
    filter.set_property("caps", peer);
    sink.set_property("async", false);
    let pipeline = gst::Pipeline::new();
    pipeline.add_many([&convert, &filter, &sink]).expect("add");
    gst::Element::link_many([&convert, &filter, &sink]).expect("link");
    pipeline.set_state(gst::State::Playing).expect("play");

    let pad = convert.static_pad("sink").expect("sink pad");
    pad.send_event(gst::event::StreamStart::new("negotiation"));
    let accepted = pad.send_event(gst::event::Caps::new(in_caps));
    let caps = accepted
        .then(|| convert.static_pad("src").expect("src pad").current_caps())
        .flatten();
    pipeline.set_state(gst::State::Null).expect("null");
    caps.map(|caps| VideoInfo::from_caps(&caps).expect("raw caps"))
}

/// Every source format, into a range of peers, must be given the output
/// `videoconvert` would give it: format, colorimetry and chroma siting. This
/// element replaces `videoconvert` on macOS, so any other choice changes what
/// an encoder or a mixer is handed. The two intended differences are spelled
/// out in the loop.
#[test]
fn output_choice_matches_videoconvert_for_every_source_format() {
    init();
    let peers: Vec<gst::Caps> = [
        "",
        // What vtenc, x264enc and x265enc offer.
        "format={AYUV64,UYVY,NV12,I420,P010_10LE,ARGB64_BE,RGBA64_LE}",
        "format={I420,YV12,Y42B,Y444,NV12,GRAY8}",
        "format={I420,Y444,Y42B,I420_10LE,Y444_10LE,I422_10LE}",
        "format={RGBA,BGRA}",
        "format=NV12",
        "format=I420",
        "format=UYVY",
        "format=P010_10LE",
        "format=RGBA",
        "format=BGRx",
        "format=NV12,colorimetry=bt709",
        "format=NV12,chroma-site=jpeg",
    ]
    .iter()
    .map(|fields| {
        let sep = if fields.is_empty() { "" } else { "," };
        format!("video/x-raw{sep}{fields}")
            .parse()
            .expect("peer caps")
    })
    .collect();

    let depth = |info: &VideoInfo| info.format_info().depth().iter().copied().max();
    let family = |info: &VideoInfo| (info.is_rgb(), info.is_yuv(), info.is_gray());
    let mut compared = 0;
    let mut mismatches = Vec::new();

    for format in VideoFormat::iter_raw() {
        let format_info = gst_video::VideoFormatInfo::from_format(format);
        let colorimetries: &[&str] = if format_info.is_yuv() {
            &["", "bt601", "bt709", "bt2100-hlg", "1:3:5:1"]
        } else if format_info.is_rgb() {
            &["", "sRGB", "1:1:5:1"]
        } else {
            &[""]
        };
        for &colorimetry in colorimetries {
            for (width, height) in [(1920, 1080), (640, 360)] {
                let mut in_caps = gst::Caps::builder("video/x-raw")
                    .field("format", format.to_str())
                    .field("width", width)
                    .field("height", height)
                    .field("framerate", gst::Fraction::new(30, 1));
                if !colorimetry.is_empty() {
                    in_caps = in_caps.field("colorimetry", colorimetry);
                }
                let in_caps = in_caps.build();
                let Ok(input) = VideoInfo::from_caps(&in_caps) else {
                    continue;
                };

                for peer in &peers {
                    let stock = negotiated_output("videoconvert", &in_caps, peer);
                    let ours = negotiated_output(super::ELEMENT_NAME, &in_caps, peer);
                    let (stock, ours) = match (stock, ours) {
                        (Some(stock), Some(ours)) => (stock, ours),
                        (None, None) => continue,
                        (stock, ours) => {
                            mismatches.push(format!(
                                "{in_caps} -> {peer}: videoconvert negotiates {}, ours {}",
                                stock.is_some(),
                                ours.is_some()
                            ));
                            continue;
                        }
                    };
                    compared += 1;

                    // Difference 1: an 8-bit source is not widened when the
                    // peer also takes 8 bits.
                    let not_widened = depth(&input) <= Some(8)
                        && depth(&stock) > Some(8)
                        && depth(&ours) <= Some(8);
                    // Difference 2: RGB to subsampled Y'CbCr is left-sited.
                    let left_sited = input.is_rgb()
                        && ours.is_yuv()
                        && ours.format_info().w_sub().iter().any(|&n| n > 0)
                        && ours.chroma_site() == gst_video::VideoChromaSite::MPEG2;

                    let mut differs = Vec::new();
                    if ours.format() != stock.format() && !not_widened {
                        differs.push("format");
                    }
                    if ours.colorimetry() != stock.colorimetry() && family(&ours) == family(&stock)
                    {
                        differs.push("colorimetry");
                    }
                    if ours.chroma_site() != stock.chroma_site() && !left_sited && !not_widened {
                        differs.push("chroma-site");
                    }
                    if !differs.is_empty() {
                        mismatches.push(format!(
                            "{in_caps} -> {peer}: {differs:?} videoconvert {:?} {} {:?}, \
                             ours {:?} {} {:?}",
                            stock.format(),
                            stock.colorimetry(),
                            stock.chroma_site(),
                            ours.format(),
                            ours.colorimetry(),
                            ours.chroma_site(),
                        ));
                    }
                }
            }
        }
    }

    assert!(compared > 1000, "only {compared} negotiations compared");
    assert!(
        mismatches.is_empty(),
        "{} of {compared} differ from videoconvert:\n{}",
        mismatches.len(),
        mismatches
            .iter()
            .step_by((mismatches.len() / 40).max(1))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
