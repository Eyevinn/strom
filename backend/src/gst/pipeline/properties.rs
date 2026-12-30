use super::{PipelineError, PipelineManager};
use crate::gst::volume_ramp::VolumeRampManager;
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom_types::mixer::{DEFAULT_VOLUME_RAMP_MS, MUTE_ANTICLICK_RAMP_MS};
use strom_types::{PipelineState, PropertyValue};
use tracing::{debug, info};

impl PipelineManager {
    /// Apply a Live Audio Router `routing_matrix` to a running pipeline.
    ///
    /// Every crosspoint of the instance is a `volume` element, so the write
    /// fans out: crosspoints named in the JSON go to their gain, and every
    /// other crosspoint of this instance goes to zero. Each write runs through
    /// `set_property`, which routes a `volume` element through the ramp
    /// manager — so a crosspoint opening or closing fades per sample instead
    /// of stepping (a step is an audible click).
    ///
    /// The crosspoints are enumerated from the live element map rather than
    /// from a build-time registry, so there is no global state to keep in step
    /// with the pipeline or to leak when a flow is torn down.
    ///
    /// `ramp_ms` is passed straight through, so with no caller override every
    /// crosspoint gets `DEFAULT_VOLUME_RAMP_MS` — the same short anti-click
    /// fade the mixer block uses for its faders. A caller that wants a
    /// broadcast-style transition can ask for a longer one.
    fn apply_live_routing(
        &self,
        instance_id: &str,
        value: &PropertyValue,
        ramp_ms: Option<u32>,
    ) -> Result<(), PipelineError> {
        use crate::blocks::builtin::liveaudiorouter;

        let PropertyValue::String(json) = value else {
            return Err(PipelineError::InvalidProperty {
                element: instance_id.to_string(),
                property: liveaudiorouter::ROUTING_MATRIX_PROPERTY.to_string(),
                reason: format!("expected a JSON string, got {value:?}"),
            });
        };

        let targets = liveaudiorouter::crosspoint_targets(
            instance_id,
            json,
            self.elements.keys().map(String::as_str),
        );
        let total = targets.len();
        let open = targets.iter().filter(|(_, gain)| *gain > 0.0).count();

        for (crosspoint_id, target) in targets {
            let Some(element) = self.elements.get(crosspoint_id) else {
                continue;
            };
            self.set_property(
                element,
                crosspoint_id,
                "volume",
                &PropertyValue::Float(target),
                ramp_ms,
            )?;
        }

        if total == 0 {
            return Err(PipelineError::ElementNotFound(format!(
                "{instance_id}: no Live Audio Router crosspoints in the running pipeline"
            )));
        }

        debug!(
            "Live Audio Router '{}': {} of {} crosspoints open",
            instance_id, open, total
        );
        Ok(())
    }

    /// Set a property on an element.
    ///
    /// `ramp_ms` is consulted only for routes that support smooth interpolation
    /// (currently audio `volume`-element `volume` and `mute`). Other properties
    /// are set immediately regardless. `None` selects the per-route default
    /// ramp (short anti-zipper for `volume`, short anti-click for `mute`); a
    /// caller can request a longer broadcast-style fade by passing an explicit
    /// duration (e.g. 500 ms for a route mute on-air/off-air).
    pub(super) fn set_property(
        &self,
        element: &gst::Element,
        element_id: &str,
        prop_name: &str,
        prop_value: &PropertyValue,
        ramp_ms: Option<u32>,
    ) -> Result<(), PipelineError> {
        debug!(
            "Setting property: {}.{} = {:?} (ramp_ms={:?})",
            element_id,
            prop_name,
            crate::redact::value(prop_name, prop_value),
            ramp_ms
        );

        // Audio volume element: route through the ramp manager to avoid
        // zipper noise (volume) and click artifacts (mute). The short-circuit
        // installs a control source / schedules the mute toggle and returns;
        // on failure (e.g. pipeline not yet running) we fall through to the
        // direct `set_property` path below. Volume accepts any numeric
        // PropertyValue (Float/Int/UInt) since clients sometimes send an
        // integer 0/1 — the underlying property is `gdouble`.
        if VolumeRampManager::is_volume_element(element) {
            if prop_name == "volume" {
                let target: Option<f64> = match prop_value {
                    PropertyValue::Float(v) => Some(*v),
                    PropertyValue::Int(v) => Some(*v as f64),
                    PropertyValue::UInt(v) => Some(*v as f64),
                    _ => None,
                };
                if let Some(target) = target {
                    let ramp_ms = ramp_ms.unwrap_or(DEFAULT_VOLUME_RAMP_MS);
                    let gate = self.send_gate(element_id);
                    // Open before the ramp is laid out, so none of it is lost.
                    if let Some(gate) = gate.filter(|_| target > 0.0) {
                        self.volume_ramps.set_send_gate(gate, element_id, true);
                    }
                    if self
                        .volume_ramps
                        .apply_volume_ramp(element, element_id, target, ramp_ms)
                    {
                        if let Some(gate) = gate.filter(|_| target <= 0.0) {
                            self.volume_ramps
                                .close_send_gate_after_ramp(element, gate, element_id, ramp_ms);
                        }
                        return Ok(());
                    }
                }
            } else if prop_name == "mute" {
                if let PropertyValue::Bool(v) = prop_value {
                    // Unmuting restores a volume, so the gate must let it by.
                    if let Some(gate) = self.send_gate(element_id).filter(|_| !*v) {
                        self.volume_ramps.set_send_gate(gate, element_id, true);
                    }
                    if self.volume_ramps.apply_mute(
                        element,
                        element_id,
                        *v,
                        ramp_ms.unwrap_or(MUTE_ANTICLICK_RAMP_MS),
                    ) {
                        return Ok(());
                    }
                }
            }
        }

        // Everything below ends up in a GLib property setter, and those panic
        // rather than fail: on a property that is missing, read-only or
        // construct-only, on a value whose type GLib would have to coerce, and
        // on one it has to clamp into range. A flow definition names both the
        // property and the value, so all of those are reachable straight from a
        // request body. Resolve the spec first and convert against it.
        let pspec =
            element
                .find_property(prop_name)
                .ok_or_else(|| PipelineError::InvalidProperty {
                    element: element_id.to_string(),
                    property: prop_name.to_string(),
                    reason: "Property not found".to_string(),
                })?;

        let value = checked_property_value(&pspec, prop_value).map_err(|reason| {
            PipelineError::InvalidProperty {
                element: element_id.to_string(),
                property: prop_name.to_string(),
                reason,
            }
        })?;

        set_checked_value(element, prop_name, &value).map_err(|reason| {
            PipelineError::InvalidProperty {
                element: element_id.to_string(),
                property: prop_name.to_string(),
                reason,
            }
        })?;

        // A send volume written without a ramp takes its gate with it.
        if prop_name == "volume" {
            if let Some(gate) = self.send_gate(element_id) {
                let open = element.property::<f64>("volume") > 0.0;
                self.volume_ramps.set_send_gate(gate, element_id, open);
            }
        }

        Ok(())
    }

