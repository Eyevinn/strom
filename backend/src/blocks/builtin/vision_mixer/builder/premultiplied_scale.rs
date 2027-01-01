//! Sizing of a premultiplied DSK on the CPU mixer.
//!
//! A premultiplied picture can be resampled as it is. A straight-alpha one
//! cannot without weighting by alpha, which `compositor` does not do: its
//! resize blends the black of transparent pixels into the graphic's edges
//! (#822). So the input is scaled to the size it has on program before
//! `stromunpremultiply`, and `compositor` has nothing left to resize.
//!
//! The target keeps the input's aspect, and the pad centres it (its
//! `sizing-policy` is `keep-aspect-ratio`). Nothing is painted around it:
//! `videoscale`'s borders are opaque black.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

use crate::blocks::BlockBuildError;

/// The largest size with the picture's display aspect that fits in `dst`, in
/// square pixels. One side is always that of `dst`, which `compositor` then
/// maps 1:1 whatever its own rounding.
fn fit_size(src: (u32, u32), par: (i32, i32), dst: (u32, u32)) -> (u32, u32) {
    let aspect_w = u128::from(src.0) * par.0.max(1) as u128;
    let aspect_h = u128::from(src.1) * par.1.max(1) as u128;
    let (dst_w, dst_h) = (u128::from(dst.0), u128::from(dst.1));
    if aspect_w == 0 || aspect_h == 0 {
        return dst;
    }
    let rounded = |num: u128, den: u128| ((num + den / 2) / den).max(1) as u32;
    if aspect_w * dst_h >= dst_w * aspect_h {
        (dst.0, rounded(dst_w * aspect_h, aspect_w).min(dst.1))
    } else {
        (rounded(dst_h * aspect_w, aspect_h).min(dst.0), dst.1)
    }
}

/// Have `scale` (a `videoscale`) bring whatever arrives to its fitted size in
/// `program`, by setting the caps of `filter`, the `capsfilter` behind it, on
/// each CAPS event. Input at program size passes through.
pub(super) fn follow_input_caps(
    scale: &gst::Element,
    filter: &gst::Element,
    program: (u32, u32),
) -> Result<(), BlockBuildError> {
    // Borders would be opaque; a rounded fit must not add a line of them.
    scale.set_property("add-borders", false);
    let sink = scale
        .static_pad("sink")
        .ok_or_else(|| BlockBuildError::ElementCreation("videoscale has no sink pad".to_string()))?;
    let filter = filter.downgrade();
    // Per CAPS event, before `videoscale` negotiates with it.
    sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gst::PadProbeData::Event(ref event)) = info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Caps(caps_event) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let (Some(filter), Ok(video)) = (
            filter.upgrade(),
            gst_video::VideoInfo::from_caps(caps_event.caps()),
        ) else {
            return gst::PadProbeReturn::Ok;
        };
        let par = video.par();
        let (width, height) = fit_size(
            (video.width(), video.height()),
            (par.numer(), par.denom()),
            program,
        );
        let caps = gst::Caps::builder("video/x-raw")
            .field("width", width as i32)
            .field("height", height as i32)
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .build();
        if filter.property::<gst::Caps>("caps") != caps {
            filter.set_property("caps", &caps);
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::fit_size;

    #[test]
    fn fit_keeps_the_aspect_and_fills_one_side() {
        let program = (320, 180);
        let square = (1, 1);
        assert_eq!(fit_size((160, 120), square, program), (240, 180));
        assert_eq!(fit_size((320, 180), square, program), (320, 180));
        assert_eq!(fit_size((1920, 1080), square, program), (320, 180));
        assert_eq!(fit_size((400, 100), square, program), (320, 80));
        assert_eq!(fit_size((100, 400), square, program), (45, 180));
        // Anamorphic 16:9.
        assert_eq!(fit_size((720, 576), (64, 45), program), (320, 180));
    }
}
