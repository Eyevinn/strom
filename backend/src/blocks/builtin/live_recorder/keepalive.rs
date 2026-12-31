//! Keeping every track of a live recording moving.
//!
//! The muxer is a live aggregator, so a quiet track does not stop it. But it
//! only finishes a fragment once each stream has reached the fragment's end,
//! and a stream's position only moves with its data. A quiet video therefore
//! keeps every other track in memory until it returns. GAP events move a quiet
//! track's position on without data, so fragments keep being written.
//!
//! One thread per recorder looks at the tracks every [`POLL`]. It holds weak
//! references only and returns once the muxer is gone.
//!
//! The buffer probe on each track is the hot path: atomics only.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How often the keepalive thread looks at the tracks.
const POLL: Duration = Duration::from_millis(100);

/// A track counts as quiet after this long without a buffer. Well above the
/// gap between two audio buffers or two video frames, and above a WHIP
/// jitter buffer's normal hiccups.
const QUIET: Duration = Duration::from_millis(500);

/// GAPs stop this far short of where the track's data would be by now, so a
/// buffer still in flight is not overtaken by a GAP that claims its time.
const GAP_MARGIN: gst::ClockTime = gst::ClockTime::from_mseconds(300);

/// How long a lag measurement counts. The lag is the smallest measured over
/// the last one to two windows: a measurement comes out too high on a
/// reordered frame or a moment of backpressure. A lag that really grew is
/// underestimated until the windows pass, so a GAP never reaches past a buffer
/// that is still arriving (see `Track::fill_gap`).
const LAG_WINDOW: Duration = Duration::from_secs(5);

/// The most lag a GAP makes room for. A GAP held back further would keep the
/// other tracks in memory for that long on every stall.
const MAX_LAG: gst::ClockTime = gst::ClockTime::from_seconds(5);

/// A connected track that has had no caps by the time another track has carried
/// data for this long is released from the muxer, which cannot write its header
/// until every pad has caps. Generous on purpose: a WHIP guest's video has been
/// seen arriving 7–9 s after their audio, and a track released here is not
/// recorded at all. The queues in front of the muxer hold the early tracks for
/// longer than this (see `TRACK_QUEUE_TIME`), so waiting holds nothing upstream.
pub const NO_DATA_TIMEOUT: Duration = Duration::from_secs(20);

const NONE: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

impl TrackKind {
    pub fn name(self) -> &'static str {
        match self {
            TrackKind::Video => "video",
            TrackKind::Audio => "audio",
        }
    }
}

/// A GAP worked out from where a track stands, not yet sent.
struct PlannedGap {
    /// Where the GAP starts and ends, in segment time (ns).
    start: u64,
    position: u64,
    /// The `segment_generation` they were worked out in.
    generation: u64,
}

/// One track of the recording, shared by its probes and the keepalive thread.
pub struct Track {
    pub label: String,
    pub kind: TrackKind,
    input: gst::glib::WeakRef<gst::Element>,
    queue: gst::glib::WeakRef<gst::Element>,
    /// The muxer pad this track holds, set when the flow starts.
    mux_pad: Mutex<Option<gst::glib::WeakRef<gst::Pad>>>,
    epoch: Instant,
    has_caps: AtomicBool,
    /// Out of the recording: the input drops everything.
    retired: AtomicBool,
    /// Milliseconds since `epoch` when the queue last took a buffer. 0 = never.
    last_buffer_ms: AtomicU64,
    /// Milliseconds since `epoch` when a buffer last arrived, kept or dropped.
    last_seen_ms: AtomicU64,
    /// End of the last buffer, in the track's segment time (ns).
    last_end_ns: AtomicU64,
    /// DTS (else PTS) of the last buffer that arrived, kept or dropped, in
    /// segment time (ns). Decode order, so it only moves forward.
    last_seen_ts_ns: AtomicU64,
    /// End of the GAPs sent so far, in segment time (ns). A buffer that starts
    /// before it arrived too late: its time is already declared empty.
    gap_until_ns: AtomicU64,
    /// Video only: a buffer was dropped, so drop until the next keyframe.
    wait_keyframe: AtomicBool,
    /// The queue's input segment, from its sink pad's segment events.
    segment: Mutex<Option<gst::FormattedSegment<gst::ClockTime>>>,
    /// How often the mapping of `segment` has changed. Read and written only
    /// with `segment` locked.
    segment_generation: AtomicU64,
}

