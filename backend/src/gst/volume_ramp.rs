//! Smooth volume transitions for audio `volume` elements.
//!
//! Sets up a `GstInterpolationControlSource` on the `volume` property so the
//! GStreamer `volume` element samples the value per-sample (see
//! `volume_transform_ip` in `gstvolume.c`), eliminating the zipper noise that
//! a direct `set_property` step change produces.
//!
//! Also provides anti-click mute handling: a brief volume ramp toward zero is
//! applied before the `mute` boolean is toggled, masking the click that would
//! otherwise occur when a hard mute lands mid-waveform.
//!
//! Long ramps (> `LONG_RAMP_THRESHOLD_MS`) are laid out along a dB-linear
//! curve. Linear amplitude interpolation sounds wrong over long durations
//! (the last quarter contains barely-audible energy); dB-linear sounds even,
//! matching how broadcast/DAW gear behaves.
//!
//! Lifecycle: bindings are owned by the `gst::Element` they attach to, so they
//! are torn down with the element. `clear()` drops the cached control sources
//! when the pipeline manager is shut down.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_controller::prelude::*;
use gstreamer_controller::{DirectControlBinding, InterpolationControlSource, InterpolationMode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, warn};

/// Below this duration we use straight linear amplitude interpolation (2
/// keyframes). The audible difference vs. dB-linear is negligible for
/// short anti-zipper / anti-click ramps, and avoids overhead.
const LONG_RAMP_THRESHOLD_MS: u32 = 50;

/// Number of keyframes laid out along the dB-linear curve for long ramps.
/// 12 gives smooth perceptual fades — the volume element still interpolates
/// per-sample between them, so the curve is continuous, not stepped.
const LOG_KEYFRAME_COUNT: usize = 12;

/// dB floor for log conversion. Amplitudes below this are treated as zero.
/// −60 dB ≈ 0.001 in amplitude — well below audible for a fade target.
const LOG_DB_FLOOR: f64 = -60.0;

/// Unity gain as far as anyone can hear (-0.00001 dB), but not equal to the
/// 1.0 at which the `volume` element passes buffers through.
const NEAR_UNITY: f64 = 1.0 - 1e-6;

/// How long past its fade-out a pending `mute=true` waits for the element to
/// process the end of the ramp. A working stream is never this far behind: the
/// element has stalled, so nothing is playing that the mute could cut.
const MUTE_WAIT_LIMIT: Duration = Duration::from_secs(1);

/// Longest pause between two looks at the position of a late element.
const MUTE_POLL_MAX: Duration = Duration::from_millis(100);

/// How long after its gate opens a send stays silent before its ramp starts.
/// The first buffers through a reopened gate can miss the ramp: one may
/// already be inside `volume` while the keyframes are written, and the bus may
/// cut off the head of a late one. Silence takes both, so the lead is longer
/// than a buffer of the usual 21 ms.
const GATE_LEAD: gst::ClockTime = gst::ClockTime::from_mseconds(50);

/// Manages per-element volume control sources and pre-mute volume state.
///
/// One instance per `PipelineManager`. Element IDs are unique within a flow,
/// so we don't need flow-scoped keys here.
pub struct VolumeRampManager {
    /// Active volume control sources keyed by element id. Kept alive while the
    /// binding is attached to the element.
    sources: Mutex<HashMap<String, InterpolationControlSource>>,
    /// Pre-mute volume per element id, captured when entering mute so we can
    /// restore it on unmute.
    pre_mute: Mutex<HashMap<String, f64>>,
    /// Per-element generation counter, bumped on every `apply_mute` call. The
    /// delayed `mute=true` toggle scheduled by `apply_mute(true, ramp_ms)`
    /// captures the generation at scheduling time and bails out on fire if it
    /// has been superseded — so a fast unmute cancels a still-pending mute.
    /// Wrapped in `Arc` so the spawned tokio task can own a handle.
    mute_gen: Arc<Mutex<HashMap<String, u64>>>,
    /// Per-send generation counter for the send gates: a gate write supersedes
    /// a close still waiting for its ramp to end.
    gate_gen: Arc<Mutex<HashMap<String, u64>>>,
    /// Sends whose gate was opened: the stream time before which their ramps
    /// do not start, `None` until the first ramp after the opening sets it.
    gate_hold: Mutex<HashMap<String, Option<gst::ClockTime>>>,
}

