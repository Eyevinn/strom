use super::{GuardedLinks, PipelineError, PipelineManager, ProcessedLinks};
use crate::redact;
use gstreamer as gst;
use gstreamer::prelude::*;
use strom_types::element::ElementPadRef;
use strom_types::{BlockInstance, Link};
use tracing::{debug, error, info, warn};

/// Adapt an element-level link that GStreamer refused, or report the refusal.
///
/// Returns `Ok(())` when a `gldownload` now joins the two elements.
fn adapt_element_link(
    src: &gst::Element,
    src_pad_name: Option<&str>,
    sink: &gst::Element,
    sink_pad_name: Option<&str>,
    refusal: gst::glib::BoolError,
    link: &Link,
) -> Result<(), PipelineError> {
    match crate::gst::gl_link::retry_element_link_with_gl_download(
        src,
        src_pad_name,
        sink,
        sink_pad_name,
    ) {
        Ok(true) => Ok(()),
        Ok(false) => Err(PipelineError::LinkError(
            link.from.clone(),
            format!("{} - {}", link.to, refusal),
        )),
        Err(adapt_error) => Err(PipelineError::LinkError(
            link.from.clone(),
            format!("{} - {} ({})", link.to, refusal, adapt_error),
        )),
    }
}

/// Block definition id of the vision mixer.
const VISION_MIXER_BLOCK_ID: &str = "builtin.vision_mixer";

/// Block definition id of the audio mixer.
const AUDIO_MIXER_BLOCK_ID: &str = crate::blocks::builtin::mixer::MIXER_BLOCK_ID;

/// Whether `id` is a block whose every output is guarded: a mixing block
/// (#1429 for the vision mixer, #933 for the audio mixer).
fn is_mixing_block(id: &str) -> bool {
    id == VISION_MIXER_BLOCK_ID || id == AUDIO_MIXER_BLOCK_ID
}

/// The resolved `element:pad` specs of a mixing block's output pads (the vision
/// mixer's and the audio mixer's), as they appear as the `from` side of an
/// expanded link. Empty for any other block.
fn mixer_output_specs(block: &BlockInstance) -> Vec<String> {
    if !is_mixing_block(&block.block_definition_id) {
        return Vec::new();
    }
    let outputs = match &block.computed_external_pads {
        Some(pads) => pads.outputs.clone(),
        None => match crate::blocks::builtin::builtin_definition(&block.block_definition_id) {
            Some(definition) => definition.external_pads.outputs.clone(),
            None => return Vec::new(),
        },
    };
    outputs
        .iter()
        .map(|pad| {
            format!(
                "{}:{}:{}",
                block.id, pad.internal_element_id, pad.internal_pad_name
            )
        })
        .collect()
}

/// Whether `name` is one a pad template such as `src_%u` would produce.
pub(super) fn name_fits_template(name: &str, template: &str) -> bool {
    let Some((prefix, conversion)) = template.split_once('%') else {
        return name == template;
    };
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    match conversion {
        "u" | "d" => !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()),
        _ => !rest.is_empty(),
    }
}

impl PipelineManager {
    /// `links` without the exact repeats of a link into one named pad. Such
    /// a repeat can never form, but it puts an auto-tee on the source, and on
    /// a late pad its refusal is reported once the stream leaves.
    ///
    /// A repeat stays where each copy gets a request pad of its own: no sink
    /// pad named, a `%u` template, or an element whose pad name is not used.
    pub(super) fn drop_repeated_links(&self, links: &[Link]) -> Vec<Link> {
        let names_one_pad = |link: &Link| {
            let (_, to) = link.to_pad_refs();
            let factory = self.elements.get(&to.element_id).and_then(|e| e.factory());
            let ignores_name = factory
                .is_some_and(|f| matches!(f.name().as_str(), "mpegtsmux" | "glvideomixerelement"));
            to.pad_name.is_some_and(|pad| !pad.contains('%')) && !ignores_name
        };
        let mut seen = std::collections::HashSet::new();
        links
            .iter()
            .filter(|l| {
                let keep = seen.insert((l.from.as_str(), l.to.as_str())) || !names_one_pad(l);
                if !keep {
                    info!(
                        "Dropping repeated link: {} -> {}",
                        redact::text(&l.from),
                        redact::text(&l.to)
                    );
                }
                keep
            })
            .cloned()
            .collect()
    }

    /// Try to link two elements according to a link definition.
    /// Returns Ok if successful, Err if pads don't exist yet (dynamic pads).
    pub(super) fn try_link_elements(&self, link: &Link) -> Result<(), PipelineError> {
        // Convert to structured ElementPadRef for type-safe handling
        let (from_ref, to_ref) = link.to_pad_refs();

        debug!(
            "Trying to link: {} -> {}",
            from_ref.element_id, to_ref.element_id
        );

        self.try_link_elements_refs(&from_ref, &to_ref, link)
    }

