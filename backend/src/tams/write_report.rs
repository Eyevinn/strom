//! What an offline write of TAMS Output reports when it ends (#1619):
//! one [`StromEvent::TamsWriteFinished`] per block and pipeline run.
//!
//! A block has one TAMS flow chain (MPEG-TS) or one per essence (MP4), each
//! with its own segmenter and uploader. Each chain holds a [`ChainWrite`], all
//! of them sharing the block's [`WriteReport`].
//!
//! - **Complete**: every chain reached end of stream and registered every
//!   segment it opened. A chain that ends with no segment opened fails the
//!   write.
//! - **Failed**: sent at once when a segment cannot be uploaded (after the
//!   uploader's retries) or written. Nothing more is written or parked.
//! - **Neither**: the flow was stopped before its end of stream, or a stop
//!   handed a finished segment to the drainer (see [`WriteReport::abandon`]).
//!   An upload that fails while the uploader finishes after such a stop still
//!   ends the write as failed.
//!
//! The state belongs to one built block, so nothing here is shared by flows.

use crate::events::EventBroadcaster;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use strom_types::events::TamsWriteResult;
use strom_types::{FlowId, StromEvent};

struct State {
    /// Chains that have not completed yet.
    chains_left: usize,
    /// Start and end (TAI ns) of what was registered.
    range: Option<(u64, u64)>,
    sent: bool,
}

/// The end-of-write report of one block, shared by its chains.
pub struct WriteReport {
    block_id: String,
    tams_source_id: String,
    tams_flow_id: String,
    failed: AtomicBool,
    abandoned: AtomicBool,
    state: Mutex<State>,
}