impl Track {
    pub fn new(
        label: String,
        kind: TrackKind,
        input: &gst::Element,
        queue: &gst::Element,
    ) -> Arc<Self> {
        Arc::new(Track {
            label,
            kind,
            input: input.downgrade(),
            queue: queue.downgrade(),
            mux_pad: Mutex::new(None),
            epoch: Instant::now(),
            has_caps: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            last_buffer_ms: AtomicU64::new(0),
            last_seen_ms: AtomicU64::new(0),
            last_end_ns: AtomicU64::new(NONE),
            last_seen_ts_ns: AtomicU64::new(NONE),
            gap_until_ns: AtomicU64::new(0),
            wait_keyframe: AtomicBool::new(false),
            segment: Mutex::new(None),
            segment_generation: AtomicU64::new(0),
        })
    }

    /// Where a stop sends this track's EOS.
    pub fn queue_sink_pad(&self) -> Option<gst::glib::WeakRef<gst::Pad>> {
        self.queue
            .upgrade()?
            .static_pad("sink")
            .map(|p| p.downgrade())
    }

    pub fn is_connected(&self) -> bool {
        self.mux_pad.lock().unwrap().is_some()
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
    }

    /// Connected to the muxer and not taken out of the recording.
    fn is_open(&self) -> bool {
        self.is_connected() && !self.is_retired()
    }

    /// Take a refused video track, which has been recorded, out of the
    /// recording. It is ended in the muxer only while another of `tracks` is
    /// recording or may yet: ending the last one would end the muxer, and with
    /// it the pipeline, while the source still runs (#931). The last one is
    /// left open, and the stop finishes the file.
    pub fn end_refused(&self, tracks: &[Arc<Track>]) {
        // Retired first, so that two tracks refused at the same time cannot
        // each count on the other.
        self.retire();
        if tracks.iter().any(|t| t.is_open()) {
            self.end_in_muxer();
        }
    }

    pub fn mark_caps(&self) {
        self.last_buffer_ms.store(
            self.epoch.elapsed().as_millis().max(1) as u64,
            Ordering::SeqCst,
        );
        self.has_caps.store(true, Ordering::SeqCst);
    }

    /// Request a muxer pad for this track and link its queue to it, if the
    /// track's input is linked. Called once, before the flow leaves NULL.
    pub fn connect_to_muxer(&self, block_id: &str, mux: &gst::Element, template: &str) {
        let linked = self
            .input
            .upgrade()
            .and_then(|i| i.static_pad("sink"))
            .is_some_and(|p| p.is_linked());
        if !linked {
            info!(
                "Live Recorder {}: {} is not connected, so it gets no muxer pad",
                block_id, self.label
            );
            return;
        }
        let Some(queue_src) = self.queue.upgrade().and_then(|q| q.static_pad("src")) else {
            return;
        };
        let Some(pad) = mux.request_pad_simple(template) else {
            error_no_pad(block_id, &self.label);
            return;
        };
        if let Err(e) = queue_src.link(&pad) {
            warn!(
                "Live Recorder {}: could not link {} to the muxer: {:?}",
                block_id, self.label, e
            );
            mux.release_request_pad(&pad);
            return;
        }
        *self.mux_pad.lock().unwrap() = Some(pad.downgrade());
    }

