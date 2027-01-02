//! What a player lets go of when playback has ended (#1939): a clip stopped at
//! its out with none queued ([`ReplayTimeline::ended`]). Once that has held
//! for [`SETTLE`], the decoded window goes, all but the picture shown, and the
//! decode workers close their decoders, which frees their pools. Both are
//! freed on the release thread. Nothing is decoded until the next command,
//! which decodes the window again (`decoded_budget` does not: it leaves the
//! group ended), or a change of the source's trim, which decodes it for the
//! new picture and frees it again. A cued or paused player keeps its window,
//! and an export is left alone.

use super::holding::{OpenDecoder, Parked, SETTLE};
use super::release::{Counted, Retired};
use super::*;

/// Where the scheduler stands with an ended group.
#[derive(Default)]
pub(super) struct EndedWindow {
    /// When the player was first seen ended.
    since: Option<Instant>,
    /// The window has been handed over.
    freed: bool,
    /// The line after the frees has been logged.
    said: bool,
    /// The source's offset when the window was freed.
    offset: i64,
}

impl FrameStore {
    /// Take everything out, leaving `shown` in a store that is otherwise
    /// empty. Its segment stays listed, so that its layout and a hole after it
    /// still find the picture, and is marked to be decoded again.
    fn take_all_but(&mut self, shown: Option<TaiFrame>) -> FrameStore {
        let mut kept = FrameStore {
            bytes_per_s: self.bytes_per_s,
            ..Default::default()
        };
        if let Some((ft, b)) = shown {
            let segment = self
                .segments
                .iter()
                .filter(|(_, d)| d.first <= ft && ft <= d.last)
                .map(|(k, _)| *k)
                .max();
            if let Some(k) = segment {
                let only = DecodedSegment {
                    first: ft,
                    last: ft,
                    bytes: b.size() as u64,
                };
                kept.segments.insert(k, only);
                if let Some(caps) = self.layouts.get(&k) {
                    kept.layouts.insert(k, caps.clone());
                }
                kept.stub = Some(k);
            }
            kept.frames.insert(ft, b);
        }
        std::mem::replace(self, kept)
    }
}

impl ReplayPlayer {
    /// Whether playback has ended for this player. Never for an export.
    fn playback_ended(&self) -> bool {
        self.clips.is_empty() && self.timeline.ended()
    }

    /// Called by the scheduler, with the lane shown and whether another is on
    /// its way. `true`: the group has ended and nothing is to be decoded.
    pub(super) fn rest_if_ended(
        &self,
        window: &mut EndedWindow,
        lane: &Arc<Lane>,
        switching: bool,
    ) -> bool {
        if switching || !self.playback_ended() {
            *window = EndedWindow::default();
            return false;
        }
        let offset = lane.stats().offset_ns();
        if window.freed && window.offset != offset {
            // The source was trimmed: the cursor shows another picture.
            *window = EndedWindow::default();
        }
        if window.freed {
            let freed = self.holding.release_waiting.load(Ordering::Relaxed) == 0
                && self.transition_bytes.load(Ordering::Relaxed) == 0
                && self.holding.worker_decoders.load(Ordering::Relaxed) == 0;
            if freed && !window.said {
                window.said = true;
                self.log_holding("ended");
            }
            return true;
        }
        let since = *window.since.get_or_insert_with(Instant::now);
        // Decode on until the picture to keep is there.
        let Some(shown) = self.shown_in(lane) else {
            return false;
        };
        if since.elapsed() >= SETTLE && lock(&lane.inflight).is_empty() {
            self.free_window(lane, shown);
            window.freed = true;
            window.offset = offset;
        }
        true
    }

    /// The picture of `lane`'s store at or before the cursor, the one the
    /// output shows. `None`: not decoded yet. `Some(None)`: there is none to
    /// keep.
    fn shown_in(&self, lane: &Arc<Lane>) -> Option<Option<TaiFrame>> {
        let (cursor, _) = self.timeline.cursor_now()?;
        let t = cursor.saturating_sub(lane.stats().offset_ns());
        // The segments the picture comes from: the one that covers the time,
        // or the one before a hole.
        let listed = lane.store().segments_in(t, t.saturating_add(1));
        let hold = lane.store().hold().filter(|h| h.holds(t));
        let decoded = lock(&lane.decoded);
        let waiting = listed
            .iter()
            .chain(hold.iter().map(|h| &h.seg))
            .any(|s| !decoded.is_decoded(s.start_ns));
        if waiting {
            return None;
        }
        let frame = decoded.frames.range(..=t).next_back();
        Some(frame.map(|(ft, b)| (*ft, b.clone())))
    }

    /// Hand `lane`'s decoded window but `shown` to the release thread, and ask
    /// the workers for their decoders.
    fn free_window(&self, lane: &Arc<Lane>, shown: Option<TaiFrame>) {
        // Listed first, so that its pictures are not read as spare buffers
        // meanwhile.
        let parked = Arc::new(Mutex::new(FrameStore::default()));
        self.holding.note_waiting(&parked);
        let bytes = {
            let mut decoded = lock_waits::lock(Waited::Decoded, &lane.decoded);
            let old = decoded.take_all_but(shown);
            let held: u64 = old.segments.values().map(|d| d.bytes).sum();
            let kept: u64 = decoded.segments.values().map(|d| d.bytes).sum();
            lane.stats()
                .cached_segments
                .store(decoded.segments.len() as u64, Ordering::Relaxed);
            *lock(&parked) = old;
            held.saturating_sub(kept)
        };
        let counted = Counted::new(&self.transition_bytes, bytes);
        self.hand_over(vec![Box::new(Parked {
            store: parked,
            _counted: counted,
        })]);
        self.decoder_closes.fetch_add(1, Ordering::Release);
    }

    /// Called by a decode worker asked to close its decoder: hand it to the
    /// release thread, unless playback goes on again.
    pub(super) fn close_ended_decoder(
        &self,
        decoder: &mut SegmentDecoder,
        open: &mut Option<OpenDecoder>,
    ) {
        if self.playback_ended() {
            self.close_decoder(decoder, open);
        }
    }

    /// Hand a decode worker's decoder, if it has one open, to the release
    /// thread. `true` when it had.
    pub(super) fn close_decoder(
        &self,
        decoder: &mut SegmentDecoder,
        open: &mut Option<OpenDecoder>,
    ) -> bool {
        let Some(session) = decoder.take_session() else {
            return false;
        };
        // Counted as open until it is closed.
        let mut batch: Vec<Retired> = vec![Box::new(session)];
        if let Some(counted) = open.take() {
            batch.push(Box::new(counted));
        }
        self.hand_over(batch);
        true
    }
}
