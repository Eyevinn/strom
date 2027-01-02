//! Detection of stalled pad tasks in a running pipeline.
//!
//! A pad task is the thread that drives data out of a pad. Elements pause their
//! own task when a downstream push fails with a non-fatal flow return such as
//! `not-negotiated` - video encoders do this, and so does `GstAggregator`,
//! which additionally marks all its sink pads flushing, stalling everything
//! upstream of it. Neither posts to the bus, and pausing a task is not a state
//! change, so the pipeline and every element in it stay `PLAYING` while that
//! branch carries nothing.
//!
//! `GstBaseSrc` is the exception: it posts a flow error before pausing, so
//! source-side failures already reach the bus handler.
//!
//! Scope: the scan reaches the flow pipeline's own elements and the bins beneath
//! them, and nothing else. Blocks that run an isolated `gst::Pipeline` of their
//! own - WHIP ingest sessions, a Media Player's decode chain - are siblings of
//! that pipeline rather than children of it, so `iterate_recurse` never enters
//! them. An `Ok` here therefore means "no stalled pad task among this flow
//! pipeline's elements", not "this flow is passing data". A WHIP Input block's
//! sessions are the exception, read from the session manager's liveness stamps
//! instead of the elements: see `merge_whip_stalls`. Sinks that live in the
//! flow pipeline, `whepserversink` included, are covered.
//!
//! A paused task on an element that is itself `PLAYING` is always wrong, so
//! that is the signal used here. The one exception is a branch behind a latched
//! mixer-output guard: its failure has already been reported as a contained
//! warning, so it does not mark a block failed. `gst_pad_get_task_state()` returns `Stopped`
//! both for a pad whose task was stopped and for a pad that never had one, so
//! `Stopped` cannot be told apart from the common case and is not reported.
//!
//! A recording block's failure is contained at its input guard, so that the
//! source keeps running, and the stall it leaves may be none at all. A latched
//! recording guard therefore fails its block by itself, until the flow
//! restarts (ADR-020).
//!
//! A WHIP Output or WHEP Input block that is reconnecting a lost session says
//! so through its session watch, which fails the block until a rebuilt session
//! connects: see `merge_reconnecting`.
//!
//! A branch that never started is the other thing reported here, and the scan
//! above cannot see it: with no link there is no pad task to pause, and a tee
//! with `allow-not-linked=true` - what every block output bus ends in - absorbs
//! the `not-linked` that would otherwise surface upstream. The flow reaches
//! `PLAYING` carrying nothing on that branch.

use crate::blocks::builtin::branch_guard::{is_failed_recording_input, is_in_latched_branch};
use crate::blocks::builtin::webrtc_reconnect::SessionWatch;
use crate::whip_session_manager::{StallSide, WhipSessionManager};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use strom_types::flow::{
    BlockHealth, BlockHealthCause, BlockHealthStatus, WhipStallFault, WhipStallMedium,
};
use strom_types::Link;

/// A pad whose task has been paused while the pipeline is playing.
struct StalledPad {
    element: String,
    pad: String,
}

/// Find the first paused pad task on `element`, and on its children if it is a bin.
fn first_stalled_pad(element: &gst::Element) -> Option<StalledPad> {
    if let Some(stalled) = stalled_pad_on(element) {
        return Some(stalled);
    }
    let bin = element.downcast_ref::<gst::Bin>()?;
    bin.iterate_recurse()
        .into_iter()
        .flatten()
        .find_map(|child| stalled_pad_on(&child))
}

/// Find the first paused pad task on `element` itself.
///
/// Four kinds of legitimately paused task are excluded.
///
/// An element held below `PLAYING` - a webrtcbin added for a newly connected
/// WHEP consumer, say - pauses its tasks as part of that transition.
///
/// A pad that has seen EOS is finished by definition: `gst_base_src_loop` pauses
/// its task on the way out for *every* reason including end of stream, and the
/// element stays `PLAYING` afterwards, so a finite source that has played out
/// would otherwise be reported as failed forever. The stall this looks for
/// pushes no EOS. A parser reading a file in pull mode runs its task on its
/// sink pad, which never carries the EOS flag because the EOS leaves through
/// the source pad; there the EOS returned by its last pull marks it finished.
///
/// An unlinked pad has no branch to report on. A `queue` feeding a block output
/// that the flow leaves unconnected gets `not-linked` from its loop and parks
/// the task there permanently - the vision mixer's `multiview_out` does exactly
/// this whenever a flow uses only the program output.
///
/// That exclusion holds only because every `tee` Strom builds sets
/// `allow-not-linked`, which keeps the `not-linked` at the unconnected branch.
/// A `tee` with its default instead returns `not-linked` upstream once all its
/// branches are unconnected, so the task that parks is the one feeding the tee,
/// on a pad that does have a peer. A raw `tee` element in a user flow does
/// exactly that, and the element upstream of it is reported as failed.
///
/// A task on an element that has never been fed is idle, not stalled, as long
/// as its own pushes have not failed. `vtenc` parks its output task on reaching
/// `PLAYING` and starts it on the first frame, so a Video Encoder on an empty
/// seat would otherwise read as failed for as long as the seat stays empty. A
/// segment must precede the first buffer, so an element with no segment on any
/// sink pad has never received data. A failed push still counts, fed or not.
///
/// A demuxer reading in pull mode runs its task on its sink pad, which gets no
/// segment and keeps the `Ok` of its last pull, while the push that stopped it
/// is on a source pad. A source pad refused as flushing therefore counts too:
/// `tsdemux` stops there without posting an error, for example when its target
/// is not yet active (#2203).
///
/// The last flow return cannot stand alone: an aggregator that fails to
/// renegotiate pauses without pushing, so its last flow stays `Ok`.
fn stalled_pad_on(element: &gst::Element) -> Option<StalledPad> {
    if element.current_state() != gst::State::Playing {
        return None;
    }
    let pads = element.pads();
    let sink_pads = || {
        pads.iter()
            .filter(|pad| pad.direction() == gst::PadDirection::Sink)
    };
    let never_fed = sink_pads().next().is_some()
        && sink_pads().all(|pad| pad.sticky_event::<gst::event::Segment>(0).is_none());
    let push_refused = || {
        pads.iter().any(|pad| {
            pad.direction() == gst::PadDirection::Src
                && pad.last_flow_result() == Err(gst::FlowError::Flushing)
        })
    };
    pads.iter()
        .find(|pad| {
            pad.task_state() == gst::TaskState::Paused
                && !pad.pad_flags().contains(gst::PadFlags::EOS)
                && pad.last_flow_result() != Err(gst::FlowError::Eos)
                && pad.peer().is_some()
                && !(never_fed && pad.last_flow_result().is_ok() && !push_refused())
        })
        // Walked only for a pad that would be reported.
        .filter(|_| !is_in_latched_branch(element))
        .map(|pad| StalledPad {
            element: element.name().to_string(),
            pad: pad.name().to_string(),
        })
}

/// Block instance ID owning `element_id`.
///
/// Block elements are namespaced `block_id:internal_id` by `BlockBuildResult`.
/// A standalone element has no prefix and is reported under its own ID so that
/// a stall outside a block is not silently dropped.
pub(super) fn owning_block(element_id: &str) -> &str {
    element_id.split(':').next().unwrap_or(element_id)
}

/// Links the linker has given up on, recorded as the flow declares them.
///
/// A refused link is retried only by the `pad-added` handler on its source
/// element, so two kinds of refusal are final. Construction records one whose
/// source pad already exists or can be requested: that pad will not be added
/// again. The handler records every attempt it makes on a pad that appears
/// later. A late pad it cannot link gets an auto-tee as its peer, so the pad's
/// own state cannot show the refusal; the record does.
///
/// A link whose source pad has not appeared yet is never recorded. That is
/// what deferral is for: `decodebin` before it has typefound, a
/// `whipserversrc` before a publisher arrives.
///
/// Recorded links are the ones the flow declares, not the ones construction
/// rewrote to go through an auto-tee, so a failure names a link and a block the
/// operator can find.
#[derive(Clone, Default)]
pub(crate) struct UnformedLinks(Arc<Mutex<Vec<LinkAttempts>>>);

/// A link that never formed, and the block it fails.
pub(crate) struct UnformedLink {
    /// The link as the flow declares it.
    pub(crate) link: Link,
    pub(crate) block: String,
}

impl From<Link> for UnformedLink {
    /// The block owning the link's source fails.
    fn from(link: Link) -> Self {
        let block = owning_block(&link.to_pad_refs().0.element_id).to_string();
        Self { link, block }
    }
}

struct LinkAttempts {
    block: String,
    link: Link,
    /// The latest outcome for each source pad tried: `true` if it linked.
    pads: Vec<(String, bool)>,
}

impl UnformedLinks {
    /// Record the outcome of linking `link` from the source pad `pad`.
    pub(crate) fn record(&self, link: &Link, pad: &str, formed: bool) {
        let block = UnformedLink::from(link.clone()).block;
        self.record_for_block(&block, link, pad, formed);
    }

    /// [`Self::record`] for a link whose failure belongs to `block`.
    pub(crate) fn record_for_block(&self, block: &str, link: &Link, pad: &str, formed: bool) {
        let mut attempts = self.0.lock().unwrap();
        let index = match attempts
            .iter()
            .position(|a| a.link.from == link.from && a.link.to == link.to)
        {
            Some(index) => index,
            None => {
                attempts.push(LinkAttempts {
                    block: block.to_string(),
                    link: link.clone(),
                    pads: Vec::new(),
                });
                attempts.len() - 1
            }
        };
        let pads = &mut attempts[index].pads;
        match pads.iter_mut().find(|(name, _)| name == pad) {
            Some(entry) => entry.1 = formed,
            None => pads.push((pad.to_string(), formed)),
        }
    }

    /// Links with no source pad linked, in the order first recorded.
    ///
    /// One pad linking is enough: a link asking for `src` is tried against
    /// every `src_N` a demuxer adds, and only the matching stream links.
    pub(crate) fn unformed(&self) -> Vec<UnformedLink> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.pads.iter().all(|(_, formed)| !formed))
            .map(|a| UnformedLink {
                link: a.link.clone(),
                block: a.block.clone(),
            })
            .collect()
    }
}

/// What the scan found wrong with a block, one sentence per fault.
#[derive(Debug, Default)]
struct Faults {
    /// Recording inputs of the block whose guard has latched.
    recording: Option<String>,
    /// A link from the block that never formed.
    link: Option<String>,
    /// A stalled pad in the block.
    stall: Option<String>,
}

/// Which faults a block's health reports, or how many scans in a row showed
/// each of them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PerFault<T> {
    recording: T,
    link: T,
    stall: T,
}