impl VolumeRampManager {
    pub fn new() -> Self {
        Self {
            sources: Mutex::new(HashMap::new()),
            pre_mute: Mutex::new(HashMap::new()),
            mute_gen: Arc::new(Mutex::new(HashMap::new())),
            gate_gen: Arc::new(Mutex::new(HashMap::new())),
            gate_hold: Mutex::new(HashMap::new()),
        }
    }

    /// True if `element` is a standalone `volume` element. Other elements may
    /// expose a `volume` property (e.g. `audiomixer` sink pads), but this
    /// module only handles the dedicated `volume` element used by the audio
    /// mixer block.
    pub fn is_volume_element(element: &gst::Element) -> bool {
        element
            .factory()
            .map(|f| f.name() == "volume")
            .unwrap_or(false)
    }

    /// Schedule a smooth interpolation of the `volume` property to `target`
    /// over `ramp_ms` milliseconds. Starts from the current interpolated
    /// value (or the property value on first call), so chained drag updates
    /// don't produce hops. Returns `false` if the element does not yet have
    /// a stream-time position — caller should fall back to a direct
    /// `set_property`.
    pub fn apply_volume_ramp(
        &self,
        element: &gst::Element,
        element_id: &str,
        target: f64,
        ramp_ms: u32,
    ) -> bool {
        self.apply_volume_ramp_inner(element, element_id, None, target, ramp_ms)
            .is_some()
    }

    /// Same as `apply_volume_ramp` but forces the ramp to start from
    /// `start_value` regardless of the current control-source state. Used by
    /// `apply_mute(false)` to force `0.0 → target` even when the control
    /// source already has keyframes at `target` from a fader change made
    /// while muted (which would otherwise produce a step-on instead of a
    /// fade-in).
    pub fn apply_volume_ramp_from(
        &self,
        element: &gst::Element,
        element_id: &str,
        start_value: f64,
        target: f64,
        ramp_ms: u32,
    ) -> bool {
        self.apply_volume_ramp_inner(element, element_id, Some(start_value), target, ramp_ms)
            .is_some()
    }

    /// Returns the stream time at which the ramp ends, or `None` if no ramp
    /// was laid out.
    fn apply_volume_ramp_inner(
        &self,
        element: &gst::Element,
        element_id: &str,
        forced_start: Option<f64>,
        target: f64,
        ramp_ms: u32,
    ) -> Option<gst::ClockTime> {
        let Some(now) = element.query_position::<gst::ClockTime>() else {
            debug!(
                "volume_ramp[{}]: no stream-time position, falling back to direct set",
                element_id
            );
            return None;
        };
        let duration = gst::ClockTime::from_mseconds(ramp_ms as u64);

        let mut sources = self.sources.lock().unwrap();
        let cs = sources.entry(element_id.to_string()).or_insert_with(|| {
            let cs = InterpolationControlSource::new();
            cs.set_mode(InterpolationMode::Linear);
            // ABSOLUTE binding: keyframe values pass through directly as the
            // property value. The non-absolute DirectControlBinding maps
            // [0,1] → [min, max], which would silently scale our intended
            // gain by the volume element's max (10.0 = +20 dB) and cause
            // distortion. We're storing keyframes in property domain, so
            // absolute is the correct mode.
            let binding = DirectControlBinding::new_absolute(element, "volume", &cs);
            if let Err(e) = element.add_control_binding(&binding) {
                warn!(
                    "volume_ramp[{}]: failed to attach control binding: {}",
                    element_id, e
                );
            } else {
                debug!(
                    "volume_ramp[{}]: attached InterpolationControlSource on volume (absolute)",
                    element_id
                );
            }
            cs
        });

        // Resolve start value: explicit override (used by unmute), otherwise
        // the interpolated control-source value at `now` (mid-ramp continuity),
        // falling back to the property value on first attach.
        let start = forced_start.unwrap_or_else(|| {
            // Disambiguated via ControlSourceExt — `value` also lives on GstObjectExt.
            gstreamer::prelude::ControlSourceExt::value(cs, now)
                .unwrap_or_else(|| element.property::<f64>("volume"))
        });

        // `volume` passes a buffer through untouched at 1.0, also with a binding
        // just attached, so the first ramp away from 1.0 could be skipped up
        // to the next buffer (#1993). A start just off 1.0 makes the element
        // leave passthrough on its own streaming thread.
        let start = if start == 1.0 { NEAR_UNITY } else { start };

        // A send whose gate has just opened ramps a little later.
        let from = self.ramp_start(element_id, now);

        // Reset accumulated keyframes to keep memory bounded across drags.
        cs.unset_all();
        // Hold `start` up to the ramp. Buffers being processed are older than
        // `now`, and for samples before the first keyframe the control binding
        // leaves the element's per-sample volumes unwritten.
        if !cs.set(gst::ClockTime::ZERO, start) {
            warn!("volume_ramp[{}]: failed to set keyframes", element_id);
            return None;
        }
        if !lay_out_keyframes(cs, from, duration, start, target, ramp_ms) {
            warn!("volume_ramp[{}]: failed to set keyframes", element_id);
            return None;
        }

        // Mirror the new target onto pre_mute when the element is currently
        // muted, so a later unmute restores the value the user expected.
        if element.property::<bool>("mute") && target > 0.0 {
            self.pre_mute
                .lock()
                .unwrap()
                .insert(element_id.to_string(), target);
        }

        debug!(
            "volume_ramp[{}]: {:.4} -> {:.4} over {}ms ({})",
            element_id,
            start,
            target,
            ramp_ms,
            if ramp_ms > LONG_RAMP_THRESHOLD_MS {
                "log"
            } else {
                "linear"
            }
        );
        Some(from + duration)
    }