    /// The gate of the send branch whose `volume` element is `element_id`, if
    /// that is a send of an audio mixer.
    fn send_gate(&self, element_id: &str) -> Option<&gst::Element> {
        self.elements
            .get(&crate::blocks::builtin::mixer::send_gate_id(element_id))
    }

    /// Update a property on a live element in the pipeline.
    /// Validates that the property can be changed in the current pipeline state.
    ///
    /// `ramp_ms` is consulted only for routes that support smooth interpolation
    /// (currently audio `volume`-element `volume` and `mute`). For other
    /// properties it is silently ignored.
    pub fn update_element_property(
        &self,
        element_id: &str,
        property_name: &str,
        value: &PropertyValue,
        ramp_ms: Option<u32>,
    ) -> Result<(), PipelineError> {
        debug!(
            "Updating property {}.{} to {:?} on running pipeline (ramp_ms={:?})",
            element_id,
            property_name,
            crate::redact::value(property_name, value),
            ramp_ms
        );

        // Get element reference
        let element = self
            .elements
            .get(element_id)
            .ok_or_else(|| PipelineError::ElementNotFound(element_id.to_string()))?;

        // Get current pipeline state
        let state = self.get_state();

        // Time Offset block: `offset_ms` is not an element property but a
        // pad-offset. Intercept and apply directly, then trigger a latency
        // recalc so downstream sinks resync. The interceptor logs the new
        // value at debug; we don't double-log here.
        if crate::blocks::builtin::time_offset::try_apply_live_offset(
            element,
            element_id,
            property_name,
            value,
        ) {
            let _ = self.pipeline.recalculate_latency();
            return Ok(());
        }

        // Strip Switcher: `program` is an input number, and the selector takes
        // a pad.
        if let Some(result) =
            crate::blocks::builtin::strip_switcher::set_program(element, property_name, value)
        {
            return result.map_err(|reason| PipelineError::InvalidProperty {
                element: element_id.to_string(),
                property: property_name.to_string(),
                reason,
            });
        }

        // HTML Input: cefsrc loads a new URL into a running browser, but does
        // not flag the property as mutable in PLAYING.
        if let Some(result) = crate::blocks::builtin::html_input::try_apply_live_url(
            element,
            element_id,
            property_name,
            value,
        ) {
            return result.map_err(|reason| PipelineError::InvalidProperty {
                element: element_id.to_string(),
                property: property_name.to_string(),
                reason,
            });
        }

        // Live Audio Router: `routing_matrix` is one JSON string describing the
        // gain of every crosspoint, and each crosspoint is its own `volume`
        // element. One property write therefore fans out to many elements —
        // handled here rather than by the single-element paths below.
        if property_name == crate::blocks::builtin::liveaudiorouter::ROUTING_MATRIX_PROPERTY {
            if let Some(instance_id) =
                crate::blocks::builtin::liveaudiorouter::instance_from_anchor(element_id)
            {
                return self.apply_live_routing(instance_id, value, ramp_ms);
            }
        }

        // Translate property name/value for elements that need conversion.
        // Mixer strom-dsp elements use different property names than LV2 conventions.
        // AudioGain stores gain in dB but GStreamer volume element expects linear.
        let mut translations = crate::blocks::builtin::mixer::translate_property_for_element(
            element,
            property_name,
            value,
        );
        if translations.is_empty() {
            translations = crate::blocks::builtin::audiogain::translate_property(
                element_id,
                property_name,
                value,
            );
        }

        if translations.is_empty() {
            // No translation needed, use original property
            self.validate_property_mutability(element, element_id, property_name, state)?;
            self.set_property(element, element_id, property_name, value, ramp_ms)?;
        } else {
            for (translated_name, translated_value) in &translations {
                debug!(
                    "Translated property {}.{} -> {}.{}",
                    element_id, property_name, element_id, translated_name
                );
                self.validate_property_mutability(element, element_id, translated_name, state)?;
                self.set_property(
                    element,
                    element_id,
                    translated_name,
                    translated_value,
                    ramp_ms,
                )?;
            }
        }

        // Audio mixer: a routing change also moves the channel in or out of
        // the N-1 returns, over the same ramp.
        if property_name == "volume" {
            self.return_taps
                .follow(&self.elements, element_id, value, |tap, tap_id, volume| {
                    let volume = PropertyValue::Float(volume);
                    self.set_property(tap, tap_id, "volume", &volume, ramp_ms)
                })?;
        }

        info!(
            "Successfully updated element property {}.{} to {:?}",
            element_id,
            property_name,
            crate::redact::value(property_name, value)
        );

        Ok(())
    }

    /// Get current value of a property from a live element.
    pub fn get_element_property(
        &self,
        element_id: &str,
        property_name: &str,
    ) -> Result<PropertyValue, PipelineError> {
        let element = self
            .elements
            .get(element_id)
            .ok_or_else(|| PipelineError::ElementNotFound(element_id.to_string()))?;

        // Time Offset block: `offset_ms` is a pad-offset rather than an
        // element property — mirror the write-path interceptor so the value
        // can be read back via the same API.
        if let Some(v) = crate::blocks::builtin::time_offset::try_read_live_offset(
            element,
            element_id,
            property_name,
        ) {
            return Ok(v);
        }

        if let Some(v) = crate::blocks::builtin::strip_switcher::program_of(element, property_name)
        {
            return Ok(v);
        }

        // Get property spec to determine type
        let pspec =
            element
                .find_property(property_name)
                .ok_or_else(|| PipelineError::InvalidProperty {
                    element: element_id.to_string(),
                    property: property_name.to_string(),
                    reason: "Property not found".to_string(),
                })?;

        read_property(element.upcast_ref(), &pspec).map_err(|reason| {
            PipelineError::InvalidProperty {
                element: element_id.to_string(),
                property: property_name.to_string(),
                reason,
            }
        })
    }

