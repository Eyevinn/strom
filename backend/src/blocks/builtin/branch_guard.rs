//! A boundary element at a recording block's input, so a failing recording
//! branch does not stop the source that feeds it.
//!
//! A source with several consumers feeds them through a `tee`. The tee hands
//! each branch's flow return back upstream, and only `NOT_LINKED` is tolerated
//! there. A recording branch that answers `ERROR` (a muxer refusing a buffer),
//! `NOT_NEGOTIATED` or `FLUSHING` therefore stops the source and every other
//! branch with it (#759, #1075, #962, #1353).
//!
//! [`branch_guard_input`] makes a small pass-through element, `StromBranchGuard`,
//! to stand where the branch's input `identity` stood. It answers upstream `OK`
//! for anything its own branch refuses. After the first such refusal it drops
//! its input for the rest of the run, so no more buffers go into a failed
//! muxer. Restarting a failed recording is not decided and is not done here.
//!
//! `FLUSHING` is also the normal answer while a pipeline flushes or stops, and
//! there upstream has to see it. A recording guard passes it on in two cases:
//! its own src pad is flushing (a flush from upstream reaches the guard before
//! anything behind it, and a deactivated guard is flushing too), or its
//! pipeline is on its way to `READY` or `NULL` (a stop deactivates the sinks
//! first, while the guard is still active). Any other `FLUSHING` is treated as
//! a failed branch.
//!
//! Why an element, and not a probe: a probe runs before the push and never sees
//! the return value, so it cannot turn a downstream error into `OK`. The flow
//! return is only visible to whoever called `gst_pad_push`. The element's chain
//! function is that caller: it pushes the buffer out of its own src pad and maps
//! the result. Events and queries take the default handlers, so caps,
//! allocation, latency and EOS pass through as they do through `identity`.
//!
//! The buffer path costs one relaxed atomic load and the push. It takes no lock,
//! allocates nothing and logs nothing. The one log line is written on the
//! failing return, once, after which the branch drops. Only a `FLUSHING` return
//! reads the pipeline's state, which takes its object lock.
//!
//! A latched recording guard also fails its block in block health, which reads
//! the latch ([`is_failed_recording_input`]). The recorder keeps its
//! `PipelineError`; the health entry is in addition to it.
//!
//! State is per element, so per input: nothing is shared between blocks or
//! flows. Like `FragmentFileSink`, the type is registered with GLib on first use
//! and is not an element factory.
//!
//! Reused by Recorder, and through `build_ts_passthrough` by Live Recorder's TS
//! mode. TAMS Output builds on the same call.
//!
//! The Vision Mixer uses it at its video inputs, so a failure inside the mixer
//! stops neither the source that feeds an input nor that source's recording.
//! Its guards come from [`branch_guard_input_reporting`], which also posts one
//! GStreamer warning on the bus when the guard latches, once, never on the OK
//! path. The bus handler turns it into a `PipelineWarning` whose source is the
//! guard's element name. The other users keep the log line only.
//!
//! The warning carries structured details (`strom-contained-failure`: the
//! block id, and the part inside the block when the guard was given one). The
//! bus handler reads them, not the text, and sets the `contained` field of the
//! `PipelineWarning` (#1430).
//!
//! A guard made by [`branch_guard_mixer_output`] also marks the branch behind
//! it as contained, for errors: [`contain_branch_of`] says whether an element
//! that posted an error sits in such a branch, and if it does, latches the
//! guards in front of it. The bus handler then reports that error as a
//! warning. The mixer's own input guards do not do this: the mixer is not a
//! contained branch, and its errors stay errors. The guards of the mixer's
//! multiview ([`branch_guard_multiviewer`]) do: the multiview is a branch of
//! the mixer, fed through them from the program tee, the input tees, the
//! overlay and the border underlays (#1431).

use crate::blocks::BlockBuildError;
use gst::glib;
use gst::glib::subclass::prelude::ObjectSubclassIsExt;
use gst::prelude::*;
use gstreamer as gst;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use strom_types::ContainedFailure;

/// Name of the structure in the details of a guard's warning.
const DETAILS_NAME: &str = "strom-contained-failure";

/// The `part` of a guard that stands for the vision mixer's multiview.
pub(crate) const MULTIVIEWER_PART: &str = "multiviewer";

/// How many elements upstream [`contain_branch_of`] looks. A real pipeline is
/// far shallower; past it the answer is "not contained".
const MAX_DEPTH: usize = 64;

glib::wrapper! {
    pub struct BranchGuard(ObjectSubclass<imp::BranchGuard>)
        @extends gst::Element, gst::Object;
}

/// Make the input element of a recording branch, named `name`.
///
/// `name` is the element name and also labels the one log line, for example the
/// block instance id with the track. It must not carry a URI or any other secret.
///
/// Flow returns, from the branch's own push:
/// - `OK` and the other success values pass as they are.
/// - `FLUSHING` passes as it is, and is not a failure, while the guard's src
///   pad is flushing or its pipeline is on its way to `READY` or `NULL`.
///   Upstream has to see it to stop pushing.
/// - Every other return (`ERROR`, `NOT_NEGOTIATED`, `NOT_SUPPORTED`, `EOS`,
///   `NOT_LINKED`, and `FLUSHING` outside those two cases) is a failure of this
///   branch: upstream gets `OK`, and the branch drops its input from then on.
///
/// The vision mixer's guards are made by the functions below and do not all
/// treat `FLUSHING` this way.
pub(crate) fn branch_guard_input(name: &str) -> Result<gst::Element, BlockBuildError> {
    let guard: BranchGuard = glib::Object::builder().property("name", name).build();
    let imp = guard.imp();
    imp.contain_flushing.store(true, Ordering::Relaxed);
    imp.pass_flushing_on_stop.store(true, Ordering::Relaxed);
    Ok(guard.upcast())
}