    /// The stream time at which a ramp asked for at `now` starts.
    fn ramp_start(&self, element_id: &str, now: gst::ClockTime) -> gst::ClockTime {
        match self.gate_hold.lock().unwrap().get_mut(element_id) {
            Some(hold) => now.max(*hold.get_or_insert(now + GATE_LEAD)),
            None => now,
        }
    }

    /// Toggle `mute` with anti-click protection. Ramps `volume` toward zero
    /// before `mute=true` is applied (masking the discontinuity click), and
    /// restores the pre-mute volume on unmute. `ramp_ms` controls both the
    /// pre-mute fade-out and the post-unmute fade-in — short values (≤50ms)
    /// behave like a click guard, longer values produce broadcast-style fades.
    ///
    /// `mute=true` follows the element's position and not the wall clock: the
    /// element reads `mute` once per buffer, so setting it before the last
    /// buffer of the fade has been processed silences that whole buffer, which
    /// is a step in the audio (#2015).
    ///
    /// Falls back to a direct `set_property` if the pipeline doesn't have a
    /// running stream-time yet.
    pub fn apply_mute(
        &self,
        element: &gst::Element,
        element_id: &str,
        target_mute: bool,
        ramp_ms: u32,
    ) -> bool {
        // Bump generation up front so any in-flight scheduled `mute=true`
        // toggle (from a previous apply_mute(true, …)) sees a stale value
        // when it fires and bails out. Both directions invalidate stale
        // pending toggles — a second mute(true) replaces the first, and
        // mute(false) cancels a pending mute(true).
        let current_gen = {
            let mut gens = self.mute_gen.lock().unwrap();
            let g = gens.entry(element_id.to_string()).or_insert(0);
            *g = g.wrapping_add(1);
            *g
        };

        if target_mute {
            // Capture pre-mute volume only if not already muted (avoid
            // overwriting on repeat-mute).
            let already_muted = element.property::<bool>("mute");
            if !already_muted {
                let current = element.property::<f64>("volume");
                if current > 0.0 {
                    self.pre_mute
                        .lock()
                        .unwrap()
                        .insert(element_id.to_string(), current);
                }
            }

            // Ramp to silence first.
            let Some(end) = self.apply_volume_ramp_inner(element, element_id, None, 0.0, ramp_ms)
            else {
                element.set_property("mute", true);
                return true;
            };

            // Schedule the boolean toggle for when the element has processed
            // the end of the ramp. Using tokio because the API path runs
            // inside the tokio runtime. The first look is just after the ramp
            // would end in real time; an element that is behind then is looked
            // at again, with growing pauses.
            // The captured generation is checked on fire: if a newer
            // apply_mute call has bumped it, this scheduled toggle is stale
            // and must not run (e.g. unmute arrived mid-fade).
            let element_weak = element.downgrade();
            let element_id_owned = element_id.to_string();
            let delay = Duration::from_millis(ramp_ms as u64 + 5);
            let mute_gen = self.mute_gen.clone();
            tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + delay + MUTE_WAIT_LIMIT;
                let mut pause = delay;
                let mut next_pause = Duration::from_millis(5);
                loop {
                    tokio::time::sleep(pause).await;
                    pause = next_pause;
                    next_pause = (next_pause * 2).min(MUTE_POLL_MAX);
                    let Some(elem) = element_weak.upgrade() else {
                        return;
                    };
                    // The position moves once a buffer has been processed.
                    let position = elem.query_position::<gst::ClockTime>();
                    // Held while `mute` is set, so that an unmute cannot come
                    // between the check and the write.
                    let gens = mute_gen.lock().unwrap();
                    if gens.get(&element_id_owned).copied() != Some(current_gen) {
                        debug!(
                            "volume_ramp[{}]: scheduled mute=true superseded, skipping",
                            element_id_owned
                        );
                        return;
                    }
                    let faded = position.is_some_and(|position| position >= end);
                    if faded || tokio::time::Instant::now() >= deadline {
                        elem.set_property("mute", true);
                        debug!(
                            "volume_ramp[{}]: mute=true after {}ms fade-out (processed: {})",
                            element_id_owned, ramp_ms, faded
                        );
                        return;
                    }
                }
            });
        } else {
            // Unmute: clear the boolean first so the controlled-volume path
            // in volume_transform_ip is not bypassed by the muted shortcut.
            element.set_property("mute", false);

            let target = self
                .pre_mute
                .lock()
                .unwrap()
                .remove(element_id)
                .unwrap_or(1.0);

            // Force start from 0 — if the user changed volume during mute,
            // the control source's keyframes may already point at `target`,
            // and a normal apply_volume_ramp would produce a flat ramp
            // (instant unmute = click). Forcing start=0 guarantees a real
            // 0→target fade-in.
            if !self.apply_volume_ramp_from(element, element_id, 0.0, target, ramp_ms) {
                element.set_property("volume", target);
            }
        }
        true
    }

    /// Open or close the gate of a send branch now, and cancel any close still
    /// waiting for a ramp. A gate that was closed makes the send's next ramp
    /// wait [`GATE_LEAD`].
    pub fn set_send_gate(&self, gate: &gst::Element, send_id: &str, open: bool) {
        let mut gens = self.gate_gen.lock().unwrap();
        let g = gens.entry(send_id.to_string()).or_insert(0);
        *g = g.wrapping_add(1);
        let was_closed = gate.property::<bool>("drop");
        set_gate_drop(gate, !open);
        if open && was_closed {
            self.gate_hold
                .lock()
                .unwrap()
                .insert(send_id.to_string(), None);
        }
    }

    /// Close the gate of a send branch once the ramp to zero just laid out on
    /// `volume` has played. The ramp runs in stream time, so this follows the
    /// element's position and not the wall clock: closing early would cut the
    /// ramp off with a click. A channel that stalls keeps its gate open until
    /// it moves again.
    pub fn close_send_gate_after_ramp(
        &self,
        volume: &gst::Element,
        gate: &gst::Element,
        send_id: &str,
        ramp_ms: u32,
    ) {
        let current_gen = {
            let mut gens = self.gate_gen.lock().unwrap();
            let g = gens.entry(send_id.to_string()).or_insert(0);
            *g = g.wrapping_add(1);
            *g
        };
        // Without a runtime or a position the gate stays open, which costs CPU
        // and nothing else.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(now) = volume.query_position::<gst::ClockTime>() else {
            return;
        };
        let end = now + gst::ClockTime::from_mseconds(u64::from(ramp_ms));
        let volume = volume.downgrade();
        let gate = gate.downgrade();
        let send_id = send_id.to_string();
        let gate_gen = self.gate_gen.clone();
        runtime.spawn(async move {
            let mut delay = Duration::from_millis(u64::from(ramp_ms) + 5);
            let mut poll = Duration::from_millis(10);
            // The first position seen at or past the end of the ramp.
            let mut reached: Option<gst::ClockTime> = None;
            loop {
                tokio::time::sleep(delay).await;
                delay = poll;
                poll = (poll * 2).min(Duration::from_millis(500));
                let (Some(volume), Some(gate)) = (volume.upgrade(), gate.upgrade()) else {
                    return;
                };
                let position = volume.query_position::<gst::ClockTime>();
                let gens = gate_gen.lock().unwrap();
                if gens.get(&send_id).copied() != Some(current_gen) {
                    return;
                }
                let Some(position) = position.filter(|p| *p >= end) else {
                    continue;
                };
                // The position may move before the buffer has left the element.
                // Once it moves again, the buffer with the end of the ramp is
                // past the gate.
                if position > *reached.get_or_insert(position) {
                    set_gate_drop(&gate, true);
                    return;
                }
            }
        });
    }

    /// Drop all cached control sources. Bindings are owned by the elements
    /// and are released when the pipeline drops; this just releases our side.
    /// Also bumps every element's generation so any in-flight scheduled
    /// `mute=true` toggle from a now-stopped pipeline becomes a no-op.
    pub fn clear(&self) {
        self.sources.lock().unwrap().clear();
        self.pre_mute.lock().unwrap().clear();
        self.gate_hold.lock().unwrap().clear();
        for generations in [&self.mute_gen, &self.gate_gen] {
            for v in generations.lock().unwrap().values_mut() {
                *v = v.wrapping_add(1);
            }
        }
    }
}