    /// Get all readable property values from a live element.
    pub fn get_element_properties(
        &self,
        element_id: &str,
    ) -> Result<HashMap<String, PropertyValue>, PipelineError> {
        let element = self
            .elements
            .get(element_id)
            .ok_or_else(|| PipelineError::ElementNotFound(element_id.to_string()))?;

        let mut properties = HashMap::new();

        // Get all properties from the element
        for pspec in element.list_properties() {
            let name = pspec.name().to_string();

            // Skip non-readable properties
            if !pspec.flags().contains(glib::ParamFlags::READABLE) {
                continue;
            }

            // Skip internal/private properties
            if name.starts_with('_') {
                continue;
            }

            // Try to get the property value
            if let Ok(value) = self.get_element_property(element_id, &name) {
                properties.insert(name, value);
            }
        }

        // Surface synthetic block properties that don't live on the element
        // itself (e.g. Time Offset's `offset_ms`, which is a pad-offset).
        if let Some((name, value)) =
            crate::blocks::builtin::time_offset::live_offset_property_entry(element, element_id)
        {
            properties.insert(name, value);
        }

        Ok(properties)
    }

    /// Update a property on a pad in the pipeline.
    /// Validates that the property can be changed in the current pipeline state.
    pub fn update_pad_property(
        &self,
        element_id: &str,
        pad_name: &str,
        property_name: &str,
        value: &PropertyValue,
    ) -> Result<(), PipelineError> {
        debug!(
            "Updating pad property {}:{}:{} to {:?}",
            element_id,
            pad_name,
            property_name,
            crate::redact::value(property_name, value)
        );

        // Get element reference
        let element = self
            .elements
            .get(element_id)
            .ok_or_else(|| PipelineError::ElementNotFound(element_id.to_string()))?;

        // Get pad reference - try static pad first, then request pad
        let pad = if let Some(p) = element.static_pad(pad_name) {
            p
        } else if let Some(p) = element.request_pad_simple(pad_name) {
            p
        } else {
            return Err(PipelineError::PadNotFound {
                element: element_id.to_string(),
                pad: pad_name.to_string(),
            });
        };

        // Get current pipeline state
        let state = self.get_state();

        // Validate property is mutable in current state (using pad's property spec)
        self.validate_pad_property_mutability(&pad, element_id, pad_name, property_name, state)?;

        // Set the property on the pad
        self.set_pad_property(&pad, element_id, pad_name, property_name, value)?;

        info!(
            "Successfully updated pad property {}:{}:{} to {:?}",
            element_id,
            pad_name,
            property_name,
            crate::redact::value(property_name, value)
        );

        Ok(())
    }

    /// Get current value of a property from a pad.
    pub fn get_pad_property(
        &self,
        element_id: &str,
        pad_name: &str,
        property_name: &str,
    ) -> Result<PropertyValue, PipelineError> {
        let element = self
            .elements
            .get(element_id)
            .ok_or_else(|| PipelineError::ElementNotFound(element_id.to_string()))?;

        // `static_pad` also finds request pads that already exist. A read must
        // not request one: the new pad would stay on the element, unlinked,
        // for the life of the flow.
        let pad = element
            .static_pad(pad_name)
            .ok_or_else(|| PipelineError::PadNotFound {
                element: element_id.to_string(),
                pad: pad_name.to_string(),
            })?;

        // Get property spec to determine type
        let pspec =
            pad.find_property(property_name)
                .ok_or_else(|| PipelineError::InvalidProperty {
                    element: format!("{}:{}", element_id, pad_name),
                    property: property_name.to_string(),
                    reason: "Property not found on pad".to_string(),
                })?;

        read_property(pad.upcast_ref(), &pspec).map_err(|reason| PipelineError::InvalidProperty {
            element: format!("{}:{}", element_id, pad_name),
            property: property_name.to_string(),
            reason,
        })
    }

    /// Get all readable property values from a pad.
    pub fn get_pad_properties(
        &self,
        element_id: &str,
        pad_name: &str,
    ) -> Result<HashMap<String, PropertyValue>, PipelineError> {
        let element = self
            .elements
            .get(element_id)
            .ok_or_else(|| PipelineError::ElementNotFound(element_id.to_string()))?;

        // `static_pad` also finds request pads that already exist. A read must
        // not request one: the new pad would stay on the element, unlinked,
        // for the life of the flow.
        let pad = element
            .static_pad(pad_name)
            .ok_or_else(|| PipelineError::PadNotFound {
                element: element_id.to_string(),
                pad: pad_name.to_string(),
            })?;

        let mut properties = HashMap::new();

        // Get all properties from the pad
        for pspec in pad.list_properties() {
            let name = pspec.name().to_string();

            // Skip non-readable properties
            if !pspec.flags().contains(glib::ParamFlags::READABLE) {
                continue;
            }

            // Skip internal/private properties
            if name.starts_with('_') {
                continue;
            }

            // Try to get the property value
            if let Ok(value) = self.get_pad_property(element_id, pad_name, &name) {
                properties.insert(name, value);
            }
        }

        Ok(properties)
    }

    /// Set a property on a pad.
    pub(super) fn set_pad_property(
        &self,
        pad: &gst::Pad,
        element_id: &str,
        pad_name: &str,
        prop_name: &str,
        prop_value: &PropertyValue,
    ) -> Result<(), PipelineError> {
        debug!(
            "Setting pad property: {}:{}:{} = {:?}",
            element_id,
            pad_name,
            prop_name,
            crate::redact::value(prop_name, prop_value)
        );

        // Some pad properties are version- or backend-specific. The clearest
        // example is `sizing-policy`, which exists on `GstVideoAggregatorPad`
        // and `GstGLVideoMixerPad` only from GStreamer 1.24 onward. On 1.22
        // calling `set_property_from_str` for a missing property panics
        // ("property '...' of type '...' not found"), which would crash the
        // tokio worker building the pipeline. Skip gracefully instead.
        if !pad.has_property(prop_name) {
            debug!(
                "Pad {}:{} has no property '{}' (likely a GStreamer version/backend difference) - skipping",
                element_id, pad_name, prop_name
            );
            return Ok(());
        }

        // Same checked conversion as the element path: `set_property_from_str`
        // panics on a value it cannot parse for the property, and pad
        // properties come from the flow definition too.
        let pspec = pad
            .find_property(prop_name)
            .ok_or_else(|| PipelineError::InvalidProperty {
                element: format!("{}:{}", element_id, pad_name),
                property: prop_name.to_string(),
                reason: "Property not found on pad".to_string(),
            })?;

        let value = checked_property_value(&pspec, prop_value).map_err(|reason| {
            PipelineError::InvalidProperty {
                element: format!("{}:{}", element_id, pad_name),
                property: prop_name.to_string(),
                reason,
            }
        })?;

        set_checked_value(pad, prop_name, &value).map_err(|reason| {
            PipelineError::InvalidProperty {
                element: format!("{}:{}", element_id, pad_name),
                property: prop_name.to_string(),
                reason,
            }
        })?;

        Ok(())
    }

