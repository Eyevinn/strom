//! A test-only build variant of the Strip Switcher: the program and preview
//! selectors carry GL memory (#1388, a spike).
//!
//! `docs/UPSTREAM_NOTES.md` (Switching) records a lock cycle in GStreamer's
//! `input-selector` that an earlier layout with the selectors on GPU memory hit,
//! and the block keeps its selectors in system memory since (ADR-019). Scaling
//! on the GPU before the download needs them on GL memory, so the question is
//! whether the block as it is today, with its leaky queues behind each selector,
//! can carry GL memory through them without the hang.
//!
//! This is not a block property and is not reachable from a flow: it is not in
//! the block definition, the API or a stored flow (ADR-002, ADR-004). Only a test
//! asks for it, through [`StripSwitcherBuilder::build_with`]. The default
//! [`BuildVariant`] is the block as it is built.
//!
//! The variant changes the memory type and nothing else. Each bus branch gets a
//! `glupload` and a `glcolorconvert` after the leaky queue in front of the
//! selector's sink pad, and a `gldownload` follows the leaky queue behind the
//! selector's source pad, in front of the converter. The topology, the queues
//! and `sync-streams` are those of the default path.
//!
//! ```text
//! tee_i -> pgm_queue_i -> pgm_up_i -> pgm_cc_i -> selector.sink_i
//! selector -> selector_q -> pgm_gldownload -> pgm_convert -> ...
//! ```
//!
//! [`StripSwitcherBuilder::build_with`]: super::StripSwitcherBuilder::build_with

use super::builder::make;
use crate::blocks::BlockBuildError;
use gstreamer as gst;
use strom_types::element::ElementPadRef;

/// How a test asks the builder to differ from the block as it is. The default is
/// the block as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildVariant {
    /// The program and preview selectors carry GL memory. Needs `backend` =
    /// `gpu` (or `auto` that resolves to it); the build refuses it otherwise.
    pub selectors_on_gl: bool,
}

impl BuildVariant {
    /// The program and preview selectors carry GL memory.
    pub const fn on_gl() -> Self {
        Self {
            selectors_on_gl: true,
        }
    }
}

/// The upload chain in front of one selector sink pad: `glupload` then
/// `glcolorconvert`. Returns the pad the leaky queue links to and the pad that
/// links to the selector.
pub(super) fn selector_feed(
    instance_id: &str,
    bus_prefix: &str,
    input: usize,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(ElementPadRef, ElementPadRef), BlockBuildError> {
    let up_id = format!("{}:{}_up_{}", instance_id, bus_prefix, input);
    let cc_id = format!("{}:{}_cc_{}", instance_id, bus_prefix, input);
    let upload = make("glupload", &up_id)?;
    let convert = make("glcolorconvert", &cc_id)?;
    links.push((
        ElementPadRef::pad(&up_id, "src"),
        ElementPadRef::pad(&cc_id, "sink"),
    ));
    let feed = (
        ElementPadRef::pad(&up_id, "sink"),
        ElementPadRef::pad(&cc_id, "src"),
    );
    elements.push((up_id, upload));
    elements.push((cc_id, convert));
    Ok(feed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::builtin::strip_switcher::StripSwitcherBuilder;
    use crate::blocks::BlockBuildContext;
    use std::collections::HashMap;
    use strom_types::PropertyValue;

    #[test]
    fn the_default_variant_changes_nothing() {
        assert!(!BuildVariant::default().selectors_on_gl);
    }

    /// The variant is for the GPU backend: on `cpu` the build is refused with a
    /// reason, it does not quietly build the default block. Needs no GL element.
    #[test]
    fn selectors_on_gl_are_refused_on_the_cpu_backend() {
        gst::init().unwrap();
        let mut properties = HashMap::new();
        properties.insert(
            "backend".to_string(),
            PropertyValue::String("cpu".to_string()),
        );
        let ctx = BlockBuildContext::new(vec![], "all".into());
        let built = StripSwitcherBuilder.build_with("t", &properties, &ctx, BuildVariant::on_gl());
        let e = built.err().expect("refused").to_string();
        assert!(e.contains("selectors_on_gl"), "{}", e);
    }
}
