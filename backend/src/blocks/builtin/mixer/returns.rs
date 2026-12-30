//! N-1 returns: per opted-in channel, the programme channels summed without
//! that channel, on an output pad `return_N` (#1929).
//!
//! ```text
//! routing_tee_C → return_tap_C → return_tap_tee_C → return_queue_C_R → return_mixer_R
//!   (own channel: return_tap_tee_R → return_own_vol_R → return_queue_R_R → return_mixer_R)
//!
//! return_mixer_R → capsfilter(F32LE) → return_limiter_R → return_out_tee_R → return_R
//! ```
//!
//! The tap sits behind the channel's fader and mute. Its gain is 1 while the
//! channel is on programme, that is routed to Main or to any group, so group
//! faders do not reach a return. Returns skip the Main compressor, EQ, limiter
//! and fader. Nothing here is built when no channel has a return.
//!
//! Each return has an `audiomixer` of its own rather than one mixer with a
//! `mix-matrix` per pad: a return is stereo, so one mixer would need two
//! output channels per return and a split and re-join behind it.

use std::collections::HashMap;
use std::sync::Mutex;

use gstreamer as gst;
use gstreamer::prelude::*;
use strom_types::block::ExternalPad;
use strom_types::element::ElementPadRef;
use strom_types::mixer::DEFAULT_LIMITER_THRESHOLD;
use strom_types::{MediaType, PropertyValue};

use super::elements::{make_audiomixer, make_limiter_element};
use super::properties::get_bool_prop;
use super::MAX_GROUPS;
use crate::blocks::builtin::srt_sink::bus_queue;
use crate::blocks::BlockBuildError;

/// The channels (0-based) that have a return.
pub(super) fn parse_returns(
    properties: &HashMap<String, PropertyValue>,
    num_channels: usize,
) -> Vec<usize> {
    (0..num_channels)
        .filter(|ch| get_bool_prop(properties, &format!("ch{}_return", ch + 1), false))
        .collect()
}

/// The output pads of `returns`.
pub(super) fn return_pads(returns: &[usize]) -> impl Iterator<Item = ExternalPad> + '_ {
    returns.iter().map(|ch| ExternalPad {
        name: format!("return_{}", ch + 1),
        label: Some(format!("Ret{}", ch + 1)),
        media_type: MediaType::Audio,
        internal_element_id: format!("return_out_tee_{}", ch),
        internal_pad_name: "src_%u".to_string(),
    })
}

/// The block settings the returns are built from.
pub(super) struct ReturnSettings<'a> {
    pub instance_id: &'a str,
    pub num_channels: usize,
    pub num_groups: usize,
    pub force_live: bool,
    pub latency_ms: u64,
    pub min_upstream_latency_ms: u64,
    pub sample_rate: u32,
    pub dsp_backend: &'a str,
}

