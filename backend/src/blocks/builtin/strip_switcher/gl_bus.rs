//! The GPU backend's GL chains: one upload per input (#1625), and behind each
//! bus selector the GPU scaler and the download (#1601).
//!
//! `docs/UPSTREAM_NOTES.md` (Switching) records a lock cycle in GStreamer's
//! `input-selector` that an earlier layout with the selectors on GPU memory hit.
//! The block's workaround is a leaky queue in front of every selector sink pad
//! and one behind the selector, and `sync-streams` off. The `gpu` backend keeps
//! that topology and carries GL memory through it, the queues in front of the
//! selectors included. The `cpu` backend builds none of this.
//!
//! ```text
//! queue_i -> input_i -> upload_i (glupload) -> glconvert_i (glcolorconvert) -> glcaps_i -> tee_i
//! tee_i -> <bus>_queue_i (leaky) -> selector.sink_i
//! selector -> selector_q (leaky) -> <bus>_glscale (glcolorscale) -> <bus>_glfit (capsfilter)
//!          -> <bus>_gldownload -> <bus>_convert -> <bus>_scale (videoscale, add-borders)
//!          -> <bus>_rate -> <bus>_caps                                    => pgm_out / prv_out
//! ```
//!
//! The gate (`input_gate`) is in front of the upload, so a hidden input is
//! never uploaded. What the producer needs in front of `glupload`
//! (`cudadownload` for CUDA memory, which outputs GL memory) is spliced in
//! behind the gate by [`gl_input_front`].
//!
//! An input whose caps state no pixel aspect ratio is given 1/1 on its way into
//! `glupload` ([`state_square_pixels`]). Without it the GL converter takes the
//! lowest value of the range downstream offers, the strip mixer computes a tile
//! of no width and the outputs show no picture (`docs/UPSTREAM_NOTES.md`).
//!
//! # Scaling keeps the aspect ratio
//!
//! `glcolorscale` has no borders, and a fixed-size filter behind it would
//! stretch an input whose shape is not the program's. So the GL scaler takes the
//! largest size that keeps the input's shape and fits in the program size
//! ([`fit_size`]), the frame is downloaded at that size, and `videoscale` with
//! `add-borders` adds the borders in system memory at program size. The size is
//! set in `<bus>_glfit` when a CAPS event reaches `<bus>_glscale` ([`install`]),
//! which happens on every cut to an input of another size.
//!
//! The CAPS probe is an event probe, not a buffer probe: it runs once per caps
//! change and takes no lock of its own. The only lock it touches is the
//! capsfilter's object lock for the length of a property set. It runs on the
//! streaming thread behind `selector_q`, so it never runs under the selector's
//! lock or the lock `InputGates::cut` holds, and nothing a streaming thread takes
//! while a cut holds a lock was added (#1585).

use super::builder::make;
use crate::blocks::BlockBuildError;
use crate::gst::gl_input_front;
use crate::gst::thumbnail_tap::fit_size;
use gstreamer as gst;
use gstreamer::prelude::*;
use strom_types::element::ElementPadRef;

/// The GL chain of one input, behind `input` (its `input_<i>`): `glupload`,
/// `glcolorconvert` and an RGBA capsfilter, which the strip's mixer and the GL
/// scaler both take, so no branch converts again. Returns the id of the element
/// that feeds the input's branches.
pub(super) fn input_feed(
    instance_id: &str,
    input_index: usize,
    input: &gst::Element,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<String, BlockBuildError> {
    let input_id = format!("{}:input_{}", instance_id, input_index);
    let up_id = format!("{}:upload_{}", instance_id, input_index);
    let cc_id = format!("{}:glconvert_{}", instance_id, input_index);
    let caps_id = format!("{}:glcaps_{}", instance_id, input_index);
    let upload = make("glupload", &up_id)?;
    let convert = make("glcolorconvert", &cc_id)?;
    let caps = gst::ElementFactory::make("capsfilter")
        .name(&caps_id)
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .features(["memory:GLMemory"])
                .field("format", "RGBA")
                .build(),
        )
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", caps_id, e)))?;
    if let Some(sink) = input.static_pad("sink") {
        gl_input_front::install(
            &sink,
            &upload,
            &format!("Strip Switcher input {}", input_index),
        );
    }
    state_square_pixels(&upload);
    for (from, to) in [(&input_id, &up_id), (&up_id, &cc_id), (&cc_id, &caps_id)] {
        links.push((
            ElementPadRef::pad(from, "src"),
            ElementPadRef::pad(to, "sink"),
        ));
    }
    elements.push((up_id, upload));
    elements.push((cc_id, convert));
    elements.push((caps_id.clone(), caps));
    Ok(caps_id)
}

