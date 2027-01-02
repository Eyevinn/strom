//! Pictures one at a time (#2219).
//!
//! [`super::SegmentDecoder`] gives every picture of a segment at once. A
//! [`PictureStream`] hands them out singly, in presentation order, and lets at
//! most `limit` of them be outside the decoder: the appsink callback that
//! delivers the last one does not return until a picture is dropped. That
//! callback runs on the thread that feeds the decoder, so the decoder stops
//! too.
//!
//! Each segment is still fed and drained on its own, as in
//! [`super::DecoderSession::decode`], so every picture is decoded once and the
//! next segment follows the last picture of the one before.
//!
//! The callback must be woken (the stream closed) before the pipeline is
//! flushed or taken to NULL: `GstBaseSink` holds its preroll lock while it
//! renders, and both wait for that lock. So the feed thread owns the session
//! and is the only one to tear it down, after its pushes have returned.

use super::{
    feed_units, keep, lock, refuse_while_wedged, retire, retire_on_thread, DecoderSession, Demuxed,
    PipelineThreads, PoolTally,
};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// One decoded picture. It counts against the stream's limit until dropped, so
/// whoever keeps `buffer` keeps the `Picture` with it.
pub struct Picture {
    /// Which segment fed to the stream it is from, counted from 0.
    pub segment: u64,
    /// [`Demuxed::first_pts`] of that segment.
    pub first_pts: Option<u64>,
    pub pts: u64,
    pub buffer: gst::Buffer,
    pub caps: gst::Caps,
    /// Last, so that it is let go after `buffer`.
    _slot: Slot,
}

/// What [`PictureStream::next`] gives.
pub enum Next {
    Picture(Picture),
    /// Every picture of this segment has been handed out.
    SegmentEnd(u64),
    /// Nothing within the wait: no segment left, the limit is reached, or the
    /// decoder is slow or hung. A caller that holds fewer than the limit and
    /// has fed a segment gives up on a hung decoder by dropping the stream.
    Pending,
}

enum Item {
    Picture(Picture),
    SegmentEnd(u64),
}

#[derive(Default)]
struct State {
    queue: VecDeque<Item>,
    /// Pictures queued here or held by the caller.
    outstanding: usize,
    /// The segment being fed, and its `first_pts`.
    segment: u64,
    first_pts: Option<u64>,
    /// The appsink has had the end of stream of that segment.
    eos: bool,
    /// The feed thread has a segment in hand.
    busy: bool,
    /// The appsink callback waits for a picture to be dropped.
    blocked: bool,
    failed: Option<String>,
    /// The stream is dropped: nothing waits and nothing more is queued.
    closed: bool,
}

/// Holds no GStreamer object but what is queued, so the appsink callbacks that
/// keep it make no reference cycle with their pipeline.
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn wait<'a>(
        &self,
        state: std::sync::MutexGuard<'a, State>,
        most: Duration,
    ) -> std::sync::MutexGuard<'a, State> {
        self.changed
            .wait_timeout(state, most)
            .unwrap_or_else(|p| p.into_inner())
            .0
    }
}

/// A picture's place in the limit. Never dropped with the state locked.
struct Slot(Arc<Shared>);

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.0.state).outstanding -= 1;
        self.0.changed.notify_all();
    }
}

/// How often a wait with nothing to wake it looks again.
const POLL: Duration = Duration::from_millis(50);

/// A [`DecoderSession`] that hands out pictures one at a time. Dropping it
/// closes the session, without blocking the caller.
pub struct PictureStream {
    shared: Arc<Shared>,
    segments: Option<Sender<Demuxed>>,
    /// Disconnects when the feed thread has ended.
    done: Option<Receiver<()>>,
}

