//! A boundary element at a recording block's input, so a failing recording
//! branch does not stop the source that feeds it.
//!
//! A source with several consumers feeds them through a `tee`. The tee hands
//! each branch's flow return back upstream, and only `NOT_LINKED` is tolerated
//! there. A recording branch that answers `ERROR` (a muxer refusing a buffer) or
//! `NOT_NEGOTIATED` therefore stopped the source and every other branch with it
//! (#759, #1075, #962).
//!
//! [`branch_guard_input`] makes a small pass-through element, `StromBranchGuard`,
//! to stand where the branch's input `identity` stood. It answers upstream `OK`
//! for anything its own branch refuses. After the first such refusal it drops
//! its input for the rest of the run, so no more buffers go into a failed
//! muxer. Restarting a failed recording is not decided and is not done here.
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
//! failing return, once, after which the branch drops.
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

use crate::blocks::BlockBuildError;
use gst::glib;
use gst::glib::subclass::prelude::ObjectSubclassIsExt;
use gst::prelude::*;
use gstreamer as gst;
use std::sync::atomic::Ordering;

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
/// - `FLUSHING` passes as it is and is not a failure. It is the normal answer
///   while the branch flushes or changes state, and upstream has to see it to
///   stop pushing. Containing it would also latch the branch off after any
///   flush.
/// - Every other return (`ERROR`, `NOT_NEGOTIATED`, `NOT_SUPPORTED`, `EOS`,
///   `NOT_LINKED`) is a failure of this branch: upstream gets `OK`, and the
///   branch drops its input from then on.
pub(crate) fn branch_guard_input(name: &str) -> Result<gst::Element, BlockBuildError> {
    let guard: BranchGuard = glib::Object::builder().property("name", name).build();
    Ok(guard.upcast())
}

/// [`branch_guard_input`], and when the guard latches it also posts one warning
/// on the bus, from the element named `name`. The text says the input was
/// contained and stays off until the flow restarts. The element name is the
/// event's `source`, so it starts with the block instance id.
pub(crate) fn branch_guard_input_reporting(name: &str) -> Result<gst::Element, BlockBuildError> {
    let guard: BranchGuard = glib::Object::builder().property("name", name).build();
    guard.imp().report.store(true, Ordering::Relaxed);
    Ok(guard.upcast())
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
    Ok(guard)
}

/// What the warning of a reporting guard says.
const CONTAINED_TEXT: &str =
    "The input was contained after a failure in the block and stays off until the flow restarts";

mod imp {
    use super::*;
    use gst::subclass::prelude::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::LazyLock;
    use tracing::warn;

    pub struct BranchGuard {
        sinkpad: gst::Pad,
        srcpad: gst::Pad,
        /// Set once the branch has failed. The buffers after it are dropped.
        failed: AtomicBool,
        /// Post a bus warning when the branch fails. Set once, at build time.
        pub(super) report: AtomicBool,
    }

    impl BranchGuard {
        /// Tell the bus, once, that this input is contained. Runs on the
        /// streaming thread at the latch only.
        fn post_contained(&self, err: gst::FlowError) {
            let element = self.obj().upcast_ref::<gst::Element>().clone();
            gst::element_warning!(
                element,
                gst::StreamError::Failed,
                ("{}", CONTAINED_TEXT),
                ["the branch returned {:?}", err]
            );
        }

        fn chain(&self, buffer: gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
            if self.failed.load(Ordering::Relaxed) {
                return Ok(gst::FlowSuccess::Ok);
            }
            match self.srcpad.push(buffer) {
                Ok(success) => Ok(success),
                Err(gst::FlowError::Flushing) => Err(gst::FlowError::Flushing),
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

        fn build(name: &str, report: bool) -> Self {
            gst::init().unwrap();
            let guard = if report {
                branch_guard_input_reporting(name)
            } else {
                branch_guard_input(name)
            }
            .expect("guard builds");
            let bus = gst::Bus::new();
            guard.set_bus(Some(&bus));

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
            guard
                .set_state(gst::State::Paused)
                .expect("guard goes to PAUSED");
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

    /// `FLUSHING` goes upstream as it is and is not a failure: the branch is
    /// not latched off, and the buffer after the flush reaches it. With the
    /// containing arm applied to `FLUSHING` the first assertion would see `OK`.
    #[test]
    fn flushing_is_passed_upstream_and_does_not_latch() {
        let h = Harness::new("guard_flushing");
        h.set_branch_answer(ANSWER_FLUSHING);
        assert_eq!(h.push(), Err(gst::FlowError::Flushing));
        assert_eq!(h.push(), Err(gst::FlowError::Flushing));
        assert_eq!(h.reached_branch(), 2);

        h.set_branch_answer(ANSWER_OK);
        assert_eq!(h.push(), Ok(gst::FlowSuccess::Ok));
        assert_eq!(h.reached_branch(), 3);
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
}