/// [`branch_guard_input`], and when the guard latches it also posts one warning
/// on the bus, from the element named `name`. The text says the input was
/// contained and stays off until the flow restarts. The element name is the
/// event's `source`, so it starts with the block instance id, which is also the
/// block id in the warning's details.
pub(crate) fn branch_guard_input_reporting(name: &str) -> Result<gst::Element, BlockBuildError> {
    let guard: BranchGuard = glib::Object::builder().property("name", name).build();
    guard.imp().report.store(true, Ordering::Relaxed);
    Ok(guard.upcast())
}

/// [`branch_guard_input_reporting`] for a guard that stands for one part of its
/// block, such as the mixer's input: `part` goes into the warning's details.
pub(crate) fn branch_guard_input_reporting_part(
    name: &str,
    part: &str,
) -> Result<gst::Element, BlockBuildError> {
    let guard = branch_guard_input_reporting(name)?;
    if let Some(imp) = guard.downcast_ref::<BranchGuard>().map(|g| g.imp()) {
        // Set once, here, before the guard is in a pipeline.
        let _ = imp.part.set(part.to_string());
    }
    Ok(guard)
}

/// [`branch_guard_input_reporting`] for the guard at the start of a consumer of
/// a vision mixer's output (#1429). Its src pad also answers a caps query as
/// the input does, with what is upstream of the guard, as an `identity` would.
/// Without it the guard advertises any caps, and a link that must be adapted
/// (GL memory into a consumer that takes system memory, #802) would not be
/// refused at link time and fail only at negotiation, where the guard would
/// hide it. The other users of the guard keep the plain src pad.
pub(crate) fn branch_guard_mixer_output(name: &str) -> Result<gst::Element, BlockBuildError> {
    let guard = branch_guard_input_reporting(name)?;
    if let Some(srcpad) = guard.static_pad("src") {
        srcpad.set_pad_flags(gst::PadFlags::PROXY_CAPS);
    }
    // What follows this guard is a contained branch: see `contain_branch_of`.
    if let Some(guard) = guard.downcast_ref::<BranchGuard>() {
        guard.imp().branch.store(true, Ordering::Relaxed);
    }
    Ok(guard)
}

/// [`branch_guard_mixer_output`] for an output of the audio mixer (#933): the
/// guard also contains `FLUSHING` from its consumer. A consumer that ends, or
/// is torn down on its own, answers `FLUSHING` or `EOS` to the push, and either
/// would reach the channel and silence it. A `FLUSHING` seen while this guard
/// is not itself flushing can only come from the consumer, so latching on it
/// does not hide a flush of the whole pipeline. The recording guards
/// ([`branch_guard_input`]) contain it too, except during a stop. The vision
/// mixer's other guards keep passing `FLUSHING` upstream.
pub(crate) fn branch_guard_mixer_output_flushing(
    name: &str,
) -> Result<gst::Element, BlockBuildError> {
    let guard = branch_guard_mixer_output(name)?;
    if let Some(guard) = guard.downcast_ref::<BranchGuard>() {
        guard.imp().contain_flushing.store(true, Ordering::Relaxed);
    }
    Ok(guard)
}

/// A guard in front of one input of the vision mixer's multiview (#1431): at
/// each pad a tee, the overlay or an underlay feeds into it. It is a branch
/// guard, so an error from an element of the multiview is a contained failure
/// of part `multiviewer` (see [`contain_branch_of`]), and the buffers it holds
/// back are what keeps the program, the inputs and their recordings running
/// when the multiview fails. `name` starts with the mixer's block id.
pub(crate) fn branch_guard_multiviewer(name: &str) -> Result<gst::Element, BlockBuildError> {
    let guard = branch_guard_input_reporting_part(name, MULTIVIEWER_PART)?;
    if let Some(guard) = guard.downcast_ref::<BranchGuard>() {
        guard.imp().branch.store(true, Ordering::Relaxed);
    }
    Ok(guard)
}

/// Latch `element`, a branch guard, from outside its streaming thread: its
/// branch has been refused for a reason the guard cannot see in a flow return
/// (a caps change the branch cannot carry). From now on the guard drops its
/// input and the source keeps running. Returns whether this call latched it, so
/// the caller reports once. An element that is not a guard is reported as
/// latched by this call, because nothing else will drop its input.
pub(crate) fn latch_input(element: &gst::Element) -> bool {
    match element.downcast_ref::<BranchGuard>() {
        Some(guard) => !guard.imp().latch(),
        None => true,
    }
}

/// Whether `element` is a recording block's input guard, made by
/// [`branch_guard_input`], whose branch has failed. Block health reads this:
/// the block is reported failed, because the latch lasts until the flow
/// restarts (ADR-020).
///
/// `false` for the mixers' guards, latched or not: what they contain is
/// reported as a `PipelineWarning` and does not fail the block.
pub(crate) fn is_failed_recording_input(element: &gst::Element) -> bool {
    element
        .downcast_ref::<BranchGuard>()
        .is_some_and(|guard| {
            let imp = guard.imp();
            imp.pass_flushing_on_stop.load(Ordering::Relaxed) && imp.is_latched()
        })
}

/// Whether `element`, a guard, has latched. For tests only.
#[cfg(test)]
pub(crate) fn is_latched(element: &gst::Element) -> bool {
    element
        .downcast_ref::<BranchGuard>()
        .is_some_and(|guard| guard.imp().is_latched())
}

