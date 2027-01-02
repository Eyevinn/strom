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

/// How long an unmuted element stays silent before its fade-in starts. Buffers
/// past the position the fade is laid out from can leave silent: one already
/// inside `volume` still muted, more while the keyframes are written. A fade
/// started at that position is then partly over at the first audible buffer,
/// which is a step (#2015). The same hazard as at a gate, so the same lead.
const UNMUTE_LEAD: gst::ClockTime = GATE_LEAD;

/// How long after its position an element's first ramp starts. The position is
/// read before the keyframes are written, and the first write also attaches the
/// binding. A buffer that passes `volume` in between keeps the old gain, and a
/// 20 ms ramp laid out from that position has ended before the next one, so the
/// whole change is one step (#2086). The same hazard as at a gate, so the same
/// lead. Later ramps get none, so that live control has no added delay; a
/// mute's fade-out is the exception, see [`MUTE_LEAD`].
const FIRST_RAMP_LEAD: gst::ClockTime = GATE_LEAD;

/// How long after its position a mute's fade-out starts. A buffer already
/// inside `volume` while the keyframes are written keeps the old gain, and one
/// laid out from the position is then part way down at the next, which is a
/// step (#2015). One mixer buffer. More delay before a mute is a maintainers'
/// decision (#2015), so this is not raised to cover longer input buffers.
const MUTE_LEAD: gst::ClockTime = gst::ClockTime::from_mseconds(10);

/// Manages per-element volume control sources and pre-mute volume state.
///
/// One instance per `PipelineManager`. Element IDs are unique within a flow,
/// so we don't need flow-scoped keys here.
pub struct VolumeRampManager {
    /// Active volume control sources keyed by element id. Kept alive while the
    /// binding is attached to the element.
    sources: Mutex<HashMap<String, InterpolationControlSource>>,
    /// Pre-mute volume per element id (the level last asked for, not the one
    /// the element is at), captured when entering mute so we can restore it on
    /// unmute.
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
    /// Elements whose latest ramp is their first, with the stream time at which
    /// it ends: later than its length from the position, by [`FIRST_RAMP_LEAD`].
    first_ramp_end: Mutex<HashMap<String, gst::ClockTime>>,
}

