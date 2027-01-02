//! The PGM take engine — `trigger_transition` with the PiP-aware path
//! (cut/fade across compositor regions) and the classic single-input path.

use super::super::{PipelineError, PipelineManager};
use gstreamer::prelude::*;
use tracing::{debug, info};

use crate::gst::crop::set_pad_crop;

use super::mixer_layout::{
    apply_input_group_to_region, apply_pip_crop_after_morph, apply_pip_layout_to_region,
    pads_for_source,
};

/// Name the animated PiP-aware take `outgoing` → `incoming` produces.
///
/// The animated path is not always a dissolve: a source present in both
/// compositions animates position, size and crop instead of cross-fading, so
/// a four-up taken to that participant full frame, or a punch-in taken back
/// to the plain source, reads as a zoom and reports "morph". `outgoing_crops`
/// and `incoming_crops` are each side's per-input crop, empty for an input;
/// they are keyed by input index, which is the pad index on the dist compositor.
fn animated_kind(
    outgoing: &[crate::gst::transitions::PadTarget],
    incoming: &[crate::gst::transitions::PadTarget],
    outgoing_crops: &strom_types::vision_mixer::PipTransforms,
    incoming_crops: &strom_types::vision_mixer::PipTransforms,
) -> &'static str {
    use crate::gst::transitions::{plan_transition, PadAction};
    let moves = plan_transition(outgoing, incoming)
        .iter()
        .any(|(_, action)| matches!(action, PadAction::Morph { .. }));
    let recrops = incoming.iter().any(|t| {
        outgoing.iter().any(|o| o.pad_idx == t.pad_idx)
            && outgoing_crops.get(&t.pad_idx).copied().unwrap_or_default()
                != incoming_crops.get(&t.pad_idx).copied().unwrap_or_default()
    });
    if moves || recrops {
        "morph"
    } else {
        "fade"
    }
}