/// The contained failure a guard's warning describes, from the details the
/// guard put on it. `None` for any other warning, which is an ordinary one.
pub(crate) fn contained_failure_from_details(
    details: Option<&gst::StructureRef>,
) -> Option<ContainedFailure> {
    let details = details?;
    if details.name().as_str() != DETAILS_NAME {
        return None;
    }
    let block_id = details.get::<&str>("block_id").ok()?.to_string();
    let part = details.get::<&str>("part").ok().map(str::to_string);
    Some(ContainedFailure { block_id, part })
}

/// Is `element`, which posted an error, inside a branch contained by a
/// [`branch_guard_mixer_output`] guard? If it is, latch the guards in front of
/// it, so the branch is off as the warning will say whatever order things
/// happened in, and return what to report. If it is not, return `None`: the
/// error is the flow's.
///
/// The walk goes upstream through the sink pads, and the answer is yes only
/// when every linked sink pad of every element on the way leads, without
/// meeting a source, to such a guard. So:
/// - an element also fed from outside a guard (a muxer with another input) is
///   not contained;
/// - an element with no linked sink pad (a source) is not contained;
/// - a guard that is not a branch guard ends the walk with `None`: the mixer's
///   own input guards, because the mixer is not a contained branch, and the
///   recording blocks' guards, whose errors stay errors until the maintainers
///   move them (#1423);
/// - a bin, an element that is a guard itself, a pad, and a graph deeper than
///   [`MAX_DEPTH`] are not contained either: the walk gives up and the error
///   stays an error.
///
/// It runs on the bus thread, once per error message, reads pad links only and
/// keeps no reference past the call. A guard still open when the error arrives
/// is the normal case: the element posts its error before it returns the flow
/// error that would latch the guard.
pub(crate) fn contain_branch_of(element: &gst::Element) -> Option<ContainedFailure> {
    if element.is::<BranchGuard>() || element.is::<gst::Bin>() {
        return None;
    }
    let mut guards: Vec<BranchGuard> = Vec::new();
    let mut visited = HashSet::new();
    if !upstream_is_contained(element, &mut guards, &mut visited, 0) || guards.is_empty() {
        return None;
    }
    for guard in &guards {
        guard.imp().latch();
    }
    guards.first().map(|guard| guard.imp().contained_failure())
}

/// Whether `element` sits in a branch [`contain_branch_of`] has already
/// reported: the same walk, with every guard on the way latched. It latches
/// nothing.
pub(crate) fn is_in_latched_branch(element: &gst::Element) -> bool {
    if element.is::<BranchGuard>() || element.is::<gst::Bin>() {
        return false;
    }
    let mut guards: Vec<BranchGuard> = Vec::new();
    upstream_is_contained(element, &mut guards, &mut HashSet::new(), 0)
        && !guards.is_empty()
        && guards.iter().all(|guard| guard.imp().is_latched())
}

/// See [`contain_branch_of`]. Guards met on the way go into `guards`.
fn upstream_is_contained(
    element: &gst::Element,
    guards: &mut Vec<BranchGuard>,
    visited: &mut HashSet<String>,
    depth: usize,
) -> bool {
    if depth >= MAX_DEPTH {
        return false;
    }
    if let Some(guard) = element.downcast_ref::<BranchGuard>() {
        if !guard.imp().branch.load(Ordering::Relaxed) {
            return false;
        }
        if !guards.contains(guard) {
            guards.push(guard.clone());
        }
        return true;
    }
    // A bin is not looked into: which of its inner elements feeds its src pad
    // is not known here.
    if element.is::<gst::Bin>() {
        return false;
    }
    // An element seen already is being checked by the call that saw it. Sound
    // because a `false` anywhere on that path propagates up to the caller.
    if !visited.insert(element.name().to_string()) {
        return true;
    }
    let mut fed = false;
    for pad in element.sink_pads() {
        let Some(peer) = pad.peer() else {
            continue;
        };
        // A peer that is a ghost pad has no element of its own to look at.
        let Some(upstream) = peer.parent_element() else {
            return false;
        };
        fed = true;
        if !upstream_is_contained(&upstream, guards, visited, depth + 1) {
            return false;
        }
    }
    fed
}

/// What the warning of a reporting guard says.
const CONTAINED_TEXT: &str =
    "The input was contained after a failure in the block and stays off until the flow restarts";

mod imp {
    use super::*;
    use gst::subclass::prelude::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{LazyLock, OnceLock};
    use tracing::warn;

    pub struct BranchGuard {
        sinkpad: gst::Pad,
        srcpad: gst::Pad,
        /// Set once the branch has failed. The buffers after it are dropped.
        failed: AtomicBool,
        /// Post a bus warning when the branch fails. Set once, at build time.
        pub(super) report: AtomicBool,
        /// What follows the guard is a contained branch: an error from an
        /// element in it is reported as a warning. Set once, at build time.
        pub(super) branch: AtomicBool,
        /// A `FLUSHING` from the branch is a failure too, as any other return.
        /// Set once, at build time, for the recording guards and the audio
        /// mixer's output guards.
        pub(super) contain_flushing: AtomicBool,
        /// With `contain_flushing`: still pass `FLUSHING` on while the pipeline
        /// is stopping. Set once, at build time, for the recording guards.
        pub(super) pass_flushing_on_stop: AtomicBool,
        /// The part of the block this guard stands for, for the warning's
        /// details. Set once, at build time, or never.
        pub(super) part: OnceLock<String>,
    }

