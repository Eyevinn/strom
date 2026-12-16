//! A boundary at a recording block's input, so a failing recording branch does
//! not stop the source that feeds it.
//!
//! A source with several consumers feeds them through a `tee`. The tee hands
//! each branch's flow return back upstream, and only `NOT_LINKED` is tolerated
//! there. A recording branch that answers `ERROR` (a muxer refusing a buffer) or
//! `NOT_NEGOTIATED` therefore stopped the source and every other branch with it
//! (#759, #1075, #962).
//!
//! [`contain_branch_failures`] takes the input `identity` of a recording branch
//! and makes its sink pad answer upstream `OK` for anything its own branch
//! refuses. After the first such refusal the branch drops its input for the rest
//! of the run, so no more buffers go into a failed muxer. Restarting a failed
//! recording is not decided and is not done here.
//!
//! How it works, and why not a probe: a probe runs before the push and never
//! sees the return value, so it cannot turn a downstream error into `OK`. The
//! flow return is only visible to whoever called `gst_pad_push`. So the sink
//! pad's chain function pushes the buffer out of the identity's src pad itself
//! and maps the result. That replaces `identity`'s own chain function, which for
//! a plain pass-through does nothing the push does not; events and queries still
//! go through the element as before.
//!
//! The buffer path costs one relaxed atomic load, one weak-reference upgrade
//! and the push. It takes no lock, allocates nothing and logs nothing. The one
//! log line is written on the failing return, once, after which the branch
//! drops.
//!
//! State is per input: the flag lives in the closure of the pad it guards, so
//! nothing is shared between blocks or flows.
//!
//! Reused by Recorder, and through `build_ts_passthrough` by Live Recorder's TS
//! mode. TAMS Output builds on the same call.

use crate::blocks::BlockBuildError;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::warn;

/// Contain the failures of the branch behind `input`, an `identity`.
///
/// `label` names the input in the one log line, for example the block instance
/// id with the track. It must not carry a URI or any other secret.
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
pub(crate) fn contain_branch_failures(
    input: &gst::Element,
    label: &str,
) -> Result<(), BlockBuildError> {
    let sink_pad = input.static_pad("sink").ok_or_else(|| {
        BlockBuildError::ElementCreation(format!("{label}: input has no sink pad"))
    })?;
    let src_pad = input.static_pad("src").ok_or_else(|| {
        BlockBuildError::ElementCreation(format!("{label}: input has no src pad"))
    })?;

    // Weak: the closure lives as long as the sink pad, which the element owns.
    let src_weak = src_pad.downgrade();
    let failed = Arc::new(AtomicBool::new(false));
    let label = label.to_string();

    // The default chain-list function calls this once per buffer, so a buffer
    // list is covered too.
    sink_pad.set_chain_function(move |_pad, _parent, buffer| {
        if failed.load(Ordering::Relaxed) {
            return Ok(gst::FlowSuccess::Ok);
        }
        let Some(src) = src_weak.upgrade() else {
            return Err(gst::FlowError::Flushing);
        };
        match src.push(buffer) {
            Ok(success) => Ok(success),
            Err(gst::FlowError::Flushing) => Err(gst::FlowError::Flushing),
            Err(err) => {
                if !failed.swap(true, Ordering::SeqCst) {
                    warn!(
                        "{}: recording branch returned {:?}; its input is dropped from now on and the source keeps running",
                        label, err
                    );
                }
                Ok(gst::FlowSuccess::Ok)
            }
        }
    });
    Ok(())
}