impl Default for VolumeRampManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Set the `drop` property of a send gate without renegotiating the channel.
///
/// `valve` pushes a RECONFIGURE event upstream on every change of `drop`. It
/// reaches the source of the channel, and the renegotiation that follows sends
/// ALLOCATION queries which wait behind the buffers in each queue downstream.
/// The channel stalls, the bus gets late audio and cuts off its start, ramp
/// included (#1977). Nothing about the format changes with a gate, so the
/// event is dropped. The probe sits on the pad only for the write.
fn set_gate_drop(gate: &gst::Element, drop: bool) {
    let probe = gate.static_pad("sink").and_then(|pad| {
        let id = pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| {
            if let Some(gst::PadProbeData::Event(ref event)) = info.data {
                if event.type_() == gst::EventType::Reconfigure {
                    return gst::PadProbeReturn::Drop;
                }
            }
            gst::PadProbeReturn::Ok
        })?;
        Some((pad, id))
    });
    gate.set_property("drop", drop);
    if let Some((pad, id)) = probe {
        pad.remove_probe(id);
    }
}

/// Insert keyframes between `(now, start)` and `(now+duration, target)`.
/// Short ramps get a straight linear pair; long ramps get a dB-linear curve
/// with `LOG_KEYFRAME_COUNT` waypoints.
fn lay_out_keyframes(
    cs: &InterpolationControlSource,
    now: gst::ClockTime,
    duration: gst::ClockTime,
    start: f64,
    target: f64,
    ramp_ms: u32,
) -> bool {
    let end = now + duration;

    // Short ramp: just two keyframes. Linear amplitude is fine.
    if ramp_ms <= LONG_RAMP_THRESHOLD_MS {
        return cs.set(now, start) && cs.set(end, target);
    }

    // Long ramp: dB-linear curve with multiple keyframes. The volume element
    // still interpolates per-sample between them (linearly in amplitude),
    // but with enough keyframes the audible result follows the dB curve.
    let start_db = amp_to_db(start);
    let end_db = amp_to_db(target);
    let target_is_zero = target <= 0.0;
    let dur_ns = duration.nseconds() as f64;

    for i in 0..=LOG_KEYFRAME_COUNT {
        let t = i as f64 / LOG_KEYFRAME_COUNT as f64;

        // Approach to true silence: a dB curve never reaches 0, so reserve
        // the last 5% of the ramp for a linear segment from `db_to_amp(95%)`
        // down to 0. Avoids a trailing inaudible tail.
        let amp = if target_is_zero && t >= 0.95 {
            let amp_at_95 = db_to_amp(start_db + 0.95 * (end_db - start_db));
            let linear_t = (t - 0.95) / 0.05;
            amp_at_95 * (1.0 - linear_t)
        } else {
            db_to_amp(start_db + t * (end_db - start_db))
        };

        let time = now + gst::ClockTime::from_nseconds((dur_ns * t) as u64);
        if !cs.set(time, amp) {
            return false;
        }
    }
    true
}