/// Give the caps that reach `upload` a pixel aspect ratio of 1/1 when they
/// state none. Caps that state one keep it. An event probe: it runs once per
/// caps change, not per buffer.
fn state_square_pixels(upload: &gst::Element) {
    let Some(sink) = upload.static_pad("sink") else {
        return;
    };
    sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        let Some(gst::PadProbeData::Event(ref event)) = info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Caps(c) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        if let Some(caps) = with_square_pixels(c.caps()) {
            info.data = Some(gst::PadProbeData::Event(gst::event::Caps::new(&caps)));
        }
        gst::PadProbeReturn::Ok
    });
}

/// `caps` with a pixel aspect ratio of 1/1, or `None` when they state one.
fn with_square_pixels(caps: &gst::CapsRef) -> Option<gst::Caps> {
    if caps.structure(0)?.has_field("pixel-aspect-ratio") {
        return None;
    }
    let mut caps = caps.to_owned();
    caps.get_mut()?
        .structure_mut(0)?
        .set("pixel-aspect-ratio", gst::Fraction::new(1, 1));
    Some(caps)
}

/// The chain behind a bus's `selector_q`: the GL scaler, the capsfilter that
/// sets its size, and `gldownload`. `bounds` is the program size. Returns the
/// element ids in link order, for the caller to put between `selector_q` and
/// `<bus>_convert`.
pub(super) fn scale_and_download(
    instance_id: &str,
    bus_prefix: &str,
    bounds: (u32, u32),
    elements: &mut Vec<(String, gst::Element)>,
) -> Result<Vec<String>, BlockBuildError> {
    let scale_id = format!("{}:{}_glscale", instance_id, bus_prefix);
    let fit_id = format!("{}:{}_glfit", instance_id, bus_prefix);
    let down_id = format!("{}:{}_gldownload", instance_id, bus_prefix);
    let scale = make("glcolorscale", &scale_id)?;
    // Open until the first CAPS event sets the size.
    let fit = gst::ElementFactory::make("capsfilter")
        .name(&fit_id)
        .property("caps", gl_caps(None))
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", fit_id, e)))?;
    install(&scale, &fit, bounds);
    let download = make("gldownload", &down_id)?;
    elements.push((scale_id.clone(), scale));
    elements.push((fit_id.clone(), fit));
    elements.push((down_id.clone(), download));
    Ok(vec![scale_id, fit_id, down_id])
}

/// The caps `<bus>_glfit` holds: GL memory, at `size` when there is one. With
/// `square` the pixel aspect ratio is set to 1/1, for an input that has another.
fn gl_caps(size: Option<(u32, u32, bool)>) -> gst::Caps {
    let mut builder = gst::Caps::builder("video/x-raw").features(["memory:GLMemory"]);
    if let Some((w, h, square)) = size {
        builder = builder.field("width", w as i32).field("height", h as i32);
        if square {
            builder = builder.field("pixel-aspect-ratio", gst::Fraction::new(1, 1));
        }
    }
    builder.build()
}