    impl BranchGuard {
        /// Latch the guard, from outside the streaming thread: the branch is
        /// known to have failed. Returns whether it was latched before. After
        /// this the guard posts no warning of its own, because the one who
        /// latched it reports.
        pub(super) fn latch(&self) -> bool {
            self.failed.swap(true, Ordering::SeqCst)
        }

        /// Whether the guard has latched.
        pub(super) fn is_latched(&self) -> bool {
            self.failed.load(Ordering::SeqCst)
        }

        /// What the warning of this guard says is contained: the block is what
        /// the element name says before its first colon.
        pub(super) fn contained_failure(&self) -> ContainedFailure {
            let name = self.obj().name();
            ContainedFailure {
                block_id: name.split(':').next().unwrap_or_default().to_string(),
                part: self.part.get().cloned(),
            }
        }

        /// Tell the bus, once, that this input is contained. Runs on the
        /// streaming thread at the latch only. The block and part go in the
        /// details of the message, as data, for the bus handler to read.
        fn post_contained(&self, err: gst::FlowError) {
            let element = self.obj().upcast_ref::<gst::Element>().clone();
            let failure = self.contained_failure();
            let block_id = failure.block_id.as_str();
            let mut details = gst::Structure::builder(DETAILS_NAME).field("block_id", block_id);
            if let Some(part) = failure.part.as_deref() {
                details = details.field("part", part);
            }
            let debug = format!("the branch returned {:?}", err);
            let message = gst::message::Warning::builder(gst::StreamError::Failed, CONTAINED_TEXT)
                .debug(debug.as_str())
                .details(details.build())
                .src(&element)
                .build();
            let _ = element.post_message(message);
        }

        /// Whether a `FLUSHING` from the branch goes upstream as it is. Called
        /// on that return only, never on the OK path.
        fn flushing_passes(&self) -> bool {
            !self.contain_flushing.load(Ordering::Relaxed)
                || self.srcpad.pad_flags().contains(gst::PadFlags::FLUSHING)
                || (self.pass_flushing_on_stop.load(Ordering::Relaxed) && self.stopping())
        }

        /// Whether the pipeline this guard is in is on its way below `PAUSED`.
        fn stopping(&self) -> bool {
            let mut top: gst::Element = self.obj().clone().upcast();
            while let Some(parent) = top.parent().and_then(|p| p.downcast::<gst::Element>().ok()) {
                top = parent;
            }
            matches!(top.pending_state(), gst::State::Ready | gst::State::Null)
        }