impl PictureStream {
    /// Take `session` over, with at most `limit` (at least 1) pictures outside
    /// its decoder. The feed thread runs as `threads`, as decoding happens on
    /// it.
    pub fn new(
        session: DecoderSession,
        threads: &PipelineThreads,
        limit: usize,
    ) -> Result<Self, String> {
        refuse_while_wedged()?;
        let shared: Arc<Shared> = Arc::default();
        let sink = session
            .pipeline
            .children()
            .into_iter()
            .find_map(|e| e.downcast::<gst_app::AppSink>().ok())
            .ok_or("no appsink")?;
        hand_out(&sink, &shared, limit.max(1), Arc::clone(&session.pool));
        let (segments, fed) = std::sync::mpsc::channel();
        let (ended, done) = std::sync::mpsc::channel::<()>();
        let feeder = Arc::clone(&shared);
        threads
            .spawn_thread("replay-stream".into(), move || {
                let _ended = ended;
                feed_segments(session, &feeder, fed);
            })
            .map_err(|e| format!("feed thread: {}", e))?;
        Ok(Self {
            shared,
            segments: Some(segments),
            done: Some(done),
        })
    }

    /// Queue a segment to decode after those fed before.
    pub fn feed(&self, segment: Demuxed) -> Result<(), String> {
        self.segments
            .as_ref()
            .and_then(|s| s.send(segment).ok())
            .ok_or_else(|| "the decode stream has ended".to_string())
    }

    /// The next picture or segment end, waiting up to `timeout`. An error is
    /// final, and comes after what was decoded before it.
    pub fn next(&self, timeout: Duration) -> Result<Next, String> {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.shared.state);
        loop {
            match state.queue.pop_front() {
                Some(Item::Picture(p)) => return Ok(Next::Picture(p)),
                Some(Item::SegmentEnd(n)) => return Ok(Next::SegmentEnd(n)),
                None => {}
            }
            if let Some(e) = &state.failed {
                return Err(e.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(Next::Pending);
            }
            state = self.shared.wait(state, deadline - now);
        }
    }

    /// Pictures queued or held by the caller.
    pub fn outstanding(&self) -> usize {
        lock(&self.shared.state).outstanding
    }
}

impl Drop for PictureStream {
    fn drop(&mut self) {
        let (queued, in_decoder) = {
            let mut state = lock(&self.shared.state);
            state.closed = true;
            let in_decoder = state.busy && !state.blocked;
            (std::mem::take(&mut state.queue), in_decoder)
        };
        self.shared.changed.notify_all();
        // Outside the lock: each picture's slot takes it.
        drop(queued);
        self.segments = None;
        // A feed thread in the decoder may never come back: count it with the
        // hung pipelines until it does.
        if let Some(done) = self.done.take().filter(|_| in_decoder) {
            retire_on_thread("replay-stream-retire", move || {
                let _ = done.recv();
            });
        }
    }
}

/// Replace the session's appsink callbacks, which collect a whole segment,
/// with ones that queue each picture and wait while `limit` are out.
fn hand_out(sink: &gst_app::AppSink, shared: &Arc<Shared>, limit: usize, pool: PoolTally) {
    let on_sample = Arc::clone(shared);
    let on_eos = Arc::clone(shared);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Flushing)?;
                let (Some(buffer), Some(caps)) = (sample.buffer_owned(), sample.caps_owned())
                else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                // Without a PTS it cannot be placed.
                let Some(pts) = buffer.pts().map(|p| p.nseconds()) else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let buffer = keep(buffer, Some(&caps), true, Some(&pool))
                    .map_err(|_| gst::FlowError::Error)?;
                drop(sample);
                let mut state = lock(&on_sample.state);
                if state.closed {
                    return Err(gst::FlowError::Flushing);
                }
                state.outstanding += 1;
                let picture = Picture {
                    segment: state.segment,
                    first_pts: state.first_pts,
                    pts,
                    buffer,
                    caps,
                    _slot: Slot(Arc::clone(&on_sample)),
                };
                state.queue.push_back(Item::Picture(picture));
                on_sample.changed.notify_all();
                // After queueing, not before: a wait here holds no picture
                // beyond the `limit`.
                state.blocked = true;
                while state.outstanding >= limit && !state.closed {
                    state = on_sample.wait(state, POLL);
                }
                state.blocked = false;
                if state.closed {
                    return Err(gst::FlowError::Flushing);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .eos(move |_| {
                lock(&on_eos.state).eos = true;
                on_eos.changed.notify_all();
            })
            .build(),
    );
}