impl WriteReport {
    pub fn new(
        block_id: String,
        tams_source_id: String,
        tams_flow_id: String,
        chains: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            block_id,
            tams_source_id,
            tams_flow_id,
            failed: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            state: Mutex::new(State {
                chains_left: chains,
                range: None,
                sent: false,
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The write has failed: nothing more is to be written.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// A finished segment was left to the drainer (the flow is stopping), so
    /// this run cannot tell that the write is complete.
    pub fn abandon(&self) {
        self.abandoned.store(true, Ordering::Release);
    }

    /// A segment `[start_ns, end_ns)` was registered.
    pub fn registered(&self, start_ns: u64, end_ns: u64) {
        let mut state = self.state();
        state.range = Some(match state.range {
            Some((start, end)) => (start.min(start_ns), end.max(end_ns)),
            None => (start_ns, end_ns),
        });
    }

    /// End the write as failed. The first reason is the one reported.
    pub fn fail(&self, events: &EventBroadcaster, flow_id: FlowId, reason: &str) {
        self.failed.store(true, Ordering::Release);
        self.send(events, flow_id, &mut self.state(), Some(reason.to_string()));
    }

    /// One chain has all of its write registered.
    fn chain_complete(&self, events: &EventBroadcaster, flow_id: FlowId) {
        let mut state = self.state();
        state.chains_left = state.chains_left.saturating_sub(1);
        if state.chains_left == 0 && !self.abandoned.load(Ordering::Acquire) {
            self.send(events, flow_id, &mut state, None);
        }
    }

    fn send(
        &self,
        events: &EventBroadcaster,
        flow_id: FlowId,
        state: &mut State,
        reason: Option<String>,
    ) {
        if std::mem::replace(&mut state.sent, true) {
            return;
        }
        events.broadcast(StromEvent::TamsWriteFinished {
            flow_id,
            block_id: self.block_id.clone(),
            tams_source_id: self.tams_source_id.clone(),
            tams_flow_id: self.tams_flow_id.clone(),
            timerange: state
                .range
                .map(|(start, end)| crate::tams::client::format_timerange(start, end)),
            result: if reason.is_some() {
                TamsWriteResult::Failed
            } else {
                TamsWriteResult::Complete
            },
            reason,
        });
    }
}

/// One chain's part of a [`WriteReport`].
pub struct ChainWrite {
    pub report: Arc<WriteReport>,
    /// Segments the segmenter has opened; each is to be registered.
    opened: AtomicU64,
    /// Every essence of the chain reached end of stream.
    ended: AtomicBool,
}

impl ChainWrite {
    pub fn new(report: Arc<WriteReport>) -> Arc<Self> {
        Arc::new(Self {
            report,
            opened: AtomicU64::new(0),
            ended: AtomicBool::new(false),
        })
    }

    pub fn segment_opened(&self) {
        self.opened.fetch_add(1, Ordering::AcqRel);
    }

    pub fn end_of_stream(&self) {
        self.ended.store(true, Ordering::Release);
    }

    /// The chain's uploader has done all it will, with `registered` segments
    /// registered. Says nothing unless the chain reached end of stream.
    pub fn uploads_done(&self, events: &EventBroadcaster, flow_id: FlowId, registered: u64) {
        if !self.ended.load(Ordering::Acquire) || self.report.abandoned.load(Ordering::Acquire) {
            return;
        }
        let opened = self.opened.load(Ordering::Acquire);
        if opened == 0 {
            self.report
                .fail(events, flow_id, "the input ended with no media to write");
        } else if registered < opened {
            let reason = format!(
                "{} of {} segments could not be written",
                opened - registered,
                opened
            );
            self.report.fail(events, flow_id, &reason);
        } else {
            self.report.chain_complete(events, flow_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast::Receiver;

    fn report(chains: usize) -> (Arc<WriteReport>, EventBroadcaster, Receiver<StromEvent>) {
        let events = EventBroadcaster::with_capacity(8);
        let rx = events.subscribe();
        let report = WriteReport::new("tams".into(), "source".into(), "flow".into(), chains);
        (report, events, rx)
    }

    fn ended_chain(report: &Arc<WriteReport>, opened: u64) -> Arc<ChainWrite> {
        let chain = ChainWrite::new(report.clone());
        for _ in 0..opened {
            chain.segment_opened();
        }
        chain.end_of_stream();
        chain
    }

    fn finished(rx: &mut Receiver<StromEvent>) -> (Option<String>, TamsWriteResult) {
        match rx.try_recv() {
            Ok(StromEvent::TamsWriteFinished {
                timerange, result, ..
            }) => (timerange, result),
            other => panic!("no TamsWriteFinished: {:?}", other),
        }
    }

    #[test]
    fn complete_once_every_chain_is_with_the_union_of_their_ranges() {
        let (report, events, mut rx) = report(2);
        let flow = FlowId::new_v4();
        report.registered(2_000_000_000, 3_000_000_000);
        ended_chain(&report, 1).uploads_done(&events, flow, 1);
        assert!(rx.try_recv().is_err(), "one chain is still writing");
        report.registered(1_000_000_000, 2_000_000_000);
        ended_chain(&report, 1).uploads_done(&events, flow, 1);
        assert_eq!(
            finished(&mut rx),
            (Some("[1:0_3:0)".to_string()), TamsWriteResult::Complete)
        );
    }

    #[test]
    fn failed_is_sent_once_and_never_followed_by_complete() {
        let (report, events, mut rx) = report(1);
        let flow = FlowId::new_v4();
        report.fail(&events, flow, "first");
        report.fail(&events, flow, "second");
        ended_chain(&report, 1).uploads_done(&events, flow, 1);
        assert_eq!(finished(&mut rx), (None, TamsWriteResult::Failed));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_segment_that_was_never_registered_fails_the_write() {
        let (report, events, mut rx) = report(1);
        ended_chain(&report, 3).uploads_done(&events, FlowId::new_v4(), 2);
        assert_eq!(finished(&mut rx).1, TamsWriteResult::Failed);
    }

    #[test]
    fn a_chain_that_ends_with_no_media_fails_the_write() {
        for chains in [1, 2] {
            let (report, events, mut rx) = report(chains);
            let flow = FlowId::new_v4();
            if chains == 2 {
                report.registered(1_000_000_000, 2_000_000_000);
                ended_chain(&report, 1).uploads_done(&events, flow, 1);
            }
            ended_chain(&report, 0).uploads_done(&events, flow, 0);
            match rx.try_recv() {
                Ok(StromEvent::TamsWriteFinished { result, reason, .. }) => {
                    assert_eq!(result, TamsWriteResult::Failed);
                    assert_eq!(
                        reason.as_deref(),
                        Some("the input ended with no media to write")
                    );
                }
                other => panic!("no TamsWriteFinished: {:?}", other),
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn nothing_is_said_without_end_of_stream_or_after_a_hand_back() {
        let (report, events, mut rx) = report(1);
        let flow = FlowId::new_v4();
        ChainWrite::new(report.clone()).uploads_done(&events, flow, 0);
        report.abandon();
        ended_chain(&report, 2).uploads_done(&events, flow, 1);
        ended_chain(&report, 1).uploads_done(&events, flow, 1);
        assert!(rx.try_recv().is_err());
    }
}