        fn chain(&self, buffer: gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
            if self.failed.load(Ordering::Relaxed) {
                return Ok(gst::FlowSuccess::Ok);
            }
            match self.srcpad.push(buffer) {
                Ok(success) => Ok(success),
                Err(gst::FlowError::Flushing) if self.flushing_passes() => {
                    Err(gst::FlowError::Flushing)
                }
                Err(err) => {
                    if !self.failed.swap(true, Ordering::SeqCst) {
                        if self.report.load(Ordering::Relaxed) {
                            self.post_contained(err);
                        } else {
                            warn!(
                                "{}: recording branch returned {:?}; its input is dropped from now on and the source keeps running",
                                self.obj().name(),
                                err
                            );
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                }
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for BranchGuard {
        const NAME: &'static str = "StromBranchGuard";
        type Type = super::BranchGuard;
        type ParentType = gst::Element;

        fn with_class(klass: &Self::Class) -> Self {
            let sink_templ = klass.pad_template("sink").unwrap();
            // No event or query function on either pad: the defaults forward
            // events and queries through the element's internal links.
            let sinkpad = gst::Pad::builder_from_template(&sink_templ)
                .chain_function(|_pad, parent, buffer| {
                    BranchGuard::catch_panic_pad_function(
                        parent,
                        || Err(gst::FlowError::Error),
                        |imp| imp.chain(buffer),
                    )
                })
                .flags(
                    gst::PadFlags::PROXY_CAPS
                        | gst::PadFlags::PROXY_ALLOCATION
                        | gst::PadFlags::PROXY_SCHEDULING,
                )
                .build();
            let src_templ = klass.pad_template("src").unwrap();
            let srcpad = gst::Pad::builder_from_template(&src_templ).build();
            Self {
                sinkpad,
                srcpad,
                failed: AtomicBool::new(false),
                report: AtomicBool::new(false),
                branch: AtomicBool::new(false),
                contain_flushing: AtomicBool::new(false),
                pass_flushing_on_stop: AtomicBool::new(false),
                part: OnceLock::new(),
            }
        }
    }

    impl ObjectImpl for BranchGuard {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.add_pad(&self.sinkpad).unwrap();
            obj.add_pad(&self.srcpad).unwrap();
        }
    }

    impl GstObjectImpl for BranchGuard {}

    impl ElementImpl for BranchGuard {
        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                let caps = gst::Caps::new_any();
                vec![
                    gst::PadTemplate::new(
                        "sink",
                        gst::PadDirection::Sink,
                        gst::PadPresence::Always,
                        &caps,
                    )
                    .unwrap(),
                    gst::PadTemplate::new(
                        "src",
                        gst::PadDirection::Src,
                        gst::PadPresence::Always,
                        &caps,
                    )
                    .unwrap(),
                ]
            });
            TEMPLATES.as_ref()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use std::sync::Arc;

    /// What the stand-in for the recording branch answers.
    const ANSWER_OK: u8 = 0;
    const ANSWER_ERROR: u8 = 1;
    const ANSWER_NOT_NEGOTIATED: u8 = 2;
    const ANSWER_NOT_SUPPORTED: u8 = 3;
    const ANSWER_EOS: u8 = 4;
    const ANSWER_NOT_LINKED: u8 = 5;
    const ANSWER_FLUSHING: u8 = 6;

    fn answer(code: u8) -> Result<gst::FlowSuccess, gst::FlowError> {
        match code {
            ANSWER_OK => Ok(gst::FlowSuccess::Ok),
            ANSWER_ERROR => Err(gst::FlowError::Error),
            ANSWER_NOT_NEGOTIATED => Err(gst::FlowError::NotNegotiated),
            ANSWER_NOT_SUPPORTED => Err(gst::FlowError::NotSupported),
            ANSWER_EOS => Err(gst::FlowError::Eos),
            ANSWER_NOT_LINKED => Err(gst::FlowError::NotLinked),
            _ => Err(gst::FlowError::Flushing),
        }
    }

    /// A guard with a pad of ours behind it, standing in for the recording
    /// branch, and a pad of ours in front, standing in for the tee. Only core
    /// GStreamer is needed.
    struct Harness {
        guard: gst::Element,
        upstream: gst::Pad,
        /// Kept alive: a pad does not own its peer.
        _branch: gst::Pad,
        /// What the branch answers next. Changed by the test.
        branch_answer: Arc<AtomicU8>,
        /// How many buffers reached the branch.
        reached_branch: Arc<AtomicUsize>,
        /// Where the guard's warnings go.
        bus: gst::Bus,
        name: String,
    }

    impl Harness {
        fn new(name: &str) -> Self {
            Self::build(name, false)
        }

        /// A guard from [`branch_guard_input_reporting`].
        fn reporting(name: &str) -> Self {
            Self::build(name, true)
        }

        /// A guard from [`branch_guard_mixer_output_flushing`].
        fn mixer_output_flushing(name: &str) -> Self {
            gst::init().unwrap();
            Self::with_guard(
                name,
                branch_guard_mixer_output_flushing(name).expect("guard builds"),
            )
        }

        fn build(name: &str, report: bool) -> Self {
            gst::init().unwrap();
            let guard = if report {
                branch_guard_input_reporting(name)
            } else {
                branch_guard_input(name)
            }
            .expect("guard builds");
            Self::with_guard(name, guard)
        }

        fn with_guard(name: &str, guard: gst::Element) -> Self {
            let bus = gst::Bus::new();
            guard.set_bus(Some(&bus));
            Self::link_and_start(name, guard, bus, None)
        }

        /// A recording guard inside a `PLAYING` pipeline, next to `sibling`.
        fn in_pipeline(name: &str, pipeline: &gst::Pipeline, sibling: &gst::Element) -> Self {
            gst::init().unwrap();
            let guard = branch_guard_input(name).expect("guard builds");
            // Before the pads are linked: adding to a bin unlinks them.
            pipeline.add_many([&guard, sibling]).unwrap();
            let bus = pipeline.bus().expect("pipeline bus");
            Self::link_and_start(name, guard, bus, Some(pipeline))
        }

        fn link_and_start(
            name: &str,
            guard: gst::Element,
            bus: gst::Bus,
            pipeline: Option<&gst::Pipeline>,
        ) -> Self {
            let branch_answer = Arc::new(AtomicU8::new(ANSWER_OK));
            let reached_branch = Arc::new(AtomicUsize::new(0));
            let (code, reached) = (Arc::clone(&branch_answer), Arc::clone(&reached_branch));
            let branch = gst::Pad::builder(gst::PadDirection::Sink)
                .chain_function(move |_pad, _parent, _buffer| {
                    reached.fetch_add(1, Ordering::SeqCst);
                    answer(code.load(Ordering::SeqCst))
                })
                .build();
            let upstream = gst::Pad::builder(gst::PadDirection::Src).build();

            guard
                .static_pad("src")
                .unwrap()
                .link(&branch)
                .expect("guard links to the branch");
            upstream
                .link(&guard.static_pad("sink").unwrap())
                .expect("upstream links to the guard");

            branch.set_active(true).unwrap();
            match pipeline {
                Some(pipeline) => pipeline
                    .set_state(gst::State::Playing)
                    .expect("pipeline goes to PLAYING"),
                None => guard
                    .set_state(gst::State::Paused)
                    .expect("guard goes to PAUSED"),
            };
            upstream.set_active(true).unwrap();
            assert!(upstream.push_event(gst::event::StreamStart::new("branch-guard-test")));
            let segment = gst::FormattedSegment::<gst::ClockTime>::new();
            assert!(upstream.push_event(gst::event::Segment::new(&segment)));

            Self {
                guard,
                upstream,
                _branch: branch,
                branch_answer,
                reached_branch,
                bus,
                name: name.to_string(),
            }
        }

        /// The contained failures the guard's warnings describe, from their
        /// details. A warning without the details has `None`.
        fn contained(&self) -> Vec<Option<ContainedFailure>> {
            let mut out = Vec::new();
            while let Some(msg) = self.bus.pop_filtered(&[gst::MessageType::Warning]) {
                if let gst::MessageView::Warning(w) = msg.view() {
                    out.push(contained_failure_from_details(w.details()));
                }
            }
            out
        }

        /// The warnings the guard posted so far, as (source name, text).
        fn warnings(&self) -> Vec<(String, String)> {
            let mut out = Vec::new();
            while let Some(msg) = self.bus.pop_filtered(&[gst::MessageType::Warning]) {
                if let gst::MessageView::Warning(w) = msg.view() {
                    let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                    out.push((src, w.error().to_string()));
                }
            }
            out
        }

        fn set_branch_answer(&self, code: u8) {
            self.branch_answer.store(code, Ordering::SeqCst);
        }

        fn push(&self) -> Result<gst::FlowSuccess, gst::FlowError> {
            self.upstream.push(gst::Buffer::new())
        }

        fn reached_branch(&self) -> usize {
            self.reached_branch.load(Ordering::SeqCst)
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = self.guard.set_state(gst::State::Null);
        }
    }

    /// Success passes through and the branch sees every buffer.
    #[test]
    fn success_passes_through() {
        let h = Harness::new("guard_ok");
        for _ in 0..5 {
            assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        }
        assert_eq!(h.reached_branch(), 5);
    }

    /// Every return that is a failure of the branch is answered `OK` upstream,
    /// and the branch gets no buffer after the first. With a plain `identity`
    /// in its place the upstream push would return the failure, and the branch
    /// would see all three buffers.
    #[test]
    fn a_failure_of_the_branch_is_contained_and_latches() {
        for (label, code) in [
            ("error", ANSWER_ERROR),
            ("not_negotiated", ANSWER_NOT_NEGOTIATED),
            ("not_supported", ANSWER_NOT_SUPPORTED),
            ("eos", ANSWER_EOS),
            ("not_linked", ANSWER_NOT_LINKED),
        ] {
            let h = Harness::new(&format!("guard_{label}"));
            h.set_branch_answer(code);
            for n in 0..3 {
                assert_eq!(
                    h.push(),
                    Ok(gst::FlowSuccess::Ok),
                    "{label}: push {n} was not answered OK upstream"
                );
            }
            assert_eq!(
                h.reached_branch(),
                1,
                "{label}: the branch kept receiving buffers after it had failed"
            );
        }
    }

    /// The latch holds also when the branch would answer `OK` again: the
    /// recording is not resumed behind the user's back.
    #[test]
    fn the_latch_does_not_release() {
        let h = Harness::new("guard_latch");
        h.set_branch_answer(ANSWER_EOS);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        h.set_branch_answer(ANSWER_OK);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(h.reached_branch(), 1);
    }

    /// A recording guard contains a `FLUSHING` that neither a flush nor a stop
    /// explains. With `FLUSHING` passed upstream the first assertion sees it,
    /// and the source would pause on it (#1353).
    #[test]
    fn flushing_from_a_failed_recording_branch_is_contained_and_latches() {
        let h = Harness::new("guard_flushing");
        h.set_branch_answer(ANSWER_FLUSHING);
        for _ in 0..3 {
            assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        }
        h.set_branch_answer(ANSWER_OK);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(
            h.reached_branch(),
            1,
            "the input is dropped after the latch"
        );
        assert!(is_latched(&h.guard));
    }

    /// A flush that has reached the guard passes as a flush: nothing latches,
    /// and data flows again after it.
    #[test]
    fn a_flush_through_a_recording_guard_passes_and_does_not_latch() {
        let h = Harness::new("guard_flush");
        let srcpad = h.guard.static_pad("src").unwrap();
        assert!(srcpad.push_event(gst::event::FlushStart::new()));
        assert_eq!(h.push(), Err(gst::FlowError::Flushing));
        assert!(!is_latched(&h.guard));

        assert!(srcpad.push_event(gst::event::FlushStop::new(true)));
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        assert!(h.upstream.push_event(gst::event::Segment::new(&segment)));
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(h.reached_branch(), 1);
        assert!(!is_latched(&h.guard));
    }

    /// A stop deactivates the sinks before the guard, so the branch answers
    /// `FLUSHING` while the guard is still active. That is not a failure.
    ///
    /// The stop is held half way: the test keeps the stream lock of another
    /// sink's pad, which that sink needs to leave `PAUSED`. Sinks go first, so
    /// the pipeline is on its way to `NULL` and the guard is untouched.
    #[test]
    fn a_recording_guard_passes_flushing_while_its_pipeline_stops() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let holder = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .build()
            .expect("fakesink");
        let h = Harness::in_pipeline("guard_stop", &pipeline, &holder);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));