impl VolumeRampManager {
    pub fn new() -> Self {
        Self {
            sources: Mutex::new(HashMap::new()),
            pre_mute: Mutex::new(HashMap::new()),
            mute_gen: Arc::new(Mutex::new(HashMap::new())),
            gate_gen: Arc::new(Mutex::new(HashMap::new())),
            gate_hold: Mutex::new(HashMap::new()),
            first_ramp_end: Mutex::new(HashMap::new()),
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
    /// don't produce hops. The first ramp on an element starts
    /// [`FIRST_RAMP_LEAD`] later. Returns `false` if the element does not yet have
    /// a stream-time position — caller should fall back to a direct
    /// `set_property`.
    pub fn apply_volume_ramp(
        &self,
        element: &gst::Element,
        element_id: &str,
        target: f64,
        ramp_ms: u32,
    ) -> bool {
        self.apply_volume_ramp_inner(
            element,
            element_id,
            None,
            target,
            ramp_ms,
            gst::ClockTime::ZERO,
        )
        .is_some()
    }

    /// Returns the stream time at which the ramp ends, or `None` if no ramp
    /// was laid out. The ramp starts no sooner than `lead` after the element's
    /// position, or [`FIRST_RAMP_LEAD`] if it is the element's first.
    fn apply_volume_ramp_inner(
        &self,
        element: &gst::Element,
        element_id: &str,
        forced_start: Option<f64>,
        target: f64,
        ramp_ms: u32,
        lead: gst::ClockTime,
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
        let first = !sources.contains_key(element_id);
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

        // A send whose gate has just opened, an unmute and a first ramp start a
        // little later.
        let lead = if first {
            lead.max(FIRST_RAMP_LEAD)
        } else {
            lead
        };
        let from = self.ramp_start(element_id, now).max(now + lead);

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

        {
            let mut ends = self.first_ramp_end.lock().unwrap();
            if first {
                ends.insert(element_id.to_string(), from + duration);
            } else {
                ends.remove(element_id);
            }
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
            "volume_ramp[{}]: {:.4} -> {:.4} over {}ms ({}), position {}, lead {}, \
             start {}, end {}",
            element_id,
            start,
            target,
            ramp_ms,
            if ramp_ms > LONG_RAMP_THRESHOLD_MS {
                "log"
            } else {
                "linear"
            },
            now,
            lead,
            from,
            from + duration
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
    /// before `mute=true` is applied (masking the discontinuity click), the
    /// fade-out starting [`MUTE_LEAD`] after the element's position, and
    /// restores the pre-mute volume on unmute, [`UNMUTE_LEAD`] later.
    /// `ramp_ms` controls both the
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
                // Zero here is a fade-out still running, whose saved level
                // stays, or a fader at zero.
                let level = self.commanded_volume(element, element_id);
                if level > 0.0 {
                    self.pre_mute
                        .lock()
                        .unwrap()
                        .insert(element_id.to_string(), level);
                }
            }

            // Ramp to silence first.
            let Some(end) =
                self.apply_volume_ramp_inner(element, element_id, None, 0.0, ramp_ms, MUTE_LEAD)
            else {
                element.set_property("mute", true);
                return true;
            };

            // Schedule the boolean toggle for when the element has processed
            // the end of the ramp: its position has reached the end and then
            // moved once more, as at a send gate. Using tokio because the API
            // path runs inside the tokio runtime. The first look is just after
            // the ramp would end in real time; an element that is behind then
            // is looked at again, with growing pauses.
            // The captured generation is checked on fire: if a newer
            // apply_mute call has bumped it, this scheduled toggle is stale
            // and must not run (e.g. unmute arrived mid-fade).
            let element_weak = element.downgrade();
            let element_id_owned = element_id.to_string();
            let delay = Duration::from_millis(ramp_ms as u64 + MUTE_LEAD.mseconds() + 5);
            let mute_gen = self.mute_gen.clone();
            tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + delay + MUTE_WAIT_LIMIT;
                let mut pause = delay;
                let mut next_pause = Duration::from_millis(5);
                let mut looks = 0_u32;
                // The first position seen at or past the end of the ramp.
                let mut reached: Option<gst::ClockTime> = None;
                loop {
                    tokio::time::sleep(pause).await;
                    looks += 1;
                    pause = next_pause;
                    next_pause = (next_pause * 2).min(MUTE_POLL_MAX);
                    let Some(elem) = element_weak.upgrade() else {
                        return;
                    };
                    // The position may move before the buffer has left the
                    // element, so the end of the ramp is past `volume` only
                    // once it moves again.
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
                    let faded = position
                        .filter(|p| *p >= end)
                        .is_some_and(|p| p >= *reached.get_or_insert(p));
                    if faded || tokio::time::Instant::now() >= deadline {
                        elem.set_property("mute", true);
                        // Without `faded`, only the deadline leads here.
                        debug!(
                            "volume_ramp[{}]: mute=true after {}ms fade-out (processed: {}), \
                             position {}, end {}, deadline fired: {}, looks: {}, \
                             first past end: {}",
                            element_id_owned,
                            ramp_ms,
                            faded,
                            position.map_or("none".to_string(), |p| p.to_string()),
                            end,
                            !faded,
                            looks,
                            reached.map_or("none".to_string(), |p| p.to_string())
                        );
                        return;
                    }
                }
            });
        } else {
            // Only an element that is muted has silent buffers to wait out. An
            // unmute during the fade-out, or a repeated one, gets no lead.
            let lead = if element.property::<bool>("mute") {
                UNMUTE_LEAD
            } else {
                gst::ClockTime::ZERO
            };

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
            let start = Some(0.0);
            if self
                .apply_volume_ramp_inner(element, element_id, start, target, ramp_ms, lead)
                .is_none()
            {
                element.set_property("volume", target);
            }
        }
        true
    }

    /// The level last asked for on `element`: where its latest ramp ends, or
    /// the property if it never had one. The property follows the ramp, so it
    /// reads 0 while an unmute holds silence and part of the level during a
    /// fade.
    fn commanded_volume(&self, element: &gst::Element, element_id: &str) -> f64 {
        self.sources
            .lock()
            .unwrap()
            .get(element_id)
            // Past the last keyframe a control source holds its value.
            .and_then(|cs| gstreamer::prelude::ControlSourceExt::value(cs, gst::ClockTime::MAX))
            .unwrap_or_else(|| element.property::<f64>("volume"))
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
        // A first ramp starts late, so it has recorded where it ends.
        let end = self
            .first_ramp_end
            .lock()
            .unwrap()
            .get(send_id)
            .copied()
            .unwrap_or_else(|| now + gst::ClockTime::from_mseconds(u64::from(ramp_ms)));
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
        self.first_ramp_end.lock().unwrap().clear();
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
    use strom_types::mixer::MUTE_ANTICLICK_RAMP_MS;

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

    const SAMPLES: usize = 480; // 10 ms at 48 kHz
    const LEVEL: f32 = 0.25;

    /// `appsrc ! volume ! appsink`, playing, with the buffers pushed by hand so
    /// that no timing is involved. The closure sends buffer `index`, all
    /// [`LEVEL`], through `volume` and returns what came out.
    fn hand_fed(muted: bool) -> (gst::Pipeline, gst::Element, impl Fn(u64) -> Vec<f32>) {
        gst::init().unwrap();
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", 48_000_i32)
            .field("channels", 1_i32)
            .build();
        let src = gstreamer_app::AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .build();
        let volume = gst::ElementFactory::make("volume")
            .property("mute", muted)
            .build()
            .expect("volume");
        let sink = gstreamer_app::AppSink::builder().sync(false).build();
        let pipeline = gst::Pipeline::new();
        pipeline
            .add_many([src.upcast_ref(), &volume, sink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([src.upcast_ref(), &volume, sink.upcast_ref()]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        let process = move |index: u64| -> Vec<f32> {
            let bytes: Vec<u8> = std::iter::repeat_n(LEVEL.to_le_bytes(), SAMPLES)
                .flatten()
                .collect();
            let mut buffer = gst::Buffer::from_mut_slice(bytes);
            {
                let buffer = buffer.get_mut().unwrap();
                buffer.set_pts(gst::ClockTime::from_mseconds(10 * index));
                buffer.set_duration(gst::ClockTime::from_mseconds(10));
            }
            src.push_buffer(buffer).expect("push");
            let sample = sink
                .try_pull_sample(gst::ClockTime::from_seconds(5))
                .expect("a buffer out of volume");
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let values = map.as_chunks::<4>().0.iter();
            values.map(|b| f32::from_le_bytes(*b)).collect()
        };
        (pipeline, volume, process)
    }

    /// Two buffers past the position an unmute was laid out from leave silent,
    /// as in the failing run of #2015. The audio after them must still fade in.
    /// The two silent ones are written here and `volume` gets the ones after
    /// them.
    #[test]
    fn an_unmute_that_buffers_outrun_makes_no_step() {
        let (pipeline, volume, process) = hand_fed(true);

        let mut heard: Vec<f32> = (0..3).flat_map(&process).collect();
        let manager = VolumeRampManager::new();
        assert!(manager.apply_mute(&volume, "v", false, 30));
        // Buffers 3 and 4 left silent.
        heard.extend(std::iter::repeat_n(0.0, 2 * SAMPLES));
        heard.extend((5..20).flat_map(&process));
        pipeline.set_state(gst::State::Null).unwrap();

        let step = heard
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.01, "a step of {step} at the unmute");
        let last = *heard.last().unwrap();
        assert!((last - LEVEL).abs() < 0.001, "no fade-in, ends at {last}");
    }

    /// A fader written at a buffer start, which two buffers outrun before the
    /// keyframes are in place, as in the failing run of #2086. The audio after
    /// them must still ramp. The two are written here, unchanged, and `volume`
    /// gets the ones after them.
    #[test]
    fn a_first_ramp_that_buffers_outrun_makes_no_step() {
        let (pipeline, volume, process) = hand_fed(false);

        let mut heard: Vec<f32> = (0..3).flat_map(&process).collect();
        let manager = VolumeRampManager::new();
        // The position is now the start of buffer 3.
        assert!(manager.apply_volume_ramp(&volume, "v", 0.0, 20));
        heard.extend(std::iter::repeat_n(LEVEL, 2 * SAMPLES));
        heard.extend((5..20).flat_map(&process));
        pipeline.set_state(gst::State::Null).unwrap();

        let step = heard
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.01, "a step of {step} at the first ramp");
        let last = *heard.last().unwrap();
        assert!(last.abs() < 0.001, "no fade-out, ends at {last}");
    }

    /// A group mute as the first change after a start, outrun like the fader
    /// above: it writes `mute` and not `volume`, and its fade-out is the
    /// element's first ramp (#2086).
    #[test]
    fn a_first_mute_that_buffers_outrun_makes_no_step() {
        // `apply_mute(true)` spawns the `mute=true` toggle. Nothing drives this
        // runtime, so what is heard is the fade-out alone.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();

        let (pipeline, volume, process) = hand_fed(false);

        let mut heard: Vec<f32> = (0..3).flat_map(&process).collect();
        let manager = VolumeRampManager::new();
        assert!(manager.apply_mute(&volume, "v", true, MUTE_ANTICLICK_RAMP_MS));
        // Buffers 3 and 4 left at the old level.
        heard.extend(std::iter::repeat_n(LEVEL, 2 * SAMPLES));
        heard.extend((5..20).flat_map(&process));
        pipeline.set_state(gst::State::Null).unwrap();

        let step = heard
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.01, "a step of {step} at the first mute");
        let last = *heard.last().unwrap();
        assert!(last.abs() < 0.001, "no fade-out, ends at {last}");
    }

    /// A group mute on an element that has ramped before, with one buffer
    /// already inside `volume` while the keyframes are written (#2015). That
    /// buffer is written here, unchanged, and `volume` gets the ones after it.
    #[test]
    fn a_later_mute_that_a_buffer_outruns_makes_no_step() {
        // Not unity, where `volume` passes buffers through (#1993).
        const FADER: f64 = 0.8;

        // `apply_mute(true)` spawns the `mute=true` toggle. Nothing drives this
        // runtime, so what is heard is the fade-out alone.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();

        let (pipeline, volume, process) = hand_fed(false);

        let mut heard: Vec<f32> = (0..3).flat_map(&process).collect();
        let manager = VolumeRampManager::new();
        assert!(manager.apply_volume_ramp(&volume, "v", FADER, 20));
        // Past the end of the first ramp, at 100 ms.
        heard.extend((3..15).flat_map(&process));
        let old = LEVEL * FADER as f32;
        let before = *heard.last().unwrap();
        assert!((before - old).abs() < 0.001, "the fader is at {before}");

        assert!(manager.apply_mute(&volume, "v", true, MUTE_ANTICLICK_RAMP_MS));
        // Buffer 15 left at the old level.
        heard.extend(std::iter::repeat_n(old, SAMPLES));
        heard.extend((16..30).flat_map(&process));
        pipeline.set_state(gst::State::Null).unwrap();

        let step = heard
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.01, "a step of {step} at the mute");
        let last = *heard.last().unwrap();
        assert!(last.abs() < 0.001, "no fade-out, ends at {last}");
    }

    /// The debug lines of a mute say where its fade-out was laid out, and where
    /// `mute=true` found the element, both after the fade and on the deadline.
    #[test]
    fn a_mute_logs_the_figures_of_its_ramp_and_toggle() {
        // The capture sees this thread only, so the toggle has to run on it.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();

        // Mutes at 150 ms, feeds the buffers up to `fed`, then `late` once the
        // toggle has looked, and returns what was logged until `mute` was set.
        let mute = |fed: u64, late: Option<u64>| -> String {
            let (pipeline, volume, process) = hand_fed(false);
            let manager = VolumeRampManager::new();
            (0..3).for_each(|i| drop(process(i)));
            // A first ramp, so that the mute's is a later one.
            assert!(manager.apply_volume_ramp(&volume, "v", 0.8, 20));
            (3..15).for_each(|i| drop(process(i)));

            let (logs, _capture) = crate::redact::test_logs::capture();
            assert!(manager.apply_mute(&volume, "v", true, MUTE_ANTICLICK_RAMP_MS));
            (15..fed).for_each(|i| drop(process(i)));
            if let Some(index) = late {
                // The toggle waits for the position to move once past the end
                // of the fade (#2015), so one more buffer follows its first
                // look.
                runtime.block_on(tokio::time::sleep(Duration::from_millis(200)));
                drop(process(index));
            }
            for _ in 0..100 {
                if volume.property::<bool>("mute") {
                    break;
                }
                runtime.block_on(tokio::time::sleep(Duration::from_millis(50)));
            }
            pipeline.set_state(gst::State::Null).unwrap();
            logs.text()
        };
        let line = |logs: &str, part: &str| -> String {
            let found = logs.lines().find(|l| l.contains(part));
            found
                .unwrap_or_else(|| panic!("no '{part}' line in:\n{logs}"))
                .to_string()
        };

        let position = gst::ClockTime::from_mseconds(150);
        let start = position + MUTE_LEAD;
        let end = start + gst::ClockTime::from_mseconds(u64::from(MUTE_ANTICLICK_RAMP_MS));

        // The position is 200 ms at the first look, past the end of the fade,
        // and 210 ms at a later one.
        let logs = mute(20, Some(20));
        let ramp = line(&logs, " over ");
        let expected = format!("position {position}, lead {MUTE_LEAD}, start {start}, end {end}");
        assert!(ramp.contains(&expected), "not '{expected}': {ramp}");
        let toggle = line(&logs, "mute=true after");
        let past = gst::ClockTime::from_mseconds(200);
        let moved = gst::ClockTime::from_mseconds(210);
        let expected =
            format!("(processed: true), position {moved}, end {end}, deadline fired: false");
        assert!(toggle.contains(&expected), "not '{expected}': {toggle}");
        let expected = format!("first past end: {past}");
        assert!(toggle.contains(&expected), "not '{expected}': {toggle}");

        // Nothing is processed after the mute, so the deadline sets it.
        let toggle = line(&mute(15, None), "mute=true after");
        let expected =
            format!("(processed: false), position {position}, end {end}, deadline fired: true");
        assert!(toggle.contains(&expected), "not '{expected}': {toggle}");
    }

    /// A position that equals the end of the fade can be that of a buffer still
    /// inside `volume`, which has not read `mute` yet. Setting it then cut the
    /// end of the fade off (#2015).
    #[test]
    fn a_mute_waits_for_the_position_to_move_past_the_fade() {
        // The capture sees this thread only, so the toggle has to run on it.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();

        let (pipeline, volume, process) = hand_fed(false);
        let manager = VolumeRampManager::new();
        (0..3).for_each(|i| drop(process(i)));
        // A first ramp, so that the mute's is a later one.
        assert!(manager.apply_volume_ramp(&volume, "v", 0.8, 20));
        (3..15).for_each(|i| drop(process(i)));

        let (logs, _capture) = crate::redact::test_logs::capture();
        assert!(manager.apply_mute(&volume, "v", true, MUTE_ANTICLICK_RAMP_MS));
        // Position 190 ms, where the fade ends. Several looks find it there.
        (15..19).for_each(|i| drop(process(i)));
        runtime.block_on(tokio::time::sleep(Duration::from_millis(200)));
        let early = volume.property::<bool>("mute");

        drop(process(19));
        for _ in 0..100 {
            if volume.property::<bool>("mute") {
                break;
            }
            runtime.block_on(tokio::time::sleep(Duration::from_millis(50)));
        }
        let muted = volume.property::<bool>("mute");
        pipeline.set_state(gst::State::Null).unwrap();

        assert!(!early, "mute=true while the position was at the fade's end");
        assert!(muted, "mute=true never landed");
        // By the position, not by the deadline of a stalled element.
        let logs = logs.text();
        assert!(logs.contains("(processed: true)"), "{logs}");
    }

    /// The gate of a send closed by its first ramp stays open until that ramp,
    /// which starts late, has played.
    #[test]
    fn a_gate_waits_for_the_end_of_a_first_ramp() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        // Lets the close take several looks at the position.
        let look = || runtime.block_on(tokio::time::sleep(Duration::from_millis(400)));

        let (pipeline, volume, process) = hand_fed(false);
        let gate = gst::ElementFactory::make("valve").build().expect("valve");
        let manager = VolumeRampManager::new();
        (0..3).for_each(|i| drop(process(i)));
        assert!(manager.apply_volume_ramp(&volume, "v", 0.0, 20));
        manager.close_send_gate_after_ramp(&volume, &gate, "v", 20);

        // Position 70 ms, then 80: past 20 ms from the write, short of the
        // ramp's end at 100 ms.
        (3..7).for_each(|i| drop(process(i)));
        look();
        drop(process(7));
        look();
        let early = gate.property::<bool>("drop");

        for i in 8..30 {
            drop(process(i));
            look();
            if gate.property::<bool>("drop") {
                break;
            }
        }
        let closed = gate.property::<bool>("drop");
        pipeline.set_state(gst::State::Null).unwrap();

        assert!(!early, "the gate closed before the ramp had played");
        assert!(closed, "the gate never closed");
    }

    /// A mute while an unmute still holds silence finds the `volume` property
    /// at 0. The next unmute must return to the fader's level, not to unity.
    #[test]
    fn a_mute_during_the_unmute_hold_keeps_the_fader_level() {
        const FADER: f64 = 0.4;

        // `apply_mute(true)` spawns the `mute=true` toggle. Nothing drives this
        // runtime, so the second unmute always comes before it.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _guard = runtime.enter();

        let (pipeline, volume, process) = hand_fed(false);
        volume.set_property("volume", FADER);
        let manager = VolumeRampManager::new();
        (0..3).for_each(|i| drop(process(i)));
        assert!(manager.apply_mute(&volume, "v", true, 30));
        // As the toggle would have left it.
        volume.set_property("mute", true);
        (3..8).for_each(|i| drop(process(i)));

        assert!(manager.apply_mute(&volume, "v", false, 30));
        drop(process(8));
        let held = volume.property::<f64>("volume");
        assert!(held < 0.3, "not inside the unmute, volume is {held}");
        assert!(manager.apply_mute(&volume, "v", true, 30));
        assert!(manager.apply_mute(&volume, "v", false, 30));
        let heard: Vec<f32> = (9..25).flat_map(&process).collect();
        let restored = volume.property::<f64>("volume");
        pipeline.set_state(gst::State::Null).unwrap();

        assert!(
            (restored - FADER).abs() < 0.001,
            "volume {restored}, not the fader's {FADER}"
        );
        let last = *heard.last().unwrap();
        let expected = LEVEL * FADER as f32;
        assert!(
            (last - expected).abs() < 0.001,
            "ends at {last}, not {expected}"
        );
    }
}
