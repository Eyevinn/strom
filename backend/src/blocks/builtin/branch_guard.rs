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

use crate::blocks::BlockBuildError;
use gst::glib;
use gst::prelude::*;
use gstreamer as gst;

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
    }

    impl BranchGuard {
        fn chain(&self, buffer: gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
            if self.failed.load(Ordering::Relaxed) {
                return Ok(gst::FlowSuccess::Ok);
            }
            match self.srcpad.push(buffer) {
                Ok(success) => Ok(success),
                Err(gst::FlowError::Flushing) => Err(gst::FlowError::Flushing),
                Err(err) => {
                    if !self.failed.swap(true, Ordering::SeqCst) {
                        warn!(
                            "{}: recording branch returned {:?}; its input is dropped from now on and the source keeps running",
                            self.obj().name(),
                            err
                        );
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
