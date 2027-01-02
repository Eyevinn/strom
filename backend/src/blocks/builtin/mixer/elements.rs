use crate::blocks::BlockBuildError;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::OnceLock;
use tracing::{error, info, warn};

use super::properties::db_to_linear;
use super::EQ_BAND_TYPE_BELL;
use strom_types::mixer::{
    DEFAULT_COMP_AUTO_MAKEUP, DEFAULT_COMP_DETECTOR, DEFAULT_GATE_HOLD, DEFAULT_GATE_REDUCTION,
    DEFAULT_LIMITER_ATTACK, DEFAULT_LIMITER_LOOKAHEAD, DEFAULT_LIMITER_RELEASE,
    STROMDSP_COMP_THRESHOLD_OFFSET_DB,
};

/// The id of the gate in the send branch whose `volume` element is `send_id`.
pub(crate) fn send_gate_id(send_id: &str) -> String {
    format!("{send_id}_sendgate")
}

/// The gate of a send branch, between its `volume` and its `queue`. A closed
/// gate drops the buffers, so the queue's thread and the bus pad have nothing
/// to do. The ramp manager drives it with the send's volume.
pub(super) fn make_send_gate(name: &str, open: bool) -> Result<gst::Element, BlockBuildError> {
    let gate = gst::ElementFactory::make("valve")
        .name(name)
        .property("drop", !open)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("send gate {name}: {e}")))?;
    // Caps and segment must still reach the bus pad of a send that starts
    // closed.
    gate.set_property_from_str("drop-mode", "forward-sticky-events");
    Ok(gate)
}

/// Cached result of checking whether audiomixer supports the force-live property.
static AUDIOMIXER_HAS_FORCE_LIVE: OnceLock<bool> = OnceLock::new();

/// Create a configured audiomixer element with force-live, latency, and start-time-selection.
///
/// Shared with `builtin.liveaudiorouter`, which sums its crosspoints on the
/// same kind of bus — one place decides how this project configures an
/// aggregator-based audio bus.
pub(crate) fn make_audiomixer(
    name: &str,
    force_live: bool,
    latency_ms: u64,
    min_upstream_latency_ms: u64,
) -> Result<gst::Element, BlockBuildError> {
    // Check if force-live is available (construct-only, must be set at build time)
    let has_force_live = *AUDIOMIXER_HAS_FORCE_LIVE.get_or_init(|| {
        gst::ElementFactory::make("audiomixer")
            .build()
            .map(|probe| probe.find_property("force-live").is_some())
            .unwrap_or(false)
    });

    let mut builder = gst::ElementFactory::make("audiomixer").name(name);
    if has_force_live {
        builder = builder.property("force-live", force_live);
    }
    let mixer = builder
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("audiomixer {}: {}", name, e)))?;

    // start-time-selection=zero: match compositor behaviour so A/V stay in sync
    // when audio and video pass through separate aggregators.  Also avoids a
    // GStreamer 1.26 race where the srcpad task can run before any buffer arrives,
    // causing the aggregator to pick the absolute monotonic clock time as start
    // time and wait for an impossibly far deadline.
    mixer.set_property_from_str("start-time-selection", "zero");
    // Selected once, at startup: a late first input must not rewind a running bus.
    crate::gst::aggregator_start::disarm_start_time_selection(&mixer);

    // latency: aggregator timeout in nanoseconds
    let latency_ns = latency_ms * 1_000_000;
    mixer.set_property("latency", latency_ns * gst::ClockTime::NSECOND);

    // min-upstream-latency: reported to upstream elements
    if mixer.find_property("min-upstream-latency").is_some() {
        let min_upstream_ns = min_upstream_latency_ms * 1_000_000;
        mixer.set_property(
            "min-upstream-latency",
            min_upstream_ns * gst::ClockTime::NSECOND,
        );
    }

    // ignore-inactive-pads: skip pads that aren't receiving data
    if mixer.find_property("ignore-inactive-pads").is_some() {
        mixer.set_property("ignore-inactive-pads", true);
    }

    Ok(mixer)
}