    /// Take the track out of the recording: the muxer stops waiting for it and
    /// its input drops what it is sent. Only for a track the muxer has had
    /// nothing from. Once `isofmp4mux` has started, it goes on waiting for a
    /// released pad and writes nothing more; use [`Track::end_in_muxer`].
    pub fn release_from_muxer(&self, mux: &gst::Element) {
        self.retire();
        let Some(pad) = self
            .mux_pad
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|p| p.upgrade())
        else {
            return;
        };
        if let Some(peer) = pad.peer() {
            let _ = peer.unlink(&pad);
        }
        mux.release_request_pad(&pad);
    }

    /// Take a track that has been recorded out of the recording: its input
    /// drops what it is sent, and EOS ends its stream in the muxer, which keeps
    /// the pad and writes the other tracks on. The EOS goes in at the queue,
    /// behind what the track has already delivered.
    pub fn end_in_muxer(&self) {
        self.retire();
        if !self.is_connected() {
            return;
        }
        let Some(queue_sink) = self.queue.upgrade().and_then(|q| q.static_pad("sink")) else {
            return;
        };
        if !queue_sink.send_event(gst::event::Eos::new()) {
            warn!(
                "Live Recorder: {} refused the EOS that would end its track — the recording may stall",
                self.label
            );
        }
    }

    /// The input's drop and caps-query probes, and the queue's position probes.
    pub fn install_probes(self: &Arc<Self>) {
        if let Some(input_sink) = self.input.upgrade().and_then(|i| i.static_pad("sink")) {
            // Without it, a retired track's branch would answer upstream with
            // not-linked, which stops a source that feeds other blocks through a tee.
            // Flushes still pass: they carry pad state the branch needs.
            let track = Arc::clone(self);
            input_sink.add_probe(
                gst::PadProbeType::BUFFER
                    | gst::PadProbeType::BUFFER_LIST
                    | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |_pad, info| {
                    if !track.retired.load(Ordering::Relaxed) {
                        return gst::PadProbeReturn::Ok;
                    }
                    // Events are discarded with Handled: before GStreamer 1.24.8 a
                    // probe that drops an event has it freed twice.
                    match info.data {
                        Some(gst::PadProbeData::Event(_)) => gst::PadProbeReturn::Handled,
                        _ => gst::PadProbeReturn::Drop,
                    }
                },
            );

            // Answer caps queries here, as the input did before its parser was
            // linked: any caps, and what cannot be recorded is refused with a
            // message when its caps arrive. Passed on, a query reaches the
            // muxer, which once it has caps answers with exactly those, including
            // fields the encoder added itself (vtenc's chroma-site). The encoder
            // then refuses its own input caps, and a converter in front of it that
            // cannot renegotiate fails with not-negotiated, which stops the source.
            input_sink.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_pad, info| match info
                .query_mut()
                .map(|q| q.view_mut())
            {
                Some(gst::QueryViewMut::Caps(q)) => {
                    let caps = q.filter_owned().unwrap_or_else(gst::Caps::new_any);
                    q.set_result(&caps);
                    gst::PadProbeReturn::Handled
                }
                // The same for ACCEPT_CAPS: the parser behind the input refuses a
                // codec it was not built for before its caps event arrives, which
                // would stop the source with not-negotiated (#931).
                Some(gst::QueryViewMut::AcceptCaps(q)) => {
                    q.set_result(true);
                    gst::PadProbeReturn::Handled
                }
                _ => gst::PadProbeReturn::Ok,
            });
        }

        let Some(queue_sink) = self.queue.upgrade().and_then(|q| q.static_pad("sink")) else {
            return;
        };

        // An ALLOCATION query is serialized: the queue holds it until it has
        // drained, then the muxer holds it until it can aggregate, which is not
        // before every track has caps. An encoder asks one before its first
        // buffer, so a late track would stop the early ones at their source, and
        // through a tee every other user of that source. The muxer allocates
        // nothing for its inputs, so answer here with no proposal.
        queue_sink.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_pad, info| match info
            .query_mut()
            .map(|q| q.view_mut())
        {
            Some(gst::QueryViewMut::Allocation(_)) => gst::PadProbeReturn::Handled,
            _ => gst::PadProbeReturn::Ok,
        });

        let track = Arc::clone(self);
        queue_sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
            if let Some(gst::PadProbeData::Event(event)) = info.data.as_ref() {
                if let gst::EventView::Segment(segment) = event.view() {
                    if let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>() {
                        let mut current = track.segment.lock().unwrap();
                        if current.as_ref().is_some_and(|c| !same_mapping(c, segment)) {
                            // Positions kept in the old segment's time mean nothing
                            // in the new one. A restart at 0 would otherwise have
                            // every buffer dropped as behind the last GAP.
                            track.last_end_ns.store(NONE, Ordering::Relaxed);
                            track.gap_until_ns.store(0, Ordering::Relaxed);
                            track.last_seen_ts_ns.store(NONE, Ordering::Relaxed);
                            // And a GAP planned in them must not be sent.
                            track.segment_generation.fetch_add(1, Ordering::Relaxed);
                        }
                        *current = Some(segment.clone());
                    }
                }
            }
            gst::PadProbeReturn::Ok
        });

        let track = Arc::clone(self);
        queue_sink.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() else {
                return gst::PadProbeReturn::Ok;
            };
            let Some(pts) = buffer.pts() else {
                return gst::PadProbeReturn::Ok;
            };
            let pts = pts.nseconds();
            let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
            let ts = buffer.dts().map_or(pts, |d| d.nseconds());
            track.last_seen_ts_ns.store(ts, Ordering::Relaxed);
            // Release: the keepalive reads the arrival time first, then a
            // timestamp at least as new as the one that arrived then.
            track.last_seen_ms.store(
                track.epoch.elapsed().as_millis().max(1) as u64,
                Ordering::Release,
            );

            // Its time was already declared empty by a GAP.
            if pts < track.gap_until_ns.load(Ordering::Relaxed) {
                if track.kind == TrackKind::Video {
                    track.wait_keyframe.store(true, Ordering::Relaxed);
                }
                return gst::PadProbeReturn::Drop;
            }
            if track.wait_keyframe.load(Ordering::Relaxed) {
                if !keyframe {
                    return gst::PadProbeReturn::Drop;
                }
                track.wait_keyframe.store(false, Ordering::Relaxed);
            }

            let end = pts + buffer.duration().map(|d| d.nseconds()).unwrap_or(0);
            track.last_end_ns.store(end, Ordering::Relaxed);
            track.last_buffer_ms.store(
                track.epoch.elapsed().as_millis().max(1) as u64,
                Ordering::Relaxed,
            );
            gst::PadProbeReturn::Ok
        });
    }

    /// The video has gone quiet. What comes back may be delta frames against
    /// frames that never reached the file, so drop until a keyframe, and ask
    /// upstream for one now: an encoder in the flow then answers with its next
    /// frame instead of the next scheduled keyframe, up to a GOP later.
    fn wait_for_keyframe(&self) {
        self.wait_keyframe.store(true, Ordering::Relaxed);
        self.request_keyframe();
    }

    /// Ask upstream for a keyframe.
    fn request_keyframe(&self) {
        if let Some(pad) = self.queue.upgrade().and_then(|q| q.static_pad("sink")) {
            pad.push_event(
                gst_video::UpstreamForceKeyUnitEvent::builder()
                    .all_headers(true)
                    .build(),
            );
        }
    }

    /// The segment the track's data is in.
    fn segment(&self) -> Option<gst::FormattedSegment<gst::ClockTime>> {
        self.segment.lock().unwrap().clone()
    }

    /// How far the last buffer that arrived ran behind the pipeline's running
    /// time when it arrived, with `running_time` taken at `now_ms`. None when
    /// no buffer has arrived since `since_ms`.
    fn arrival_lag(
        &self,
        running_time: gst::ClockTime,
        now_ms: u64,
        since_ms: u64,
    ) -> Option<(u64, gst::ClockTime)> {
        let seen_ms = self.last_seen_ms.load(Ordering::Acquire);
        if seen_ms <= since_ms {
            return None;
        }
        let ts = self.last_seen_ts_ns.load(Ordering::Relaxed);
        if ts == NONE {
            return None;
        }
        let data_time = self
            .segment()?
            .to_running_time(gst::ClockTime::from_nseconds(ts))?;
        let arrived_at = running_time.saturating_sub(gst::ClockTime::from_mseconds(
            now_ms.saturating_sub(seen_ms),
        ));
        Some((seen_ms, arrived_at.saturating_sub(data_time)))
    }

    /// Buffers are arriving, but behind the GAPs already sent, so they are
    /// dropped. The track is catching up, not quiet: another GAP would only
    /// move the line it has to catch up to.
    fn catching_up(&self, now_ms: u64) -> bool {
        let seen_ms = now_ms.saturating_sub(self.last_seen_ms.load(Ordering::Relaxed));
        let seen_ts = self.last_seen_ts_ns.load(Ordering::Relaxed);
        seen_ms < QUIET.as_millis() as u64
            && seen_ts != NONE
            && seen_ts < self.gap_until_ns.load(Ordering::Relaxed)
    }

    /// DTS (else PTS) of the last buffer to arrive, if one arrived within
    /// [`QUIET`] of `now_ms`.
    fn arriving_ts(&self, now_ms: u64) -> Option<u64> {
        let seen_ms = self.last_seen_ms.load(Ordering::Acquire);
        if seen_ms == 0 || now_ms.saturating_sub(seen_ms) >= QUIET.as_millis() as u64 {
            return None;
        }
        let ts = self.last_seen_ts_ns.load(Ordering::Relaxed);
        (ts != NONE).then_some(ts)
    }

    /// Send a GAP from where the track stands to where its data would be by
    /// `running_time`: less its `lag` and the margin. Returns whether one went
    /// out.
    fn fill_gap(&self, running_time: gst::ClockTime, lag: gst::ClockTime) -> bool {
        self.plan_gap(running_time, lag)
            .is_some_and(|gap| self.send_gap(gap))
    }

    /// The GAP [`Track::fill_gap`] would send, if any.
    fn plan_gap(&self, running_time: gst::ClockTime, lag: gst::ClockTime) -> Option<PlannedGap> {
        let target = running_time.checked_sub(GAP_MARGIN + lag)?;
        let (segment, generation) = {
            let segment = self.segment.lock().unwrap();
            let generation = self.segment_generation.load(Ordering::Relaxed);
            (segment.clone()?, generation)
        };
        let position = segment.position_from_running_time(target)?;
        let last_end = self.last_end_ns.load(Ordering::Relaxed);
        let gap_until = self.gap_until_ns.load(Ordering::Relaxed);
        let start = match (last_end, gap_until) {
            (NONE, 0) => return None,
            (NONE, g) => g,
            (e, g) => e.max(g),
        };
        let mut position = position.nseconds();
        // Buffers are still arriving, only dropped while the video waits for a
        // keyframe. Their time is not empty: a GAP past them would drop the
        // keyframe too, and every frame after it until the lag estimate caught
        // up with a lag that grew.
        if let Some(arriving) = self.arriving_ts(self.epoch.elapsed().as_millis() as u64) {
            position = position.min(arriving);
        }
        if position <= start {
            return None;
        }
        Some(PlannedGap {
            start,
            position,
            generation,
        })
    }

    /// Send a planned GAP, unless the segment has changed since it was
    /// planned. Returns whether it went out.
    fn send_gap(&self, planned: PlannedGap) -> bool {
        let PlannedGap {
            start,
            position,
            generation,
        } = planned;
        let Some(queue) = self.queue.upgrade() else {
            return false;
        };
        // Only a track with nothing waiting is quiet. A track whose queue holds
        // buffers is being held back by the muxer, and its upstream thread may be
        // parked in a push into that queue, holding the stream lock this event
        // would wait for.
        if queue.property::<u32>("current-level-buffers") > 0 {
            return false;
        }
        let Some(queue_sink) = queue.static_pad("sink") else {
            return false;
        };
        let gap = gst::event::Gap::builder(gst::ClockTime::from_nseconds(start))
            .duration(gst::ClockTime::from_nseconds(position - start))
            .build();
        {
            // The segment probe resets `gap_until_ns` under this lock, so a
            // position in the old segment's time cannot be stored after it
            // (#1447). Not held for the send: the probe takes it with the pad's
            // stream lock held, which the send waits for.
            let _segment = self.segment.lock().unwrap();
            if self.segment_generation.load(Ordering::Relaxed) != generation {
                return false;
            }
            self.gap_until_ns.store(position, Ordering::Relaxed);
        }
        queue_sink.send_event(gap)
    }
}