fn make(factory: &str, id: &str) -> Result<gst::Element, BlockBuildError> {
    gst::ElementFactory::make(factory)
        .name(id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{} {}: {}", factory, id, e)))
}

/// Link the `src` pad of `from` to the `sink` pad of `to`.
fn link_static(links: &mut Vec<(ElementPadRef, ElementPadRef)>, from: &str, to: &str) {
    links.push((
        ElementPadRef::pad(from, "src"),
        ElementPadRef::pad(to, "sink"),
    ));
}

/// Add the elements and links of `returns` behind the channels' routing tees.
pub(super) fn build_returns(
    settings: &ReturnSettings<'_>,
    properties: &HashMap<String, PropertyValue>,
    returns: &[usize],
    elements: &mut Vec<(String, gst::Element)>,
    internal_links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(), BlockBuildError> {
    if returns.is_empty() {
        return Ok(());
    }
    let instance_id = settings.instance_id;
    // The buses: mixer → F32 caps → limiter → tee.
    for &r in returns {
        let mixer_id = format!("{}:return_mixer_{}", instance_id, r);
        let mixer = make_audiomixer(
            &mixer_id,
            settings.force_live,
            settings.latency_ms,
            settings.min_upstream_latency_ms,
        )?;
        elements.push((mixer_id.clone(), mixer));

        // F32 keeps the headroom of the sum for the limiter: a fixed-point
        // mix clips before the limiter sees it.
        let caps_id = format!("{}:return_caps_{}", instance_id, r);
        let caps = make("capsfilter", &caps_id)?;
        caps.set_property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("format", "F32LE")
                .field("rate", settings.sample_rate as i32)
                .build(),
        );
        elements.push((caps_id.clone(), caps));

        let limiter_id = format!("{}:return_limiter_{}", instance_id, r);
        let limiter = make_limiter_element(
            &limiter_id,
            true,
            DEFAULT_LIMITER_THRESHOLD as f64,
            settings.dsp_backend,
        )?;
        elements.push((limiter_id.clone(), limiter));

        let tee_id = format!("{}:return_out_tee_{}", instance_id, r);
        let tee = make("tee", &tee_id)?;
        tee.set_property("allow-not-linked", true);
        elements.push((tee_id.clone(), tee));

        link_static(internal_links, &mixer_id, &caps_id);
        link_static(internal_links, &caps_id, &limiter_id);
        link_static(internal_links, &limiter_id, &tee_id);
    }

    // The taps: every channel feeds every return, its own through a gate.
    for ch in 0..settings.num_channels {
        let on_main = get_bool_prop(properties, &format!("ch{}_to_main", ch + 1), true);
        let on_group = (1..=settings.num_groups).any(|group| {
            get_bool_prop(properties, &format!("ch{}_to_grp{}", ch + 1, group), false)
        });

        let tap_id = format!("{}:return_tap_{}", instance_id, ch);
        let tap = make("volume", &tap_id)?;
        tap.set_property("volume", if on_main || on_group { 1.0_f64 } else { 0.0 });
        elements.push((tap_id.clone(), tap));

        let tap_tee_id = format!("{}:return_tap_tee_{}", instance_id, ch);
        let tap_tee = make("tee", &tap_tee_id)?;
        tap_tee.set_property("allow-not-linked", true);
        elements.push((tap_tee_id.clone(), tap_tee));

        internal_links.push((
            ElementPadRef::element(format!("{}:routing_tee_{}", instance_id, ch)),
            ElementPadRef::pad(&tap_id, "sink"),
        ));
        link_static(internal_links, &tap_id, &tap_tee_id);

        for &r in returns {
            let queue_id = format!("{}:return_queue_{}_{}", instance_id, ch, r);
            // Leaky: a stalled return consumer must not hold the channel's
            // thread, and with it Main and the other returns (#1992).
            let queue = bus_queue(
                instance_id,
                &format!("return_{}", r + 1),
                ch + 1,
                queue_id.clone(),
            )?;
            elements.push((queue_id.clone(), queue));

            if ch == r {
                let own_id = format!("{}:return_own_vol_{}", instance_id, r);
                let own = make("volume", &own_id)?;
                let include_own = get_bool_prop(
                    properties,
                    &format!("ch{}_return_include_own", r + 1),
                    false,
                );
                own.set_property("volume", if include_own { 1.0_f64 } else { 0.0 });
                elements.push((own_id.clone(), own));
                internal_links.push((
                    ElementPadRef::element(&tap_tee_id),
                    ElementPadRef::pad(&own_id, "sink"),
                ));
                link_static(internal_links, &own_id, &queue_id);
            } else {
                internal_links.push((
                    ElementPadRef::element(&tap_tee_id),
                    ElementPadRef::pad(&queue_id, "sink"),
                ));
            }
            internal_links.push((
                ElementPadRef::pad(&queue_id, "src"),
                ElementPadRef::element(format!("{}:return_mixer_{}", instance_id, r)),
            ));
        }
    }
    Ok(())
}

/// Keeps each return tap open while its channel is on programme, as the
/// channel's routing changes on a running flow.
///
/// A tap follows several routing gates (to Main, or to any group), and a live
/// property writes one element only. One instance per pipeline manager.
#[derive(Default)]
pub(crate) struct ReturnTaps {
    /// What each routing gate was last asked to be, by element id. Kept
    /// because a gate that is still ramping does not read as its target.
    routes: Mutex<HashMap<String, bool>>,
}

/// The block instance and channel (0-based) of a routing gate's element id.
fn routing_gate(element_id: &str) -> Option<(&str, usize)> {
    let (instance_id, name) = element_id.rsplit_once(':')?;
    let channel = match name.strip_prefix("to_main_vol_") {
        Some(channel) => channel,
        None => name.strip_prefix("to_grp")?.split_once("_vol_")?.1,
    };
    Some((instance_id, channel.parse().ok()?))
}

impl ReturnTaps {
    /// After `value` was written to the volume of `element_id`: if that is a
    /// routing gate of a channel with a return tap, call `write` with the tap
    /// and the volume it should now have.
    pub(crate) fn follow<E>(
        &self,
        elements: &HashMap<String, gst::Element>,
        element_id: &str,
        value: &PropertyValue,
        write: impl FnOnce(&gst::Element, &str, f64) -> Result<(), E>,
    ) -> Result<(), E> {
        let Some((instance_id, channel)) = routing_gate(element_id) else {
            return Ok(());
        };
        let tap_id = format!("{}:return_tap_{}", instance_id, channel);
        let Some(tap) = elements.get(&tap_id) else {
            return Ok(());
        };
        let open = match value {
            PropertyValue::Float(v) => *v > 0.0,
            PropertyValue::Int(v) => *v > 0,
            PropertyValue::UInt(v) => *v > 0,
            _ => return Ok(()),
        };

        // Held across the tap write, so changes to two gates of one channel
        // cannot leave the tap at the older answer. The gate itself is written
        // before the lock, so two concurrent opposite writes to one gate are
        // not ordered here.
        let mut routes = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        routes.insert(element_id.to_string(), open);
        let to_main = format!("{}:to_main_vol_{}", instance_id, channel);
        let to_groups =
            (0..MAX_GROUPS).map(|group| format!("{}:to_grp{}_vol_{}", instance_id, group, channel));
        let mut on_programme = false;
        for gate in std::iter::once(to_main).chain(to_groups) {
            let Some(element) = elements.get(&gate) else {
                continue;
            };
            // A gate never written still has the value it was built with.
            on_programme |= match routes.get(&gate) {
                Some(open) => *open,
                None => element.property::<f64>("volume") > 0.0,
            };
        }
        write(tap, &tap_id, if on_programme { 1.0 } else { 0.0 })
    }
}