/// Let a channel input with nothing behind it answer upstream LATENCY queries
/// itself: not live, no latency of its own.
///
/// A channel's sink pad is the block's input. Unlinked, or linked to a
/// producer that cannot answer yet (a WHIP Input slot with no publisher,
/// whose decodebin has not exposed a pad), the query fails at this pad, and
/// with it every bus mixer's query: each one walks every channel chain
/// upstream. An aggregator with `force-live` caches its upstream latency only
/// once a query succeeds and otherwise asks again on every aggregate cycle,
/// thousands of times a second for as long as the channel stays empty.
///
/// The answer contributes nothing to the combined latency, the same as
/// GStreamer's default handling of a pad with no peer one hop further
/// downstream: only live answers count towards the minimum and the live flag,
/// so a not-live answer leaves both to the inputs that are fed. Answering
/// live would make a bus without `force-live` and with non-live inputs claim
/// to be live. A producer that can answer is asked as usual, and its
/// answer is passed on unchanged. When it starts delivering, the first buffer
/// on each aggregator pad makes the aggregator query again.
///
/// A QUERY probe: it fires per query, never per buffer.
pub(super) fn answer_latency_for_unfed_input(element: &gst::Element) {
    let Some(pad) = element.static_pad("sink") else {
        return;
    };
    pad.add_probe(gst::PadProbeType::QUERY_UPSTREAM, |pad, info| {
        let Some(query) = info.query_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        if !matches!(query.view(), gst::QueryView::Latency(_)) {
            return gst::PadProbeReturn::Ok;
        }
        let answered = pad.peer().is_some_and(|peer| peer.query(query));
        if !answered {
            if let gst::QueryViewMut::Latency(latency) = query.view_mut() {
                latency.set(false, gst::ClockTime::ZERO, gst::ClockTime::NONE);
            }
        }
        gst::PadProbeReturn::Handled
    });
}

/// Create the capsfilter that follows a bus mixer and pins it to `rate`.
/// Only the rate is fixed: format and channels stay with whatever the bus
/// negotiates.
pub(super) fn make_rate_pin(name: &str, rate: u32) -> Result<gst::Element, BlockBuildError> {
    gst::ElementFactory::make("capsfilter")
        .name(name)
        .property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("rate", rate as i32)
                .build(),
        )
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("capsfilter {}: {}", name, e)))
}

/// Element factory for one of the built-in strom-dsp elements.
fn stromdsp_factory(kind: &str) -> &'static str {
    match kind {
        "gate" => "stromdsp-gate",
        "compressor" => "stromdsp-compressor",
        "equalizer" => "stromdsp-equalizer",
        _ => "stromdsp-limiter",
    }
}

/// Keep an input's EOS off a force-live bus built by [`make_audiomixer`].
///
/// A live source that gives up pushes EOS: `ndisrc` after its receive timeout,
/// `srtsrc` when its caller leaves with `keep-listening` off. `audiomixer`
/// counts an EOS pad as ready, and `ignore-inactive-pads` makes it skip every
/// pad that has never had a buffer. So when the ended input is the only one
/// that ever carried audio, every pad the bus still looks at is ready and it
/// stops waiting for the clock: it emits silence as fast as it can, minutes of
/// timestamps per second. Consumers that sync then sit on a backlog, and audio
/// from a source that joins later is stamped behind the bus and dropped.
///
/// Without the EOS the ended input reads as an idle one, which the bus already
/// covers with silence on its latency timeout. Call this only for a force-live
/// bus: without force-live, a bus is meant to end when its inputs do.
pub(crate) fn drop_input_eos(pad: &gst::Pad, input: String) {
    pad.add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| match info.event() {
            Some(event) if event.type_() == gst::EventType::Eos => {
                info!("{} ended; its bus keeps running without it", input);
                gst::PadProbeReturn::Drop
            }
            _ => gst::PadProbeReturn::Ok,
        },
    );
}

/// Create a gate element, falling back to identity passthrough if unavailable.
pub(super) fn make_gate_element(
    name: &str,
    enabled: bool,
    threshold_db: f64,
    attack_ms: f64,
    release_ms: f64,
    backend: &str,
) -> Result<gst::Element, BlockBuildError> {
    if backend == "stromdsp" {
        if let Ok(gate) = gst::ElementFactory::make(stromdsp_factory("gate"))
            .name(name)
            .build()
        {
            gate.set_property("enabled", enabled);
            gate.set_property("open-threshold", threshold_db as f32);
            gate.set_property("close-threshold", threshold_db as f32);
            gate.set_property("attack", attack_ms as f32);
            gate.set_property("release", release_ms as f32);
            gate.set_property("hold", DEFAULT_GATE_HOLD);
            gate.set_property("reduction", DEFAULT_GATE_REDUCTION);
            return Ok(gate);
        }
        error!(
            "{} not available for {}, using passthrough",
            stromdsp_factory("gate"),
            name
        );
    } else if let Ok(gate) = gst::ElementFactory::make("lsp-plug-in-plugins-lv2-gate-stereo")
        .name(name)
        .build()
    {
        if gate.find_property("enabled").is_some() {
            gate.set_property("enabled", enabled);
        }
        if gate.find_property("gt").is_some() {
            gate.set_property("gt", db_to_linear(threshold_db) as f32);
        }
        if gate.find_property("at").is_some() {
            gate.set_property("at", attack_ms as f32);
        }
        if gate.find_property("rt").is_some() {
            gate.set_property("rt", release_ms as f32);
        }
        return Ok(gate);
    } else {
        error!(
            "LSP LV2 gate (lsp-plug-in-plugins-lv2-gate-stereo) not available for {}, using passthrough",
            name
        );
    }
    gst::ElementFactory::make("identity")
        .name(name)
        .property("silent", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("gate fallback {}: {}", name, e)))
}

