//! The `backend` property of the Strip Switcher and the GPU strip chain.
//!
//! `auto` (the default) builds `gpu` where the host can run it and `cpu`
//! elsewhere: `gpu` only when all of [`GL_ELEMENTS`] are in the registry and
//! `gpu::has_hardware_gl()` is true (a Mesa software renderer is not hardware),
//! otherwise `cpu`. `auto` never fails the build for missing GL. The choice is
//! made by the pure [`resolve`] and logged at info. A block with no `backend`
//! value is `auto`.
//!
//! `cpu` builds what the block always built: a `compositor` for
//! the strip, and the program and preview selectors in system memory. `gpu`
//! composes the strip with `glvideomixerelement` and carries the program and
//! preview in GL memory: the inputs are downloaded and converted in system
//! memory once, at the block's input, then each bus uploads its own copy after
//! its leaky queue, the selector and the cut run on GL memory, and the picture
//! is scaled on the GPU behind the selector's queue (keeping its aspect ratio,
//! with borders added after the download) and then downloaded (`gl_bus`). The
//! strip's output is downloaded too, so the block's outputs are in system
//! memory on both backends, as with the `compositor` block (its `gl_output`
//! off).
//!
//! The GPU chain of one strip tile and of the strip's output:
//!
//! ```text
//! tile feed -> strip_up_<t> (glupload) -> strip_cc_<t> (glcolorconvert) -> strip_mixer (tile t)
//! strip_mixer -> strip_gldownload -> strip_caps                          => strip_out
//! ```
//!
//! The GPU chain of one bus (program or preview), in `gl_bus`:
//!
//! ```text
//! bus_queue_<i> (leaky) -> <bus>_up_<i> -> <bus>_cc_<i> -> selector
//! selector -> selector_q (leaky) -> <bus>_glscale -> <bus>_glfit -> <bus>_gldownload
//!          -> <bus>_convert -> <bus>_scale (add-borders) -> <bus>_rate -> <bus>_caps
//! ```
//!
//! The gate in front of each input (`input_gate`) stays in front of the whole
//! block's input chain, so a hidden input still costs a queue and a probe and
//! is never uploaded.
//!
//! An explicit `gpu` on a host without the GL elements fails the build with a
//! message that names them. It does not fall back to `cpu` silently, as the
//! `compositor` block does not. An explicit `cpu` is always `cpu`.

use super::builder::make;
use crate::blocks::BlockBuildError;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom_types::{element::ElementPadRef, PropertyValue};
use tracing::info;

/// Name of the block property that picks the backend.
pub const BACKEND_PROPERTY: &str = "backend";

/// The values of the `backend` property, in the order the block lists them.
pub const BACKENDS: [&str; 3] = ["auto", "cpu", "gpu"];

/// The GStreamer elements the GPU chain is made of.
pub const GL_ELEMENTS: [&str; 5] = [
    "glvideomixerelement",
    "glupload",
    "glcolorconvert",
    "gldownload",
    "glcolorscale",
];

/// Which backend composes the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// `gpu` on a host with the GL elements and hardware GL, otherwise `cpu`.
    Auto,
    Cpu,
    Gpu,
    /// A value that is not in [`BACKENDS`]; refused by `Settings::validate`.
    Unknown,
}

