//! The `backend` property of the Strip Switcher and the GPU strip chain.
//!
//! `cpu` (the default) builds what the block always built: a `compositor` for
//! the strip. `gpu` composes the strip with `glvideomixerelement` and keeps
//! everything else as it is: the inputs are downloaded and converted in system
//! memory, the selectors and the cut stay in system memory, and the strip's
//! output is downloaded, so the block's outputs are in system memory on both
//! backends, as with the `compositor` block (its `gl_output` off).
//!
//! The GPU chain of one strip tile and of the strip's output:
//!
//! ```text
//! tile feed -> strip_up_<t> (glupload) -> strip_cc_<t> (glcolorconvert) -> strip_mixer (tile t)
//! strip_mixer -> strip_gldownload -> strip_caps                          => strip_out
//! ```
//!
//! The gate in front of each input (`input_gate`) stays in front of the whole
//! block's input chain, so a hidden input still costs a queue and a probe and
//! is never uploaded.
//!
//! An explicit `gpu` on a host without the GL elements fails the build with a
//! message that names them. It does not fall back to `cpu` silently, as the
//! `compositor` block does not.

use super::builder::make;
use crate::blocks::BlockBuildError;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom_types::{element::ElementPadRef, PropertyValue};

/// Name of the block property that picks the backend.
pub const BACKEND_PROPERTY: &str = "backend";

/// The values of the `backend` property, in the order the block lists them.
pub const BACKENDS: [&str; 2] = ["cpu", "gpu"];

/// The GStreamer elements the GPU strip chain is made of.
pub const GL_ELEMENTS: [&str; 4] = [
    "glvideomixerelement",
    "glupload",
    "glcolorconvert",
    "gldownload",
];

/// Which backend composes the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Cpu,
    Gpu,
    /// A value that is not in [`BACKENDS`]; refused by `Settings::validate`.
    Unknown,
}

impl Backend {
    /// The backend a block's properties ask for: `cpu` when the property is
    /// absent (flows stored before it existed).
    pub fn parse(properties: &HashMap<String, PropertyValue>) -> Self {
        match properties.get(BACKEND_PROPERTY) {
            None => Backend::Cpu,
            Some(PropertyValue::String(s)) => match s.trim() {
                "cpu" => Backend::Cpu,
                "gpu" => Backend::Gpu,
                _ => Backend::Unknown,
            },
            Some(_) => Backend::Unknown,
        }
    }
}

/// The name of the first of [`GL_ELEMENTS`] that `has` does not know, if any.
pub fn missing_gl_element(has: impl Fn(&str) -> bool) -> Option<&'static str> {
    GL_ELEMENTS.iter().copied().find(|name| !has(name))
}

/// Refuse the GPU backend on a host that lacks one of the GL elements.
pub fn ensure_gl_elements() -> Result<(), BlockBuildError> {
    let registry = gst::Registry::get();
    let has = |name: &str| {
        registry
            .find_feature(name, gst::ElementFactory::static_type())
            .is_some()
    };
    match missing_gl_element(has) {
        None => Ok(()),
        Some(name) => Err(BlockBuildError::InvalidConfiguration(format!(
            "backend: gpu was asked for but {} is not available on this host; set backend to cpu",
            name
        ))),
    }
}

/// The strip's mixer on the GPU: `glvideomixerelement`, set up as the CPU
/// `compositor` is (live, black background, the block's latency, a pad that
/// has not delivered a buffer is not waited for).
pub fn gl_strip_mixer(mixer_id: &str, latency_ms: u64) -> Result<gst::Element, BlockBuildError> {
    let mixer = gst::ElementFactory::make("glvideomixerelement")
        .name(mixer_id)
        .property("force-live", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("glvideomixerelement: {}", e)))?;
    mixer.set_property_from_str("background", "black");
    if mixer.has_property("latency") {
        mixer.set_property_from_str(
            "latency",
            &latency_ms.saturating_mul(1_000_000).to_string(),
        );
    }
    if mixer.has_property("ignore-inactive-pads") {
        mixer.set_property("ignore-inactive-pads", true);
    }
    crate::gst::aggregator_start::disarm_start_time_selection(&mixer);
    Ok(mixer)
}