/// Create a compressor element, falling back to identity passthrough if unavailable.
#[allow(clippy::too_many_arguments)]
pub(super) fn make_compressor_element(
    name: &str,
    enabled: bool,
    threshold_db: f64,
    ratio: f64,
    attack_ms: f64,
    release_ms: f64,
    makeup_db: f64,
    backend: &str,
) -> Result<gst::Element, BlockBuildError> {
    if backend == "stromdsp" {
        if let Ok(comp) = gst::ElementFactory::make(stromdsp_factory("compressor"))
            .name(name)
            .build()
        {
            comp.set_property("enabled", enabled);
            let threshold_db = threshold_db + STROMDSP_COMP_THRESHOLD_OFFSET_DB;
            // The element takes 0..=1 linear; the offset can push 0 dB past it.
            comp.set_property("threshold", db_to_linear(threshold_db).min(1.0) as f32);
            comp.set_property("ratio", ratio as f32);
            comp.set_property("attack", attack_ms as f32);
            comp.set_property("release", release_ms as f32);
            comp.set_property("makeup-gain", db_to_linear(makeup_db) as f32);
            comp.set_property_from_str("detector", DEFAULT_COMP_DETECTOR);
            comp.set_property("auto-makeup", DEFAULT_COMP_AUTO_MAKEUP);
            return Ok(comp);
        }
        error!(
            "{} not available for {}, using passthrough",
            stromdsp_factory("compressor"),
            name
        );
    } else if let Ok(comp) = gst::ElementFactory::make("lsp-plug-in-plugins-lv2-compressor-stereo")
        .name(name)
        .build()
    {
        if comp.find_property("enabled").is_some() {
            comp.set_property("enabled", enabled);
        }
        if comp.find_property("al").is_some() {
            comp.set_property("al", db_to_linear(threshold_db) as f32);
        }
        if comp.find_property("cr").is_some() {
            comp.set_property("cr", ratio as f32);
        }
        if comp.find_property("at").is_some() {
            comp.set_property("at", attack_ms as f32);
        }
        if comp.find_property("rt").is_some() {
            comp.set_property("rt", release_ms as f32);
        }
        if comp.find_property("mk").is_some() {
            comp.set_property("mk", db_to_linear(makeup_db) as f32);
        }
        return Ok(comp);
    } else {
        error!(
            "LSP LV2 compressor (lsp-plug-in-plugins-lv2-compressor-stereo) not available for {}, using passthrough",
            name
        );
    }
    gst::ElementFactory::make("identity")
        .name(name)
        .property("silent", true)
        .build()
        .map_err(|e| {
            BlockBuildError::ElementCreation(format!("compressor fallback {}: {}", name, e))
        })
}