/// Whether two segments put the same timestamp at the same running time.
fn same_mapping(
    a: &gst::FormattedSegment<gst::ClockTime>,
    b: &gst::FormattedSegment<gst::ClockTime>,
) -> bool {
    a.start() == b.start()
        && a.base() == b.base()
        && a.offset() == b.offset()
        && a.rate() == b.rate()
}

/// How far a track's data runs behind the pipeline's running time: the
/// smallest lag measured in the current and the previous [`LAG_WINDOW`]. A
/// program behind a mixer and an encoder with lookahead runs a second or more
/// behind; a GAP up to the running time would claim time its data has not
/// reached yet, and the data would be dropped when it came.
#[derive(Default)]
struct Lag {
    current: Option<gst::ClockTime>,
    previous: Option<gst::ClockTime>,
    window_start: Option<Instant>,
    /// Arrival time (ms since the track's epoch) of the last buffer measured.
    last_ms: u64,
}

impl Lag {
    fn add(&mut self, lag: gst::ClockTime) {
        let now = Instant::now();
        if self
            .window_start
            .is_none_or(|start| now.duration_since(start) >= LAG_WINDOW)
        {
            // A window with no measurement (the track was quiet) keeps the
            // one before it.
            if self.current.is_some() {
                self.previous = self.current.take();
            }
            self.window_start = Some(now);
        }
        self.current = Some(self.current.map_or(lag, |c| c.min(lag)));
    }