    /// Validate that a pad property can be changed in the current pipeline state.
    fn validate_pad_property_mutability(
        &self,
        pad: &gst::Pad,
        element_id: &str,
        pad_name: &str,
        property_name: &str,
        current_state: PipelineState,
    ) -> Result<(), PipelineError> {
        let pspec =
            pad.find_property(property_name)
                .ok_or_else(|| PipelineError::InvalidProperty {
                    element: format!("{}:{}", element_id, pad_name),
                    property: property_name.to_string(),
                    reason: "Property not found on pad".to_string(),
                })?;

        let flags = pspec.flags();

        // Check if property is writable
        if !flags.contains(glib::ParamFlags::WRITABLE) {
            return Err(PipelineError::InvalidProperty {
                element: format!("{}:{}", element_id, pad_name),
                property: property_name.to_string(),
                reason: "Property is not writable".to_string(),
            });
        }

        // Check if property is construct-only
        if flags.contains(glib::ParamFlags::CONSTRUCT_ONLY) {
            return Err(PipelineError::InvalidProperty {
                element: format!("{}:{}", element_id, pad_name),
                property: property_name.to_string(),
                reason: "Property is construct-only and cannot be changed after pad creation"
                    .to_string(),
            });
        }

        // Check if property can be changed in current state
        // GStreamer-specific flags (from gstreamer-sys)
        // GST_PARAM_MUTABLE_READY = 0x400
        // GST_PARAM_MUTABLE_PAUSED = 0x800
        // GST_PARAM_MUTABLE_PLAYING = 0x1000
        // GST_PARAM_CONTROLLABLE = 0x200
        let flags_bits = flags.bits();
        let mutable_in_ready = (flags_bits & 0x400) != 0;
        let mutable_in_paused = (flags_bits & 0x800) != 0;
        let mutable_in_playing = (flags_bits & 0x1000) != 0;
        let controllable = (flags_bits & 0x200) != 0;

        // Controllable properties can generally be changed at runtime
        let can_change_at_runtime = controllable;

        match current_state {
            PipelineState::Playing => {
                if !mutable_in_playing && !can_change_at_runtime {
                    return Err(PipelineError::PropertyNotMutable {
                        element: format!("{}:{}", element_id, pad_name),
                        property: property_name.to_string(),
                        state: current_state,
                    });
                }
            }
            PipelineState::Paused => {
                if !mutable_in_paused && !mutable_in_playing && !can_change_at_runtime {
                    return Err(PipelineError::PropertyNotMutable {
                        element: format!("{}:{}", element_id, pad_name),
                        property: property_name.to_string(),
                        state: current_state,
                    });
                }
            }
            PipelineState::Ready => {
                if !mutable_in_ready && !mutable_in_paused && !mutable_in_playing {
                    return Err(PipelineError::PropertyNotMutable {
                        element: format!("{}:{}", element_id, pad_name),
                        property: property_name.to_string(),
                        state: current_state,
                    });
                }
            }
            PipelineState::Null => {
                // All writable, non-construct-only properties can be changed in NULL state
            }
        }

        Ok(())
    }

    /// Validate that a property can be changed in the current pipeline state.
    fn validate_property_mutability(
        &self,
        element: &gst::Element,
        element_id: &str,
        property_name: &str,
        current_state: PipelineState,
    ) -> Result<(), PipelineError> {
        let pspec =
            element
                .find_property(property_name)
                .ok_or_else(|| PipelineError::InvalidProperty {
                    element: element_id.to_string(),
                    property: property_name.to_string(),
                    reason: "Property not found".to_string(),
                })?;

        let flags = pspec.flags();

        // Check if property is writable
        if !flags.contains(glib::ParamFlags::WRITABLE) {
            return Err(PipelineError::InvalidProperty {
                element: element_id.to_string(),
                property: property_name.to_string(),
                reason: "Property is not writable".to_string(),
            });
        }

        // Check if property is construct-only
        if flags.contains(glib::ParamFlags::CONSTRUCT_ONLY) {
            return Err(PipelineError::InvalidProperty {
                element: element_id.to_string(),
                property: property_name.to_string(),
                reason: "Property is construct-only and cannot be changed after element creation"
                    .to_string(),
            });
        }

        // Check if property can be changed in current state
        // GStreamer-specific flags (from gstreamer-sys)
        // GST_PARAM_MUTABLE_READY = 0x400
        // GST_PARAM_MUTABLE_PAUSED = 0x800
        // GST_PARAM_MUTABLE_PLAYING = 0x1000
        // GST_PARAM_CONTROLLABLE = 0x200
        let flags_bits = flags.bits();
        let mutable_in_ready = (flags_bits & 0x400) != 0;
        let mutable_in_paused = (flags_bits & 0x800) != 0;
        let mutable_in_playing = (flags_bits & 0x1000) != 0;
        let controllable = (flags_bits & 0x200) != 0;

        // Controllable properties can generally be changed at runtime
        // They're designed for dynamic updates via GstController
        let can_change_at_runtime = controllable;

        match current_state {
            PipelineState::Playing => {
                if !mutable_in_playing && !can_change_at_runtime {
                    return Err(PipelineError::PropertyNotMutable {
                        element: element_id.to_string(),
                        property: property_name.to_string(),
                        state: current_state,
                    });
                }
            }
            PipelineState::Paused => {
                if !mutable_in_paused && !mutable_in_playing && !can_change_at_runtime {
                    return Err(PipelineError::PropertyNotMutable {
                        element: element_id.to_string(),
                        property: property_name.to_string(),
                        state: current_state,
                    });
                }
            }
            PipelineState::Ready => {
                if !mutable_in_ready && !mutable_in_paused && !mutable_in_playing {
                    return Err(PipelineError::PropertyNotMutable {
                        element: element_id.to_string(),
                        property: property_name.to_string(),
                        state: current_state,
                    });
                }
            }
            PipelineState::Null => {
                // All writable, non-construct-only properties can be changed in NULL state
            }
        }

        Ok(())
    }
}

/// How many enum members an error message lists before it gives up.
const MAX_LISTED_ENUM_VALUES: usize = 24;