impl Backend {
    /// The backend a block's properties ask for: `auto` when the property is
    /// absent (flows stored before it existed).
    pub fn parse(properties: &HashMap<String, PropertyValue>) -> Self {
        match properties.get(BACKEND_PROPERTY) {
            None => Backend::Auto,
            Some(PropertyValue::String(s)) => match s.trim() {
                "auto" => Backend::Auto,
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

/// What the block builds: the GPU chain or the CPU one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolved {
    Cpu,
    Gpu,
}

/// Choose what to build. `missing_gl_element` is [`missing_gl_element`]'s answer
/// on this host and `hardware_gl` is `gpu::has_hardware_gl()`. `auto` is `Gpu`
/// only with no missing element and hardware GL. An explicit `cpu` or `gpu` is
/// kept as asked (an explicit `gpu` with a missing element is refused by
/// [`ensure_gl_elements`], not here). `Unknown` is refused before the build and
/// maps to `Cpu`.
pub fn resolve(backend: Backend, missing_gl_element: Option<&str>, hardware_gl: bool) -> Resolved {
    match backend {
        Backend::Gpu => Resolved::Gpu,
        Backend::Cpu | Backend::Unknown => Resolved::Cpu,
        Backend::Auto => {
            if missing_gl_element.is_none() && hardware_gl {
                Resolved::Gpu
            } else {
                Resolved::Cpu
            }
        }
    }
}

/// The registry's answer for [`missing_gl_element`] on this host. Public so a
/// test can ask what `auto` resolves to here without a second rule.
pub fn missing_on_this_host() -> Option<&'static str> {
    let registry = gst::Registry::get();
    missing_gl_element(|name| {
        registry
            .find_feature(name, gst::ElementFactory::static_type())
            .is_some()
    })
}

/// Choose the backend for a block's build on this host and log the choice. An
/// explicit `gpu` without the GL elements is an error; `auto` never is.
pub fn choose(backend: Backend, instance_id: &str) -> Result<bool, BlockBuildError> {
    if backend == Backend::Gpu {
        ensure_gl_elements()?;
    }
    let missing = missing_on_this_host();
    let hardware_gl = crate::gpu::has_hardware_gl();
    let resolved = resolve(backend, missing, hardware_gl);
    info!(
        "Strip Switcher {}: backend {:?} -> {:?} (missing GL element: {:?}, hardware GL: {})",
        instance_id, backend, resolved, missing, hardware_gl
    );
    Ok(resolved == Resolved::Gpu)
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
        mixer.set_property_from_str("latency", &latency_ms.saturating_mul(1_000_000).to_string());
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
    fn the_backend_is_auto_unless_cpu_or_gpu_is_asked_for() {
        assert_eq!(Backend::parse(&props(None)), Backend::Auto);
        let s = |v: &str| props(Some(PropertyValue::String(v.to_string())));
        assert_eq!(Backend::parse(&s("auto")), Backend::Auto);
        assert_eq!(Backend::parse(&s(" auto ")), Backend::Auto);
        assert_eq!(Backend::parse(&s("cpu")), Backend::Cpu);
        assert_eq!(Backend::parse(&s("gpu")), Backend::Gpu);
        assert_eq!(Backend::parse(&s(" gpu ")), Backend::Gpu);
    }

    #[test]
    fn any_other_value_is_unknown() {
        let s = |v: &str| props(Some(PropertyValue::String(v.to_string())));
        for v in ["", "GPU", "Auto", "opengl"] {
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

    /// The resolver on every combination. `auto` is the only value that reads
    /// the host, and it reaches `Gpu` only with every GL element and hardware GL.
    #[test]
    fn the_resolver_covers_every_combination() {
        use Resolved::{Cpu, Gpu};
        let missing = [None, Some("glupload")];
        for m in missing {
            for hw in [false, true] {
                assert_eq!(resolve(Backend::Cpu, m, hw), Cpu, "cpu {:?} {}", m, hw);
                // An explicit gpu is kept; `ensure_gl_elements` refuses it.
                assert_eq!(resolve(Backend::Gpu, m, hw), Gpu, "gpu {:?} {}", m, hw);
                assert_eq!(resolve(Backend::Unknown, m, hw), Cpu);
            }
        }
        assert_eq!(resolve(Backend::Auto, None, true), Gpu);
        assert_eq!(resolve(Backend::Auto, None, false), Cpu);
        assert_eq!(resolve(Backend::Auto, Some("gldownload"), true), Cpu);
        assert_eq!(resolve(Backend::Auto, Some("gldownload"), false), Cpu);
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
        for v in ["opengl", "", "GPU"] {
            let p = text(&[(BACKEND_PROPERTY, word(v))]);
            let e = Settings::parse(&p).validate(4).unwrap_err();
            assert!(e.starts_with("backend:"), "{}", e);
            // The strip-layout API refuses what the block will not build.
            assert!(Settings::layout_of(&p).is_err());
            let built =
                StripSwitcherBuilder.build("t", &p, &BlockBuildContext::new(vec![], "all".into()));
            assert!(built.is_err(), "{:?} built", v);
        }
        for v in ["auto", "cpu", "gpu"] {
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

    /// `backend` unset parses as `auto`, and `auto` is not an error on a host
    /// without hardware GL (CI), where it builds the CPU block.
    #[test]
    fn unset_is_auto_and_auto_never_fails_the_build() {
        let p = text(&[]);
        assert_eq!(Settings::parse(&p).backend, Backend::Auto);
        let a = text(&[(BACKEND_PROPERTY, word("auto"))]);
        assert_eq!(Settings::parse(&a).backend, Backend::Auto);
        gst::init().unwrap();
        // Builds on any host: with GL it is the GPU chain, without it the CPU one.
        assert!(description(&p)
            .0
            .iter()
            .any(|e| e.starts_with("t:strip_mixer ")));
        assert_eq!(description(&p), description(&a));
    }

    /// `backend` = `cpu` builds the CPU block on any host: a `compositor` for the
    /// strip, no GL element, the strip's mixer linked straight to `strip_caps`.
    /// With `backend` unset the block is `auto`, which is this block where there
    /// is no hardware GL.
    #[test]
    fn cpu_builds_the_cpu_block() {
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
            let (elements, links) = description(&cpu);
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

    /// The CPU block's buses are what `main` built before the GPU backend
    /// carried GL memory on them (#1601): per input a leaky queue linked straight
    /// to the selector, and per bus `selector -> selector_q -> convert -> scale ->
    /// rate -> caps`, exactly those links out of the selector's queue and nothing
    /// GL or GL-sized.
    #[test]
    fn cpu_buses_are_unchanged() {
        let u = PropertyValue::UInt;
        let mut p = text(&[
            ("num_inputs", u(4)),
            ("strip_inputs", u(2)),
            ("strip_sets", u(2)),
            ("buses", u(2)),
        ]);
        p.insert(BACKEND_PROPERTY.to_string(), word("cpu"));
        let (elements, links) = description(&p);
        for (bus, selector) in [("pgm", "selector"), ("prv", "selector_prv")] {
            let q = format!("t:{}_q", selector);
            let chain = [
                format!("t:{}", selector),
                q.clone(),
                format!("t:{}_convert", bus),
                format!("t:{}_scale", bus),
                format!("t:{}_rate", bus),
                format!("t:{}_caps", bus),
            ];
            for w in chain.windows(2) {
                let wanted = format!(
                    "{:?} -> {:?}",
                    ElementPadRef::pad(&w[0], "src"),
                    ElementPadRef::pad(&w[1], "sink")
                );
                assert!(links.contains(&wanted), "missing {}", wanted);
            }
            // Nothing but the converter leaves the selector's queue.
            let from_q = format!("{:?} -> ", ElementPadRef::pad(&q, "src"));
            assert_eq!(links.iter().filter(|l| l.starts_with(&from_q)).count(), 1);
            for i in 0..4 {
                let into = format!(
                    "{:?} -> {:?}",
                    ElementPadRef::pad(&format!("t:{}_queue_{}", bus, i), "src"),
                    ElementPadRef::pad(&format!("t:{}", selector), format!("sink_{}", i))
                );
                assert!(links.contains(&into), "missing {}", into);
            }
            for suffix in ["glscale", "glfit", "gldownload"] {
                let name = format!("t:{}_{}", bus, suffix);
                assert!(!elements.iter().any(|e| e.starts_with(&name)), "{}", name);
            }
            for i in 0..4 {
                for kind in ["up", "cc"] {
                    let name = format!("t:{}_{}_{}", bus, kind, i);
                    assert!(!elements.iter().any(|e| e.starts_with(&name)), "{}", name);
                }
            }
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