/// Whether `pad_name` is what a link asking for `asked` may be given.
fn pad_fits(pad_name: &str, asked: Option<&str>) -> bool {
    let Some(asked) = asked else {
        return true;
    };
    pad_name == asked
        || (asked.contains('%') && super::linking::name_fits_template(pad_name, asked))
        // As the `pad-added` handler matches `src` to a demuxer's `src_0`.
        || pad_name
            .strip_prefix(asked)
            .and_then(|rest| rest.strip_prefix('_'))
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Whether `element` is one Strom puts into a link: a tee, a mixer output
/// guard, or the `gldownload` of `gst::gl_link`.
fn is_inserted(element: &gst::Element) -> bool {
    let name = element.name();
    name.starts_with("auto_tee_")
        || name.ends_with("_autotee")
        || name.contains(":mixer_out_guard_")
        || name.ends_with("_gldownload")
}

/// Whether the two ends of `link` are connected in the pipeline, however that
/// came about. A flow may declare one connection twice, or spell it two ways,
/// and the repeat is refused while the data flows.
fn is_joined(elements: &HashMap<String, gst::Element>, link: &Link) -> bool {
    let (from, to) = link.to_pad_refs();
    let (Some(source), Some(sink)) = (elements.get(&from.element_id), elements.get(&to.element_id))
    else {
        return false;
    };
    sink.sink_pads()
        .into_iter()
        .filter(|pad| pad_fits(&pad.name(), to.pad_name.as_deref()))
        .any(|pad| {
            let mut peer = pad.peer();
            while let Some(pad) = peer {
                let Some(element) = pad.parent_element() else {
                    return false;
                };
                if &element == source {
                    // Every output of a tee carries the same data.
                    return element.factory().is_some_and(|f| f.name() == "tee")
                        || pad_fits(&pad.name(), from.pad_name.as_deref());
                }
                if !is_inserted(&element) {
                    return false;
                }
                peer = element.static_pad("sink").and_then(|sink| sink.peer());
            }
            false
        })
}

/// Find the faults of every block with at least one element in `elements`.
///
/// `unformed_links` are the links the linker gave up on, from
/// [`UnformedLinks::unformed`].
///
/// Call only while the pipeline is playing; a paused task is expected in any
/// other pipeline state.
fn scan_block_faults(
    elements: &HashMap<String, gst::Element>,
    unformed_links: &[UnformedLink],
) -> BTreeMap<String, Faults> {
    let mut by_block: BTreeMap<String, Faults> = BTreeMap::new();
    // Sorted, so that a block with several failed inputs names them in one order.
    let mut failed_inputs: Vec<&String> = Vec::new();

    for (element_id, element) in elements {
        if is_failed_recording_input(element) {
            failed_inputs.push(element_id);
        }

        let faults = by_block
            .entry(owning_block(element_id).to_string())
            .or_default();

        // The first stalled pad found names the stall.
        if faults.stall.is_some() {
            continue;
        }
        if let Some(stalled) = first_stalled_pad(element) {
            faults.stall = Some(format!(
                "pad task paused on {}:{} - this branch is not passing data",
                stalled.element, stalled.pad
            ));
        }
    }

    failed_inputs.sort();
    for element_id in failed_inputs {
        let Some(faults) = by_block.get_mut(owning_block(element_id)) else {
            continue;
        };
        let text =
            format!("recording input {element_id} failed - it stays off until the flow restarts");
        faults.recording = Some(match faults.recording.take() {
            Some(found) => format!("{found}; {text}"),
            None => text,
        });
    }

    // Reported against the block owning the source element, which is where the
    // branch dies. Where a block has several, the first names it.
    for UnformedLink { link, block } in unformed_links {
        let Some(faults) = by_block.get_mut(block) else {
            continue;
        };
        if faults.link.is_some() || is_joined(elements, link) {
            continue;
        }
        // A tee Strom inserted has no name the operator knows.
        let ends = if link.to.starts_with("auto_tee_") {
            format!("from {}", link.from)
        } else {
            format!("{} -> {}", link.from, link.to)
        };
        faults.link = Some(format!(
            "link {ends} never formed - this branch is carrying no data"
        ));
    }

    by_block
}

/// The health of each block in `faults`.
///
/// A failed recording input is named first, then a link, then a stall. A link
/// is named ahead of a stall: a task parked behind a link that never
/// formed is the symptom. The stall stays in the detail, since it may be on
/// another branch of the block.
fn health_of(faults: &BTreeMap<String, Faults>) -> Vec<BlockHealth> {
    faults
        .iter()
        .map(|(block_id, faults)| {
            let found: Vec<&str> = [&faults.recording, &faults.link, &faults.stall]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
            BlockHealth {
                block_id: block_id.clone(),
                status: if found.is_empty() {
                    BlockHealthStatus::Ok
                } else {
                    BlockHealthStatus::Failed
                },
                detail: (!found.is_empty()).then(|| found.join("; ")),
                causes: Vec::new(),
            }
        })
        .collect()
}

/// The cause to report for the session in `slot` whose chain stopped on `side`.
///
/// A session is reported only if it has carried audio, so the sides that name
/// the slot as a whole (`Ingress`, `Output`) are the audio that gates it.
fn whip_cause(slot: usize, side: StallSide) -> BlockHealthCause {
    let (medium, fault) = match side {
        StallSide::Ingress | StallSide::AudioIngress => {
            (WhipStallMedium::Audio, WhipStallFault::PublisherStopped)
        }
        StallSide::Output => (WhipStallMedium::Audio, WhipStallFault::FlowStalled),
        StallSide::MediumOutput("video") => (WhipStallMedium::Video, WhipStallFault::FlowStalled),
        StallSide::MediumOutput(_) => (WhipStallMedium::Audio, WhipStallFault::FlowStalled),
    };
    BlockHealthCause::WhipMedium {
        slot: u32::try_from(slot).unwrap_or(u32::MAX),
        medium,
        fault,
    }
}

/// Fold the stalled slots of WHIP Input block `block_id` into its health entry,
/// so the block has one entry whichever scan found the failure.
///
/// `stalls` is sorted by slot, which keeps the causes in a stable order: the
/// edge logic announces a change when they differ.
fn merge_whip_stalls(
    snapshot: &mut Vec<BlockHealth>,
    block_id: &str,
    stalls: &[(usize, StallSide)],
) {
    if stalls.is_empty() {
        return;
    }
    let text = stalls
        .iter()
        .map(|(slot, side)| format!("WHIP slot {slot}: {side}"))
        .collect::<Vec<_>>()
        .join("; ");
    fail_block(snapshot, block_id, text)
        .causes
        .extend(stalls.iter().map(|(slot, side)| whip_cause(*slot, *side)));
}

/// Mark block `block_id` failed in `snapshot`, adding `text` to its detail,
/// and return its one entry.
fn fail_block<'a>(
    snapshot: &'a mut Vec<BlockHealth>,
    block_id: &str,
    text: String,
) -> &'a mut BlockHealth {
    let index = match snapshot.iter().position(|h| h.block_id == block_id) {
        Some(index) => index,
        None => {
            snapshot.push(BlockHealth {
                block_id: block_id.to_string(),
                status: BlockHealthStatus::Ok,
                detail: None,
                causes: Vec::new(),
            });
            snapshot.len() - 1
        }
    };
    let entry = &mut snapshot[index];
    entry.detail = Some(match entry.detail.take() {
        Some(existing) => format!("{existing}; {text}"),
        None => text,
    });
    entry.status = BlockHealthStatus::Failed;
    entry
}

/// Fail each block of the flow whose WebRTC session is being reconnected.
fn merge_reconnecting(
    snapshot: &mut Vec<BlockHealth>,
    session_watches: &[(String, Arc<SessionWatch>)],
) {
    for (block_id, watch) in session_watches {
        if watch.is_reconnecting() {
            let text = "WebRTC session not connected - reconnecting".to_string();
            fail_block(snapshot, block_id, text)
                .causes
                .push(BlockHealthCause::Reconnecting);
        }
    }
}

/// Fold the stalls of every WHIP Input block of one flow into `snapshot`.
///
/// `whip_blocks` is the flow's own `(block_id, endpoint_id)` pairs: from a block
/// to its endpoint, never the reverse, because block ids repeat across flows.
/// The health task calls this on every poll, with the manager the app gave the
/// flow.
fn merge_whip_slot_stalls(
    snapshot: &mut Vec<BlockHealth>,
    whip_blocks: &[(String, String)],
    sessions: &WhipSessionManager,
) {
    for (block_id, endpoint_id) in whip_blocks {
        merge_whip_stalls(snapshot, block_id, &sessions.slot_stalls(endpoint_id));
    }
}

/// The flow's `(block_id, endpoint_id)` pairs, one per WHIP Input endpoint:
/// from a block to its endpoint, never the reverse, because block ids repeat
/// across flows. The health task builds its list with this, once, at spawn.
fn whip_block_pairs(endpoints: &[crate::blocks::WhipEndpointInfo]) -> Vec<(String, String)> {
    endpoints
        .iter()
        .map(|info| (info.block_id.clone(), info.endpoint_id.clone()))
        .collect()
}

/// A change in one block's health worth announcing.
#[derive(Debug, PartialEq, Eq)]
enum Transition {
    /// The block failed.
    Failed,
    /// The block is still failed, for different reasons. `detail` is not
    /// compared: it may carry a duration that changes on every scan.
    CausesChanged,
    /// The block is healthy again.
    Recovered,
}

/// What a failed block was last announced with.
struct Announced {
    causes: Vec<BlockHealthCause>,
    faults: PerFault<bool>,
}

/// What to announce for `health`, showing `faults`, given what the block was
/// last announced as failed with (`None` if it was not).
///
/// A block with a link that never formed stays failed whatever its pads do, so
/// there a stall coming or going is a change of its own.
fn transition(
    health: &BlockHealth,
    faults: PerFault<bool>,
    announced: Option<&Announced>,
) -> Option<Transition> {
    let failed = health.status.is_failed();
    let Some(announced) = announced else {
        return failed.then_some(Transition::Failed);
    };
    if !failed {
        return Some(Transition::Recovered);
    }
    let was = announced.faults;
    let changed = announced.causes != health.causes
        || was.recording != faults.recording
        || was.link != faults.link
        || ((was.link || faults.link) && was.stall != faults.stall);
    changed.then_some(Transition::CausesChanged)
}

/// What to announce for `health`, recording in `failed`, keyed by block id,
/// what it is now announced with.
fn next_transition(
    health: &BlockHealth,
    faults: PerFault<bool>,
    failed: &mut HashMap<String, Announced>,
) -> Option<Transition> {
    let next = transition(health, faults, failed.get(&health.block_id));
    match next {
        Some(Transition::Failed | Transition::CausesChanged) => {
            failed.insert(
                health.block_id.clone(),
                Announced {
                    causes: health.causes.clone(),
                    faults,
                },
            );
        }
        Some(Transition::Recovered) => {
            failed.remove(&health.block_id);
        }
        None => {}
    }
    next
}

/// One poll of the health task: scan `elements`, confirm failures, fold in
/// the stalls of the flow's WHIP slots, and work out what to announce.
///
/// Returns the new snapshot and the `BlockHealthChanged` events for the
/// blocks whose health changed since the last poll. The task is a thin loop
/// over this, so the whole path is testable without a timer.
#[allow(clippy::too_many_arguments)]
fn poll_block_health(
    elements: &HashMap<String, gst::Element>,
    unformed_links: &[UnformedLink],
    strikes: &mut HashMap<String, PerFault<u32>>,
    failed: &mut HashMap<String, Announced>,
    whip_blocks: &[(String, String)],
    whip_sessions: Option<&WhipSessionManager>,
    session_watches: &[(String, Arc<SessionWatch>)],
    flow_id: strom_types::FlowId,
    flow_name: &str,
) -> (Vec<BlockHealth>, Vec<strom_types::StromEvent>) {
    let mut faults = scan_block_faults(elements, unformed_links);

    // Drop unconfirmed faults before anything observes them.
    confirm_faults(&mut faults, strikes);
    let mut snapshot = health_of(&faults);

    // A stalled WHIP slot is already judged over time by
    // `SessionActivity::idle`, so it skips the strike count.
    if let Some(sessions) = whip_sessions {
        merge_whip_slot_stalls(&mut snapshot, whip_blocks, sessions);
    }
    // The reconnect supervisor has already judged the session lost, so this
    // skips the strike count too.
    merge_reconnecting(&mut snapshot, session_watches);

    // Blocks whose elements have gone away drop out of the scan entirely;
    // forget them rather than leaving a stale entry that no later iteration
    // can clear.
    failed.retain(|block_id, _| snapshot.iter().any(|h| &h.block_id == block_id));
    strikes.retain(|block_id, _| snapshot.iter().any(|h| &h.block_id == block_id));

    let mut announcements = Vec::new();
    for health in &snapshot {
        let faults = faults
            .get(&health.block_id)
            .map_or_else(Default::default, |f| PerFault {
                recording: f.recording.is_some(),
                link: f.link.is_some(),
                stall: f.stall.is_some(),
            });
        match next_transition(health, faults, failed) {
            Some(Transition::Failed) => {
                tracing::error!(
                    "Block '{}' in flow '{}' has stopped: {}. The pipeline still reports Playing",
                    health.block_id,
                    flow_name,
                    health.detail.as_deref().unwrap_or("no detail")
                );
                announcements.push(strom_types::StromEvent::BlockHealthChanged {
                    flow_id,
                    block_id: health.block_id.clone(),
                    status: health.status,
                    detail: health.detail.clone(),
                    causes: health.causes.clone(),
                });
            }
            Some(Transition::CausesChanged) => {
                tracing::error!(
                    "Block '{}' in flow '{}' is still stopped: {}",
                    health.block_id,
                    flow_name,
                    health.detail.as_deref().unwrap_or("no detail")
                );
                announcements.push(strom_types::StromEvent::BlockHealthChanged {
                    flow_id,
                    block_id: health.block_id.clone(),
                    status: health.status,
                    detail: health.detail.clone(),
                    causes: health.causes.clone(),
                });
            }
            Some(Transition::Recovered) => {
                tracing::info!(
                    "Block '{}' in flow '{}' resumed passing data",
                    health.block_id,
                    flow_name
                );
                announcements.push(strom_types::StromEvent::BlockHealthChanged {
                    flow_id,
                    block_id: health.block_id.clone(),
                    status: health.status,
                    detail: None,
                    causes: Vec::new(),
                });
            }
            None => {}
        }
    }

    (snapshot, announcements)
}