/// Create a parametric EQ element, falling back to identity passthrough if unavailable.
pub(super) fn make_eq_element(
    name: &str,
    enabled: bool,
    bands: &[(f64, f64, f64); 4],
    backend: &str,
) -> Result<gst::Element, BlockBuildError> {
    if backend == "stromdsp" {
        if let Ok(eq) = gst::ElementFactory::make(stromdsp_factory("equalizer"))
            .name(name)
            .build()
        {
            eq.set_property("enabled", enabled);
            eq.set_property("num-bands", 4u32);
            for (band, (freq, gain_db, q)) in bands.iter().enumerate() {
                eq.set_property(&format!("band{}-type", band), EQ_BAND_TYPE_BELL);
                eq.set_property(&format!("band{}-frequency", band), *freq as f32);
                eq.set_property(&format!("band{}-gain", band), *gain_db as f32); // dB directly
                eq.set_property(&format!("band{}-q", band), *q as f32);
                eq.set_property(&format!("band{}-enabled", band), true);
            }
            return Ok(eq);
        }
        error!(
            "{} not available for {}, using passthrough",
            stromdsp_factory("equalizer"),
            name
        );
    } else if let Ok(eq) =
        gst::ElementFactory::make("lsp-plug-in-plugins-lv2-para-equalizer-x8-stereo")
            .name(name)
            .build()
    {
        if eq.find_property("enabled").is_some() {
            eq.set_property("enabled", enabled);
        }
        for (band, (freq, gain_db, q)) in bands.iter().enumerate() {
            let ft_prop = format!("ft-{}", band);
            let f_prop = format!("f-{}", band);
            let g_prop = format!("g-{}", band);
            let q_prop = format!("q-{}", band);
            if eq.find_property(&ft_prop).is_some() {
                eq.set_property_from_str(&ft_prop, "Bell");
            }
            if eq.find_property(&f_prop).is_some() {
                eq.set_property(&f_prop, *freq as f32);
            }
            if eq.find_property(&g_prop).is_some() {
                eq.set_property(&g_prop, db_to_linear(*gain_db) as f32);
            }
            if eq.find_property(&q_prop).is_some() {
                eq.set_property(&q_prop, *q as f32);
            }
        }
        return Ok(eq);
    } else {
        error!(
            "LSP LV2 EQ (lsp-plug-in-plugins-lv2-para-equalizer-x8-stereo) not available for {}, using passthrough",
            name
        );
    }
    gst::ElementFactory::make("identity")
        .name(name)
        .property("silent", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("eq fallback {}: {}", name, e)))
}

/// Create a limiter element, falling back to identity passthrough if unavailable.
pub(super) fn make_limiter_element(
    name: &str,
    enabled: bool,
    threshold_db: f64,
    backend: &str,
) -> Result<gst::Element, BlockBuildError> {
    if backend == "stromdsp" {
        if let Ok(lim) = gst::ElementFactory::make(stromdsp_factory("limiter"))
            .name(name)
            .build()
        {
            lim.set_property("enabled", enabled);
            lim.set_property("threshold", threshold_db as f32); // dB directly
            lim.set_property("attack", DEFAULT_LIMITER_ATTACK);
            lim.set_property("release", DEFAULT_LIMITER_RELEASE);
            lim.set_property("lookahead", DEFAULT_LIMITER_LOOKAHEAD);
            return Ok(lim);
        }
        error!(
            "{} not available for {}, using passthrough",
            stromdsp_factory("limiter"),
            name
        );
    } else if let Ok(lim) = gst::ElementFactory::make("lsp-plug-in-plugins-lv2-limiter-stereo")
        .name(name)
        .build()
    {
        if lim.find_property("enabled").is_some() {
            lim.set_property("enabled", enabled);
        }
        if lim.find_property("th").is_some() {
            lim.set_property("th", db_to_linear(threshold_db) as f32);
        }
        return Ok(lim);
    } else {
        error!(
            "LSP LV2 limiter (lsp-plug-in-plugins-lv2-limiter-stereo) not available for {}, using passthrough",
            name
        );
    }
    gst::ElementFactory::make("identity")
        .name(name)
        .property("silent", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("limiter fallback {}: {}", name, e)))
}

/// Create a high-pass filter element. Uses audiocheblimit from gst-plugins-good,
/// falls back to identity passthrough if unavailable.
pub(super) fn make_hpf_element(
    name: &str,
    enabled: bool,
    cutoff_hz: f64,
) -> Result<gst::Element, BlockBuildError> {
    if let Ok(hpf) = gst::ElementFactory::make("audiocheblimit")
        .name(name)
        .build()
    {
        // mode: 0=low-pass, 1=high-pass
        hpf.set_property_from_str("mode", "high-pass");
        hpf.set_property_from_str("poles", "4"); // 24dB/oct slope
        if enabled {
            hpf.set_property("cutoff", cutoff_hz as f32);
        }
        // cutoff=0 (default) enables GstBaseTransform passthrough mode
        return Ok(hpf);
    }
    // Try audiowsinclimit as alternative
    if let Ok(hpf) = gst::ElementFactory::make("audiowsinclimit")
        .name(name)
        .build()
    {
        hpf.set_property_from_str("mode", "high-pass");
        if enabled {
            hpf.set_property("cutoff", cutoff_hz as f32);
        }
        return Ok(hpf);
    }
    warn!("No HPF plugin available for {}, using passthrough", name);
    gst::ElementFactory::make("identity")
        .name(name)
        .property("silent", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("hpf fallback {}: {}", name, e)))
}