        let holder_pad = holder.static_pad("sink").unwrap();
        let held = holder_pad.stream_lock();
        let stopping = pipeline.clone();
        let stop = std::thread::spawn(move || stopping.set_state(gst::State::Null));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while pipeline.pending_state() != gst::State::Null {
            assert!(
                std::time::Instant::now() < deadline,
                "the pipeline never started to stop"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        h.set_branch_answer(ANSWER_FLUSHING);
        assert_eq!(h.push(), Err(gst::FlowError::Flushing));
        assert_eq!(
            h.reached_branch(),
            2,
            "the FLUSHING came from the branch, through the guard"
        );
        assert!(!is_latched(&h.guard));

        drop(held);
        stop.join().expect("stop thread").expect("pipeline stops");
    }

    /// Collects what is logged on this thread.
    #[derive(Clone, Default)]
    struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogCapture {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogCapture {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// A recording guard logs nothing while its branch answers `OK`, and one
    /// line that names the input when the branch fails.
    #[test]
    fn a_recording_guard_logs_one_warning_that_names_the_input() {
        let capture = LogCapture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // A second live dispatcher keeps another test's thread from caching the
        // callsite as disabled (see `header_value_never_reaches_the_log`).
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let _guard = tracing::subscriber::set_default(subscriber);

        let h = Harness::new("rec:video_input_0");
        for _ in 0..5 {
            assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        }
        assert_eq!(capture.text(), "", "nothing is logged on the OK path");

        h.set_branch_answer(ANSWER_FLUSHING);
        for _ in 0..5 {
            assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        }
        let logged = capture.text();
        assert_eq!(logged.lines().count(), 1, "{logged}");
        assert!(
            logged.contains("WARN") && logged.contains("rec:video_input_0"),
            "{logged}"
        );
    }

    /// An audio mixer output guard contains `FLUSHING` from its consumer: one
    /// warning, then the input is dropped. `a_reporting_guard_posts_nothing_on_flushing`
    /// is the counterpart: it fails if the flag leaks to the mixer's other guards.
    #[test]
    fn a_mixer_output_flushing_guard_contains_flushing() {
        let h = Harness::mixer_output_flushing("cons:mixer_out_guard_0");
        h.set_branch_answer(ANSWER_FLUSHING);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        h.set_branch_answer(ANSWER_OK);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(
            h.reached_branch(),
            1,
            "the input is dropped after the latch"
        );
        let warnings = h.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(is_latched(&h.guard));
    }

    /// A reporting guard posts exactly one warning per latch, from itself, and
    /// says the input stays off until the flow restarts. Pushes after the latch
    /// post no more, and neither does the branch recovering.
    #[test]
    fn a_reporting_guard_posts_one_warning_per_latch() {
        for (label, code) in [
            ("error", ANSWER_ERROR),
            ("not_negotiated", ANSWER_NOT_NEGOTIATED),
            ("not_supported", ANSWER_NOT_SUPPORTED),
            ("eos", ANSWER_EOS),
            ("not_linked", ANSWER_NOT_LINKED),
        ] {
            let h = Harness::reporting(&format!("report_{label}"));
            h.set_branch_answer(code);
            for _ in 0..5 {
                assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
            }
            h.set_branch_answer(ANSWER_OK);
            assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
            let warnings = h.warnings();
            assert_eq!(warnings.len(), 1, "{label}: {warnings:?}");
            assert_eq!(warnings[0].0, h.name, "{label}: the source is the guard");
            assert!(
                warnings[0].1.contains("stays off until the flow restarts"),
                "{label}: {warnings:?}"
            );
        }
    }

    /// Nothing is posted while the branch answers `OK`.
    #[test]
    fn a_reporting_guard_posts_nothing_on_ok() {
        let h = Harness::reporting("report_ok");
        for _ in 0..10 {
            assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        }
        assert!(h.warnings().is_empty());
    }

    /// `FLUSHING` is not a failure, so it posts nothing, and the guard still
    /// reports a real failure after it.
    #[test]
    fn a_reporting_guard_posts_nothing_on_flushing() {
        let h = Harness::reporting("report_flushing");
        h.set_branch_answer(ANSWER_FLUSHING);
        for _ in 0..3 {
            assert_eq!(h.push(), Err(gst::FlowError::Flushing));
        }
        assert!(h.warnings().is_empty());
        h.set_branch_answer(ANSWER_ERROR);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(h.warnings().len(), 1);
    }

    /// The other users of the guard keep today's behaviour: no bus message.
    #[test]
    fn a_plain_guard_posts_nothing_when_it_latches() {
        let h = Harness::new("report_plain");
        h.set_branch_answer(ANSWER_ERROR);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(h.reached_branch(), 1);
        assert!(h.warnings().is_empty());
    }

    /// The warning's details say which block and part were contained, as data:
    /// the block is the name before the first colon, the part is what the guard
    /// was given. Without the details a warning is an ordinary one.
    #[test]
    fn the_warning_carries_the_block_and_part_as_details() {
        let h = Harness::reporting("blk:guard_0");
        h.set_branch_answer(ANSWER_ERROR);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(
            h.contained(),
            vec![Some(ContainedFailure {
                block_id: "blk".to_string(),
                part: None,
            })]
        );

        gst::init().unwrap();
        let guard = branch_guard_input_reporting_part("blk:guard_1", "input").unwrap();
        let imp = guard.downcast_ref::<BranchGuard>().unwrap().imp();
        assert_eq!(
            imp.contained_failure(),
            ContainedFailure {
                block_id: "blk".to_string(),
                part: Some("input".to_string()),
            }
        );
    }

    #[test]
    fn a_warning_without_the_details_is_not_a_contained_failure() {
        gst::init().unwrap();
        assert_eq!(contained_failure_from_details(None), None);
        let other = gst::Structure::builder("something-else")
            .field("block_id", "blk")
            .build();
        assert_eq!(contained_failure_from_details(Some(&other)), None);
        let ours = gst::Structure::builder(DETAILS_NAME)
            .field("block_id", "blk")
            .field("part", "multiviewer")
            .build();
        assert_eq!(
            contained_failure_from_details(Some(&ours)),
            Some(ContainedFailure {
                block_id: "blk".to_string(),
                part: Some("multiviewer".to_string()),
            })
        );
    }

    fn make(factory: &str, name: &str) -> gst::Element {
        gst::init().unwrap();
        gst::ElementFactory::make(factory)
            .name(name)
            .build()
            .unwrap_or_else(|e| panic!("{factory}: {e}"))
    }

    fn link(from: &gst::Element, to: &gst::Element) {
        from.link(to)
            .unwrap_or_else(|e| panic!("{} -> {}: {e}", from.name(), to.name()));
    }

    fn latched(guard: &gst::Element) -> bool {
        is_latched(guard)
    }

    /// An element behind a mixer output guard is in a contained branch, and
    /// the guard is latched by the answer, before any flow return could. The
    /// same element behind the mixer's own input guard is not: with the
    /// `branch` flag ignored the second half fails.
    #[test]
    fn an_element_behind_an_output_guard_is_contained_and_latches_it() {
        let src = make("fakesrc", "c_src");
        let guard = branch_guard_mixer_output("cons:mixer_out_guard_0").unwrap();
        let queue = make("queue", "c_q");
        let sink = make("fakesink", "c_sink");
        link(&src, &guard);
        link(&guard, &queue);
        link(&queue, &sink);

        assert!(!latched(&guard));
        for element in [&queue, &sink] {
            assert_eq!(
                contain_branch_of(element),
                Some(ContainedFailure {
                    block_id: "cons".to_string(),
                    part: None,
                }),
                "{}",
                element.name()
            );
        }
        assert!(latched(&guard), "the guard stays off after the answer");

        let src = make("fakesrc", "i_src");
        let guard = branch_guard_input_reporting("mix:guard_0").unwrap();
        let queue = make("queue", "i_q");
        link(&src, &guard);
        link(&guard, &queue);
        assert_eq!(contain_branch_of(&queue), None);
        assert!(!latched(&guard));
    }

    /// A multiview guard marks the branch behind it as contained, as part
    /// `multiviewer` of the mixer (#1431). An element fed by one guard and by
    /// a source with no guard (an overlay or underlay left unguarded) is not.
    #[test]
    fn an_element_behind_multiview_guards_is_contained_as_the_multiviewer() {
        let tee_src = make("fakesrc", "m_src");
        let overlay_src = make("fakesrc", "m_overlay");
        let guard = branch_guard_multiviewer("mix:mv_guard_pgm").unwrap();
        let overlay_guard = branch_guard_multiviewer("mix:mv_guard_overlay").unwrap();
        let comp = make("funnel", "m_comp");
        let sink = make("fakesink", "m_sink");
        link(&tee_src, &guard);
        link(&guard, &comp);
        link(&overlay_src, &overlay_guard);
        link(&overlay_guard, &comp);
        link(&comp, &sink);

        assert_eq!(
            contain_branch_of(&sink),
            Some(ContainedFailure {
                block_id: "mix".to_string(),
                part: Some("multiviewer".to_string()),
            })
        );
        assert!(latched(&guard) && latched(&overlay_guard));

        // The same compositor with one feed that has no guard is not contained.
        let comp = make("funnel", "u_comp");
        let guard = branch_guard_multiviewer("mix:mv_guard_u").unwrap();
        let (u_src, u_bare) = (make("fakesrc", "u_src"), make("fakesrc", "u_bare"));
        link(&u_src, &guard);
        link(&guard, &comp);
        link(&u_bare, &comp);
        assert_eq!(contain_branch_of(&comp), None);
        assert!(!latched(&guard));
    }

    /// Only what is behind a guard is contained: a source, the guard itself,
    /// a bin, and the element in front of the guard are not.
    #[test]
    fn what_is_not_behind_a_guard_is_not_contained() {
        let src = make("fakesrc", "n_src");
        let before = make("queue", "n_before");
        let guard = branch_guard_mixer_output("cons:mixer_out_guard_0").unwrap();
        let after = make("queue", "n_after");
        link(&src, &before);
        link(&before, &guard);
        link(&guard, &after);

        assert_eq!(contain_branch_of(&src), None);
        assert_eq!(contain_branch_of(&before), None);
        assert_eq!(contain_branch_of(&guard), None);
        assert_eq!(contain_branch_of(gst::Pipeline::new().upcast_ref()), None);
        assert!(!latched(&guard));
        assert!(contain_branch_of(&after).is_some());
    }

    /// With a tee in front of the guard, the guarded consumer is contained and
    /// the unguarded one is not: the shape Strom builds for a mixer output with
    /// two consumers.
    #[test]
    fn of_two_consumers_on_a_tee_only_the_guarded_one_is_contained() {
        let src = make("fakesrc", "t_src");
        let tee = make("tee", "t_tee");
        let q_guarded = make("queue", "t_q1");
        let guard = branch_guard_mixer_output("one:mixer_out_guard_0").unwrap();
        let sink_guarded = make("fakesink", "t_sink1");
        let q_plain = make("queue", "t_q2");
        let sink_plain = make("fakesink", "t_sink2");
        link(&src, &tee);
        link(&tee, &q_guarded);
        link(&q_guarded, &guard);
        link(&guard, &sink_guarded);
        link(&tee, &q_plain);
        link(&q_plain, &sink_plain);

        assert_eq!(contain_branch_of(&sink_plain), None);
        assert_eq!(contain_branch_of(&q_plain), None);
        assert!(!latched(&guard));
        assert!(contain_branch_of(&sink_guarded).is_some());
        assert!(latched(&guard));
    }

    /// An element with an input outside the guard is not contained, whatever
    /// else feeds it: a muxer that also carries audio from elsewhere.
    #[test]
    fn an_element_with_an_unguarded_input_is_not_contained() {
        let video = make("fakesrc", "m_video");
        let guard = branch_guard_mixer_output("cons:mixer_out_guard_0").unwrap();
        let audio = make("fakesrc", "m_audio");
        let mux = make("funnel", "m_mux");
        link(&video, &guard);
        link(&guard, &mux);
        link(&audio, &mux);

        assert_eq!(contain_branch_of(&mux), None);
        assert!(!latched(&guard));
    }

    /// A recording block's own guard ends the walk: its errors stay errors.
    #[test]
    fn a_consumer_with_its_own_plain_guard_is_not_contained() {
        let src = make("fakesrc", "r_src");
        let out_guard = branch_guard_mixer_output("rec:mixer_out_guard_0").unwrap();
        let own_guard = branch_guard_input("rec:video_in").unwrap();
        let muxer = make("identity", "r_mux");
        link(&src, &out_guard);
        link(&out_guard, &own_guard);
        link(&own_guard, &muxer);

        assert_eq!(contain_branch_of(&muxer), None);
        assert!(!latched(&out_guard));
    }
}