/// How often the running pipeline is scanned for stalled pad tasks.
const HEALTH_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Consecutive scans a block must look stalled before it is reported.
///
/// Pad tasks are briefly paused for legitimate reasons - a flushing seek, a
/// dynamic bin being linked in - so a single sample is not enough to call a
/// block failed. Costs one extra poll interval of detection latency.
const CONFIRMATIONS_BEFORE_FAILED: u32 = 2;

/// The scan's timer. A tick that comes late, because the runtime was stalled,
/// delays the ones after it instead of firing them back to back, so two scans
/// that confirm a failure are always an interval apart.
fn health_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(HEALTH_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// Keep a fault only once [`CONFIRMATIONS_BEFORE_FAILED`] scans in a row have
/// shown it, counted per block and per fault in `strikes`.
fn confirm_faults(
    faults: &mut BTreeMap<String, Faults>,
    strikes: &mut HashMap<String, PerFault<u32>>,
) {
    let confirm = |found: &mut Option<String>, count: &mut u32| {
        *count = if found.is_some() { *count + 1 } else { 0 };
        if *count < CONFIRMATIONS_BEFORE_FAILED {
            *found = None;
        }
    };
    for (block_id, faults) in faults {
        let counts = strikes.entry(block_id.clone()).or_default();
        confirm(&mut faults.recording, &mut counts.recording);
        confirm(&mut faults.link, &mut counts.link);
        confirm(&mut faults.stall, &mut counts.stall);
    }
}

impl super::PipelineManager {
    /// Current per-block health. Empty until the health task has run once.
    pub fn get_block_health(&self) -> Vec<BlockHealth> {
        self.block_health.read().unwrap().clone()
    }

    /// Start the periodic scan for stalled pad tasks.
    pub(super) fn start_block_health_task(&mut self) {
        self.stop_block_health_task();

        // WeakRef, not a clone: a task holding strong element references would
        // keep the pipeline alive past drop.
        let weak_elements: Vec<(String, gst::glib::WeakRef<gst::Element>)> = self
            .elements
            .iter()
            .map(|(id, element)| (id.clone(), element.downgrade()))
            .collect();

        // The flow's own (block, endpoint) pairs: from a block to its endpoint,
        // never the reverse, because block ids repeat across flows.
        let whip_blocks = whip_block_pairs(&self.whip_endpoints);
        let whip_sessions = self.whip_session_manager.clone();
        let session_watches = self.session_watches.clone();

        let unformed_links = self.unformed_links.clone();
        let cached_state = self.cached_state.clone();
        let block_health = self.block_health.clone();
        let events = self.events.clone();
        let flow_id = self.flow_id;
        let flow_name = self.flow_name.clone();

        let task = tokio::spawn(async move {
            let mut interval = health_interval();
            // Blocks announced as failed, with what they were announced with.
            let mut failed: HashMap<String, Announced> = HashMap::new();
            let mut strikes = HashMap::new();

            loop {
                interval.tick().await;

                // Only meaningful while playing - a paused task is expected in
                // every other state, including during startup and shutdown.
                if *cached_state.read().unwrap() != strom_types::PipelineState::Playing {
                    failed.clear();
                    strikes.clear();
                    block_health.write().unwrap().clear();
                    continue;
                }

                let elements: HashMap<String, gst::Element> = weak_elements
                    .iter()
                    .filter_map(|(id, weak)| weak.upgrade().map(|el| (id.clone(), el)))
                    .collect();
                if elements.is_empty() {
                    continue;
                }

                let (snapshot, announcements) = poll_block_health(
                    &elements,
                    &unformed_links.unformed(),
                    &mut strikes,
                    &mut failed,
                    &whip_blocks,
                    whip_sessions.as_deref(),
                    &session_watches,
                    flow_id,
                    &flow_name,
                );
                for event in announcements {
                    events.broadcast(event);
                }
                *block_health.write().unwrap() = snapshot;
            }
        });

        self.block_health_task = Some(task);
    }

    /// Stop the periodic health scan and drop the last snapshot.
    pub(super) fn stop_block_health_task(&mut self) {
        if let Some(task) = self.block_health_task.take() {
            task.abort();
        }
        self.block_health.write().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::BlockRegistry;
    use crate::events::EventBroadcaster;
    use crate::gst::pipeline::PipelineManager;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use strom_types::{Element, Flow, Link, PropertyValue};

    /// `videoconvert:src` and `audioconvert:sink` have no format in common, so
    /// a link between them is refused, now and on every retry.
    fn unlinkable_pair() -> (HashMap<String, gst::Element>, Link) {
        gst::init().unwrap();
        let elements: HashMap<String, gst::Element> = [
            ("vconv", "videoconvert"),
            ("aconv", "audioconvert"),
            ("holder", "fakesink"),
        ]
        .into_iter()
        .map(|(id, factory)| {
            (
                id.to_string(),
                gst::ElementFactory::make(factory)
                    .name(id)
                    .build()
                    .expect("element should build"),
            )
        })
        .collect();
        let link = Link {
            from: "vconv:src".to_string(),
            to: "aconv:sink".to_string(),
        };
        (elements, link)
    }

    fn scan_block_health(
        elements: &HashMap<String, gst::Element>,
        unformed_links: &[UnformedLink],
    ) -> Vec<BlockHealth> {
        health_of(&scan_block_faults(elements, unformed_links))
    }

    fn failure_detail(health: &[BlockHealth], block_id: &str) -> Option<String> {
        health
            .iter()
            .find(|h| h.block_id == block_id && h.status == BlockHealthStatus::Failed)
            .and_then(|h| h.detail.clone())
    }

    fn link(from: &str, to: &str) -> Link {
        Link {
            from: from.to_string(),
            to: to.to_string(),
        }
    }

    #[test]
    fn an_unformed_link_fails_the_block_owning_its_source() {
        let (elements, link) = unlinkable_pair();

        assert!(
            scan_block_health(&elements, &[])
                .iter()
                .all(|h| h.status == BlockHealthStatus::Ok),
            "nothing is stalled, so the pad-task scan must find nothing"
        );

        let detail = failure_detail(&scan_block_health(&elements, &[link.into()]), "vconv")
            .expect("the unformed link must fail the block owning its source");
        assert!(
            detail.contains("vconv:src -> aconv:sink"),
            "the detail must name the link: {}",
            detail
        );
    }

    #[test]
    fn the_first_unformed_link_names_the_block() {
        gst::init().unwrap();
        let elements: HashMap<String, gst::Element> = ["mix:dist", "mix:mv"]
            .into_iter()
            .map(|id| {
                (
                    id.to_string(),
                    gst::ElementFactory::make("identity")
                        .build()
                        .expect("identity should build"),
                )
            })
            .collect();
        let unformed = [
            link("mix:dist:src", "out:sink").into(),
            link("mix:mv:src", "mv_out:sink").into(),
        ];

        let detail = failure_detail(&scan_block_health(&elements, &unformed), "mix")
            .expect("the block must be reported");
        assert!(
            detail.contains("mix:dist:src -> out:sink"),
            "the first unformed link must name the block: {}",
            detail
        );
        assert!(
            !detail.contains("mix:mv:src"),
            "only one link is named: {}",
            detail
        );
    }

    /// Reporting a pad that has not appeared yet would mark every `decodebin`
    /// failed for as long as it takes to typefind.
    #[test]
    fn only_a_source_pad_that_exists_or_can_be_requested_is_final() {
        gst::init().unwrap();
        let make = |factory: &str| gst::ElementFactory::make(factory).build().unwrap();

        assert!(PipelineManager::source_pad_is_available(
            &make("videoconvert"),
            "src"
        ));
        assert!(
            PipelineManager::source_pad_is_available(&make("tee"), "src_1"),
            "a request pad that was refused is released again, and nothing retries it"
        );
        assert!(
            !PipelineManager::source_pad_is_available(&make("decodebin"), "src_0"),
            "decodebin's src pads appear once it has typefound"
        );
        assert!(
            !PipelineManager::source_pad_is_available(&make("videoconvert"), "sink"),
            "a sink pad is not a source pad"
        );
    }

    /// A link asking for `src` is tried against every `src_N` a demuxer adds.
    #[test]
    fn one_linked_pad_forms_the_link() {
        let links = UnformedLinks::default();
        let declared = link("demux:src", "vconv:sink");

        links.record(&declared, "src_0", false);
        assert_eq!(links.unformed().len(), 1);

        links.record(&declared, "src_1", true);
        assert!(
            links.unformed().is_empty(),
            "the video stream linked, so the audio stream's refusal is not a failure"
        );
    }

    /// A publisher that reconnects re-adds the same pad; its latest attempt counts.
    #[test]
    fn a_pad_refused_after_it_once_linked_is_unformed() {
        let links = UnformedLinks::default();
        let declared = link("whip:src_0", "vconv:sink");

        links.record(&declared, "src_0", true);
        links.record(&declared, "src_0", false);
        assert_eq!(links.unformed().len(), 1);
    }

    #[test]
    fn a_failed_block_is_announced_again_when_its_causes_change() {
        // The scan compares causes, not what they say, so a placeholder will do.
        let cause = || BlockHealthCause::Unknown;
        let health = |status, detail: &str, causes| BlockHealth {
            block_id: "whip".to_string(),
            status,
            detail: Some(detail.to_string()),
            causes,
        };
        let one_seat = vec![cause()];
        let failed_one = health(
            BlockHealthStatus::Failed,
            "slot 0 for 2.0 s",
            one_seat.clone(),
        );

        let next = |health: &BlockHealth, announced: Option<&Vec<BlockHealthCause>>| {
            let announced = announced.map(|causes| Announced {
                causes: causes.clone(),
                faults: PerFault::default(),
            });
            transition(health, PerFault::default(), announced.as_ref())
        };

        assert_eq!(next(&failed_one, None), Some(Transition::Failed));
        assert_eq!(
            next(
                &health(
                    BlockHealthStatus::Failed,
                    "slot 0 for 4.0 s",
                    one_seat.clone()
                ),
                Some(&one_seat)
            ),
            None,
            "the same causes with a newer duration in the detail are not news"
        );
        assert_eq!(
            next(
                &health(
                    BlockHealthStatus::Failed,
                    "slots 0 and 1",
                    vec![cause(), cause()]
                ),
                Some(&one_seat)
            ),
            Some(Transition::CausesChanged),
            "a second seat losing its audio has to reach a client"
        );
        assert_eq!(
            next(
                &BlockHealth {
                    block_id: "whip".to_string(),
                    status: BlockHealthStatus::Ok,
                    detail: None,
                    causes: Vec::new(),
                },
                Some(&one_seat)
            ),
            Some(Transition::Recovered)
        );
    }

    // ----- Failed recording inputs -----

    /// One poll of the health task over `elements`.
    fn poll_guards(
        elements: &HashMap<String, gst::Element>,
        strikes: &mut HashMap<String, PerFault<u32>>,
        failed: &mut HashMap<String, Announced>,
    ) -> (Vec<BlockHealth>, Vec<strom_types::StromEvent>) {
        poll_block_health(
            elements,
            &[],
            strikes,
            failed,
            &[],
            None,
            &[],
            strom_types::FlowId::nil(),
            "guards",
        )
    }

    /// TAMS Output, Live Recorder and Recorder inputs are all made by
    /// `branch_guard_input`; a latched one fails its block, and stays so.
    #[test]
    fn a_latched_recording_guard_fails_its_block() {
        use crate::blocks::builtin::branch_guard::{branch_guard_input, latch_input};
        gst::init().unwrap();
        let elements: HashMap<String, gst::Element> = [
            "tams:video_in",
            "live:video_input_0",
            "live:audio_input_0",
            "idle:video_input_0",
        ]
        .into_iter()
        .map(|id| {
            (
                id.to_string(),
                branch_guard_input(id).expect("guard builds"),
            )
        })
        .collect();
        let mut strikes = HashMap::new();
        let mut failed = HashMap::new();

        for _ in 0..CONFIRMATIONS_BEFORE_FAILED {
            let (snapshot, events) = poll_guards(&elements, &mut strikes, &mut failed);
            assert!(
                snapshot.iter().all(|h| h.status == BlockHealthStatus::Ok),
                "an open guard is not a failure: {snapshot:?}"
            );
            assert!(events.is_empty(), "{events:?}");
        }

        for id in ["tams:video_in", "live:video_input_0", "live:audio_input_0"] {
            assert!(latch_input(&elements[id]));
        }
        let mut announced = Vec::new();
        let mut snapshot = Vec::new();
        // Several polls past the confirmation: the entry stays failed and is
        // announced once per block.
        for _ in 0..CONFIRMATIONS_BEFORE_FAILED + 3 {
            let (polled, events) = poll_guards(&elements, &mut strikes, &mut failed);
            snapshot = polled;
            announced.extend(events);
        }

        assert_eq!(
            failure_detail(&snapshot, "tams").as_deref(),
            Some("recording input tams:video_in failed - it stays off until the flow restarts")
        );
        assert_eq!(
            failure_detail(&snapshot, "live").as_deref(),
            Some(
                "recording input live:audio_input_0 failed - it stays off until the flow restarts; \
                 recording input live:video_input_0 failed - it stays off until the flow restarts"
            )
        );
        assert_eq!(failure_detail(&snapshot, "idle"), None);

        let mut announced_blocks: Vec<&str> = announced
            .iter()
            .map(|event| match event {
                strom_types::StromEvent::BlockHealthChanged {
                    block_id,
                    status: BlockHealthStatus::Failed,
                    ..
                } => block_id.as_str(),
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        announced_blocks.sort_unstable();
        assert_eq!(announced_blocks, ["live", "tams"]);
    }

    /// The mixers' guards report a `PipelineWarning`; latching one does not
    /// fail the block.
    #[test]
    fn a_latched_mixer_guard_does_not_fail_its_block() {
        use crate::blocks::builtin::branch_guard::{
            branch_guard_input_reporting, branch_guard_mixer_output_flushing,
            branch_guard_multiviewer, latch_input,
        };
        gst::init().unwrap();
        let elements: HashMap<String, gst::Element> = [
            (
                "vm:video_in_guard",
                branch_guard_input_reporting("vm:video_in_guard"),
            ),
            (
                "am:out_guard",
                branch_guard_mixer_output_flushing("am:out_guard"),
            ),
            ("mv:mv_guard", branch_guard_multiviewer("mv:mv_guard")),
        ]
        .into_iter()
        .map(|(id, guard)| (id.to_string(), guard.expect("guard builds")))
        .collect();
        for guard in elements.values() {
            assert!(latch_input(guard));
        }
        let mut strikes = HashMap::new();
        let mut failed = HashMap::new();
        for _ in 0..CONFIRMATIONS_BEFORE_FAILED {
            let (snapshot, events) = poll_guards(&elements, &mut strikes, &mut failed);
            assert!(
                snapshot.iter().all(|h| h.status == BlockHealthStatus::Ok),
                "{snapshot:?}"
            );
            assert!(events.is_empty(), "{events:?}");
        }
    }

    // ----- Reconnecting sessions -----

    #[test]
    fn a_reconnecting_session_fails_its_block_until_it_connects() {
        let watch = SessionWatch::new();
        let watches = [("whep".to_string(), Arc::clone(&watch))];
        let mut strikes = HashMap::new();
        let mut failed = HashMap::new();
        let mut poll = || {
            poll_block_health(
                &HashMap::new(),
                &[],
                &mut strikes,
                &mut failed,
                &[],
                None,
                &watches,
                strom_types::FlowId::nil(),
                "test flow",
            )
        };
        assert!(poll().1.is_empty());

        watch.set_reconnecting(true);
        let (snapshot, announced) = poll();
        assert_eq!(snapshot[0].causes, vec![BlockHealthCause::Reconnecting]);
        assert!(
            matches!(
                announced.as_slice(),
                [strom_types::StromEvent::BlockHealthChanged {
                    status: BlockHealthStatus::Failed,
                    ..
                }]
            ),
            "{announced:?}"
        );
        assert!(poll().1.is_empty(), "announced once");

        watch.set_reconnecting(false);
        // The block has no elements here, so its entry goes away with the
        // cause; the flow test covers the `ok` announcement.
        assert!(poll().0.is_empty());
    }

    // ----- WHIP slot stalls -----

    use crate::whip_session_manager::{
        ActivityStamp, SessionActivity, SlotOutput, VIDEO_REPAIR_WINDOW,
    };

    /// How long a fixture session has been running: well past the decode grace.
    const RUNNING_FOR: Duration = Duration::from_secs(60);
    /// Longer than the stall threshold, shorter than the run.
    const QUIET: Duration = Duration::from_secs(10);

    fn stamp(last: Duration) -> ActivityStamp {
        ActivityStamp::backdated(RUNNING_FOR, last)
    }

    /// A session that carries audio, and video when `video_in` is given:
    /// `audio_in`, `audio_out`, `video_in` and `video_out` are how long ago each
    /// last stamped.
    fn session(
        audio_in: Duration,
        audio_out: Duration,
        video: Option<(Duration, Duration)>,
    ) -> SessionActivity {
        let (video_in, video_out) = match video {
            Some((video_in, video_out)) => (stamp(video_in), stamp(video_out)),
            None => (
                ActivityStamp::new(Instant::now()),
                ActivityStamp::new(Instant::now()),
            ),
        };
        let any_in = video.map_or(audio_in, |(video_in, _)| video_in.min(audio_in));
        SessionActivity::from_media_stamps(
            stamp(any_in),
            stamp(audio_in),
            video_in,
            Arc::new(SlotOutput {
                audio: Arc::new(stamp(audio_out)),
                video: Arc::new(video_out),
            }),
        )
    }

    fn stalls(sessions: &[(usize, &SessionActivity)]) -> Vec<(usize, StallSide)> {
        sessions
            .iter()
            .filter_map(|(slot, activity)| Some((*slot, activity.reported_stall()?)))
            .collect()
    }

    fn whip(slot: u32, medium: WhipStallMedium, fault: WhipStallFault) -> BlockHealthCause {
        BlockHealthCause::WhipMedium {
            slot,
            medium,
            fault,
        }
    }

    /// One poll of a WHIP Input block that the pad scan found healthy: the
    /// slots' stalls merged in, then the edge logic the health task runs.
    fn poll(
        announced: &mut HashMap<String, Announced>,
        sessions: &[(usize, &SessionActivity)],
    ) -> (BlockHealth, Option<Transition>) {
        let mut snapshot = vec![BlockHealth {
            block_id: "whip".to_string(),
            status: BlockHealthStatus::Ok,
            detail: None,
            causes: Vec::new(),
        }];
        merge_whip_stalls(&mut snapshot, "whip", &stalls(sessions));
        assert_eq!(snapshot.len(), 1, "one block gives one entry");
        let health = snapshot.remove(0);
        let next = next_transition(&health, PerFault::default(), announced);
        (health, next)
    }

    #[test]
    fn a_stalled_medium_is_reported_once_and_reported_recovered_once() {
        let mut announced = HashMap::new();
        let healthy = session(Duration::ZERO, Duration::ZERO, None);

        let (health, next) = poll(&mut announced, &[(0, &healthy)]);
        assert_eq!((health.status, next), (BlockHealthStatus::Ok, None));

        // The publisher's audio stops arriving.
        let gone = session(QUIET, QUIET, None);
        let (health, next) = poll(&mut announced, &[(0, &gone)]);
        assert_eq!(next, Some(Transition::Failed));
        assert_eq!(health.status, BlockHealthStatus::Failed);
        assert_eq!(
            health.causes,
            vec![whip(
                0,
                WhipStallMedium::Audio,
                WhipStallFault::PublisherStopped
            )]
        );
        assert!(health.detail.unwrap().contains("WHIP slot 0"));

        // Polling again changes nothing, whatever the stall's age.
        for _ in 0..3 {
            let (_, next) = poll(&mut announced, &[(0, &gone)]);
            assert_eq!(next, None, "a steady stall is not announced again");
        }

        // The medium produces again.
        let (health, next) = poll(&mut announced, &[(0, &healthy)]);
        assert_eq!(next, Some(Transition::Recovered));
        assert_eq!(health.status, BlockHealthStatus::Ok);
        assert!(health.causes.is_empty());
        let (_, next) = poll(&mut announced, &[(0, &healthy)]);
        assert_eq!(next, None);
    }

    /// A microphone that dies while the camera keeps sending. The seat stays
    /// usable to takeover and the watchdog, and health reports the audio.
    #[test]
    fn audio_that_stops_while_video_arrives_is_reported_without_costing_the_seat() {
        let mut announced = HashMap::new();
        let now = Duration::ZERO;
        let lost = session(QUIET, QUIET, Some((now, now)));

        let (idle, _) = lost.idle().expect("past the decode grace");
        assert!(
            idle < QUIET,
            "takeover must not see the seat as idle: {idle:?}"
        );

        let (health, next) = poll(&mut announced, &[(0, &lost)]);
        assert_eq!(next, Some(Transition::Failed));
        assert_eq!(
            health.causes,
            vec![whip(
                0,
                WhipStallMedium::Audio,
                WhipStallFault::PublisherStopped
            )]
        );
        assert!(health.detail.unwrap().contains("while its video does"));

        let back = session(now, now, Some((now, now)));
        let (_, next) = poll(&mut announced, &[(0, &back)]);
        assert_eq!(next, Some(Transition::Recovered));
    }

    #[test]
    fn a_poll_announces_audio_that_stopped_while_video_arrives() {
        gst::init().unwrap();
        let manager = WhipSessionManager::new();
        let now = Duration::ZERO;
        let lost = Arc::new(session(QUIET, QUIET, Some((now, now))));
        manager.register_stalled_session_for_tests("lost-mic", lost, gst::Pipeline::new());

        let (_, announced) = poll_block_health(
            &HashMap::new(),
            &[],
            &mut HashMap::new(),
            &mut HashMap::new(),
            &[("whip".to_string(), "lost-mic".to_string())],
            Some(&manager),
            &[],
            uuid::Uuid::new_v4(),
            "test flow",
        );
        assert!(
            matches!(
                announced.as_slice(),
                [strom_types::StromEvent::BlockHealthChanged { causes, .. }]
                    if *causes == vec![whip(
                        0,
                        WhipStallMedium::Audio,
                        WhipStallFault::PublisherStopped
                    )]
            ),
            "{announced:?}"
        );
    }

    #[test]
    fn audio_behind_video_by_less_than_the_threshold_is_not_reported() {
        let now = Duration::ZERO;
        let late = Duration::from_millis(1500);
        let s = session(late, late, Some((now, now)));
        assert_eq!(s.reported_stall(), None);
    }

    #[test]
    fn a_second_stalled_slot_changes_the_causes_and_one_recovering_does_too() {
        let mut announced = HashMap::new();
        let healthy = session(Duration::ZERO, Duration::ZERO, None);
        // Audio arrives, nothing leaves the slot's chain.
        let blocked = session(Duration::ZERO, QUIET, None);
        let gone = session(QUIET, QUIET, None);

        let (_, next) = poll(&mut announced, &[(0, &blocked), (1, &healthy)]);
        assert_eq!(next, Some(Transition::Failed));

        let (health, next) = poll(&mut announced, &[(0, &blocked), (1, &gone)]);
        assert_eq!(next, Some(Transition::CausesChanged));
        assert_eq!(
            health.causes,
            vec![
                whip(0, WhipStallMedium::Audio, WhipStallFault::FlowStalled),
                whip(1, WhipStallMedium::Audio, WhipStallFault::PublisherStopped),
            ]
        );
        let (_, next) = poll(&mut announced, &[(0, &blocked), (1, &gone)]);
        assert_eq!(next, None);

        let (health, next) = poll(&mut announced, &[(0, &healthy), (1, &gone)]);
        assert_eq!(next, Some(Transition::CausesChanged));
        assert_eq!(health.status, BlockHealthStatus::Failed);
        assert_eq!(health.causes.len(), 1);

        let (_, next) = poll(&mut announced, &[(0, &healthy), (1, &healthy)]);
        assert_eq!(next, Some(Transition::Recovered));
    }

    #[test]
    fn frozen_video_is_reported_as_the_video_after_the_repair_window() {
        let mut announced = HashMap::new();
        let repairing = session(
            Duration::ZERO,
            Duration::ZERO,
            Some((Duration::ZERO, VIDEO_REPAIR_WINDOW / 2)),
        );
        let (_, next) = poll(&mut announced, &[(0, &repairing)]);
        assert_eq!(next, None, "keyframe repair still has its chance");

        let frozen = session(
            Duration::ZERO,
            Duration::ZERO,
            Some((Duration::ZERO, VIDEO_REPAIR_WINDOW + QUIET)),
        );
        let (health, next) = poll(&mut announced, &[(0, &frozen)]);
        assert_eq!(next, Some(Transition::Failed));
        assert_eq!(
            health.causes,
            vec![whip(0, WhipStallMedium::Video, WhipStallFault::FlowStalled)]
        );
    }

    #[test]
    fn nothing_is_reported_for_an_empty_slot_a_video_only_publisher_or_a_stopped_camera() {
        let mut announced = HashMap::new();

        // No session in the slot.
        let manager = crate::whip_session_manager::WhipSessionManager::new();
        assert!(manager.slot_stalls("no-such-endpoint").is_empty());
        let (health, next) = poll(&mut announced, &[]);
        assert_eq!((health.status, next), (BlockHealthStatus::Ok, None));

        // Video only: silence between frames means nothing without audio.
        let video_only = SessionActivity::video_only_from_stamps(
            stamp(QUIET),
            Arc::new(SlotOutput::with_audio(stamp(QUIET))),
        );
        let (_, next) = poll(&mut announced, &[(0, &video_only)]);
        assert_eq!(next, None);

        // The publisher turned its camera off while its audio plays on.
        let camera_off = session(
            Duration::ZERO,
            Duration::ZERO,
            Some((VIDEO_REPAIR_WINDOW + QUIET, VIDEO_REPAIR_WINDOW + QUIET)),
        );
        let (_, next) = poll(&mut announced, &[(0, &camera_off)]);
        assert_eq!(next, None);
    }

    /// The per-poll merge the health task runs, against a real manager: only
    /// the block whose own `(block_id, endpoint_id)` pair names the stalled
    /// endpoint gets the cause. A second block with the same id on another
    /// endpoint (a block id is only unique within a flow) gets nothing.
    #[test]
    fn the_poll_merge_reads_the_manager_by_block_and_endpoint() {
        gst::init().unwrap();
        let manager = WhipSessionManager::new();
        let gone = Arc::new(session(QUIET, QUIET, None));
        manager.register_stalled_session_for_tests("stalled-endpoint", gone, gst::Pipeline::new());

        let entry = |block_id: &str| BlockHealth {
            block_id: block_id.to_string(),
            status: BlockHealthStatus::Ok,
            detail: None,
            causes: Vec::new(),
        };
        let pair = |block: &str, endpoint: &str| (block.to_string(), endpoint.to_string());

        let mut snapshot = vec![entry("whip"), entry("other")];
        merge_whip_slot_stalls(
            &mut snapshot,
            &[pair("whip", "stalled-endpoint"), pair("other", "quiet")],
            &manager,
        );
        let find = |id: &str| snapshot.iter().find(|h| h.block_id == id).unwrap();
        assert_eq!(find("whip").status, BlockHealthStatus::Failed);
        assert_eq!(
            find("whip").causes,
            vec![whip(
                0,
                WhipStallMedium::Audio,
                WhipStallFault::PublisherStopped
            )]
        );
        assert_eq!(find("other").status, BlockHealthStatus::Ok);
        assert!(find("other").causes.is_empty());

        // A flow with no pair for the endpoint reports nothing, whatever the
        // manager holds.
        let mut unrelated = vec![entry("whip")];
        merge_whip_slot_stalls(&mut unrelated, &[pair("whip", "quiet")], &manager);
        assert_eq!(unrelated[0].status, BlockHealthStatus::Ok);
    }

    /// The health task's list comes from `whip_block_pairs`: one pair per
    /// endpoint, block first and endpoint second. An empty result for a flow
    /// with endpoints, or swapped fields, fails this.
    #[test]
    fn whip_block_pairs_maps_each_endpoint_block_first() {
        let info = |block: &str, endpoint: &str, port: u16| crate::blocks::WhipEndpointInfo {
            block_id: block.to_string(),
            endpoint_id: endpoint.to_string(),
            internal_port: port,
            mode: strom_types::block::StreamMode::AudioVideo,
        };
        let endpoints = vec![
            info("block-a", "endpoint-a", 7001),
            info("block-b", "endpoint-b", 7002),
        ];
        assert_eq!(
            whip_block_pairs(&endpoints),
            vec![
                ("block-a".to_string(), "endpoint-a".to_string()),
                ("block-b".to_string(), "endpoint-b".to_string()),
            ]
        );
        assert!(whip_block_pairs(&[]).is_empty());
    }

    /// The whole per-poll path the health task runs, with a real manager
    /// holding a stalled session: the poll announces the block with the
    /// `WhipMedium` cause. With no manager the same poll announces nothing, so
    /// removing the WHIP merge from `poll_block_health` fails the first half.
    #[test]
    fn a_poll_announces_a_stalled_whip_slot_only_when_the_flow_has_a_manager() {
        gst::init().unwrap();
        let manager = WhipSessionManager::new();
        let gone = Arc::new(session(QUIET, QUIET, None));
        manager.register_stalled_session_for_tests("stalled-endpoint", gone, gst::Pipeline::new());
        let whip_blocks = vec![("whip".to_string(), "stalled-endpoint".to_string())];
        let flow_id = uuid::Uuid::new_v4();
        let elements = HashMap::new();

        let mut strikes = HashMap::new();
        let mut failed = HashMap::new();
        let (snapshot, announced) = poll_block_health(
            &elements,
            &[],
            &mut strikes,
            &mut failed,
            &whip_blocks,
            Some(&manager),
            &[],
            flow_id,
            "test flow",
        );
        let stall = whip(0, WhipStallMedium::Audio, WhipStallFault::PublisherStopped);
        let expected = vec![stall];
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].causes, expected);
        assert_eq!(announced.len(), 1);
        match &announced[0] {
            strom_types::StromEvent::BlockHealthChanged {
                flow_id: event_flow,
                block_id,
                status,
                causes,
                ..
            } => {
                assert_eq!(*event_flow, flow_id);
                assert_eq!(block_id, "whip");
                assert_eq!(*status, BlockHealthStatus::Failed);
                assert_eq!(*causes, expected);
            }
            other => panic!("expected BlockHealthChanged, got {other:?}"),
        }

        // Still stalled with the same causes on the next poll: not announced
        // again.
        let (_, again) = poll_block_health(
            &elements,
            &[],
            &mut strikes,
            &mut failed,
            &whip_blocks,
            Some(&manager),
            &[],
            flow_id,
            "test flow",
        );
        assert!(again.is_empty());

        // The same flow without a manager has nothing to read.
        let (snapshot, announced) = poll_block_health(
            &elements,
            &[],
            &mut HashMap::new(),
            &mut HashMap::new(),
            &whip_blocks,
            None,
            &[],
            flow_id,
            "test flow",
        );
        assert!(snapshot.is_empty());
        assert!(announced.is_empty());
    }

    #[test]
    fn a_stalled_slot_joins_a_pad_task_failure_in_the_same_entry() {
        let gone = session(QUIET, QUIET, None);
        let mut snapshot = vec![BlockHealth {
            block_id: "whip".to_string(),
            status: BlockHealthStatus::Failed,
            detail: Some("pad task paused on whip:x:src".to_string()),
            causes: Vec::new(),
        }];
        merge_whip_stalls(&mut snapshot, "whip", &stalls(&[(2, &gone)]));
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].status, BlockHealthStatus::Failed);
        let detail = snapshot[0].detail.as_deref().unwrap();
        assert!(detail.contains("pad task paused") && detail.contains("WHIP slot 2"));
        assert_eq!(snapshot[0].causes.len(), 1);

        // A block the pad scan never saw still gets its entry.
        let mut empty = Vec::new();
        merge_whip_stalls(&mut empty, "other", &stalls(&[(0, &gone)]));
        assert_eq!(empty[0].block_id, "other");
    }

    #[test]
    fn a_block_is_reported_only_after_two_stalled_scans_in_a_row() {
        let mut strikes = HashMap::new();
        let mut scan = |status: BlockHealthStatus| {
            let mut faults = BTreeMap::from([(
                "enc".to_string(),
                Faults {
                    recording: None,
                    link: None,
                    stall: status.is_failed().then(|| "stalled".to_string()),
                },
            )]);
            confirm_faults(&mut faults, &mut strikes);
            health_of(&faults)[0].status
        };
        use BlockHealthStatus::{Failed, Ok};

        assert_eq!(scan(Failed), Ok, "one stalled scan is not enough");
        assert_eq!(scan(Failed), Failed);
        assert_eq!(scan(Ok), Ok);
        assert_eq!(scan(Failed), Ok, "a healthy scan starts the count again");
    }

    #[tokio::test(start_paused = true)]
    async fn scans_stay_an_interval_apart_after_a_stall() {
        let mut interval = health_interval();
        interval.tick().await;
        // Nothing polls the timer for three intervals.
        tokio::time::advance(HEALTH_POLL_INTERVAL * 3).await;
        interval.tick().await;

        let late_scan = tokio::time::Instant::now();
        interval.tick().await;
        assert!(
            late_scan.elapsed() >= HEALTH_POLL_INTERVAL,
            "the scan after a late one came {:?} later",
            late_scan.elapsed()
        );
    }

    #[test]
    fn block_elements_are_attributed_to_their_block() {
        assert_eq!(owning_block("whep:videoenc"), "whep");
        assert_eq!(owning_block("whep:sink:inner"), "whep");
        assert_eq!(owning_block("standalone_element"), "standalone_element");
    }

    fn element(id: &str, element_type: &str, props: &[(&str, PropertyValue)]) -> Element {
        Element {
            id: id.to_string(),
            element_type: element_type.to_string(),
            properties: props
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            pad_properties: HashMap::new(),
            position: (0.0, 0.0),
        }
    }

    /// videotestsrc -> compositor -> capsfilter -> fakesink, as a real flow.
    fn stall_flow() -> Flow {
        let mut flow = Flow::new("block health test");
        flow.elements = vec![
            element(
                "src",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("comp", "compositor", &[]),
            element("filter", "capsfilter", &[]),
            element("sink", "fakesink", &[("sync", PropertyValue::Bool(false))]),
        ];
        flow.links = vec![
            Link {
                from: "src".to_string(),
                to: "comp".to_string(),
            },
            Link {
                from: "comp".to_string(),
                to: "filter".to_string(),
            },
            Link {
                from: "filter".to_string(),
                to: "sink".to_string(),
            },
        ];
        flow
    }

    /// videotestsrc -> tee, with one tee branch queued and left unconnected.
    ///
    /// Mirrors a block output the flow does not wire up - the vision mixer's
    /// `multiview_out` is exactly this - where the queue's loop takes
    /// `not-linked` and parks its task for good.
    fn unwired_output_flow() -> Flow {
        let mut flow = Flow::new("unwired output health test");
        flow.elements = vec![
            element(
                "src",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("split", "tee", &[]),
            element("q_used", "queue", &[]),
            element("sink", "fakesink", &[("sync", PropertyValue::Bool(false))]),
            // Fed by the tee, going nowhere.
            element("q_dangling", "queue", &[]),
        ];
        flow.links = vec![
            Link {
                from: "src".to_string(),
                to: "split".to_string(),
            },
            Link {
                from: "split".to_string(),
                to: "q_used".to_string(),
            },
            Link {
                from: "q_used".to_string(),
                to: "sink".to_string(),
            },
            Link {
                from: "split".to_string(),
                to: "q_dangling".to_string(),
            },
        ];
        flow
    }

    /// A live chain that keeps the pipeline running, plus a declared link between
    /// two elements with no format in common.
    ///
    /// Nothing feeds the unlinkable pair, so no pad task parks and the pad-task
    /// scan has nothing to find - the same blind spot a real flow presents when
    /// a block's `allow-not-linked` output tee absorbs the `not-linked` from
    /// below an unformed link.
    fn unformed_link_flow() -> Flow {
        let mut flow = Flow::new("unformed link health test");
        flow.elements = vec![
            element(
                "src",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("sink", "fakesink", &[("sync", PropertyValue::Bool(false))]),
            element("vconv", "videoconvert", &[]),
            element("aconv", "audioconvert", &[]),
        ];
        flow.links = vec![
            Link {
                from: "src".to_string(),
                to: "sink".to_string(),
            },
            Link {
                from: "vconv:src".to_string(),
                to: "aconv:sink".to_string(),
            },
        ];
        flow
    }

    /// videotestsrc with a fixed buffer count -> fakesink. Runs to EOS.
    fn finite_source_flow() -> Flow {
        let mut flow = Flow::new("eos health test");
        flow.elements = vec![
            element(
                "src",
                "videotestsrc",
                &[("num-buffers", PropertyValue::Int(5))],
            ),
            element("sink", "fakesink", &[("sync", PropertyValue::Bool(false))]),
        ];
        flow.links = vec![Link {
            from: "src".to_string(),
            to: "sink".to_string(),
        }];
        flow
    }

    /// filesrc -> rawaudioparse -> fakesink, reading a short raw audio file.
    ///
    /// rawaudioparse pulls from filesrc, so its pad task runs on its sink pad.
    fn pull_mode_clip_flow(path: &std::path::Path) -> Flow {
        let mut flow = Flow::new("pull mode eos health test");
        flow.elements = vec![
            element(
                "src",
                "filesrc",
                &[(
                    "location",
                    PropertyValue::String(path.to_string_lossy().to_string()),
                )],
            ),
            element("parse", "rawaudioparse", &[]),
            element("sink", "fakesink", &[("sync", PropertyValue::Bool(false))]),
        ];
        flow.links = vec![
            Link {
                from: "src".to_string(),
                to: "parse".to_string(),
            },
            Link {
                from: "parse".to_string(),
                to: "sink".to_string(),
            },
        ];
        flow
    }

    /// Live source -> identity -> fakesink.
    ///
    /// Unfed, the source is an appsrc that never pushes and stands in for an
    /// empty WHIP seat: nothing reaches the identity, not even a segment. Fed,
    /// it is a live videotestsrc.
    fn identity_flow(fed: bool) -> Flow {
        let mut flow = Flow::new("identity health test");
        let src = if fed {
            element(
                "src",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            )
        } else {
            element(
                "src",
                "appsrc",
                &[
                    ("is-live", PropertyValue::Bool(true)),
                    ("format", PropertyValue::String("time".to_string())),
                ],
            )
        };
        flow.elements = vec![
            src,
            element("mid", "identity", &[]),
            element(
                "sink",
                "fakesink",
                &[
                    ("sync", PropertyValue::Bool(false)),
                    ("async", PropertyValue::Bool(false)),
                ],
            ),
        ];
        flow.links = vec![
            Link {
                from: "src".to_string(),
                to: "mid".to_string(),
            },
            Link {
                from: "mid".to_string(),
                to: "sink".to_string(),
            },
        ];
        flow
    }

    /// Give `pad` a task that pauses itself, as `vtenc` parks its output task.
    ///
    /// The pause has to come from inside the task: `gst_pad_pause_task` from
    /// another thread waits on the stream lock.
    fn park_task(pad: &gst::Pad) {
        let weak_pad = pad.downgrade();
        pad.start_task(move || {
            if let Some(pad) = weak_pad.upgrade() {
                let _ = pad.pause_task();
            }
        })
        .expect("task should start");
        assert!(
            wait_for(
                || pad.task_state() == gst::TaskState::Paused,
                Duration::from_secs(5)
            ),
            "task never paused"
        );
    }

    fn wait_for(condition: impl Fn() -> bool, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        condition()
    }

    /// A `queue` whose source pad is left unconnected takes `not-linked` from its
    /// loop and parks the task while the element stays `PLAYING`. Blocks expose
    /// optional outputs built this way, so reporting it would mark most flows
    /// using them permanently failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unwired_output_branch_is_not_reported_as_failed() {
        gst::init().unwrap();

        let mut manager = PipelineManager::new(
            &unwired_output_flow(),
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

        manager.start().expect("pipeline should start");
        assert!(
            wait_for(
                || manager.get_state() == strom_types::PipelineState::Playing,
                Duration::from_secs(10)
            ),
            "pipeline never reached Playing"
        );

        let went_failed = wait_for(
            || {
                manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.status == BlockHealthStatus::Failed)
            },
            HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 3),
        );
        assert!(
            !went_failed,
            "an unwired output branch must not read as failed: {:?}",
            manager.get_block_health()
        );

        manager.stop().expect("pipeline should stop");
    }

    /// `gst_base_src_loop` pauses its pad task on the way out for every reason,
    /// end of stream included, and leaves the element in `PLAYING`. Playing a
    /// finite source to completion must not read as a failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_reaches_eos_is_not_reported_as_failed() {
        gst::init().unwrap();

        let mut manager = PipelineManager::new(
            &finite_source_flow(),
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

        manager.start().expect("pipeline should start");

        // Let the source play out and the scan run several times over the
        // drained pipeline.
        assert!(
            wait_for(
                || manager
                    .elements
                    .get("src")
                    .map(|e| e.static_pad("src").unwrap().pad_flags())
                    .is_some_and(|f| f.contains(gst::PadFlags::EOS)),
                Duration::from_secs(15)
            ),
            "source never reached EOS"
        );
        // Watch across several scans - long enough that a block would clear the
        // confirmation threshold - and assert it never flips to failed.
        let went_failed = wait_for(
            || {
                manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.status == BlockHealthStatus::Failed)
            },
            HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 3),
        );
        assert!(
            !went_failed,
            "a drained finite source must not read as failed: {:?}",
            manager.get_block_health()
        );
        assert!(
            !manager.get_block_health().is_empty(),
            "health scan never produced a snapshot"
        );

        manager.stop().expect("pipeline should stop");
    }

    /// A parser reading a file in pull mode pauses its sink pad task at the end
    /// of the file. The EOS goes out through its source pad, so the paused pad
    /// never carries the EOS flag; what marks it finished is the EOS its last
    /// pull returned. A clip played to the end must not read as a failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_mode_parser_at_end_of_file_is_not_reported_as_failed() {
        gst::init().unwrap();

        let path = std::env::temp_dir().join(format!(
            "strom-health-pull-mode-{}.raw",
            uuid::Uuid::new_v4()
        ));
        // A fifth of a second of rawaudioparse's default S16LE 44.1 kHz stereo.
        std::fs::write(&path, vec![0u8; 44_100 * 4 / 5]).unwrap();

        let mut manager = PipelineManager::new(
            &pull_mode_clip_flow(&path),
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

        manager.start().expect("pipeline should start");
        assert!(
            wait_for(
                || manager.elements["sink"]
                    .static_pad("sink")
                    .unwrap()
                    .pad_flags()
                    .contains(gst::PadFlags::EOS),
                Duration::from_secs(15)
            ),
            "clip never reached EOS"
        );
        // The premise: the paused task sits on a pad with no EOS flag.
        let parse_sink = manager.elements["parse"].static_pad("sink").unwrap();
        assert!(
            wait_for(
                || parse_sink.task_state() == gst::TaskState::Paused,
                Duration::from_secs(5)
            ),
            "rawaudioparse did not run its sink pad task in pull mode"
        );
        assert!(!parse_sink.pad_flags().contains(gst::PadFlags::EOS));

        let went_failed = wait_for(
            || {
                manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.status == BlockHealthStatus::Failed)
            },
            HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 3),
        );
        let health = manager.get_block_health();
        manager.stop().expect("pipeline should stop");
        let _ = std::fs::remove_file(&path);
        assert!(
            !went_failed,
            "a clip played to the end must not read as failed: {:?}",
            health
        );
        assert!(!health.is_empty(), "health scan never produced a snapshot");
    }

    /// `vtenc` parks its output task as soon as it reaches `PLAYING` and only
    /// starts it on the first frame, so a Video Encoder on an empty seat sits
    /// paused with nothing wrong. No element available on Linux CI parks a task
    /// before data, so this parks one on an unfed `identity`, producing the
    /// same pad state: task paused, last push `Ok`, no segment on the input.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_element_that_was_never_fed_is_not_reported_as_failed() {
        gst::init().unwrap();

        let mut manager = PipelineManager::new(
            &identity_flow(false),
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

        manager.start().expect("pipeline should start");
        assert!(
            wait_for(
                || manager.get_state() == strom_types::PipelineState::Playing,
                Duration::from_secs(10)
            ),
            "pipeline never reached Playing"
        );

        let mid_src = manager.elements["mid"].static_pad("src").unwrap();
        park_task(&mid_src);

        let went_failed = wait_for(
            || {
                manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.status == BlockHealthStatus::Failed)
            },
            HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 3),
        );
        assert!(
            !went_failed,
            "an element that never received data must not read as failed: {:?}",
            manager.get_block_health()
        );
        assert!(
            !manager.get_block_health().is_empty(),
            "health scan never produced a snapshot"
        );

        mid_src.stop_task().expect("task should stop");
        manager.stop().expect("pipeline should stop");
    }

    /// The same parked task on an element that has received data is still
    /// reported, even though its last push succeeded. The scan reads only pad
    /// state, so the identity passing buffers on the upstream thread does not
    /// matter here.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_parked_task_on_an_element_that_was_fed_is_reported() {
        gst::init().unwrap();

        let mut manager = PipelineManager::new(
            &identity_flow(true),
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

        manager.start().expect("pipeline should start");
        let mid = manager.elements["mid"].clone();
        assert!(
            wait_for(
                || mid
                    .static_pad("sink")
                    .unwrap()
                    .sticky_event::<gst::event::Segment>(0)
                    .is_some(),
                Duration::from_secs(10)
            ),
            "identity never received data"
        );

        let mid_src = mid.static_pad("src").unwrap();
        park_task(&mid_src);
        assert!(mid_src.last_flow_result().is_ok());

        assert!(
            wait_for(
                || manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.block_id == "mid" && h.status == BlockHealthStatus::Failed),
                Duration::from_secs(15)
            ),
            "a parked task on a fed element was not reported: {:?}",
            manager.get_block_health()
        );

        mid_src.stop_task().expect("task should stop");
        manager.stop().expect("pipeline should stop");
    }

    /// The case from the field: a Video Encoder block on a seat with no guest.
    /// On macOS it selects `vtenc`, whose output task is paused until the first
    /// frame arrives.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_video_encoder_is_not_reported_as_failed() {
        gst::init().unwrap();

        crate::gpu::detect_gpu_capabilities();

        let mut flow = identity_flow(false);
        flow.elements.retain(|e| e.id != "mid");
        flow.blocks.push(strom_types::BlockInstance {
            id: "venc".to_string(),
            block_definition_id: "builtin.videoenc".to_string(),
            name: None,
            properties: HashMap::from([(
                "codec".to_string(),
                PropertyValue::String("h264".to_string()),
            )]),
            position: strom_types::block::Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        });
        flow.links = vec![
            Link {
                from: "src".to_string(),
                to: "venc:video_in".to_string(),
            },
            Link {
                from: "venc:encoded_out".to_string(),
                to: "sink".to_string(),
            },
        ];

        let mut manager = PipelineManager::new(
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

        manager.start().expect("pipeline should start");
        assert!(
            wait_for(
                || manager.get_state() == strom_types::PipelineState::Playing,
                Duration::from_secs(10)
            ),
            "pipeline never reached Playing"
        );

        // The premise: the idle encoder really does sit with a paused task.
        let encoder = manager.elements.get("venc:encoder").unwrap().clone();
        assert!(
            wait_for(
                || encoder.static_pad("src").unwrap().task_state() == gst::TaskState::Paused,
                Duration::from_secs(5)
            ),
            "expected {} to park its output task before data",
            encoder.factory().unwrap().name()
        );

        let went_failed = wait_for(
            || {
                manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.status == BlockHealthStatus::Failed)
            },
            HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 3),
        );
        assert!(
            !went_failed,
            "an idle Video Encoder must not read as failed: {:?}",
            manager.get_block_health()
        );

        manager.stop().expect("pipeline should stop");
    }

    /// A link that construction could not make and nothing retried. The branch
    /// below it carries no data, and with no pad task to pause there is nothing
    /// for the stalled-pad scan to find.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_that_never_formed_is_reported_on_a_playing_pipeline() {
        gst::init().unwrap();

        let mut manager = PipelineManager::new(
            &unformed_link_flow(),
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

        manager.start().expect("pipeline should start");
        assert!(
            wait_for(
                || manager.get_state() == strom_types::PipelineState::Playing,
                Duration::from_secs(10)
            ),
            "pipeline never reached Playing"
        );

        assert!(
            wait_for(
                || failure_detail(&manager.get_block_health(), "vconv").is_some(),
                HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 4),
            ),
            "the unformed link was not reported: {:?}",
            manager.get_block_health()
        );

        let health = manager.get_block_health();
        let detail = failure_detail(&health, "vconv").unwrap();
        assert!(
            detail.contains("vconv:src -> aconv:sink"),
            "the detail must name the link: {}",
            detail
        );
        // Nothing is stalled: the pad-task scan contributes no failure here, so
        // removing the unformed-link check leaves this flow reading healthy.
        assert!(
            health
                .iter()
                .filter(|h| h.status == BlockHealthStatus::Failed)
                .all(|h| h.block_id == "vconv"),
            "only the block owning the unformed link should fail: {:?}",
            health
        );
        assert_eq!(manager.get_state(), strom_types::PipelineState::Playing);

        manager.stop().expect("pipeline should stop");
    }

    /// A link declared twice forms once; the refused repeat is not a failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_declared_twice_is_healthy_when_it_formed() {
        let mut flow = fan_out_flow("aconv:sink");
        flow.links = vec![
            link("src", "vconv"),
            link("vconv:src", "vsink:sink"),
            link("vconv:src", "vsink:sink"),
            link("aconv", "asink"),
        ];
        let health = health_after_playing(&flow, |manager| {
            let sink = manager.elements.get("vsink").unwrap();
            assert!(sink.static_pad("sink").unwrap().is_linked());
        });
        assert_eq!(failed_blocks(&health), Vec::<&str>::new(), "{:?}", health);
    }

    /// The same connection with and without its pad names.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_spelled_two_ways_is_healthy_when_it_formed() {
        for spellings in [
            [("vconv", "vsink"), ("vconv:src", "vsink:sink")],
            [("vconv:src", "vsink:sink"), ("vconv", "vsink")],
        ] {
            let mut flow = fan_out_flow("aconv:sink");
            flow.links = vec![link("src", "vconv"), link("aconv", "asink")];
            flow.links
                .extend(spellings.iter().map(|(from, to)| link(from, to)));
            let health = health_after_playing(&flow, |_| {});
            assert_eq!(failed_blocks(&health), Vec::<&str>::new(), "{:?}", health);
        }
    }

    /// `decodebin` behind a live source, with `links` from it.
    fn dec_flow(links: &[(&str, &str)]) -> Flow {
        let mut flow = Flow::new("late pad spelling health test");
        flow.elements = vec![
            element(
                "src",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("dec", "decodebin", &[]),
            element(
                "vsink",
                "fakesink",
                &[
                    ("sync", PropertyValue::Bool(false)),
                    ("async", PropertyValue::Bool(false)),
                ],
            ),
        ];
        flow.links = vec![link("src", "dec")];
        flow.links
            .extend(links.iter().map(|(from, to)| link(from, to)));
        flow
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_pad_link_spelled_two_ways_is_healthy_when_it_formed() {
        // Whichever spelling comes second is the one refused.
        for spellings in [["dec:src", "dec:src_0"], ["dec:src_0", "dec:src"]] {
            let flow = dec_flow(&spellings.map(|from| (from, "vsink:sink")));
            let health = health_after_playing(&flow, |manager| {
                let sink = manager.elements.get("vsink").unwrap();
                assert!(sink.static_pad("sink").unwrap().is_linked());
            });
            assert_eq!(failed_blocks(&health), Vec::<&str>::new(), "{:?}", health);
        }
    }

    /// A link declared twice must not leave a refusal behind to be reported
    /// once the stream it did carry is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_declared_twice_is_not_reported_after_its_stream_leaves() {
        let flow = dec_flow(&[("dec:src", "vsink:sink"); 2]);
        health_after_playing(&flow, |manager| {
            let sink = manager.elements["vsink"].static_pad("sink").unwrap();
            let source = sink.peer().expect("the late pad should be linked");
            source.unlink(&sink).unwrap();
            std::thread::sleep(HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 1));
            let health = manager.get_block_health();
            assert_eq!(failed_blocks(&health), Vec::<&str>::new(), "{:?}", health);
        });
    }

    /// Each copy of a link that names no one sink pad gets a request pad.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_link_that_gets_its_own_request_pad_is_kept() {
        for to in ["mix", "mix:sink_%u"] {
            let mut flow = fan_out_flow("aconv:sink");
            flow.elements = vec![
                element(
                    "src",
                    "audiotestsrc",
                    &[("is-live", PropertyValue::Bool(true))],
                ),
                element("mix", "audiomixer", &[]),
            ];
            flow.links = vec![link("src:src", to), link("src:src", to)];
            health_after_playing(&flow, |manager| {
                let pads = manager.elements["mix"].sink_pads();
                assert_eq!(pads.iter().filter(|p| p.is_linked()).count(), 2, "{to}");
            });
        }
    }

    /// The tee construction puts on a late pad is not a name the operator knows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_late_pad_fan_out_does_not_name_the_tee() {
        // The audio consumer leaves the tee unable to take decoded video.
        let mut flow = dec_flow(&[("dec:src", "vsink:sink"), ("dec:src", "aconv:sink")]);
        flow.elements.extend([
            element("aconv", "audioconvert", &[]),
            element(
                "asink",
                "fakesink",
                &[
                    ("sync", PropertyValue::Bool(false)),
                    ("async", PropertyValue::Bool(false)),
                ],
            ),
        ]);
        flow.links.push(link("aconv", "asink"));
        let health = health_after_playing(&flow, |_| {});
        let detail = failure_detail(&health, "dec").expect("dec must be reported");
        assert!(detail.contains("dec:src"), "{detail}");
        assert!(!detail.contains("auto_tee"), "{detail}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_tee_outputs_into_one_sink_are_one_connection() {
        let mut flow = fan_out_flow("aconv:sink");
        flow.elements.retain(|e| e.id != "vconv");
        flow.elements.push(element(
            "split",
            "tee",
            &[("allow-not-linked", PropertyValue::Bool(true))],
        ));
        flow.links = vec![
            link("src", "split"),
            link("split:src_%u", "vsink:sink"),
            link("split:src_1", "vsink:sink"),
            link("aconv", "asink"),
        ];
        let health = health_after_playing(&flow, |manager| {
            let sink = manager.elements.get("vsink").unwrap();
            assert!(sink.static_pad("sink").unwrap().is_linked());
        });
        assert_eq!(failed_blocks(&health), Vec::<&str>::new(), "{:?}", health);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_declared_twice_is_reported_when_neither_formed() {
        let mut flow = fan_out_flow("aconv:sink");
        flow.elements.retain(|e| e.id != "vsink");
        flow.links = vec![
            link("src", "vconv"),
            link("vconv:src", "aconv:sink"),
            link("vconv:src", "aconv:sink"),
            link("aconv", "asink"),
        ];
        let health = health_after_playing(&flow, |_| {});
        assert_eq!(failed_blocks(&health), ["vconv"], "{:?}", health);
    }

    /// Block outputs on a tee are declared as `src_%u`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_link_from_a_tee_template_is_reported() {
        let mut flow = fan_out_flow("aconv:sink");
        flow.elements.retain(|e| e.id != "vsink" && e.id != "vconv");
        flow.elements.push(element(
            "split",
            "tee",
            &[("allow-not-linked", PropertyValue::Bool(true))],
        ));
        flow.links = vec![
            link("src", "split"),
            link("split:src_%u", "aconv:sink"),
            link("aconv", "asink"),
        ];
        let health = health_after_playing(&flow, |_| {});
        assert_eq!(failed_blocks(&health), ["split"], "{:?}", health);
    }

    #[test]
    fn only_a_request_template_can_be_named_as_a_source_pad() {
        gst::init().unwrap();
        let make = |factory: &str| gst::ElementFactory::make(factory).build().unwrap();
        assert!(PipelineManager::source_pad_is_available(
            &make("tee"),
            "src_%u"
        ));
        // decodebin adds its `src_%u` pads by itself, later.
        assert!(!PipelineManager::source_pad_is_available(
            &make("decodebin"),
            "src_%u"
        ));
    }

    /// A block with a dead link stays failed, so a stall on another of its
    /// branches has to be announced as a change.
    #[test]
    fn a_stall_behind_a_dead_link_is_announced() {
        gst::init().unwrap();
        let block = gst::Bin::with_name("vconv:other");
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .unwrap();
        let pad = gst::Pad::builder(gst::PadDirection::Src)
            .name("src")
            .build();
        block.add_pad(&pad).unwrap();
        pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        block.set_state(gst::State::Playing).unwrap();
        pad.set_active(true).unwrap();
        let elements: HashMap<String, gst::Element> =
            [("vconv:other".to_string(), block.clone().upcast())].into();

        let dead = [UnformedLink::from(link("vconv:src", "aconv:sink"))];
        let mut strikes = HashMap::new();
        let mut failed = HashMap::new();
        let mut poll = |unformed: &[UnformedLink]| {
            let (_, announced) = poll_block_health(
                &elements,
                unformed,
                &mut strikes,
                &mut failed,
                &[],
                None,
                &[],
                uuid::Uuid::new_v4(),
                "test flow",
            );
            announced
                .into_iter()
                .map(|event| match event {
                    strom_types::StromEvent::BlockHealthChanged { status, detail, .. } => {
                        (status, detail.unwrap_or_default())
                    }
                    other => panic!("unexpected event: {other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let link_only = |events: &[(BlockHealthStatus, String)]| {
            matches!(events, [(BlockHealthStatus::Failed, detail)]
                if detail.contains("never formed") && !detail.contains("pad task paused"))
        };

        assert!(poll(&dead).is_empty(), "one scan is not yet a failure");
        // A stall seen once is left out of the scan that confirms the link.
        park_task(&pad);
        let events = poll(&dead);
        assert!(link_only(&events), "{events:?}");
        pad.stop_task().unwrap();
        assert!(poll(&dead).is_empty());

        // A single stalled scan is not a stall.
        park_task(&pad);
        assert!(poll(&dead).is_empty());
        pad.stop_task().unwrap();
        assert!(poll(&dead).is_empty());

        park_task(&pad);
        assert!(poll(&dead).is_empty());
        let events = poll(&dead);
        assert!(
            matches!(events.as_slice(), [(BlockHealthStatus::Failed, detail)]
                if detail.contains("never formed") && detail.contains("pad task paused")),
            "{events:?}"
        );
        assert!(poll(&dead).is_empty(), "announced once");

        pad.stop_task().unwrap();
        let events = poll(&dead);
        assert!(link_only(&events), "{events:?}");

        let events = poll(&[]);
        assert!(
            matches!(events.as_slice(), [(BlockHealthStatus::Ok, _)]),
            "{events:?}"
        );
        block.set_state(gst::State::Null).unwrap();
    }

    /// Play `flow` until some block is reported failed or the report window
    /// closes, and return what the health scan last said. `inspect` sees the
    /// running pipeline before it stops.
    fn health_after_playing(
        flow: &Flow,
        inspect: impl FnOnce(&PipelineManager),
    ) -> Vec<BlockHealth> {
        gst::init().unwrap();
        let mut manager = PipelineManager::new(
            flow,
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

        manager.start().expect("pipeline should start");
        assert!(
            wait_for(
                || manager.get_state() == strom_types::PipelineState::Playing,
                Duration::from_secs(10)
            ),
            "pipeline never reached Playing"
        );
        wait_for(
            || {
                manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.status.is_failed())
            },
            HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 4),
        );
        let health = manager.get_block_health();
        inspect(&manager);
        manager.stop().expect("pipeline should stop");
        health
    }

    fn failed_blocks(health: &[BlockHealth]) -> Vec<&str> {
        health
            .iter()
            .filter(|h| h.status.is_failed())
            .map(|h| h.block_id.as_str())
            .collect()
    }

    /// `vconv:src` feeds a fakesink and an audioconvert, so construction puts an
    /// auto-tee on it and the refused link starts from one of the tee's pads.
    fn fan_out_flow(refused_to: &str) -> Flow {
        let mut flow = Flow::new("fan-out unformed link health test");
        flow.elements = vec![
            element(
                "src",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("vconv", "videoconvert", &[]),
            element("vsink", "fakesink", &[("sync", PropertyValue::Bool(false))]),
            element("aconv", "audioconvert", &[]),
            element(
                "asink",
                "fakesink",
                &[
                    ("sync", PropertyValue::Bool(false)),
                    ("async", PropertyValue::Bool(false)),
                ],
            ),
        ];
        flow.links = vec![
            link("src", "vconv"),
            link("vconv:src", "vsink:sink"),
            link("vconv:src", refused_to),
            link("aconv", "asink"),
        ];
        flow
    }

    /// The failure must land on a block in the flow and name the link the flow
    /// declares, not the auto-tee construction inserted.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_branch_of_a_fan_out_is_reported_against_its_source() {
        let health = health_after_playing(&fan_out_flow("aconv:sink"), |_| {});
        assert_eq!(failed_blocks(&health), ["vconv"], "{:?}", health);
        let detail = failure_detail(&health, "vconv").unwrap();
        assert!(
            detail.contains("vconv:src -> aconv:sink"),
            "the detail must name the declared link: {}",
            detail
        );
    }

    /// Linking to an element with no pad named requests a pad on the tee and
    /// releases it again when the link is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_fan_out_branch_naming_no_sink_pad_is_reported() {
        let health = health_after_playing(&fan_out_flow("aconv"), |_| {});
        assert_eq!(failed_blocks(&health), ["vconv"], "{:?}", health);
    }

    /// An audio mixer whose main output goes to a `videoconvert`, which cannot
    /// take audio, and to whatever else `more` names. Construction puts a
    /// guard on each of those links.
    fn mixer_consumer_flow(more: &[&str]) -> Flow {
        let mut flow = Flow::new("mixer consumer unformed link health test");
        flow.blocks = vec![strom_types::BlockInstance {
            id: "mix".to_string(),
            block_definition_id: "builtin.mixer".to_string(),
            name: None,
            properties: HashMap::new(),
            position: strom_types::block::Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        }];
        flow.elements = vec![element("vconv", "videoconvert", &[])];
        flow.links = vec![link("mix:main_out", "vconv:sink")];
        for id in more {
            flow.elements.push(element(
                id,
                "fakesink",
                &[
                    ("sync", PropertyValue::Bool(false)),
                    ("async", PropertyValue::Bool(false)),
                ],
            ));
            flow.links.push(link("mix:main_out", &format!("{id}:sink")));
        }
        flow
    }

    /// The guard is Strom's own element: the failure stays on the consumer,
    /// and names the mixer's own output, not the guard.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_mixer_consumer_is_reported_with_the_declared_link() {
        for more in [&[][..], &["asink"][..]] {
            let health = health_after_playing(&mixer_consumer_flow(more), |_| {});
            assert_eq!(failed_blocks(&health), ["vconv"], "{more:?}: {health:?}");
            let detail = failure_detail(&health, "vconv").unwrap();
            assert!(
                detail.contains("link mix:main_out_tee:src_%u -> vconv:sink never formed"),
                "{more:?}: {detail}"
            );
        }
    }

    /// `decodebin` passes raw video through on a pad it adds once it has
    /// typefound, after construction has finished.
    fn late_pad_flow(to: &str) -> Flow {
        let mut flow = Flow::new("late pad health test");
        flow.elements = vec![
            element(
                "src",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("dec", "decodebin", &[]),
            element(
                "vsink",
                "fakesink",
                &[
                    ("sync", PropertyValue::Bool(false)),
                    ("async", PropertyValue::Bool(false)),
                ],
            ),
            element("aconv", "audioconvert", &[]),
            element(
                "asink",
                "fakesink",
                &[
                    ("sync", PropertyValue::Bool(false)),
                    ("async", PropertyValue::Bool(false)),
                ],
            ),
        ];
        flow.links = vec![
            link("src", "dec"),
            link("dec:src", to),
            link("aconv", "asink"),
        ];
        flow
    }

    /// The `pad-added` handler gives a pad it cannot link an auto-tee, so the
    /// pad has a peer and only the handler's record shows the refusal.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_pad_that_cannot_link_is_reported() {
        let health = health_after_playing(&late_pad_flow("aconv:sink"), |_| {});
        assert_eq!(failed_blocks(&health), ["dec"], "{:?}", health);
        let detail = failure_detail(&health, "dec").unwrap();
        assert!(
            detail.contains("dec:src -> aconv:sink"),
            "the detail must name the declared link: {}",
            detail
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_pad_that_links_is_not_reported() {
        let health = health_after_playing(&late_pad_flow("vsink:sink"), |manager| {
            let vsink = manager.elements.get("vsink").unwrap();
            assert!(
                vsink.static_pad("sink").unwrap().is_linked(),
                "decodebin's late pad never linked, so this test proves nothing"
            );
        });
        assert!(
            failed_blocks(&health).is_empty(),
            "a late pad that linked must read as healthy: {:?}",
            health
        );
    }

    /// `decodebin` unpacks a stream with audio and video into two late pads.
    /// The flow's one link from `dec:src` is tried against both: the audio pad
    /// is refused by `videoconvert`, the video pad links.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_pad_refused_beside_one_that_linked_is_not_reported() {
        let mut flow = Flow::new("demuxed late pads health test");
        flow.elements = vec![
            element(
                "vsrc",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element(
                "asrc",
                "audiotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("mux", "matroskamux", &[]),
            element("dec", "decodebin", &[]),
            element("vconv", "videoconvert", &[]),
            element("vsink", "fakesink", &[("sync", PropertyValue::Bool(false))]),
        ];
        flow.links = vec![
            link("vsrc:src", "mux:video_0"),
            link("asrc:src", "mux:audio_0"),
            link("mux", "dec"),
            link("dec:src", "vconv:sink"),
            link("vconv", "vsink"),
        ];

        let health = health_after_playing(&flow, |manager| {
            let vsink = manager.elements.get("vsink").unwrap();
            let vconv_linked = manager
                .elements
                .get("vconv")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .is_linked();
            assert!(
                vconv_linked && vsink.static_pad("sink").unwrap().is_linked(),
                "the video pad never linked, so this test proves nothing"
            );
            let dec_pads = manager.elements.get("dec").unwrap().src_pads().len();
            assert_eq!(
                dec_pads, 2,
                "decodebin must add an audio and a video pad for the refusal to happen"
            );
        });
        assert!(
            failed_blocks(&health).is_empty(),
            "the audio pad's refusal must not fail a link the video pad formed: {:?}",
            health
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_branch_is_reported_while_the_pipeline_still_says_playing() {
        gst::init().unwrap();

        let mut manager = PipelineManager::new(
            &stall_flow(),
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

        manager.start().expect("pipeline should start");
        assert!(
            wait_for(
                || manager.get_state() == strom_types::PipelineState::Playing,
                Duration::from_secs(10)
            ),
            "pipeline never reached Playing"
        );
        assert!(
            wait_for(
                || !manager.get_block_health().is_empty(),
                Duration::from_secs(10)
            ),
            "health scan never produced a snapshot"
        );
        assert!(
            manager
                .get_block_health()
                .iter()
                .all(|h| h.status == BlockHealthStatus::Ok),
            "a healthy pipeline should report no failures: {:?}",
            manager.get_block_health()
        );

        // Retighten the capsfilter to a format the compositor cannot produce.
        // The next push fails negotiation and the compositor pauses its source
        // pad task without posting anything to the bus.
        manager
            .elements
            .get("filter")
            .expect("capsfilter should exist")
            .set_property(
                "caps",
                gst::Caps::builder("video/x-bayer")
                    .field("format", "bggr")
                    .build(),
            );

        assert!(
            wait_for(
                || manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.block_id == "comp" && h.status == BlockHealthStatus::Failed),
                Duration::from_secs(15)
            ),
            "stalled compositor was not reported: {:?}",
            manager.get_block_health()
        );

        // The failure has to be visible without the pipeline state changing,
        // which is the case the scan exists for.
        assert_eq!(manager.get_state(), strom_types::PipelineState::Playing);

        // An element deliberately held below Playing has paused pad tasks for a
        // legitimate reason and must not be reported. Upstream elements that
        // are still Playing and now blocked behind it are a real stall and stay
        // reported, so only the paused element itself is checked here.
        let compositor = manager.elements.get("comp").unwrap().clone();
        compositor.set_state(gst::State::Paused).unwrap();
        assert!(
            wait_for(
                || manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.block_id == "comp" && h.status == BlockHealthStatus::Ok),
                Duration::from_secs(15)
            ),
            "a paused element should not be reported as failed: {:?}",
            manager.get_block_health()
        );

        manager.stop().expect("pipeline should stop");
    }

    /// A mixer-output consumer that fails is reported once, as a contained
    /// warning; its parked task does not also mark a block failed. The guard is
    /// named for the capsfilter, so the parked queue is under another id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_parked_task_in_a_contained_mixer_consumer_is_not_reported() {
        gst::init().unwrap();

        let mut flow = Flow::new("contained consumer health test");
        flow.elements = vec![
            element(
                "cam",
                "videotestsrc",
                &[("is-live", PropertyValue::Bool(true))],
            ),
            element("pgm", "fakesink", &[("async", PropertyValue::Bool(false))]),
            element("filter", "capsfilter", &[]),
            element("mvq", "queue", &[]),
            element(
                "bad",
                "identity",
                &[("error-after", PropertyValue::Int(30))],
            ),
            element("mv", "fakesink", &[("async", PropertyValue::Bool(false))]),
        ];
        flow.blocks.push(strom_types::BlockInstance {
            // Mixer state is global per block id.
            id: "health_vm".to_string(),
            block_definition_id: "builtin.vision_mixer".to_string(),
            name: None,
            properties: HashMap::from([
                (
                    "compositor_preference".to_string(),
                    PropertyValue::String("cpu".to_string()),
                ),
                ("num_inputs".to_string(), PropertyValue::UInt(2)),
            ]),
            position: strom_types::block::Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        });
        flow.links = [
            ("cam", "health_vm:video_in_0"),
            ("health_vm:pgm_out", "pgm"),
            ("health_vm:multiview_out", "filter"),
            ("filter", "mvq"),
            ("mvq", "bad"),
            ("bad", "mv"),
        ]
        .into_iter()
        .map(|(from, to)| Link {
            from: from.to_string(),
            to: to.to_string(),
        })
        .collect();

        let mut manager = PipelineManager::new(
            &flow,
            EventBroadcaster::default(),
            &BlockRegistry::new("test_blocks.json"),
            Vec::new(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .expect("pipeline should build");

        manager.start().expect("pipeline should start");

        // The premise: the branch is off and its queue has parked.
        let queue_src = manager.elements["mvq"].static_pad("src").unwrap();
        let guard = manager.elements["filter:mixer_out_guard_1"].clone();
        assert!(
            wait_for(
                || queue_src.task_state() == gst::TaskState::Paused
                    && crate::blocks::builtin::branch_guard::is_latched(&guard),
                Duration::from_secs(20)
            ),
            "the consumer never failed behind its guard"
        );

        let went_failed = wait_for(
            || {
                manager
                    .get_block_health()
                    .iter()
                    .any(|h| h.status == BlockHealthStatus::Failed)
            },
            HEALTH_POLL_INTERVAL * (CONFIRMATIONS_BEFORE_FAILED + 3),
        );
        let health = manager.get_block_health();
        assert_eq!(queue_src.task_state(), gst::TaskState::Paused);
        manager.stop().expect("pipeline should stop");
        assert!(
            !went_failed,
            "a contained consumer must not read as failed: {health:?}"
        );
        assert!(!health.is_empty(), "health scan never produced a snapshot");
    }
}