/// Convert a client-supplied `PropertyValue` into a `glib::Value` that `pspec`
/// is known to accept.
///
/// GLib's property setters signal every kind of misuse by panicking: an
/// unwritable or construct-only property, a value whose type it would have to
/// coerce, and a value `g_param_value_validate` has to clamp all abort the
/// calling thread. `POST /api/flows` lets a client pick the property name and
/// the value, so an unchecked `set_property` turns a request body into a panic
/// — `{"pattern": 1}` on a `videotestsrc` is enough, and the unwind crosses the
/// axum handler and skips the flow's teardown. Nothing reaches GLib from here
/// without having been checked against the spec first.
fn checked_property_value(
    pspec: &glib::ParamSpec,
    prop_value: &PropertyValue,
) -> Result<glib::Value, String> {
    if !pspec.flags().contains(glib::ParamFlags::WRITABLE) {
        return Err("Property is not writable".to_string());
    }
    if pspec.flags().contains(glib::ParamFlags::CONSTRUCT_ONLY) {
        return Err(
            "Property is construct-only and cannot be set after element creation".to_string(),
        );
    }

    let target = pspec.value_type();
    let target_name = target.name();

    // Strings go through GStreamer's own deserializer, which understands enum
    // nicks, flag lists ("a+b"), caps, fractions and structures. It is the same
    // conversion `set_property_from_str` performs, without its `unwrap` — a
    // string that doesn't parse comes back as an error rather than a panic.
    if let PropertyValue::String(v) = prop_value {
        if target == gst::Structure::static_type() && v == "NULL" {
            return Ok(None::<gst::Structure>.to_value());
        }
        return deserialized_value(pspec, v, target_name);
    }

    if let PropertyValue::Bool(v) = prop_value {
        if target == glib::Type::BOOL {
            return Ok(v.to_value());
        }
    }

    // GLib enums are integers underneath, so an integer that names a real
    // member is as good as its nick string. One that doesn't is an error:
    // GLib would clamp it to the property default and then panic because it
    // had to clamp.
    if target.is_a(glib::Type::ENUM) {
        let n = integer_operand(prop_value, target_name)?;
        let class = glib::EnumClass::with_type(target)
            .ok_or_else(|| format!("Cannot read the enum class of {}", target_name))?;
        return i32::try_from(n)
            .ok()
            .and_then(|n| class.to_value(n))
            .ok_or_else(|| {
                format!(
                    "{} is not a valid {} value ({})",
                    n,
                    target_name,
                    enum_choices(&class)
                )
            });
    }

    // Flags are a bitmask of integers, so the deserializer assembles the whole
    // mask at once; `check_against_spec` is what tests it against the class.
    if target.is_a(glib::Type::FLAGS) {
        let n = integer_operand(prop_value, target_name)?;
        let bits =
            u32::try_from(n).map_err(|_| format!("{} is not a {} bitmask", n, target_name))?;
        return deserialized_value(pspec, &bits.to_string(), target_name);
    }

    // Numbers: convert into the property's own type and reject anything outside
    // the range the spec declares, for the same reason as the enum above.
    macro_rules! ranged_int {
        ($spec:ty, $rust:ty) => {{
            let n = integer_operand(prop_value, target_name)?;
            let (min, max) = pspec
                .downcast_ref::<$spec>()
                .map(|p| (p.minimum() as i128, p.maximum() as i128))
                .unwrap_or((<$rust>::MIN as i128, <$rust>::MAX as i128));
            if n < min || n > max {
                return Err(out_of_range(n, target_name, min, max));
            }
            Ok((n as $rust).to_value())
        }};
    }

    macro_rules! ranged_float {
        ($spec:ty, $rust:ty) => {{
            let n = float_operand(prop_value, target_name)?;
            let (min, max) = pspec
                .downcast_ref::<$spec>()
                .map(|p| (p.minimum() as f64, p.maximum() as f64))
                .unwrap_or((<$rust>::MIN as f64, <$rust>::MAX as f64));
            // A NaN fails this comparison too, which is what we want.
            if !(min..=max).contains(&n) {
                return Err(out_of_range(n, target_name, min, max));
            }
            Ok((n as $rust).to_value())
        }};
    }

    match target {
        glib::Type::I8 => ranged_int!(glib::ParamSpecChar, i8),
        glib::Type::U8 => ranged_int!(glib::ParamSpecUChar, u8),
        glib::Type::I32 => ranged_int!(glib::ParamSpecInt, i32),
        glib::Type::U32 => ranged_int!(glib::ParamSpecUInt, u32),
        glib::Type::I64 => ranged_int!(glib::ParamSpecInt64, i64),
        glib::Type::U64 => ranged_int!(glib::ParamSpecUInt64, u64),
        glib::Type::F32 => ranged_float!(glib::ParamSpecFloat, f32),
        glib::Type::F64 => ranged_float!(glib::ParamSpecDouble, f64),
        // Everything else — booleans written as 0/1, fractions, caps,
        // structures, boxed and object types, and the C `long` types glib-rs
        // cannot build a `Value` for — is only reachable through the
        // deserializer, so hand it the value's text form. A pad property
        // rejected here is only logged (`linking.rs`) and the flow starts
        // misconfigured, so accept every shape GStreamer can parse.
        _ => deserialized_value(pspec, &text_form(prop_value), target_name),
    }
}

/// Build a value from its text form and check the result against the spec.
///
/// `gst_value_deserialize` parses text into the property's type but never
/// consults the `GParamSpec`, so `"-5"` for a `gint` whose minimum is `-1`
/// comes back happily — GLib then clamps it and panics because it had to.
/// `-5` in its integer form is rejected before it gets that far; two
/// spellings of one value must not differ, and `catch_unwind` is a backstop
/// rather than the guard an ordinary request runs into.
fn deserialized_value(
    pspec: &glib::ParamSpec,
    text: &str,
    target_name: &str,
) -> Result<glib::Value, String> {
    let value = glib::Value::deserialize_with_pspec(text, pspec)
        .map_err(|_| format!("Cannot parse \"{}\" as {}", text, target_name))?;
    check_against_spec(pspec, &value, target_name)?;
    Ok(value)
}