/// Set `fit`'s caps to the aspect-keeping size when a CAPS event reaches
/// `scale`'s sink pad, before `scale` negotiates its output. The probe holds the
/// capsfilter weakly (ADR-003).
fn install(scale: &gst::Element, fit: &gst::Element, bounds: (u32, u32)) {
    let Some(sink) = scale.static_pad("sink") else {
        return;
    };
    let fit = fit.downgrade();
    sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(event)) = &info.data {
            if let gst::EventView::Caps(c) = event.view() {
                if let (Some(fit), Some(size)) = (fit.upgrade(), size_for(c.caps(), bounds)) {
                    fit.set_property("caps", gl_caps(Some(size)));
                }
            }
        }
        gst::PadProbeReturn::Ok
    });
}

/// The size `<bus>_glfit` takes for an input of `caps`, and whether the pixel
/// aspect ratio has to be set to 1/1. `None` when the caps have no size.
fn size_for(caps: &gst::CapsRef, bounds: (u32, u32)) -> Option<(u32, u32, bool)> {
    let s = caps.structure(0)?;
    let w = u32::try_from(s.get::<i32>("width").ok()?).ok()?;
    let h = u32::try_from(s.get::<i32>("height").ok()?).ok()?;
    let par = s
        .get::<gst::Fraction>("pixel-aspect-ratio")
        .map(|f| (f.numer(), f.denom()))
        .unwrap_or((1, 1));
    let par_u = (
        u32::try_from(par.0).unwrap_or(1),
        u32::try_from(par.1).unwrap_or(1),
    );
    let (fw, fh) = fit_size((w, h), par_u, bounds);
    Some((fw, fh, par != (1, 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(w: i32, h: i32, par: Option<(i32, i32)>) -> gst::Caps {
        gst::init().unwrap();
        let mut b = gst::Caps::builder("video/x-raw")
            .features(["memory:GLMemory"])
            .field("width", w)
            .field("height", h);
        if let Some((n, d)) = par {
            b = b.field("pixel-aspect-ratio", gst::Fraction::new(n, d));
        }
        b.build()
    }

    #[test]
    fn an_input_of_the_programs_shape_is_scaled_to_the_program() {
        assert_eq!(
            size_for(&caps(1920, 1080, None), (1280, 720)),
            Some((1280, 720, false))
        );
    }

    /// 4:3 into 16:9 is pillarboxed, never stretched: the scaler's size keeps 4:3
    /// and the borders are added behind the download.
    #[test]
    fn another_shape_keeps_its_aspect_ratio() {
        assert_eq!(
            size_for(&caps(1440, 1080, Some((1, 1))), (1280, 720)),
            Some((960, 720, false))
        );
        // 21:9 into 16:9 is letterboxed.
        assert_eq!(
            size_for(&caps(2560, 1080, None), (1280, 720)),
            Some((1280, 540, false))
        );
    }

    /// An anamorphic input is fitted by the shape it is shown in, and leaves the
    /// scaler with square pixels.
    #[test]
    fn a_pixel_aspect_ratio_is_part_of_the_shape() {
        assert_eq!(
            size_for(&caps(960, 720, Some((4, 3))), (1280, 720)),
            Some((1280, 720, true))
        );
    }

    #[test]
    fn caps_without_a_size_give_none() {
        gst::init().unwrap();
        let c = gst::Caps::builder("video/x-raw").build();
        assert_eq!(size_for(&c, (1280, 720)), None);
    }

    #[test]
    fn only_caps_without_a_pixel_aspect_ratio_are_given_square_pixels() {
        let added = with_square_pixels(&caps(320, 180, None))
            .expect("a ratio is added");
        let par = added
            .structure(0)
            .unwrap()
            .get::<gst::Fraction>("pixel-aspect-ratio")
            .unwrap();
        assert_eq!(par, gst::Fraction::new(1, 1));
        assert!(with_square_pixels(&caps(960, 720, Some((4, 3)))).is_none());
    }

    #[test]
    fn the_open_caps_ask_for_gl_memory_and_no_size() {
        gst::init().unwrap();
        let c = gl_caps(None).to_string();
        assert!(c.contains("memory:GLMemory"), "{}", c);
        assert!(!c.contains("width"), "{}", c);
        let sized = gl_caps(Some((960, 720, false))).to_string();
        assert!(sized.contains("width=(int)960"), "{}", sized);
    }
}