impl PipelineManager {
    /// Trigger a transition on a compositor/mixer block.
    ///
    /// Reads the authoritative PGM/PVW source from overlay state. When either
    /// bus is a PiP, takes the source-aware path that animates pads across
    /// dist + multiview compositors; otherwise runs a standard single-pad
    /// transition on the mv mixer.
    ///
    /// `from_input`/`to_input` are only consulted for a block that registered
    /// no overlay state (a plain compositor). They are required in that case
    /// and ignored otherwise.
    ///
    /// Returns `(was_ftb_cancelled, old_pgm, new_pgm, actual_kind)`. The two
    /// middle elements are `None` when the corresponding bus is a PiP source.
    /// `actual_kind` is the transition that actually ran — differs from
    /// `transition_type` when the engine downgraded the request (Slide across
    /// heterogeneous PiP/input sources downgrades to "fade") and when an
    /// animated take moved a shared source instead of dissolving ("morph").
    pub fn trigger_transition(
        &self,
        block_instance_id: &str,
        from_input: Option<usize>,
        to_input: Option<usize>,
        transition_type: &str,
        duration_ms: u64,
    ) -> Result<(bool, Option<usize>, Option<usize>, String), PipelineError> {
        use crate::gst::transitions::{TransitionController, TransitionType};

        debug!(
            "Triggering {} transition on {} from input {:?} to {:?} ({}ms)",
            transition_type, block_instance_id, from_input, to_input, duration_ms
        );

        // Refuse an unknown name before anything changes: the FTB cancel and
        // FX reset below must not happen for a take that never runs.
        let trans_type = transition_type.parse::<TransitionType>().map_err(|_| {
            PipelineError::InvalidProperty {
                element: block_instance_id.to_string(),
                property: "transition_type".to_string(),
                reason: format!("Unknown transition type: {}", transition_type),
            }
        })?;

        // Find the mixer element for this block
        let mixer_id = format!("{}:mixer", block_instance_id);
        let mixer = self
            .elements
            .get(&mixer_id)
            .ok_or_else(|| PipelineError::ElementNotFound(mixer_id.clone()))?;

        // Read authoritative PGM/PVW source from overlay state. `None` means
        // the bus is a PiP — handled by the PiP-aware branch below.
        let overlay_state = crate::blocks::builtin::vision_mixer::overlay::get_overlay_state(
            &self.flow_id,
            block_instance_id,
        );
        let num_video_inputs = overlay_state
            .as_ref()
            .map(|s| s.num_inputs)
            .unwrap_or(usize::MAX);

        // Without overlay state the request indices are the only thing naming
        // the pads to animate, so an omitted one leaves the take
        // underspecified rather than merely redundant.
        if overlay_state.is_none() && (from_input.is_none() || to_input.is_none()) {
            return Err(PipelineError::InvalidProperty {
                element: block_instance_id.to_string(),
                property: "from_input/to_input".to_string(),
                reason: "block has no live PGM/PVW state: both indices are required".to_string(),
            });
        }

        // When overlay state is missing entirely, fall back to the request-
        // provided indices. When state exists but reports None (PiP on bus),
        // pass None through so the PiP-aware branch below handles it.
        let old_pgm: Option<usize> = match overlay_state.as_ref() {
            Some(s) => s.pgm_input(),
            None => from_input,
        };
        let new_pgm: Option<usize> = match overlay_state.as_ref() {
            Some(s) => s.pvw_input(),
            None => to_input,
        };

        // The vision mixer page sends indices on every take, so a disagreement
        // is routine rather than a fault — debug, not warn.
        if overlay_state.is_some()
            && (from_input.is_some_and(|i| Some(i) != old_pgm)
                || to_input.is_some_and(|i| Some(i) != new_pgm))
        {
            debug!(
                "Discarding client indices {:?} -> {:?} on {}: bus state says {:?} -> {:?}",
                from_input, to_input, block_instance_id, old_pgm, new_pgm
            );
        }

        // Auto-cancel FTB if active. Zone-border underlays need no special
        // handling here: they are regular pads driven by the take paths
        // below exactly like their content pads.
        let was_ftb = overlay_state
            .as_ref()
            .map(|s| {
                s.ftb_active
                    .swap(false, std::sync::atomic::Ordering::Relaxed)
            })
            .unwrap_or(false);
        if was_ftb {
            info!(
                "Auto-cancelling FTB before transition on {}",
                block_instance_id
            );
        }

        // Reset transition shader slots (uniform-only) so an interrupted
        // wipe or master envelope can't linger into this take. No-op when
        // the FX engine isn't built.
        self.reset_take_fx(block_instance_id);

        let (canvas_width, canvas_height) = self.dist_canvas_size(block_instance_id);

        // --- PiP-aware Take ---
        // If either bus is currently a PiP (or will become one via swap), use a
        // Source-aware path. Cut snaps geometry+alpha; Fade cross-fades alphas
        // across both compositor regions (dist for PGM, mv PVW for PVW).
        // Slide/Push/Dip-to-Black with PiP downgrade to Fade — explicit position
        // animation across heterogeneous Source kinds isn't supported yet.
        if let Some(state) = overlay_state.as_ref() {
            let old_pgm_pip = state.pgm_pip();
            let old_pvw_pip = state.pvw_pip();
            if old_pgm_pip.is_some() || old_pvw_pip.is_some() {
                let mv_comp_id = format!("{}:mv_comp", block_instance_id);
                let mv_comp = self
                    .elements
                    .get(&mv_comp_id)
                    .ok_or_else(|| PipelineError::ElementNotFound(mv_comp_id.clone()))?;

                let is_cut = duration_ms == 0 || matches!(trans_type, TransitionType::Cut);
                // Explicit position animation across heterogeneous Source kinds
                // (input ↔ PiP) isn't supported yet — Slide/Push/Dip-to-Black
                // silently degrade to Fade in this branch. Surface that in the
                // log so operators don't think the requested transition ran.
                if !is_cut && !matches!(trans_type, TransitionType::Fade | TransitionType::Cut) {
                    info!(
                        "PiP-aware Take on {}: transition '{}' downgraded to Fade ({}ms) — non-Fade transitions across PiPs not supported yet",
                        block_instance_id, transition_type, duration_ms
                    );
                }

                // Swap Source state PVW ↔ PGM.
                let new_pgm_pip = old_pvw_pip;
                let new_pvw_pip = old_pgm_pip;
                let new_pgm_swap = state.pvw_input();
                let new_pvw_swap = state.pgm_input();

                let dist_region = (0, 0, canvas_width, canvas_height);
                let r = &state.layout.pvw_rect;
                let pvw_region = (r.x as i32, r.y as i32, r.w as i32, r.h as i32);
                // Fallback aspect = PGM canvas aspect (typically 16:9), used
                // for tile-grid cells and for inputs whose caps are unknown.
                let src_aspect = if canvas_height > 0 {
                    canvas_width as f64 / canvas_height as f64
                } else {
                    16.0 / 9.0
                };
                let src_aspects =
                    self.vision_mixer_source_aspects(block_instance_id, state.num_inputs);
                let pgm_w = state.pgm_w.max(1) as f64;
                let dist_underlay =
                    state
                        .dist_underlay_base()
                        .map(|base| crate::gst::underlay::UnderlayCtx {
                            base,
                            scale: canvas_width as f64 / pgm_w,
                        });
                let pvw_underlay =
                    state
                        .mv_pvw_underlay_base()
                        .map(|base| crate::gst::underlay::UnderlayCtx {
                            base,
                            scale: state.layout.pvw_rect.w / pgm_w,
                        });

                let old_dist_targets = pads_for_source(
                    state,
                    old_pgm_pip,
                    old_pgm,
                    dist_region,
                    0,
                    strom_types::vision_mixer::DIST_PGM_ZORDER,
                    strom_types::vision_mixer::DIST_PIP_OVERLAY_ZORDER,
                    src_aspect,
                    &src_aspects,
                    dist_underlay,
                );
                let new_dist_targets = pads_for_source(
                    state,
                    new_pgm_pip,
                    new_pgm_swap,
                    dist_region,
                    0,
                    strom_types::vision_mixer::DIST_PGM_ZORDER,
                    strom_types::vision_mixer::DIST_PIP_OVERLAY_ZORDER,
                    src_aspect,
                    &src_aspects,
                    dist_underlay,
                );
                let old_pvw_targets = pads_for_source(
                    state,
                    old_pvw_pip,
                    state.pvw_input(),
                    pvw_region,
                    state.num_inputs + 1,
                    strom_types::vision_mixer::MV_BIG_DISPLAY_ZORDER,
                    strom_types::vision_mixer::MV_PVW_PIP_OVERLAY_ZORDER,
                    src_aspect,
                    &src_aspects,
                    pvw_underlay,
                );
                let new_pvw_targets = pads_for_source(
                    state,
                    new_pvw_pip,
                    new_pvw_swap,
                    pvw_region,
                    state.num_inputs + 1,
                    strom_types::vision_mixer::MV_BIG_DISPLAY_ZORDER,
                    strom_types::vision_mixer::MV_PVW_PIP_OVERLAY_ZORDER,
                    src_aspect,
                    &src_aspects,
                    pvw_underlay,
                );

                let mut master_fx_ran = None;
                if is_cut {
                    // Snap apply: set the new active pads, then hide the rest of the region.
                    if let Some(p) = new_pgm_pip {
                        apply_pip_layout_to_region(
                            mixer,
                            0,
                            state.num_inputs,
                            dist_region,
                            state.pip_bg_input(p),
                            &state.pip_zones(p),
                            &state.pip_transforms(p),
                            strom_types::vision_mixer::DIST_PGM_ZORDER,
                            strom_types::vision_mixer::DIST_PIP_OVERLAY_ZORDER,
                            src_aspect,
                            &src_aspects,
                            dist_underlay,
                        );
                    } else {
                        apply_input_group_to_region(
                            mixer,
                            0,
                            state.num_inputs,
                            dist_region,
                            new_pgm_swap,
                            strom_types::vision_mixer::DIST_PGM_ZORDER,
                            src_aspect,
                            &src_aspects,
                            dist_underlay,
                        );
                    }
                    if let Some(p) = new_pvw_pip {
                        apply_pip_layout_to_region(
                            mv_comp,
                            state.num_inputs + 1,
                            state.num_inputs,
                            pvw_region,
                            state.pip_bg_input(p),
                            &state.pip_zones(p),
                            &state.pip_transforms(p),
                            strom_types::vision_mixer::MV_BIG_DISPLAY_ZORDER,
                            strom_types::vision_mixer::MV_PVW_PIP_OVERLAY_ZORDER,
                            src_aspect,
                            &src_aspects,
                            pvw_underlay,
                        );
                    } else {
                        apply_input_group_to_region(
                            mv_comp,
                            state.num_inputs + 1,
                            state.num_inputs,
                            pvw_region,
                            new_pvw_swap,
                            strom_types::vision_mixer::MV_BIG_DISPLAY_ZORDER,
                            src_aspect,
                            &src_aspects,
                            pvw_underlay,
                        );
                    }
                } else {
                    // Morph transition: sources shared between old and new
                    // animate position+size; fresh sources alpha-fade in; departing
                    // sources alpha-fade out. Runs in parallel on both dist (PGM)
                    // and mv PVW big regions.
                    let dist_controller =
                        TransitionController::new(mixer.clone(), canvas_width, canvas_height);
                    dist_controller
                        .animate_pad_transition(
                            &old_dist_targets,
                            &new_dist_targets,
                            duration_ms,
                            &self.pipeline,
                        )
                        .map_err(|e| PipelineError::TransitionError(e.to_string()))?;

                    let mv_controller = TransitionController::new(
                        mv_comp.clone(),
                        state.layout.canvas_width as i32,
                        state.layout.canvas_height as i32,
                    );
                    mv_controller
                        .animate_pad_transition(
                            &old_pvw_targets,
                            &new_pvw_targets,
                            duration_ms,
                            &self.pipeline,
                        )
                        .map_err(|e| PipelineError::TransitionError(e.to_string()))?;

                    // Apply per-source crop for the incoming compositions:
                    // pads shared between old and new (e.g. a source that is
                    // fullscreen on PGM and cropped in the incoming PiP)
                    // animate their crop in sync with the geometry morph;
                    // fresh pads snap; fading-out pads keep their crop until
                    // hidden. An input-mode side uses an empty transform map,
                    // so shared pads animate their punch-out back to no crop.
                    let new_pgm_transforms = new_pgm_pip
                        .map(|p| state.pip_transforms(p))
                        .unwrap_or_default();
                    apply_pip_crop_after_morph(
                        mixer,
                        &dist_controller,
                        &self.pipeline,
                        &new_pgm_transforms,
                        state.num_inputs,
                        0,
                        &old_dist_targets,
                        &new_dist_targets,
                        duration_ms,
                    );
                    let new_pvw_transforms = new_pvw_pip
                        .map(|p| state.pip_transforms(p))
                        .unwrap_or_default();
                    apply_pip_crop_after_morph(
                        mv_comp,
                        &mv_controller,
                        &self.pipeline,
                        &new_pvw_transforms,
                        state.num_inputs,
                        state.num_inputs + 1,
                        &old_pvw_targets,
                        &new_pvw_targets,
                        duration_ms,
                    );

                    // Master-FX takes keep their full-frame envelope on the
                    // PiP path too — the pad animation underneath is the
                    // morph above, but the glitch/flash/punch still lands,
                    // and it is what the take reports.
                    if let TransitionType::MasterFx(kind) = trans_type {
                        if self.vision_mixer_fx_available(block_instance_id) {
                            if let Ok(now) = dist_controller.current_stream_time(&self.pipeline) {
                                if self
                                    .apply_master_envelope(
                                        block_instance_id,
                                        kind,
                                        now,
                                        duration_ms,
                                    )
                                    .is_ok()
                                {
                                    master_fx_ran = Some(kind);
                                }
                            }
                        }
                    }
                }

                // Persist new state.
                state.set_pgm_pip(new_pgm_pip);
                state.set_pvw_pip(new_pvw_pip);
                state.set_pgm_input(new_pgm_swap);
                state.set_pvw_input(new_pvw_swap);
                crate::blocks::builtin::vision_mixer::overlay::trigger_overlay_update(
                    &self.flow_id,
                    block_instance_id,
                );

                info!(
                    "PiP-aware Take on {} ({}{}ms): PGM pip={:?} input={:?}; PVW pip={:?} input={:?}",
                    block_instance_id,
                    if is_cut { "Cut, " } else { "Fade, " },
                    duration_ms,
                    new_pgm_pip,
                    new_pgm_swap,
                    new_pvw_pip,
                    new_pvw_swap,
                );
                let actual_kind = if is_cut {
                    "cut".to_string()
                } else if let Some(kind) = master_fx_ran {
                    TransitionType::MasterFx(kind).to_string()
                } else {
                    let old_pgm_crops = old_pgm_pip
                        .map(|p| state.pip_transforms(p))
                        .unwrap_or_default();
                    let new_pgm_crops = new_pgm_pip
                        .map(|p| state.pip_transforms(p))
                        .unwrap_or_default();
                    animated_kind(
                        &old_dist_targets,
                        &new_dist_targets,
                        &old_pgm_crops,
                        &new_pgm_crops,
                    )
                    .to_string()
                };
                return Ok((was_ftb, old_pgm, new_pgm_swap, actual_kind));
            }
        }

        // Reset all video pads to a clean state before the transition:
        // clear control bindings, restore alpha/position/size for the current
        // PGM input. Single-input PGM only (multi-source compositions are PiPs).
        self.reset_classic_take_pads(
            block_instance_id,
            mixer,
            overlay_state.as_deref(),
            old_pgm,
            num_video_inputs,
            canvas_width,
            canvas_height,
        );

        // Single-input transition only. Multi-source compositions are now
        // expressed as PiPs which are handled by the PiP-aware branch above.
        let from = old_pgm.or(from_input).unwrap_or(0);
        let to = new_pgm.or(to_input).unwrap_or(0);
        let controller = TransitionController::new(mixer.clone(), canvas_width, canvas_height);

        // Shader transitions need the FX engine — downgrade to Fade when it
        // isn't built (CPU backend or Shader FX disabled).
        let trans_type = match trans_type {
            TransitionType::Wipe(_) | TransitionType::MasterFx(_)
                if !self.vision_mixer_fx_available(block_instance_id) =>
            {
                info!(
                    "Transition '{}' downgraded to Fade on {} — shader FX engine not available",
                    transition_type, block_instance_id
                );
                TransitionType::Fade
            }
            t => t,
        };

        match trans_type {
            TransitionType::Wipe(kind) => {
                self.shader_wipe_take(block_instance_id, &controller, from, to, kind, duration_ms)?;
            }
            TransitionType::MasterFx(kind) => {
                self.master_fx_take(block_instance_id, &controller, from, to, kind, duration_ms)?;
            }
            t => {
                controller
                    .transition(from, to, t, duration_ms, &self.pipeline)
                    .map_err(|e| PipelineError::TransitionError(e.to_string()))?;
            }
        }

        let actual_kind = if duration_ms == 0 {
            TransitionType::Cut.to_string()
        } else {
            trans_type.to_string()
        };
        Ok((was_ftb, old_pgm, new_pgm, actual_kind))
    }
    /// Put every dist mixer pad in its resting state for an input-to-input
    /// take: animation bindings neutralised, inputs aspect-fit to the canvas
    /// with only `active_pgm_input` visible, DSKs as switched, everything
    /// else (border underlays, stinger pads) hidden.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reset_classic_take_pads(
        &self,
        block_instance_id: &str,
        mixer: &gstreamer::Element,
        overlay_state: Option<
            &crate::blocks::builtin::vision_mixer::overlay::VisionMixerOverlayState,
        >,
        active_pgm_input: Option<usize>,
        num_video_inputs: usize,
        canvas_width: i32,
        canvas_height: i32,
    ) {
        let classic_aspects = self.vision_mixer_source_aspects(
            block_instance_id,
            if num_video_inputs == usize::MAX {
                0
            } else {
                num_video_inputs
            },
        );
        let canvas_aspect = if canvas_height > 0 {
            canvas_width as f64 / canvas_height as f64
        } else {
            16.0 / 9.0
        };

        for pad in mixer.sink_pads() {
            let name = pad.name();
            if name.starts_with("sink_") {
                if let Ok(idx) = name.trim_start_matches("sink_").parse::<usize>() {
                    // Neutralize lingering animation bindings (keyframe wipe
                    // — never removed, see crate::gst::control_bindings).
                    crate::gst::control_bindings::wipe_control_bindings(
                        pad.upcast_ref(),
                        &["alpha", "xpos", "ypos", "width", "height"],
                    );
                    if idx < num_video_inputs {
                        // Classic takes are input↔input — wipe any crop left
                        // behind by an earlier PiP render on these pads.
                        set_pad_crop(&pad, &Default::default());
                        // Explicit geometry: aspect-fit the source into the
                        // canvas (pads run sizing-policy=none).
                        let aspect = classic_aspects.get(&idx).copied().unwrap_or(canvas_aspect);
                        let (x, y, w, h) = strom_types::vision_mixer::aspect_fit_rect(
                            0,
                            0,
                            canvas_width,
                            canvas_height,
                            aspect,
                        );
                        pad.set_property("xpos", x);
                        pad.set_property("ypos", y);
                        pad.set_property("width", w);
                        pad.set_property("height", h);
                        if Some(idx) == active_pgm_input {
                            pad.set_property("alpha", 1.0f64);
                            pad.set_property("zorder", strom_types::vision_mixer::DIST_PGM_ZORDER);
                        } else {
                            pad.set_property("alpha", 0.0f64);
                        }
                    } else if let Some(state) = overlay_state {
                        let dsk_idx = idx - num_video_inputs;
                        if dsk_idx < state.dsk_enabled.len() {
                            let enabled = state.dsk_enabled[dsk_idx]
                                .load(std::sync::atomic::Ordering::Relaxed);
                            let alpha = if enabled { 1.0f64 } else { 0.0f64 };
                            pad.set_property("alpha", alpha);
                        } else {
                            // Border underlay and stinger pads: classic takes
                            // are input↔input — no zones on PGM, no borders,
                            // no stinger on air.
                            pad.set_property("alpha", 0.0f64);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::animated_kind;
    use crate::gst::transitions::PadTarget;
    use strom_types::vision_mixer::{PipTransforms, SourceCrop};

    fn none() -> PipTransforms {
        PipTransforms::new()
    }

    fn pad(idx: usize, x: i32, y: i32, w: i32, h: i32) -> PadTarget {
        PadTarget {
            pad_idx: idx,
            x,
            y,
            w,
            h,
            zorder: 10,
            underlay: None,
        }
    }

    #[test]
    fn disjoint_compositions_report_fade() {
        // Nothing is shared between the two looks, so every pad cross-fades.
        let old = vec![pad(0, 0, 0, 640, 720), pad(1, 640, 0, 640, 720)];
        let new = vec![pad(2, 0, 0, 640, 720), pad(3, 640, 0, 640, 720)];
        assert_eq!(animated_kind(&old, &new, &none(), &none()), "fade");
    }

    #[test]
    fn shared_source_that_moves_reports_morph() {
        // Input 1 is a quadrant in the outgoing look and full frame in the
        // incoming one: it animates, and the audience sees a zoom, not a
        // dissolve.
        let old = vec![pad(0, 0, 0, 640, 360), pad(1, 640, 0, 640, 360)];
        let new = vec![pad(1, 0, 0, 1280, 720)];
        assert_eq!(animated_kind(&old, &new, &none(), &none()), "morph");
    }

    #[test]
    fn shared_source_that_stays_put_reports_fade() {
        // Input 0 keeps its exact box, so it is affirmed rather than morphed;
        // the visible change is input 1 fading out and input 2 fading in.
        let old = vec![pad(0, 0, 0, 640, 360), pad(1, 640, 0, 640, 360)];
        let new = vec![pad(0, 0, 0, 640, 360), pad(2, 640, 0, 640, 360)];
        assert_eq!(animated_kind(&old, &new, &none(), &none()), "fade");
    }

    #[test]
    fn shared_source_whose_crop_eases_reports_morph() {
        // A 2x punch-in on input 1 taken back to input 1 uncropped: the box
        // stays full frame but the crop animates out, so the audience sees a
        // zoom-out, not a dissolve.
        let full = vec![pad(1, 0, 0, 1280, 720)];
        let mut punched = none();
        punched.insert(
            1,
            SourceCrop {
                left: 0.25,
                top: 0.25,
                right: 0.25,
                bottom: 0.25,
            },
        );
        assert_eq!(animated_kind(&full, &full, &punched, &none()), "morph");
        assert_eq!(animated_kind(&full, &full, &punched, &punched), "fade");
    }
}