/// Reject a deserialized value the `GParamSpec` would have to clamp.
///
/// Enums need no check here: GStreamer's deserializer resolves them through
/// the enum class and fails on a name, nick or integer that is not a member.
/// Flags and the ranged numeric types do — the deserializer assembles those
/// arithmetically and hands back whatever it read.
fn check_against_spec(
    pspec: &glib::ParamSpec,
    value: &glib::Value,
    target_name: &str,
) -> Result<(), String> {
    let target = pspec.value_type();

    if target.is_a(glib::Type::FLAGS) {
        let class = glib::FlagsClass::with_type(target)
            .ok_or_else(|| format!("Cannot read the flags class of {}", target_name))?;
        let mask = class.values().iter().fold(0u32, |m, v| m | v.value());
        // Flags transform to their integer form; a class GLib cannot transform
        // is left to the `catch_unwind`.
        if let Some(bits) = value
            .transform::<u32>()
            .ok()
            .and_then(|v| v.get::<u32>().ok())
        {
            if bits & !mask != 0 {
                return Err(format!(
                    "{} sets bits that are not part of {} (valid mask: {:#x})",
                    bits, target_name, mask
                ));
            }
        }
        return Ok(());
    }

    macro_rules! check_int {
        ($spec:ty, $rust:ty) => {{
            if let (Some(p), Ok(n)) = (pspec.downcast_ref::<$spec>(), value.get::<$rust>()) {
                let (n, min, max) = (n as i128, p.minimum() as i128, p.maximum() as i128);
                if n < min || n > max {
                    return Err(out_of_range(n, target_name, min, max));
                }
            }
        }};
    }

    macro_rules! check_float {
        ($spec:ty, $rust:ty) => {{
            if let (Some(p), Ok(n)) = (pspec.downcast_ref::<$spec>(), value.get::<$rust>()) {
                let (n, min, max) = (n as f64, p.minimum() as f64, p.maximum() as f64);
                if !(min..=max).contains(&n) {
                    return Err(out_of_range(n, target_name, min, max));
                }
            }
        }};
    }

    match target {
        glib::Type::I8 => check_int!(glib::ParamSpecChar, i8),
        glib::Type::U8 => check_int!(glib::ParamSpecUChar, u8),
        glib::Type::I32 => check_int!(glib::ParamSpecInt, i32),
        glib::Type::U32 => check_int!(glib::ParamSpecUInt, u32),
        glib::Type::I64 => check_int!(glib::ParamSpecInt64, i64),
        glib::Type::U64 => check_int!(glib::ParamSpecUInt64, u64),
        glib::Type::F32 => check_float!(glib::ParamSpecFloat, f32),
        glib::Type::F64 => check_float!(glib::ParamSpecDouble, f64),
        _ => {}
    }

    Ok(())
}

/// One wording for "the spec would have had to clamp this".
fn out_of_range<T: std::fmt::Display>(n: T, target_name: &str, min: T, max: T) -> String {
    format!(
        "Value {} is out of range for {} ({}..={})",
        n, target_name, min, max
    )
}

/// Read a property off an element or a pad as a [`PropertyValue`].
///
/// Enums come back as their nick (`snow`, `keep-aspect-ratio`): that is the
/// form the write path accepts, so a value read here can be written back.
/// Types not handled here (flags, caps, boxed, objects) are reported as
/// unsupported, and the listing callers leave them out of their maps.
fn read_property(obj: &glib::Object, pspec: &glib::ParamSpec) -> Result<PropertyValue, String> {
    let name = pspec.name();
    let value_type = pspec.value_type();

    let value = match value_type.name() {
        "gchararray" => {
            let v = obj.property::<Option<String>>(name);
            // A cefsrc whose page is being born holds a marker, not its URL,
            // and a steered one keeps its first URL. Only `url` is mapped.
            v.map(|v| crate::cef_pages::shown_string_property(obj, name, v))
                .map(PropertyValue::String)
                .unwrap_or(PropertyValue::String(String::new()))
        }
        "gboolean" => PropertyValue::Bool(obj.property::<bool>(name)),
        "gint" | "glong" => PropertyValue::Int(obj.property::<i32>(name) as i64),
        "gint64" => PropertyValue::Int(obj.property::<i64>(name)),
        "guint" | "gulong" => PropertyValue::UInt(obj.property::<u32>(name) as u64),
        "guint64" => PropertyValue::UInt(obj.property::<u64>(name)),
        "gfloat" => PropertyValue::Float(obj.property::<f32>(name) as f64),
        "gdouble" => PropertyValue::Float(obj.property::<f64>(name)),
        // Each enum reports its own type name (`GstVideoTestSrcPattern`), so
        // it is matched by ancestry, and read through the GValue: glib will
        // not hand an enum GValue out as a `gint`.
        _ if value_type.is_a(glib::Type::ENUM) => {
            let value = obj.property_value(name);
            let (_, member) = glib::EnumValue::from_value(&value)
                .ok_or_else(|| format!("Cannot read enum value of type {}", value_type.name()))?;
            PropertyValue::String(member.nick().to_string())
        }
        other => return Err(format!("Unsupported property type: {}", other)),
    };

    Ok(value)
}

/// The text form GStreamer's deserializer takes.
fn text_form(prop_value: &PropertyValue) -> String {
    match prop_value {
        PropertyValue::String(v) => v.clone(),
        PropertyValue::Int(v) => v.to_string(),
        PropertyValue::UInt(v) => v.to_string(),
        PropertyValue::Float(v) => v.to_string(),
        PropertyValue::Bool(v) => v.to_string(),
    }
}

/// Apply an already-checked value, refusing to let GLib abort the thread.
///
/// `checked_property_value` aims to leave nothing for GLib to reject, but a
/// `GParamSpec` subclass may carry validation of its own that it can only
/// report by panicking. An unwind from here would cross the axum handler,
/// which drops the client's connection without a response and skips the
/// caller's teardown, leaving a half-built flow behind — so treat a panic as
/// one more way for the value to be invalid.
fn set_checked_value<O: IsA<glib::Object>>(
    obj: &O,
    prop_name: &str,
    value: &glib::Value,
) -> Result<(), String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        obj.set_property_from_value(prop_name, value);
    }))
    .map_err(|_| "GLib rejected the value (see the log for details)".to_string())
}

/// Apply a client-supplied property the way the generic path does.
///
/// Block builders apply their own properties, with the raw setters the generic
/// path no longer uses: `set_property_from_str` is `find_property().unwrap()`
/// plus a setter that aborts the thread whenever `g_param_value_validate` has
/// to clamp. A block that forwards a request body into it is one call away
/// from the panic class the generic path closed, so blocks go through here
/// instead — the same conversion, returning the reason rather than unwinding.
///
/// The check reads the element's own `GParamSpec`, so there is no second copy
/// of the range to drift from the element's.
pub(crate) fn set_property_checked<O: IsA<glib::Object>>(
    obj: &O,
    prop_name: &str,
    prop_value: &PropertyValue,
) -> Result<(), String> {
    let pspec = obj
        .find_property(prop_name)
        .ok_or_else(|| "Property not found".to_string())?;
    let value = checked_property_value(&pspec, prop_value)?;
    set_checked_value(obj, prop_name, &value)
}

/// The integer a client meant, whatever numeric shape it arrived in.
fn integer_operand(prop_value: &PropertyValue, target_name: &str) -> Result<i128, String> {
    match prop_value {
        PropertyValue::Int(v) => Ok(*v as i128),
        PropertyValue::UInt(v) => Ok(*v as i128),
        // A client that went through JSON may have lost the difference between
        // 2 and 2.0. A value with an actual fraction is a real mismatch.
        PropertyValue::Float(v) if v.is_finite() && v.fract() == 0.0 => Ok(*v as i128),
        PropertyValue::Float(v) => Err(format!(
            "Property expects {}, got the non-integer value {}",
            target_name, v
        )),
        PropertyValue::Bool(_) => Err(format!("Property expects {}, got a boolean", target_name)),
        PropertyValue::String(_) => Err(format!("Property expects {}, got a string", target_name)),
    }
}