    fn get(&self) -> gst::ClockTime {
        let lag = match (self.current, self.previous) {
            (Some(c), Some(p)) => c.min(p),
            (Some(l), None) | (None, Some(l)) => l,
            (None, None) => gst::ClockTime::ZERO,
        };
        lag.min(MAX_LAG)
    }
}

/// Whether releasing `track`, which has delivered nothing, would end the muxer:
/// no other connected track is still recording or may yet. Ending the muxer
/// ends the pipeline while the sources still run (#2044), so such a track is
/// kept, and the stop finishes the file.
fn release_would_end_muxer(track: &Arc<Track>, tracks: &[Arc<Track>]) -> bool {
    !tracks
        .iter()
        .any(|other| !Arc::ptr_eq(other, track) && other.is_open())
}

fn error_no_pad(block_id: &str, label: &str) {
    tracing::error!(
        "Live Recorder {}: the muxer refused a pad for {} — it will not be recorded",
        block_id,
        label
    );
}

/// Start the keepalive thread for one recorder.
pub fn spawn(block_id: &str, mux: &gst::Element, tracks: Vec<Arc<Track>>) {
    let mux = mux.downgrade();
    let thread_block_id = block_id.to_string();
    let spawned = std::thread::Builder::new()
        .name(format!("liverec-{}", block_id))
        .spawn(move || run(&thread_block_id, mux, &tracks));
    if let Err(e) = spawned {
        tracing::error!(
            "Live Recorder {}: could not start the keepalive thread: {} — a quiet video will hold the other tracks in memory",
            block_id,
            e
        );
    }
}