/// Put `glupload` and `glcolorconvert` in front of the mixer pad of tile `t`.
/// Returns the pad the tile's feed links to.
pub fn tile_feed(
    instance_id: &str,
    t: usize,
    mixer_pad: ElementPadRef,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<ElementPadRef, BlockBuildError> {
    let up_id = format!("{}:strip_up_{}", instance_id, t);
    let cc_id = format!("{}:strip_cc_{}", instance_id, t);
    let upload = make("glupload", &up_id)?;
    let convert = make("glcolorconvert", &cc_id)?;
    links.push((
        ElementPadRef::pad(&up_id, "src"),
        ElementPadRef::pad(&cc_id, "sink"),
    ));
    links.push((ElementPadRef::pad(&cc_id, "src"), mixer_pad));
    elements.push((up_id.clone(), upload));
    elements.push((cc_id, convert));
    Ok(ElementPadRef::pad(&up_id, "sink"))
}

/// Download the strip's mixer output to system memory, in front of
/// `strip_caps`.
pub fn download(
    instance_id: &str,
    mixer_id: &str,
    caps_id: &str,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(), BlockBuildError> {
    let down_id = format!("{}:strip_gldownload", instance_id);
    let download = make("gldownload", &down_id)?;
    links.push((
        ElementPadRef::pad(mixer_id, "src"),
        ElementPadRef::pad(&down_id, "sink"),
    ));
    links.push((
        ElementPadRef::pad(&down_id, "src"),
        ElementPadRef::pad(caps_id, "sink"),
    ));
    elements.push((down_id, download));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::builtin::strip_switcher::{Settings, StripSwitcherBuilder};
    use crate::blocks::{BlockBuildContext, BlockBuilder};

    fn props(value: Option<PropertyValue>) -> HashMap<String, PropertyValue> {
        value
            .into_iter()
            .map(|v| (BACKEND_PROPERTY.to_string(), v))
            .collect()
    }

    #[test]
    fn the_backend_is_cpu_unless_gpu_is_asked_for() {
        assert_eq!(Backend::parse(&props(None)), Backend::Cpu);
        let s = |v: &str| props(Some(PropertyValue::String(v.to_string())));
        assert_eq!(Backend::parse(&s("cpu")), Backend::Cpu);
        assert_eq!(Backend::parse(&s("gpu")), Backend::Gpu);
        assert_eq!(Backend::parse(&s(" gpu ")), Backend::Gpu);
    }

    #[test]
    fn any_other_value_is_unknown() {
        let s = |v: &str| props(Some(PropertyValue::String(v.to_string())));
        for v in ["", "auto", "GPU", "opengl"] {
            assert_eq!(Backend::parse(&s(v)), Backend::Unknown, "{:?}", v);
        }
        assert_eq!(
            Backend::parse(&props(Some(PropertyValue::Bool(true)))),
            Backend::Unknown
        );
        assert_eq!(
            Backend::parse(&props(Some(PropertyValue::UInt(1)))),
            Backend::Unknown
        );
    }

    #[test]
    fn a_host_without_a_gl_element_is_named_in_the_refusal() {
        assert_eq!(missing_gl_element(|_| true), None);
        assert_eq!(
            missing_gl_element(|n| n != "glvideomixerelement"),
            Some("glvideomixerelement")
        );
        assert_eq!(missing_gl_element(|_| false), Some("glvideomixerelement"));
        assert_eq!(
            missing_gl_element(|n| n != "gldownload"),
            Some("gldownload")
        );
    }

    fn text(pairs: &[(&str, PropertyValue)]) -> HashMap<String, PropertyValue> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn word(v: &str) -> PropertyValue {
        PropertyValue::String(v.to_string())
    }

    #[test]
    fn an_unknown_backend_is_refused_with_a_reason() {
        for v in ["auto", "opengl", ""] {
            let p = text(&[(BACKEND_PROPERTY, word(v))]);
            let e = Settings::parse(&p).validate(4).unwrap_err();
            assert!(e.starts_with("backend:"), "{}", e);
            // The strip-layout API refuses what the block will not build.
            assert!(Settings::layout_of(&p).is_err());
            let built = StripSwitcherBuilder.build(
                "t",
                &p,
                &BlockBuildContext::new(vec![], "all".into()),
            );
            assert!(built.is_err(), "{:?} built", v);
        }
        for v in ["cpu", "gpu"] {
            let p = text(&[(BACKEND_PROPERTY, word(v))]);
            assert!(Settings::parse(&p).validate(4).is_ok(), "{}", v);
            assert!(Settings::layout_of(&p).is_ok(), "{}", v);
        }
    }

    /// What a built block is, as text: each element's id and factory, and each
    /// link.
    fn description(p: &HashMap<String, PropertyValue>) -> (Vec<String>, Vec<String>) {
        gst::init().unwrap();
        let r = StripSwitcherBuilder
            .build("t", p, &BlockBuildContext::new(vec![], "all".into()))
            .unwrap();
        let elements = r
            .elements
            .iter()
            .map(|(id, e)| format!("{} {}", id, e.factory().map(|f| f.name()).unwrap()))
            .collect();
        let links = r
            .internal_links
            .iter()
            .map(|(a, b)| format!("{:?} -> {:?}", a, b))
            .collect();
        (elements, links)
    }

    /// `backend` unset and `backend` = `cpu` build the same block, and it is the
    /// CPU block: a `compositor` for the strip, no GL element, the strip's mixer
    /// linked straight to `strip_caps`.
    #[test]
    fn unset_and_cpu_build_the_same_cpu_block() {
        let u = PropertyValue::UInt;
        let layouts = [
            text(&[]),
            text(&[
                ("num_inputs", u(4)),
                ("strip_inputs", u(2)),
                ("strip_sets", u(2)),
                ("buses", u(2)),
                ("audio", PropertyValue::Bool(true)),
            ]),
        ];
        for base in layouts {
            let mut cpu = base.clone();
            cpu.insert(BACKEND_PROPERTY.to_string(), word("cpu"));
            let unset = description(&base);
            assert_eq!(unset, description(&cpu));
            let (elements, links) = unset;
            assert!(elements.contains(&"t:strip_mixer compositor".to_string()));
            for e in &elements {
                assert!(
                    GL_ELEMENTS.iter().all(|gl| !e.ends_with(gl)) && !e.contains("strip_up"),
                    "GL element in the CPU block: {}",
                    e
                );
            }
            assert!(links
                .iter()
                .any(|l| l.contains("strip_mixer") && l.contains("strip_caps")));
        }
    }

    #[test]
    fn both_strip_mixers_take_the_strip_set() {
        // `set_program` and `program_of` find the strip's mixer by factory.
        assert!(super::super::builder::is_strip_mixer("compositor"));
        assert!(super::super::builder::is_strip_mixer("glvideomixerelement"));
        assert!(!super::super::builder::is_strip_mixer("input-selector"));
    }
}