    /// Type-safe link implementation using ElementPadRef structs.
    fn try_link_elements_refs(
        &self,
        from_ref: &ElementPadRef,
        to_ref: &ElementPadRef,
        link: &Link,
    ) -> Result<(), PipelineError> {
        let from_element = &from_ref.element_id;
        let from_pad = from_ref.pad_name.as_deref();
        let to_element = &to_ref.element_id;
        let to_pad = to_ref.pad_name.as_deref();

        let src = self
            .elements
            .get(from_element)
            .ok_or_else(|| PipelineError::ElementNotFound(from_element.to_string()))?;

        let sink = self
            .elements
            .get(to_element)
            .ok_or_else(|| PipelineError::ElementNotFound(to_element.to_string()))?;

        // Link with or without specific pads
        if let (Some(src_pad_name), None) = (from_pad, to_pad) {
            // Source pad specified, sink pad auto-requested (for aggregators)
            let element_type_name = sink
                .factory()
                .map(|f| f.name().to_string())
                .unwrap_or_default();

            if element_type_name == "mpegtsmux" || element_type_name == "glvideomixerelement" {
                debug!(
                    "Linking {}:{} -> {} (aggregator, auto-request sink pad)",
                    from_element, src_pad_name, element_type_name
                );
                // Use link_pads with source pad specified and sink pad as None
                // This lets GStreamer automatically request and create a new sink pad on the aggregator
                if let Err(e) = src.link_pads(Some(src_pad_name), sink, None::<&str>) {
                    return Err(PipelineError::LinkError(
                        link.from.clone(),
                        format!("Failed to auto-link to {}: {}", element_type_name, e),
                    ));
                }
                debug!("Successfully linked: {} -> {}", link.from, link.to);
                return Ok(());
            } else {
                // Not an aggregator - try simple link_pads
                if let Err(e) = src.link_pads(Some(src_pad_name), sink, None::<&str>) {
                    return adapt_element_link(src, Some(src_pad_name), sink, None, e, link);
                }
                debug!("Successfully linked: {} -> {}", link.from, link.to);
                return Ok(());
            }
        } else if let (Some(src_pad_name), Some(sink_pad_name)) = (from_pad, to_pad) {
            // Try to get the pad - try static first, then request if not found
            let src_pad_obj = if let Some(pad) = src.static_pad(src_pad_name) {
                pad
            } else {
                // Pad not static - try to request it
                // First try request_pad_simple with the exact name
                if let Some(pad) = src.request_pad_simple(src_pad_name) {
                    pad
                } else {
                    // If that didn't work, try finding a compatible pad template
                    // This handles cases like "src_0" needing the "src_%u" template (e.g., tee)
                    // IMPORTANT: We get pad templates directly from the element, not from the factory.
                    // Accessing static_pad_templates from the factory can corrupt GStreamer state
                    // for aggregator elements like mpegtsmux (see discovery.rs:533-538).
                    let element_pad_templates = src.pad_template_list();
                    let pad_template = element_pad_templates
                        .iter()
                        .filter(|tmpl| {
                            tmpl.presence() == gst::PadPresence::Request
                                && tmpl.direction() == gst::PadDirection::Src
                        })
                        .find(|tmpl| {
                            let name_template = tmpl.name_template();
                            // Check if this template could produce the requested pad name
                            if name_template.contains("%u") || name_template.contains("%d") {
                                let prefix = name_template.split('%').next().unwrap_or("");
                                src_pad_name.starts_with(prefix)
                            } else {
                                name_template == src_pad_name
                            }
                        });

                    if let Some(pad_tmpl) = pad_template {
                        let tmpl_name = pad_tmpl.name_template();
                        debug!(
                            "Found matching pad template '{}' for pad name '{}'",
                            tmpl_name, src_pad_name
                        );
                        // Request a new pad from the template - let GStreamer auto-name it
                        if let Some(pad) = src.request_pad(pad_tmpl, None, None) {
                            debug!(
                                "Successfully requested pad '{}' for requested name '{}'",
                                pad.name(),
                                src_pad_name
                            );
                            pad
                        } else {
                            // Couldn't get pad from template
                            return Err(PipelineError::LinkError(
                                link.from.clone(),
                                format!(
                                    "Source pad {} not available (tried template '{}')",
                                    src_pad_name, tmpl_name
                                ),
                            ));
                        }
                    } else {
                        // No compatible template found - might be a dynamic pad
                        return Err(PipelineError::LinkError(
                            link.from.clone(),
                            format!(
                                "Source pad {} not available yet (dynamic pad)",
                                src_pad_name
                            ),
                        ));
                    }
                }
            };

            // Try to get sink pad - try static first, then request if not found
            debug!(
                "Getting sink pad '{}' on element '{}'",
                sink_pad_name, to_element
            );

            // Special handling for aggregator elements (mpegtsmux, glvideomixerelement) -
            // use link_pads with specified source pad and None for sink to let GStreamer auto-create request pads.
            // Aggregators need to be in READY state before requesting pads, but link_pads handles this automatically.
            let element_type_name = sink
                .factory()
                .map(|f| f.name().to_string())
                .unwrap_or_default();
            if element_type_name == "mpegtsmux" || element_type_name == "glvideomixerelement" {
                debug!(
                    "Using link_pads(Some({}), None) for aggregator: {}",
                    src_pad_name, element_type_name
                );
                // For aggregator elements, use link_pads with source pad specified and sink pad as None
                // This lets GStreamer automatically request and create a new sink pad on the aggregator
                // This avoids NULL pointer crashes and pad name collisions
                if let Err(e) = src.link_pads(Some(src_pad_name), sink, None::<&str>) {
                    return Err(PipelineError::LinkError(
                        link.from.clone(),
                        format!("Failed to auto-link to {}: {}", element_type_name, e),
                    ));
                }
                debug!(
                    "Auto-linked to {}: {}:{} -> {}:auto",
                    element_type_name, from_element, src_pad_name, to_element
                );
                return Ok(());
            }

            let sink_pad_obj = if let Some(pad) = sink.static_pad(sink_pad_name) {
                debug!("Found static sink pad: {}", sink_pad_name);
                pad
            } else {
                debug!("Requesting dynamic sink pad: {}", sink_pad_name);
                // Pad not static - try to request it
                // First try request_pad_simple with the exact name
                if let Some(pad) = sink.request_pad_simple(sink_pad_name) {
                    debug!("Requested sink pad: {}", sink_pad_name);
                    pad
                } else {
                    debug!("Trying pad template matching...");

                    // If that didn't work, try finding a compatible pad template
                    // This handles cases like "sink_0" needing the "sink_%u" template
                    // IMPORTANT: We get pad templates directly from the element, not from the factory.
                    // Accessing static_pad_templates from the factory can corrupt GStreamer state
                    // for aggregator elements like mpegtsmux (see discovery.rs:533-538).
                    // Get pad template list directly from the element (not factory)
                    let element_pad_templates = sink.pad_template_list();
                    debug!(
                        "Available pad templates from element: {:?}",
                        element_pad_templates
                            .iter()
                            .map(|t| format!(
                                "{} (direction: {:?}, presence: {:?})",
                                t.name_template(),
                                t.direction(),
                                t.presence()
                            ))
                            .collect::<Vec<_>>()
                    );

                    let pad_template = element_pad_templates
                        .iter()
                        .filter(|tmpl| {
                            tmpl.presence() == gst::PadPresence::Request
                                && tmpl.direction() == gst::PadDirection::Sink
                        })
                        .find(|tmpl| {
                            let name_template = tmpl.name_template();
                            // Check if this template could produce the requested pad name
                            // e.g., "sink_%u" can produce "sink_0", "sink_1", etc.
                            if name_template.contains("%u") || name_template.contains("%d") {
                                let prefix = name_template.split('%').next().unwrap_or("");
                                let matches = sink_pad_name.starts_with(prefix);
                                debug!(
                                    "Checking template '{}': prefix='{}', pad_name='{}', matches={}",
                                    name_template, prefix, sink_pad_name, matches
                                );
                                matches
                            } else {
                                name_template == sink_pad_name
                            }
                        });

                    if let Some(pad_tmpl) = pad_template {
                        let tmpl_name = pad_tmpl.name_template();
                        info!(
                            "Found matching pad template '{}' for pad name '{}'",
                            tmpl_name, sink_pad_name
                        );
                        // Request a new pad from the template - let GStreamer auto-name it
                        info!("Calling request_pad on element with template (this may block)...");
                        if let Some(pad) = sink.request_pad(pad_tmpl, None, None) {
                            info!(
                                "Successfully requested pad '{}' for requested name '{}'",
                                pad.name(),
                                sink_pad_name
                            );
                            pad
                        } else {
                            // Couldn't get pad from template
                            return Err(PipelineError::LinkError(
                                link.to.clone(),
                                format!(
                                    "Sink pad {} not available (tried template '{}')",
                                    sink_pad_name, tmpl_name
                                ),
                            ));
                        }
                    } else {
                        // No compatible template found - might be a dynamic pad
                        return Err(PipelineError::LinkError(
                            link.to.clone(),
                            format!("Sink pad {} not available yet (dynamic pad)", sink_pad_name),
                        ));
                    }
                }
            };

            if let Err(e) = src_pad_obj.link(&sink_pad_obj) {
                // A GL-memory producer and a system-memory consumer share no
                // format. Adapt here, where both pads are known; every other
                // refusal returns the original error.
                match crate::gst::gl_link::retry_link_with_gl_download(
                    &src_pad_obj,
                    &sink_pad_obj,
                    e,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(PipelineError::LinkError(
                            link.from.clone(),
                            format!("{} - {}", link.to, e),
                        ))
                    }
                    Err(adapt_error) => {
                        return Err(PipelineError::LinkError(
                            link.from.clone(),
                            format!("{} - {} ({})", link.to, e, adapt_error),
                        ))
                    }
                }
            }

            debug!("Successfully linked: {} -> {}", link.from, link.to);
        } else if let Some(sink_pad_name) = to_pad {
            // Source is element-level, destination names a pad: let GStreamer
            // pick a compatible source pad but honour the sink pad the caller
            // asked for. link() would ignore it and pick both ends itself.
            if let Err(e) = src.link_pads(None::<&str>, sink, Some(sink_pad_name)) {
                adapt_element_link(src, None, sink, Some(sink_pad_name), e, link)?;
            }

            debug!("Successfully linked: {} -> {}", link.from, link.to);
        } else {
            // Simple link without pad names - check if sink is an aggregator
            let element_type_name = sink
                .factory()
                .map(|f| f.name().to_string())
                .unwrap_or_default();

            if element_type_name == "mpegtsmux" || element_type_name == "glvideomixerelement" {
                warn!(
                    "Aggregator {} linked without pad names - this may cause issues. Consider using explicit pad names.",
                    element_type_name
                );
            }

            if let Err(e) = src.link(sink) {
                adapt_element_link(src, None, sink, None, e, link)?;
            }

            debug!("Successfully linked: {} -> {}", link.from, link.to);
        }