/// The feed thread: one segment after another until the stream is dropped or
/// one fails.
fn feed_segments(mut session: DecoderSession, shared: &Shared, fed: Receiver<Demuxed>) {
    for (number, d) in (0u64..).zip(fed.iter()) {
        {
            let mut state = lock(&shared.state);
            if state.closed {
                return;
            }
            state.segment = number;
            state.first_pts = d.first_pts;
            state.eos = false;
            state.busy = true;
        }
        let result = feed_segment(&mut session, shared, d);
        let mut state = lock(&shared.state);
        state.busy = false;
        if state.closed {
            return;
        }
        match result {
            Ok(()) => state.queue.push_back(Item::SegmentEnd(number)),
            Err(e) => {
                state.failed = Some(e);
                drop(state);
                shared.changed.notify_all();
                retire(session);
                return;
            }
        }
        shared.changed.notify_all();
    }
}

/// Feed one segment and wait until the appsink has had its end of stream: the
/// flush before the next segment would throw away what is still on its way.
fn feed_segment(session: &mut DecoderSession, shared: &Shared, d: Demuxed) -> Result<(), String> {
    let flush = std::mem::replace(&mut session.used, true);
    let caps = (session.caps.as_ref() != Some(&d.caps)).then(|| d.caps.clone());
    if caps.is_some() {
        session.caps = Some(d.caps.clone());
    }
    feed_units(&session.feed, &session.errors, flush, caps, d.units)?;
    let mut state = lock(&shared.state);
    while !state.eos && !state.closed {
        if let Some(e) = session.errors.take() {
            return Err(e);
        }
        state = shared.wait(state, POLL);
    }
    session.errors.take().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::super::{
        demux_bytes, pick_decoder, session_watch, CudaContexts, FrameMemory, SegmentDecoder,
    };
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::tests::write_segments_with;
    use std::sync::atomic::Ordering;

    const WAIT: Duration = Duration::from_secs(10);
    const QUIET: Duration = Duration::from_millis(500);

    /// Four 25-picture objects with B-frames from the segment writer, of two
    /// patterns by turns, so that neighbours differ.
    fn objects() -> Vec<Vec<u8>> {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_segments_with(root.path(), "ball", "ball", false, 2);
        write_segments_with(root.path(), "smpte", "smpte", false, 2);
        ["ball", "smpte", "ball", "smpte"]
            .iter()
            .enumerate()
            .map(|(i, dir)| std::fs::read(root.path().join(format!("{dir}/seg_{i}.ts"))).unwrap())
            .collect()
    }

    fn session() -> DecoderSession {
        DecoderSession::new(
            pick_decoder(),
            FrameMemory::System,
            None,
            &PipelineThreads::Outside,
            &CudaContexts::default(),
        )
        .expect("session")
    }

    fn demux(object: &[u8], sink_caps: &gst::Caps) -> Demuxed {
        let d = demux_bytes(
            Arc::new(object.to_vec()),
            None,
            sink_caps,
            WAIT,
            &PipelineThreads::Outside,
        )
        .expect("demux");
        let pts: Vec<_> = d.units.iter().map(|u| u.pts()).collect();
        assert!(
            pts.windows(2).any(|w| w[1] < w[0]),
            "the material has no B-frames"
        );
        d
    }

    /// A stream with all of `objects` fed to it, and the count of pictures
    /// that have left its decoder.
    fn stream(
        objects: &[Vec<u8>],
        limit: usize,
    ) -> (
        PictureStream,
        Arc<std::sync::atomic::AtomicUsize>,
        gst::glib::WeakRef<gst::Pipeline>,
    ) {
        let session = session();
        let decoder_src = session
            .feed
            .peer()
            .and_then(|p| p.parent_element())
            .and_then(|e| e.static_pad("src"))
            .expect("decoder source pad");
        let decoded = session_watch::count_buffers(&decoder_src);
        let pipeline = session.pipeline.downgrade();
        let sink_caps = session.sink_caps.clone();
        let stream = PictureStream::new(session, &PipelineThreads::Outside, limit).expect("stream");
        for object in objects {
            stream.feed(demux(object, &sink_caps)).expect("fed");
        }
        (stream, decoded, pipeline)
    }

    fn picture(stream: &PictureStream) -> Picture {
        match stream.next(WAIT).expect("decoding") {
            Next::Picture(p) => p,
            Next::SegmentEnd(n) => panic!("segment {n} ended instead of a picture"),
            Next::Pending => panic!("no picture in time"),
        }
    }

    fn bytes(b: &gst::Buffer) -> Vec<u8> {
        b.map_readable().unwrap().to_vec()
    }

    #[test]
    fn a_stream_gives_each_picture_once_in_order_across_segments() {
        const LIMIT: usize = 4;
        let objects = objects();
        // What a whole-segment decode of each object gives.
        let mut whole = SegmentDecoder::new(pick_decoder());
        let want: Vec<_> = objects
            .iter()
            .map(|o| {
                whole
                    .decode(Arc::new(o.clone()), None, WAIT)
                    .expect("decode")
            })
            .collect();
        let (stream, _, _) = stream(&objects, LIMIT);
        // A window as a player keeps it: the oldest goes when it is full.
        let mut held = VecDeque::new();
        for (segment, want) in want.iter().enumerate() {
            assert_eq!(want.frames.len(), 25, "segment {segment}");
            for (i, (pts, buffer)) in want.frames.iter().enumerate() {
                if held.len() == LIMIT {
                    held.pop_front();
                }
                let got = picture(&stream);
                assert_eq!(got.segment, segment as u64, "picture {i}");
                assert_eq!(got.pts, *pts, "segment {segment} picture {i}");
                assert_eq!(got.first_pts, want.first_pts);
                assert_eq!(got.caps, want.caps);
                assert!(
                    bytes(&got.buffer) == bytes(buffer),
                    "segment {segment} picture {i} differs"
                );
                held.push_back(got);
                assert!(stream.outstanding() <= LIMIT);
            }
            held.clear();
            match stream.next(WAIT).expect("decoding") {
                Next::SegmentEnd(n) => assert_eq!(n, segment as u64),
                _ => panic!("segment {segment}: more than 25 pictures, or no end"),
            }
        }
        assert!(matches!(stream.next(QUIET), Ok(Next::Pending)));
    }

    #[test]
    fn a_stream_stops_its_decoder_while_the_limit_is_out() {
        const LIMIT: usize = 4;
        let objects = objects();
        let (stream, decoded, _) = stream(&objects[..2], LIMIT);
        let mut held: VecDeque<Picture> = (0..LIMIT).map(|_| picture(&stream)).collect();
        // Nothing more, and the decoder has put out no more either.
        assert!(matches!(stream.next(QUIET), Ok(Next::Pending)));
        assert_eq!(stream.outstanding(), LIMIT);
        assert_eq!(decoded.load(Ordering::Relaxed), LIMIT);
        // One let go, one more comes.
        for more in 1..=30 {
            held.pop_front();
            held.push_back(picture_or_end(&stream));
            assert_eq!(stream.outstanding(), LIMIT);
            assert!(decoded.load(Ordering::Relaxed) <= LIMIT + more);
        }
        assert!(matches!(stream.next(QUIET), Ok(Next::Pending)));
        assert_eq!(decoded.load(Ordering::Relaxed), LIMIT + 30);
    }

    /// [`picture`] that steps over a segment end.
    fn picture_or_end(stream: &PictureStream) -> Picture {
        loop {
            match stream.next(WAIT).expect("decoding") {
                Next::Picture(p) => return p,
                Next::SegmentEnd(_) => {}
                Next::Pending => panic!("no picture in time"),
            }
        }
    }

    #[test]
    fn dropping_a_blocked_stream_closes_its_decoder() {
        let objects = objects();
        let (stream, _, pipeline) = stream(&objects[..1], 2);
        let held = [picture(&stream), picture(&stream)];
        assert!(matches!(stream.next(QUIET), Ok(Next::Pending)));
        let started = Instant::now();
        drop(stream);
        assert!(started.elapsed() < Duration::from_secs(1));
        while pipeline.upgrade().is_some() {
            assert!(started.elapsed() < WAIT, "the decoder pipeline is alive");
            std::thread::sleep(Duration::from_millis(10));
        }
        // What the caller holds outlives the stream.
        assert!(held.iter().all(|p| !bytes(&p.buffer).is_empty()));
    }
}