/// The float a client meant, whatever numeric shape it arrived in.
fn float_operand(prop_value: &PropertyValue, target_name: &str) -> Result<f64, String> {
    match prop_value {
        PropertyValue::Float(v) => Ok(*v),
        PropertyValue::Int(v) => Ok(*v as f64),
        PropertyValue::UInt(v) => Ok(*v as f64),
        PropertyValue::Bool(_) => Err(format!("Property expects {}, got a boolean", target_name)),
        PropertyValue::String(_) => Err(format!("Property expects {}, got a string", target_name)),
    }
}

/// The members of an enum, for an error message that tells a client what it
/// could have sent instead.
fn enum_choices(class: &glib::EnumClass) -> String {
    let values = class.values();
    let mut listed: Vec<String> = values
        .iter()
        .take(MAX_LISTED_ENUM_VALUES)
        .map(|v| format!("{}={}", v.value(), v.nick()))
        .collect();
    if values.len() > MAX_LISTED_ENUM_VALUES {
        listed.push("...".to_string());
    }
    format!("valid: {}", listed.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `videotestsrc` carries one of everything this module has to get right:
    /// an enum (`pattern`), a ranged integer (`num-buffers`), a boolean
    /// (`is-live`) and, from `GstObject`, a string (`name`). It ships in
    /// gstreamer-plugins-base, which CI installs, so these tests run rather
    /// than skip.
    fn videotestsrc() -> gst::Element {
        gst::init().unwrap();
        gst::ElementFactory::make("videotestsrc")
            .build()
            .expect("videotestsrc missing - install gstreamer1.0-plugins-base")
    }

    fn convert(
        element: &gst::Element,
        prop_name: &str,
        prop_value: PropertyValue,
    ) -> Result<glib::Value, String> {
        let pspec = element
            .find_property(prop_name)
            .unwrap_or_else(|| panic!("videotestsrc has no '{}' property", prop_name));
        checked_property_value(&pspec, &prop_value)
    }

    /// An integer names an enum member as well as its nick does, and the value
    /// that comes back is the enum's own type, not the `gint64` the operand
    /// arrived as.
    #[test]
    fn enum_accepts_an_in_range_integer() {
        let src = videotestsrc();
        let value = convert(&src, "pattern", PropertyValue::Int(1)).expect("1 is `snow`");

        let (_class, member) =
            glib::EnumValue::from_value(&value).expect("not an enum value of the property's type");
        assert_eq!(member.nick(), "snow");

        // And it is actually accepted by the element.
        src.set_property_from_value("pattern", &value);
        assert_eq!(
            glib::EnumValue::from_value(&src.property_value("pattern"))
                .unwrap()
                .1
                .nick(),
            "snow"
        );
    }

    #[test]
    fn enum_accepts_a_nick_string() {
        let src = videotestsrc();
        let value = convert(&src, "pattern", PropertyValue::String("snow".to_string()))
            .expect("`snow` is a pattern nick");
        assert_eq!(
            glib::EnumValue::from_value(&value).unwrap().1.value(),
            1,
            "nick did not resolve to the same member as the integer"
        );
    }

    /// The reported panic: GLib clamps an unknown enum integer to the property
    /// default and then aborts because it had to clamp.
    #[test]
    fn enum_rejects_an_out_of_range_integer() {
        let src = videotestsrc();
        let err = convert(&src, "pattern", PropertyValue::Int(99_999))
            .expect_err("99999 is not a GstVideoTestSrcPattern");
        assert!(err.contains("99999"), "unhelpful message: {}", err);
        assert!(
            err.contains("snow"),
            "message lists no alternatives: {}",
            err
        );
    }

    #[test]
    fn enum_rejects_an_unknown_nick() {
        let src = videotestsrc();
        convert(
            &src,
            "pattern",
            PropertyValue::String("harlequin".to_string()),
        )
        .expect_err("`harlequin` is not a pattern nick");
    }

    #[test]
    fn integer_property_accepts_a_value_inside_the_declared_range() {
        let src = videotestsrc();
        let value = convert(&src, "num-buffers", PropertyValue::Int(10)).expect("10 is in range");
        assert_eq!(value.get::<i32>().expect("not a gint"), 10);
    }

    /// `num-buffers` is a `gint` but its spec starts at -1. A value GLib would
    /// have to clamp panics just like a type mismatch does.
    #[test]
    fn integer_property_rejects_a_value_the_spec_would_clamp() {
        let src = videotestsrc();
        let err = convert(&src, "num-buffers", PropertyValue::Int(-5))
            .expect_err("-5 is below the num-buffers minimum");
        assert!(err.contains("-1"), "message omits the range: {}", err);
    }

    #[test]
    fn integer_property_rejects_a_value_too_wide_for_the_type() {
        let src = videotestsrc();
        convert(&src, "num-buffers", PropertyValue::Int(5_000_000_000))
            .expect_err("5000000000 does not fit in a gint");
    }

    /// A client that has been through JSON may have lost the difference
    /// between 2 and 2.0, but 2.5 is a real mismatch.
    #[test]
    fn integer_property_accepts_a_whole_float_but_not_a_fractional_one() {
        let src = videotestsrc();
        let value =
            convert(&src, "num-buffers", PropertyValue::Float(10.0)).expect("10.0 is a whole 10");
        assert_eq!(value.get::<i32>().unwrap(), 10);

        convert(&src, "num-buffers", PropertyValue::Float(10.5))
            .expect_err("10.5 is not an integer");
    }

    #[test]
    fn integer_property_rejects_a_string_that_is_not_a_number() {
        let src = videotestsrc();
        convert(
            &src,
            "num-buffers",
            PropertyValue::String("not-a-number".to_string()),
        )
        .expect_err("`not-a-number` is not a gint");
    }

    #[test]
    fn boolean_property_rejects_a_non_boolean_string() {
        let src = videotestsrc();
        convert(&src, "is-live", PropertyValue::String("banana".to_string()))
            .expect_err("`banana` is not a gboolean");
    }

    /// Any shape GStreamer's deserializer can parse for the target type is
    /// accepted, rather than turned into a type error the caller may only log.
    #[test]
    fn a_number_names_a_string_property() {
        let src = videotestsrc();
        let value = convert(&src, "name", PropertyValue::Int(5))
            .expect("5 is a gchararray GStreamer takes");
        assert_eq!(value.get::<String>().expect("not a gchararray"), "5");
    }

    /// Booleans arrive as 0/1 from clients that went through a form or an
    /// untyped config. Both spellings reach the same `gboolean`.
    #[test]
    fn boolean_property_accepts_an_integer() {
        let src = videotestsrc();
        for (sent, expected) in [
            (PropertyValue::Int(1), true),
            (PropertyValue::Int(0), false),
        ] {
            let value = convert(&src, "is-live", sent).expect("0 and 1 are gbooleans");
            assert_eq!(value.get::<bool>().expect("not a gboolean"), expected);
        }
    }

    /// Pad properties come from the same flow definition and take the same
    /// conversion. `linking.rs` only logs a pad property it cannot set, so a
    /// rejection here starts the flow misconfigured instead of reporting
    /// anything. `audiomixer`'s `sink_%u` pads carry the `mute` a mixer route
    /// sets.
    #[test]
    fn pad_boolean_property_accepts_an_integer() {
        gst::init().unwrap();
        let mixer = gst::ElementFactory::make("audiomixer")
            .build()
            .expect("audiomixer missing - install gstreamer1.0-plugins-base");
        let pad = mixer.request_pad_simple("sink_%u").expect("no sink pad");
        let pspec = pad.find_property("mute").expect("no 'mute' on the pad");

        let value = checked_property_value(&pspec, &PropertyValue::Int(1)).expect("1 is muted");
        pad.set_property_from_value("mute", &value);
        assert!(pad.property::<bool>("mute"));
    }

    /// The clamp path the type check misses, in its string spelling: `-5` is
    /// below the `num-buffers` minimum whether it arrives as a number or as
    /// text, and GLib panics on either.
    #[test]
    fn integer_property_rejects_an_out_of_range_string() {
        let src = videotestsrc();
        let err = convert(&src, "num-buffers", PropertyValue::String("-5".to_string()))
            .expect_err("-5 is below the num-buffers minimum");
        assert!(err.contains("-1"), "message omits the range: {}", err);
    }

    /// `rtspsrc protocols` is a `GstRTSPLowerTrans` bitmask. GStreamer's
    /// deserializer reads a raw integer without consulting the flags class, so
    /// stray bits arrive intact and GLib rejects them by panicking.
    #[test]
    fn flags_property_rejects_stray_bits_in_a_string() {
        gst::init().unwrap();
        let src = gst::ElementFactory::make("rtspsrc")
            .build()
            .expect("rtspsrc missing - install gstreamer1.0-plugins-good");
        let pspec = src.find_property("protocols").unwrap();

        let value = checked_property_value(&pspec, &PropertyValue::String("0x4".to_string()))
            .expect("udp-mcast is a real GstRTSPLowerTrans bit");
        src.set_property_from_value("protocols", &value);

        let err = checked_property_value(&pspec, &PropertyValue::String("0xff0".to_string()))
            .expect_err("0xff0 sets bits GstRTSPLowerTrans does not define");
        assert!(err.contains("mask"), "message omits the mask: {}", err);
    }

    /// The `gdouble` coercion the mixer relies on: a client that sends volume
    /// as 1 rather than 1.0 still gets a gdouble.
    #[test]
    fn double_property_accepts_an_integer() {
        gst::init().unwrap();
        let volume = gst::ElementFactory::make("volume")
            .build()
            .expect("volume missing - install gstreamer1.0-plugins-base");
        let pspec = volume.find_property("volume").unwrap();
        let value = checked_property_value(&pspec, &PropertyValue::Int(1)).expect("1 is a volume");
        assert_eq!(value.get::<f64>().expect("not a gdouble"), 1.0);
    }

    /// A pad with a string `passphrase`, which the pads of the elements CI
    /// installs for these tests do not offer for a live write.
    mod secret_pad {
        use gstreamer as gst;
        use gstreamer::glib;
        use gstreamer::prelude::*;
        use gstreamer::subclass::prelude::*;
        use std::sync::Mutex;

        #[derive(Default)]
        pub struct Imp {
            passphrase: Mutex<Option<String>>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for Imp {
            const NAME: &'static str = "StromRedactSecretPad";
            type Type = SecretPad;
            type ParentType = gst::Pad;
        }

        impl ObjectImpl for Imp {
            fn properties() -> &'static [glib::ParamSpec] {
                static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> =
                    std::sync::OnceLock::new();
                PROPS.get_or_init(|| vec![glib::ParamSpecString::builder("passphrase").build()])
            }
            fn set_property(&self, _id: usize, value: &glib::Value, _pspec: &glib::ParamSpec) {
                *self.passphrase.lock().unwrap() = value.get().unwrap();
            }
            fn property(&self, _id: usize, _pspec: &glib::ParamSpec) -> glib::Value {
                self.passphrase.lock().unwrap().to_value()
            }
        }

        impl GstObjectImpl for Imp {}
        impl PadImpl for Imp {}

        glib::wrapper! {
            pub struct SecretPad(ObjectSubclass<Imp>) @extends gst::Pad, gst::Object;
        }
    }

    // `PipelineManager::new` needs the multi-threaded runtime. The write is
    // synchronous, so it logs on this thread, where the lines are captured.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_pad_property_write_is_logged_without_the_secret() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut manager = PipelineManager::new(
            &strom_types::Flow::new("pad"),
            crate::events::EventBroadcaster::default(),
            &crate::blocks::BlockRegistry::new(dir.path().join("blocks.json")),
            vec![],
            "all".to_string(),
            None,
            dir.path().to_path_buf(),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .expect("pipeline");
        let pad = glib::Object::builder::<secret_pad::SecretPad>()
            .property("name", "in")
            .property("direction", gst::PadDirection::Sink)
            .build();
        let bin = gst::Bin::new();
        bin.add_pad(&pad).expect("add pad");
        manager.elements.insert("secret".to_string(), bin.upcast());
        let (logs, _guard) = crate::redact::test_logs::capture();

        manager
            .update_pad_property(
                "secret",
                "in",
                "passphrase",
                &PropertyValue::String("hunter2-live".to_string()),
            )
            .expect("set passphrase");

        // The write reached the pad, so the success line is one of a real write.
        assert_eq!(
            pad.property::<Option<String>>("passphrase").as_deref(),
            Some("hunter2-live")
        );
        let logs = logs.text();
        for line in [
            "Updating pad property secret:in:passphrase",
            "Setting pad property: secret:in:passphrase",
            "Successfully updated pad property secret:in:passphrase",
        ] {
            assert!(logs.contains(line), "no '{line}' line in:\n{logs}");
        }
        crate::redact::test_logs::assert_no_secret(&logs);
    }
}