fn amp_to_db(amp: f64) -> f64 {
    if amp <= 0.0 {
        LOG_DB_FLOOR
    } else {
        (20.0 * amp.log10()).max(LOG_DB_FLOOR)
    }
}

fn db_to_amp(db: f64) -> f64 {
    if db <= LOG_DB_FLOOR {
        0.0
    } else {
        10f64.powf(db / 20.0)
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn db_amp_round_trip() {
        // Values at or below LOG_DB_FLOOR map to silence by design and are
        // not expected to round-trip — see `db_handles_zero_and_below_floor`.
        for amp in [0.01, 0.1, 0.5, 1.0, 2.0, 10.0] {
            let db = amp_to_db(amp);
            let back = db_to_amp(db);
            assert!(
                (back - amp).abs() / amp < 1e-9,
                "round-trip failed: {} -> {} -> {}",
                amp,
                db,
                back
            );
        }
    }

    #[test]
    fn db_handles_zero_and_below_floor() {
        assert_eq!(amp_to_db(0.0), LOG_DB_FLOOR);
        assert_eq!(amp_to_db(-0.5), LOG_DB_FLOOR);
        assert_eq!(db_to_amp(LOG_DB_FLOOR), 0.0);
        assert_eq!(db_to_amp(-100.0), 0.0);
    }
}