fn run(block_id: &str, mux: gst::glib::WeakRef<gst::Element>, tracks: &[Arc<Track>]) {
    let mut first_data: Option<Instant> = None;
    let mut quiet_reported = vec![false; tracks.len()];
    let mut asked_on_return = vec![false; tracks.len()];
    let mut lags: Vec<Lag> = tracks.iter().map(|_| Lag::default()).collect();

    loop {
        std::thread::sleep(POLL);
        let Some(mux) = mux.upgrade() else {
            return;
        };
        if first_data.is_none() && tracks.iter().any(|t| t.has_caps.load(Ordering::SeqCst)) {
            first_data = Some(Instant::now());
        }
        let running_time = mux.current_running_time();

        for (((track, reported), asked_on_return), lag) in tracks
            .iter()
            .zip(quiet_reported.iter_mut())
            .zip(asked_on_return.iter_mut())
            .zip(lags.iter_mut())
        {
            if !track.is_connected() || track.is_retired() {
                continue;
            }

            if !track.has_caps.load(Ordering::SeqCst) {
                let waited_out = first_data.is_some_and(|t| t.elapsed() >= NO_DATA_TIMEOUT);
                // Otherwise kept: it may still arrive, and the stop drain ends it.
                if waited_out && !release_would_end_muxer(track, tracks) {
                    warn!(
                        "Live Recorder {}: {} has carried nothing for {}s while other tracks record — recording without it",
                        block_id,
                        track.label,
                        NO_DATA_TIMEOUT.as_secs()
                    );
                    track.release_from_muxer(&mux);
                }
                continue;
            }

            let now_ms = track.epoch.elapsed().as_millis() as u64;
            if let Some((seen_ms, measured)) =
                running_time.and_then(|rt| track.arrival_lag(rt, now_ms, lag.last_ms))
            {
                lag.last_ms = seen_ms;
                lag.add(measured);
            }
            let quiet_ms = now_ms.saturating_sub(track.last_buffer_ms.load(Ordering::Relaxed));
            if quiet_ms < QUIET.as_millis() as u64 {
                if *reported {
                    info!("Live Recorder {}: {} is back", block_id, track.label);
                    *reported = false;
                }
                *asked_on_return = false;
                continue;
            }
            let Some(running_time) = running_time else {
                continue;
            };
            // Asking for a keyframe now would get one that is dropped too.
            if track.catching_up(now_ms) {
                continue;
            }
            // Video is arriving again but everything so far was a delta, dropped
            // while waiting for a keyframe. An encoder that went on encoding
            // through the stall used up the first request, so ask once more.
            let seen_ms = now_ms.saturating_sub(track.last_seen_ms.load(Ordering::Relaxed));
            if *reported
                && !*asked_on_return
                && seen_ms < QUIET.as_millis() as u64
                && track.wait_keyframe.load(Ordering::Relaxed)
            {
                track.request_keyframe();
                *asked_on_return = true;
            }
            if track.fill_gap(running_time, lag.get()) && !*reported {
                if track.kind == TrackKind::Video {
                    track.wait_for_keyframe();
                }
                info!(
                    "Live Recorder {}: {} has been quiet for {}ms — recording the other tracks past it",
                    block_id, track.label, quiet_ms
                );
                *reported = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A video track on a running `queue`, with its probes, in a segment that
    /// starts at running time 0 and with data up to 2 s.
    fn video_track() -> (gst::Pipeline, gst::Pad, Arc<Track>) {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let input = gst::ElementFactory::make("identity").build().unwrap();
        let queue = gst::ElementFactory::make("queue").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .property("sync", false)
            .build()
            .unwrap();
        pipeline.add_many([&input, &queue, &sink]).unwrap();
        queue.link(&sink).unwrap();
        let track = Track::new("video".into(), TrackKind::Video, &input, &queue);
        track.install_probes();
        pipeline.set_state(gst::State::Playing).unwrap();

        let pad = queue.static_pad("sink").unwrap();
        assert!(pad.send_event(gst::event::StreamStart::new("video")));
        send_segment(&pad, gst::ClockTime::ZERO);
        // Set rather than pushed: a buffer still in the queue would hold the
        // GAP back, and whether it has left is up to the queue's thread.
        track.last_end_ns.store(
            gst::ClockTime::from_seconds(2).nseconds(),
            Ordering::Relaxed,
        );
        (pipeline, pad, track)
    }

    /// Give `track` a muxer pad, as `connect_to_muxer` does. Any pad serves:
    /// these tests have no muxer.
    fn connect(track: &Track, pad: &gst::Pad) {
        *track.mux_pad.lock().unwrap() = Some(pad.downgrade());
    }

    /// A connected video track with caps, as `video_track` builds it, beside a
    /// connected audio track that has had none.
    fn video_and_silent_audio() -> (gst::Pipeline, Vec<Arc<Track>>) {
        let (pipeline, pad, video) = video_track();
        connect(&video, &pad);
        video.mark_caps();
        let input = gst::ElementFactory::make("identity").build().unwrap();
        let queue = gst::ElementFactory::make("queue").build().unwrap();
        let audio = Track::new("audio".into(), TrackKind::Audio, &input, &queue);
        connect(&audio, &queue.static_pad("sink").unwrap());
        (pipeline, vec![video, audio])
    }

    /// The video is refused and ended in the muxer while the audio has had
    /// nothing: releasing the audio then would end the muxer (#2044).
    #[test]
    fn a_silent_track_is_kept_when_its_release_would_end_the_muxer() {
        let (pipeline, tracks) = video_and_silent_audio();
        let (video, audio) = (&tracks[0], &tracks[1]);
        video.end_refused(&tracks);
        assert!(video.is_retired());

        assert!(
            release_would_end_muxer(audio, &tracks),
            "the silent audio would be released, which ends the muxer"
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn a_silent_track_is_released_while_another_track_records() {
        let (pipeline, tracks) = video_and_silent_audio();

        assert!(!release_would_end_muxer(&tracks[1], &tracks));
        pipeline.set_state(gst::State::Null).unwrap();
    }

    fn send_segment(pad: &gst::Pad, base: gst::ClockTime) {
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_base(base);
        assert!(pad.send_event(gst::event::Segment::new(&segment)));
    }

    /// The keepalive thread works a GAP out, the source restarts its timestamps
    /// under a new segment, and only then does the thread go on (#1447).
    #[test]
    fn a_gap_from_the_old_segment_does_not_outlive_a_new_one() {
        let (pipeline, pad, track) = video_track();
        let now = gst::ClockTime::from_seconds(4);
        let planned = track
            .plan_gap(now, gst::ClockTime::ZERO)
            .expect("a GAP for the quiet video");

        send_segment(&pad, now);
        let sent = track.send_gap(planned);

        assert_eq!(
            track.gap_until_ns.load(Ordering::Relaxed),
            0,
            "a position in the old segment survived the new one"
        );
        let mut buffer = gst::Buffer::new();
        let b = buffer.get_mut().unwrap();
        b.set_pts(gst::ClockTime::ZERO);
        b.set_duration(gst::ClockTime::from_mseconds(33));
        pad.chain(buffer).unwrap();
        assert_eq!(
            track.last_end_ns.load(Ordering::Relaxed),
            gst::ClockTime::from_mseconds(33).nseconds(),
            "the restarted video was dropped"
        );
        assert!(!sent, "a GAP from the old segment was sent");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// A segment that maps timestamps as the one before does, as a sticky event
    /// sent again, leaves a planned GAP good.
    #[test]
    fn a_gap_is_sent_when_the_segment_keeps_its_mapping() {
        let (pipeline, pad, track) = video_track();
        let planned = track
            .plan_gap(gst::ClockTime::from_seconds(4), gst::ClockTime::ZERO)
            .expect("a GAP for the quiet video");

        send_segment(&pad, gst::ClockTime::ZERO);

        assert!(track.send_gap(planned));
        assert_eq!(
            track.gap_until_ns.load(Ordering::Relaxed),
            (gst::ClockTime::from_seconds(4) - GAP_MARGIN).nseconds()
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