        Ok(())
    }

    /// Parse element:pad format into (element_id, optional pad_name).
    /// Handles namespaced block elements like "block_0:rtpL24pay:sink".
    /// Splits from the right to get the last colon-separated part as the pad name.
    fn parse_element_pad(spec: &str) -> (&str, Option<&str>) {
        if let Some((element, pad)) = spec.rsplit_once(':') {
            (element, Some(pad))
        } else {
            (spec, None)
        }
    }

    /// Set up pad-added signal handlers for elements with dynamic pads.
    /// This handles two cases:
    /// 1. Dynamic pads with pending links - link them when they appear
    /// 2. Dynamic pads WITHOUT links - auto-attach a tee with allow-not-linked=true
    ///    so unlinked streams don't block the pipeline
    ///
    /// `tees` maps each auto-tee construction inserted to the source it stands
    /// in for, so an attempt is recorded against the link the flow declares.
    pub(super) fn setup_dynamic_pad_handlers(
        &mut self,
        tees: &std::collections::HashMap<String, String>,
    ) {
        info!(
            "Setting up dynamic pad handlers ({} pending link(s))",
            self.pending_links.len()
        );

        // Build weak ref maps for the closures to avoid circular references.
        // Strong refs to pipeline/elements inside pad-added closures would prevent
        // the pipeline from ever being finalized (elements own the closures via
        // signal handlers, and the closures would own the pipeline).
        let elements_weak: std::collections::HashMap<String, gst::glib::WeakRef<gst::Element>> =
            self.elements
                .iter()
                .map(|(name, elem)| (name.clone(), elem.downgrade()))
                .collect();
        let pending_links = self.pending_links.clone();
        let pipeline_weak: gst::glib::WeakRef<gst::Pipeline> = self.pipeline.downgrade();
        let dynamic_pad_tees = self.dynamic_pad_tees.clone();
        let declared_links: Vec<Link> = pending_links
            .iter()
            .map(|link| Self::declared_link(link, tees))
            .collect();
        let unformed_links = self.unformed_links.clone();

        for (element_id, element) in &self.elements {
            let element_id = element_id.clone();
            let elements_weak = elements_weak.clone();
            let pending_links = pending_links.clone();
            let pipeline_weak = pipeline_weak.clone();
            let dynamic_pad_tees = dynamic_pad_tees.clone();
            let declared_links = declared_links.clone();
            let unformed_links = unformed_links.clone();

            // Connect to pad-added signal
            element.connect_pad_added(move |_elem, new_pad| {
                let new_pad_name = new_pad.name();

                // Only handle src pads (output pads)
                if new_pad.direction() != gst::PadDirection::Src {
                    return;
                }

                debug!("Dynamic src pad added on element {}: {}", element_id, new_pad_name);

                // Check if any pending links match this pad
                let mut found_link = false;
                for (link, declared) in pending_links.iter().zip(&declared_links) {
                    let (from_elem, from_pad) = Self::parse_element_pad(&link.from);
                    let (to_elem, to_pad) = Self::parse_element_pad(&link.to);

                    // Check if this new pad matches a pending source pad
                    if from_elem == element_id {
                        if let Some(expected_pad_name) = from_pad {
                            // Smart pad matching for dynamic pads:
                            // - Exact match: "src_0" == "src_0"
                            // - Pattern match: "src" matches "src_0", "src_1", etc.
                            //   (for elements with Sometimes pads like decodebin's src_%u template)
                            let pad_matches = new_pad_name == expected_pad_name
                                || (new_pad_name.starts_with(expected_pad_name)
                                    && new_pad_name
                                        .strip_prefix(expected_pad_name)
                                        .is_some_and(|suffix| {
                                            suffix.starts_with('_')
                                                && suffix[1..].chars().all(|c| c.is_ascii_digit())
                                        }));

                            if pad_matches {
                                if new_pad_name != expected_pad_name {
                                    debug!(
                                        "Dynamic pad pattern match: expected '{}', got '{}' on element {}",
                                        expected_pad_name, new_pad_name, element_id
                                    );
                                }
                                // Upgrade weak refs to get the elements
                                let sink_elem: Option<gst::Element> = elements_weak
                                    .get(to_elem)
                                    .and_then(gst::glib::WeakRef::upgrade);
                                let src_elem: Option<gst::Element> = elements_weak
                                    .get(from_elem)
                                    .and_then(gst::glib::WeakRef::upgrade);

                                if let (Some(_src_elem), Some(sink_elem)) =
                                    (src_elem, sink_elem)
                                {
                                    if let Some(sink_pad_name) = to_pad {
                                        // Get the sink pad
                                        let sink_pad = if let Some(pad) =
                                            sink_elem.static_pad(sink_pad_name)
                                        {
                                            pad
                                        } else if let Some(pad) =
                                            sink_elem.request_pad_simple(sink_pad_name)
                                        {
                                            pad
                                        } else {
                                            warn!(
                                                "Sink pad {} not found on {}",
                                                sink_pad_name, to_elem
                                            );
                                            unformed_links.record(declared, &new_pad_name, false);
                                            continue;
                                        };

                                        // Try to link
                                        match new_pad.link(&sink_pad) {
                                            Ok(_) => {
                                                info!(
                                                    "Successfully linked dynamic pad: {} -> {}",
                                                    link.from, link.to
                                                );
                                                found_link = true;
                                                unformed_links.record(declared, &new_pad_name, true);
                                            }
                                            Err(e) => {
                                                error!(
                                                    "Failed to link dynamic pad {} -> {}: {}",
                                                    link.from, link.to, e
                                                );
                                                unformed_links.record(declared, &new_pad_name, false);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // If no pending link matched this pad, auto-attach a tee with allow-not-linked=true
                // This prevents unlinked dynamic pads from blocking the pipeline.
                // Skip elements that already have allow-not-linked=true (e.g. thumbnail tees) —
                // they handle unlinked pads themselves and may get pads requested later at runtime.
                let Some(pipeline) = pipeline_weak.upgrade() else {
                    return;
                };
                let is_allow_not_linked = {
                    if let Some(elem) = pipeline.by_name(&element_id) {
                        elem.has_property("allow-not-linked")
                            && elem.property::<bool>("allow-not-linked")
                    } else {
                        false
                    }
                };
                if !found_link && new_pad.peer().is_none() && !is_allow_not_linked {
                    let tee_name = format!("{}_{}_autotee", element_id, new_pad_name);
                    info!(
                        "Auto-creating tee '{}' for unlinked dynamic pad {}:{}",
                        tee_name, element_id, new_pad_name
                    );

                    // Create a tee with allow-not-linked=true
                    let tee = match gst::ElementFactory::make("tee")
                        .name(&tee_name)
                        .property("allow-not-linked", true)
                        .build()
                    {
                        Ok(t) => t,
                        Err(e) => {
                            error!("Failed to create auto-tee for {}:{}: {}", element_id, new_pad_name, e);
                            return;
                        }
                    };

                    // Add tee to pipeline
                    if let Err(e) = pipeline.add(&tee) {
                        error!("Failed to add auto-tee to pipeline: {}", e);
                        return;
                    }

                    // Sync tee state with pipeline
                    if let Err(e) = tee.sync_state_with_parent() {
                        error!("Failed to sync auto-tee state: {}", e);
                        return;
                    }

                    // Link dynamic pad to tee sink
                    let tee_sink = match tee.static_pad("sink") {
                        Some(pad) => pad,
                        None => {
                            error!("Auto-tee has no sink pad");
                            return;
                        }
                    };

                    match new_pad.link(&tee_sink) {
                        Ok(_) => {
                            info!(
                                "Successfully auto-linked dynamic pad {}:{} -> {}",
                                element_id, new_pad_name, tee_name
                            );

                            // Record this auto-tee for the API/frontend
                            if let Ok(mut tees) = dynamic_pad_tees.write() {
                                tees.entry(element_id.clone())
                                    .or_default()
                                    .insert(new_pad_name.to_string(), tee_name);
                            }
                        }
                        Err(e) => {
                            error!(
                                "Failed to link dynamic pad {}:{} to auto-tee: {}",
                                element_id, new_pad_name, e
                            );
                            // Clean up the tee we added
                            let _ = pipeline.remove(&tee);
                        }
                    }
                }
            });
        }
    }

    /// Enable QoS on all pads of all elements (for buffer drop monitoring).
    /// This should be called after all linking is complete.
    pub(super) fn enable_qos_on_all_pads(&self) {
        info!("Enabling QoS on all pads that support it");

        for (element_id, element) in &self.elements {
            // Iterate over all pads (both src and sink)
            for pad in element.pads() {
                if pad.has_property("qos") {
                    pad.set_property("qos", true);
                    debug!("Enabled QoS on pad {}:{}", element_id, pad.name());
                }
            }
        }
    }

    /// Apply stored pad properties to pads after they've been created.
    /// This must be called after all linking is complete, since request pads
    /// (like audiomixer sink_%u) don't exist until they're requested during linking.
    pub(super) fn apply_pad_properties(&self) {
        if self.pad_properties.is_empty() {
            return;
        }

        info!(
            "Applying pad properties for {} element(s)",
            self.pad_properties.len()
        );

        for (element_id, pad_props) in &self.pad_properties {
            let Some(element) = self.elements.get(element_id) else {
                warn!(
                    "Element {} not found when trying to apply pad properties",
                    element_id
                );
                continue;
            };

            // Debug: List all pads on this element (with error handling for corrupted pad names)
            let all_pads: Vec<String> = element
                .pads()
                .iter()
                .filter_map(|p| {
                    // Safely try to get pad name - if it fails (corrupted memory), skip it
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.name().to_string()))
                        .ok()
                })
                .collect();
            info!(
                "Element {} has {} pad(s): {:?}",
                element_id,
                all_pads.len(),
                all_pads
            );

            for (pad_name, properties) in pad_props {
                // Get the pad - it should already exist from linking
                // Try static pad first, then iterate through all pads (for request pads)
                let pad = if let Some(p) = element.static_pad(pad_name) {
                    p
                } else {
                    // For request pads (like mixer sink_0, sink_1), they were created during linking
                    // Iterate through existing pads instead of calling request_pad_simple (which can crash)
                    match element
                        .pads()
                        .into_iter()
                        .find(|p| p.name().as_str() == pad_name.as_str())
                    {
                        Some(p) => p,
                        None => {
                            warn!(
                                "Pad {}:{} not found when trying to apply pad properties. Available pads: {:?}",
                                element_id, pad_name, all_pads
                            );
                            continue;
                        }
                    }
                };

                // Enable QoS by default if the pad supports it (for buffer drop monitoring)
                if pad.has_property("qos") {
                    pad.set_property("qos", true);
                    debug!("Enabled QoS on pad {}:{}", element_id, pad_name);
                }

                info!(
                    "Applying {} properties to pad {}:{}: {:?}",
                    properties.len(),
                    element_id,
                    pad_name,
                    properties.keys().collect::<Vec<_>>()
                );

                // Apply each property
                for (prop_name, prop_value) in properties {
                    if let Err(e) =
                        self.set_pad_property(&pad, element_id, pad_name, prop_name, prop_value)
                    {
                        error!(
                            "Failed to set pad property {}:{}:{}: {}",
                            element_id, pad_name, prop_name, e
                        );
                    } else {
                        info!(
                            "Set pad property {}:{}:{} = {:?}",
                            element_id,
                            pad_name,
                            prop_name,
                            crate::redact::value(prop_name, prop_value)
                        );
                    }
                }
            }
        }
    }

    /// Put one reporting guard at the start of every link that leaves a vision
    /// mixer's output (PGM, multiview), so a consumer outside the mixer that
    /// refuses buffers does not stop the mixer or the other consumers (#1429).
    ///
    /// The link `mixer_out -> consumer` becomes `mixer_out -> guard` and
    /// `guard -> consumer`. This runs before [`Self::insert_tees_if_needed`], so
    /// a mixer output with several consumers gets a tee that feeds one guard
    /// per consumer, and an output with one consumer is guarded the same way.
    /// Links that do not start at a mixer output are returned as they are.
    ///
    /// Each guard is named `<consumer block or element id>:mixer_out_guard_<n>`.
    /// Open Live attributes a warning to the part of the source before the first
    /// colon, and ends the production on an error from the mixer's block, so the
    /// name never carries the mixer's id.
    ///
    /// A consumer that is itself a mixing block is not guarded here: a guard
    /// would turn its own errors into warnings, and a vision mixer's inputs
    /// start with a guard of their own.
    ///
    /// Every output of the audio mixer (main, monitor, aux, group) is guarded
    /// the same way, and those guards also contain `FLUSHING`: the ids are in
    /// `contain_flushing` (#933).
    pub(super) fn guard_mixer_output_consumers(
        links: Vec<Link>,
        blocks: &[BlockInstance],
    ) -> GuardedLinks {
        let mut outputs: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        for block in blocks {
            // The audio mixer's guards also contain FLUSHING (#933).
            let audio = block.block_definition_id == AUDIO_MIXER_BLOCK_ID;
            for spec in mixer_output_specs(block) {
                outputs.insert(spec, audio);
            }
        }
        if outputs.is_empty() {
            return GuardedLinks {
                links,
                guards: Vec::new(),
                contain_flushing: Vec::new(),
            };
        }

        let mut guarded = Vec::with_capacity(links.len());
        let mut guards: Vec<String> = Vec::new();
        let mut contain_flushing: Vec<String> = Vec::new();
        for link in links {
            let Some(&flushing) = outputs.get(&link.from) else {
                guarded.push(link);
                continue;
            };
            let consumer_element = ElementPadRef::from_string(&link.to).element_id;
            let consumer = blocks
                .iter()
                .find(|b| consumer_element.starts_with(&format!("{}:", b.id)));
            if consumer.is_some_and(|b| is_mixing_block(&b.block_definition_id)) {
                guarded.push(link);
                continue;
            }
            let owner = consumer.map_or(consumer_element.as_str(), |b| b.id.as_str());
            let guard_id = format!("{}:mixer_out_guard_{}", owner, guards.len());
            guarded.push(Link {
                from: link.from,
                to: format!("{}:sink", guard_id),
            });
            guarded.push(Link {
                from: format!("{}:src", guard_id),
                to: link.to,
            });
            if flushing {
                contain_flushing.push(guard_id.clone());
            }
            guards.push(guard_id);
        }
        GuardedLinks {
            links: guarded,
            guards,
            contain_flushing,
        }
    }

    /// The link as the flow declares it, for a link construction may have
    /// rewritten to start from an auto-tee.
    pub(super) fn declared_link(
        link: &Link,
        tees: &std::collections::HashMap<String, String>,
    ) -> Link {
        let (from_ref, _) = link.to_pad_refs();
        match tees.get(&from_ref.element_id) {
            Some(source) => Link {
                from: source.clone(),
                to: link.to.clone(),
            },
            None => link.clone(),
        }
    }

    /// `link` with a mixer output guard taken out of it: the end that is a
    /// guard is replaced by what `guarded`, the links before tee insertion,
    /// joins on the guard's other side.
    pub(super) fn unguarded_link(link: Link, guards: &[String], guarded: &[Link]) -> Link {
        let guard_of = |spec: &str| {
            let element = ElementPadRef::from_string(spec).element_id;
            guards.contains(&element).then_some(element)
        };
        let Link { mut from, mut to } = link;
        if let Some(guard) = guard_of(&from) {
            let sink = format!("{}:sink", guard);
            if let Some(into) = guarded.iter().find(|l| l.to == sink) {
                from = into.from.clone();
            }
        }
        if let Some(guard) = guard_of(&to) {
            let src = format!("{}:src", guard);
            if let Some(out) = guarded.iter().find(|l| l.from == src) {
                to = out.to.clone();
            }
        }
        Link { from, to }
    }

    /// Whether `src` has, or can be asked for, a source pad named `pad_name`.
    ///
    /// A refused link to such a pad is never retried: the `pad-added` handler
    /// only runs for pads that appear later, and a request pad that failed to
    /// link was released again. A pad that only appears on its own, such as
    /// `decodebin`'s `src_%u`, is still to come.
    pub(super) fn source_pad_is_available(src: &gst::Element, pad_name: &str) -> bool {
        if src
            .static_pad(pad_name)
            .is_some_and(|pad| pad.direction() == gst::PadDirection::Src)
        {
            return true;
        }
        src.pad_template_list().iter().any(|template| {
            template.direction() == gst::PadDirection::Src
                && template.presence() == gst::PadPresence::Request
                // A block output on a tee is declared as `src_%u` itself.
                && (pad_name == template.name_template()
                    || name_fits_template(pad_name, template.name_template()))
        })
    }

    /// Analyze links and insert tee elements where multiple links share the same source.
    pub(super) fn insert_tees_if_needed(original_links: &[strom_types::Link]) -> ProcessedLinks {
        use std::collections::HashMap;

        // Count how many times each source spec appears
        let mut source_counts: HashMap<String, usize> = HashMap::new();
        for link in original_links {
            *source_counts.entry(link.from.clone()).or_insert(0) += 1;
        }

        // Find sources that need a tee (appear more than once)
        let sources_needing_tee: Vec<String> = source_counts
            .iter()
            .filter(|(_, &count)| count > 1)
            .map(|(src, _)| src.clone())
            .collect();

        if sources_needing_tee.is_empty() {
            // No tees needed, return original links
            info!("No tee elements needed");
            return ProcessedLinks {
                links: original_links.to_vec(),
                tees: HashMap::new(),
            };
        }

        info!(
            "Auto-inserting {} tee element(s) for sources with multiple outputs",
            sources_needing_tee.len()
        );

        let mut new_links = Vec::new();
        let mut tees = HashMap::new();
        let mut tee_src_counters: HashMap<String, usize> = HashMap::new();

        for src_spec in &sources_needing_tee {
            let tee_id = format!("auto_tee_{}", src_spec.replace(":", "_"));
            tees.insert(tee_id.clone(), src_spec.clone());

            // Add link from original source to tee (without explicit sink pad, tee will auto-connect)
            new_links.push(strom_types::Link {
                from: src_spec.clone(),
                to: format!("{}:sink", tee_id),
            });

            info!("Created tee element '{}' for source '{}'", tee_id, src_spec);
        }

        // Process original links
        for link in original_links {
            if sources_needing_tee.contains(&link.from) {
                // This source needs a tee - link from tee to destination
                let tee_id = format!("auto_tee_{}", link.from.replace(":", "_"));

                // Get next src pad from tee (src_0, src_1, src_2, ...)
                let counter = tee_src_counters.entry(tee_id.clone()).or_insert(0);
                let tee_src_pad = format!("{}:src_{}", tee_id, counter);
                *counter += 1;

                new_links.push(strom_types::Link {
                    from: tee_src_pad,
                    to: link.to.clone(),
                });
            } else {
                // No tee needed, keep original link
                new_links.push(link.clone());
            }
        }

        ProcessedLinks {
            links: new_links,
            tees,
        }
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use std::collections::HashMap;
    use strom_types::block::Position;

    fn block(id: &str, definition: &str) -> BlockInstance {
        BlockInstance {
            id: id.to_string(),
            block_definition_id: definition.to_string(),
            name: None,
            properties: HashMap::new(),
            position: Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        }
    }

    fn link(from: &str, to: &str) -> Link {
        Link {
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    fn pairs(links: &[Link]) -> Vec<(&str, &str)> {
        links
            .iter()
            .map(|l| (l.from.as_str(), l.to.as_str()))
            .collect()
    }

    /// Only the links that start at the mixer's PGM or multiview output get a
    /// guard. The mixer's inputs, other blocks' outputs and plain elements stay
    /// as they are, and the guard is named for the consumer, never the mixer.
    #[test]
    fn a_guard_is_added_only_on_mixer_output_links() {
        let blocks = vec![
            block("vm", "builtin.vision_mixer"),
            block("rec", "builtin.recorder"),
        ];
        let links = vec![
            // Into the mixer.
            link("src:src", "vm:guard_0:sink"),
            // PGM to a block, and to a plain element.
            link("vm:queue_dist_out:src", "rec:video_in:sink"),
            link("vm:queue_dist_out:src", "pgm_sink:sink"),
            // Multiview to a plain element.
            link("vm:queue_mv_out:src", "mv_sink:sink"),
            // An element inside the mixer, and an unrelated link.
            link("vm:queue_0:src", "vm:mixer:sink_0"),
            link("other:src", "other_sink:sink"),
        ];
        let out = PipelineManager::guard_mixer_output_consumers(links, &blocks);

        assert_eq!(
            pairs(&out.links),
            vec![
                ("src:src", "vm:guard_0:sink"),
                ("vm:queue_dist_out:src", "rec:mixer_out_guard_0:sink"),
                ("rec:mixer_out_guard_0:src", "rec:video_in:sink"),
                ("vm:queue_dist_out:src", "pgm_sink:mixer_out_guard_1:sink"),
                ("pgm_sink:mixer_out_guard_1:src", "pgm_sink:sink"),
                ("vm:queue_mv_out:src", "mv_sink:mixer_out_guard_2:sink"),
                ("mv_sink:mixer_out_guard_2:src", "mv_sink:sink"),
                ("vm:queue_0:src", "vm:mixer:sink_0"),
                ("other:src", "other_sink:sink"),
            ]
        );
        assert_eq!(
            out.guards,
            vec![
                "rec:mixer_out_guard_0",
                "pgm_sink:mixer_out_guard_1",
                "mv_sink:mixer_out_guard_2",
            ]
        );
        // Open Live attributes by the part before the first colon: never the
        // mixer.
        for guard in &out.guards {
            assert_ne!(guard.split(':').next(), Some("vm"));
        }
    }

    /// Without a vision mixer nothing changes, and a mixer feeding another
    /// mixer is left to that mixer's own input guards.
    #[test]
    fn no_guard_without_a_mixer_output_link_or_for_another_mixer() {
        let links = vec![link("a:src", "b:sink")];
        let out = PipelineManager::guard_mixer_output_consumers(links.clone(), &[]);
        assert_eq!(pairs(&out.links), pairs(&links));
        assert!(out.guards.is_empty());

        let blocks = vec![
            block("vm1", "builtin.vision_mixer"),
            block("vm2", "builtin.vision_mixer"),
        ];
        let links = vec![link("vm1:queue_dist_out:src", "vm2:guard_0:sink")];
        let out = PipelineManager::guard_mixer_output_consumers(links.clone(), &blocks);
        assert_eq!(pairs(&out.links), pairs(&links));
        assert!(out.guards.is_empty());
    }

    /// The audio mixer's outputs are guarded too, and only those guards also
    /// contain `FLUSHING` (#933). A vision mixer's guard does not.
    #[test]
    fn audio_mixer_output_guards_contain_flushing() {
        let blocks = vec![
            block("mix", "builtin.mixer"),
            block("vm", "builtin.vision_mixer"),
            block("rec", "builtin.recorder"),
        ];
        let links = vec![
            link("mix:main_out_tee:src_%u", "rec:audio_in:sink"),
            link("mix:monitor_out_tee:src_%u", "mon:sink"),
            link("vm:queue_dist_out:src", "pgm:sink"),
        ];
        let out = PipelineManager::guard_mixer_output_consumers(links, &blocks);
        assert_eq!(
            out.guards,
            vec![
                "rec:mixer_out_guard_0",
                "mon:mixer_out_guard_1",
                "pgm:mixer_out_guard_2",
            ]
        );
        assert_eq!(
            out.contain_flushing,
            vec!["rec:mixer_out_guard_0", "mon:mixer_out_guard_1"]
        );
    }
}

#[cfg(test)]
mod repeated_link_tests {
    use super::*;
    use crate::blocks::BlockRegistry;
    use crate::events::EventBroadcaster;
    use std::collections::HashMap;
    use strom_types::{Element, Flow};

    fn element(id: &str, element_type: &str) -> Element {
        Element {
            id: id.to_string(),
            element_type: element_type.to_string(),
            properties: HashMap::new(),
            pad_properties: HashMap::new(),
            position: (0.0, 0.0),
        }
    }

    fn link(from: &str, to: &str) -> Link {
        Link {
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    /// Only an exact repeat into one named sink pad is dropped, and each
    /// dropped link is logged.
    #[tokio::test(flavor = "multi_thread")]
    async fn drop_repeated_links_drops_and_logs_only_repeats_into_a_named_pad() {
        gst::init().unwrap();
        let mut flow = Flow::new("repeated link test");
        flow.elements = vec![
            element("mix", "audiomixer"),
            element("ts", "mpegtsmux"),
            element("out", "fakesink"),
        ];
        let manager = PipelineManager::new(
            &flow,
            EventBroadcaster::default(),
            &BlockRegistry::new("test_blocks.json"),
            vec!["stun:stun.l.google.com:19302".to_string()],
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .expect("pipeline should build");

        let named = link("a:src", "out:sink");
        let kept_repeats = [
            // No sink pad named.
            link("b:src", "mix"),
            // A request pad template.
            link("c:src", "mix:sink_%u"),
            // An element whose pad name is not used.
            link("d:src", "ts:sink_65"),
        ];
        let mut links = vec![named.clone(), named.clone()];
        let mut expected = vec![("a:src", "out:sink")];
        for repeat in &kept_repeats {
            links.extend([repeat.clone(), repeat.clone()]);
            expected.extend([(repeat.from.as_str(), repeat.to.as_str()); 2]);
        }

        let (logs, _guard) = crate::redact::test_logs::capture();
        let kept = manager.drop_repeated_links(&links);

        let kept: Vec<(&str, &str)> = kept
            .iter()
            .map(|l| (l.from.as_str(), l.to.as_str()))
            .collect();
        assert_eq!(kept, expected);

        let logs = logs.text();
        let dropped: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("Dropping repeated link"))
            .collect();
        assert_eq!(dropped.len(), 1, "one link is dropped:\n{logs}");
        assert!(
            dropped[0].contains("Dropping repeated link: a:src -> out:sink"),
            "the line must name both ends:\n{logs}"
        );
    }

    /// Link ends are client-chosen ids, so the line that names a dropped link
    /// masks a secret in either end.
    #[tokio::test(flavor = "multi_thread")]
    async fn drop_repeated_links_logs_no_secret_from_either_end() {
        gst::init().unwrap();
        let mut flow = Flow::new("repeated link secret test");
        flow.elements = vec![element("out", "fakesink")];
        let manager = PipelineManager::new(
            &flow,
            EventBroadcaster::default(),
            &BlockRegistry::new("test_blocks.json"),
            vec!["stun:stun.l.google.com:19302".to_string()],
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .expect("pipeline should build");
        let secret = link("passphrase=hunter2:src", "token=hunter2:sink");

        let (logs, _guard) = crate::redact::test_logs::capture();
        manager.drop_repeated_links(&[secret.clone(), secret]);

        let logs = logs.text();
        assert!(
            logs.contains("Dropping repeated link"),
            "the repeat must be dropped and logged:\n{logs}"
        );
        crate::redact::test_logs::assert_no_secret(&logs);
    }
}
