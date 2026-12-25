//! Cut encoded streams into segment files at scheduled running times, and close
//! each file as soon as the first frame after its end has arrived.
//!
//! `splitmuxsink` decides whether a GOP starts a new file only once that GOP is
//! complete, that is when the keyframe after it has arrived
//! (`check_completed_gop` / `handle_gathered_gop` / `need_new_fragment` in
//! gst-plugins-good `gst/multifile/gstsplitmuxsink.c`). The file that ends at a
//! split is therefore finalized one whole GOP after its last frame. TAMS
//! Output knows where each segment ends (the next point on its TAI grid, with
//! a keyframe requested there), so it splits itself: the first keyframe at or
//! after the split point closes the open file at once.
//!
//! Each fragment is muxed by its own small pipeline (`appsrc`s → muxer →
//! `filesink`), outside the flow's pipeline, so finishing a file (EOS through
//! the muxer, waiting for the sink) never holds the flow's streaming threads.
//! The flow's pipeline ends each essence in an `appsink`; [`Segmenter::push`]
//! routes every buffer into the fragment it belongs to by its running time.
//!
//! - The **reference** essence (video if any, otherwise the first audio)
//!   decides where a fragment starts: at its first keyframe whose running time
//!   is at or after the scheduled split.
//! - Other essences follow by running time. A buffer at or past a scheduled
//!   split that the reference has not reached yet is held until the reference
//!   decides (the keyframe may come late, or not at all if the encoder ignored
//!   the request), as long as the reference lags it by at most
//!   [`MAX_HOLD_NS`]: a video encoder with lookahead delivers its frames well
//!   after the audio of the same time. Before the reference's first keyframe,
//!   other essences are held whatever the lag (bounded in number), since the
//!   first fragment starts there. A fragment that has been split off stays
//!   open until every other essence has passed the split, so a lagging audio
//!   track still ends up in the right file; a track that lags more than
//!   [`MAX_LAG_NS`] is not waited for.
//!
//! An essence may deliver its first buffer after the reference has opened a
//! fragment: the video's first keyframe can beat the audio encoder's first
//! frame. A muxer built then would have no pad for it, so it is not built
//! until every essence has caps or has ended, and what is written meanwhile is
//! kept. At about real time the wait ends once the reference is
//! [`MAX_LAG_NS`] into the fragment. A split does not end it: a fragment split
//! off while still waiting stays open for an essence that has delivered
//! nothing, until the reference is [`MAX_LAG_NS`] past the split or the next
//! split comes. An essence with no caps by then starts in a later fragment
//! (#1755).
//!
//! Those bounds are in running time and assume the essences arrive at about
//! real time. A file written faster than that (offline mode) has no such
//! pacing, so one essence can be several segments ahead of another: it uses
//! [`Skew::UNPACED`], with wider bounds, where every split-off fragment stays
//! open until the others have passed its split, and the wait for an essence's
//! caps has no bound in running time (#1639).

use crate::tams::uploader::{FragmentReady, PadMediaEnd};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

/// The PID of the PCR in an MPEG-TS segment. It carries nothing else, and no
/// track's fixed PID reaches it.
const TS_PCR_PID: i32 = 0x100;

/// Longest a fragment waits for EOS out of its muxer before it is torn down.
const FINISH_TIMEOUT: Duration = Duration::from_secs(3);

/// Longest a split-off fragment waits for the other essences to pass the
/// split, measured on the reference's running time.
pub const MAX_LAG_NS: u64 = 1_000_000_000;

/// How far ahead of the reference another essence's buffers are held for a
/// split the reference has not reached yet. Larger than the latency of a
/// video encoder with lookahead; past it the reference is taken to have
/// stalled, and held buffers go to the open fragment.
pub const MAX_HOLD_NS: u64 = 5_000_000_000;

/// How long the reference may stay without data, measured on the running
/// time of the other essences' buffers held for it, before the segmenter
/// reports it (#937). No timer thread: the span is what the media itself shows.
pub const REFERENCE_WAIT_NS: u64 = MAX_HOLD_NS;

/// How far apart the essences of an [`Skew::UNPACED`] segmenter may run, in
/// running time, before a lagging one is no longer waited for. Each segment in
/// that span keeps a muxing pipeline open.
const UNPACED_SKEW_NS: u64 = 10_000_000_000;

/// How far apart the essences of one segmenter may run, and what that costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Skew {
    /// [`MAX_LAG_NS`] in [`Skew::LIVE`].
    max_lag_ns: u64,
    /// [`MAX_HOLD_NS`] in [`Skew::LIVE`].
    max_hold_ns: u64,
    /// Keep every split-off fragment open until the other essences have passed
    /// its split, also one that has not delivered yet, and wait without a
    /// running-time bound to build a fragment's muxer ([`Mux::Waiting`]).
    /// Otherwise at most one waits: the next split closes it, and a buffer
    /// that comes for it later goes into the fragment after it; and the muxer
    /// waits for an essence's caps only until the reference is `max_lag_ns`
    /// into the open fragment, or `max_lag_ns` past the split of a split-off
    /// one.
    keep_closing: bool,
}

impl Skew {
    /// Essences that arrive at about real time.
    pub const LIVE: Skew = Skew {
        max_lag_ns: MAX_LAG_NS,
        max_hold_ns: MAX_HOLD_NS,
        keep_closing: false,
    };
    /// Essences that arrive as fast as their sources and encoders let them.
    pub const UNPACED: Skew = Skew {
        max_lag_ns: UNPACED_SKEW_NS,
        max_hold_ns: UNPACED_SKEW_NS,
        keep_closing: true,
    };
}

/// Most buffers held per essence.
const MAX_HELD: usize = 1000;

/// Most reference buffers held back for frames that come later in decode
/// order but earlier in presentation (B-frames), see [`Inner::reorder`].
/// More than an encoder's reorder depth; a hole that stays longer (frames
/// lost upstream) is written as it is.
const MAX_REORDER: usize = 16;

/// What the segmenter hands the owner when it opens a fragment.
pub struct OpenRequest<'a> {
    /// Index of the fragment (0, 1, ...), for the file name.
    pub fragment_id: u32,
    /// Running time of the fragment's first (reference) buffer.
    pub running_time_ns: u64,
    /// The fragment's first reference sample (buffer, caps and segment).
    pub sample: &'a gst::Sample,
    /// The `appsink` that received it (clock and base time of the flow).
    pub element: &'a gst::Element,
}

/// The owner's answer to an [`OpenRequest`].
pub struct OpenDecision {
    /// File to write the new fragment to.
    pub location: PathBuf,
    /// The fragment this one ends, ready to upload once its file is complete.
    pub prev_ready: Option<FragmentReady>,
    /// Running time at which the new fragment is to end.
    pub next_split_ns: Option<u64>,
    /// The flow time (TAI, nanoseconds) of the new fragment's first reference
    /// buffer. When set, the finished file's timestamps are rewritten to the
    /// flow time at 90 kHz modulo 2^33 (see [`crate::tams::ts_rebase`]); only
    /// for MPEG-TS. `None`: the file keeps the muxer's timestamps.
    pub rebase_to_ns: Option<u64>,
}

/// How one essence enters each fragment's muxer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MuxStream {
    /// Name of the muxer sink pad to request, e.g. `sink_66` (MPEG-TS PID 66).
    /// `None`: the muxer picks.
    pub pad_name: Option<String>,
    /// ISO 639 language code, sent as a `language-code` tag (MPEG-TS writes
    /// it as the stream's ISO 639 language descriptor).
    pub language: Option<String>,
    /// Name of the block input this essence comes in on (e.g. `video_in_0`),
    /// for the warning when the reference carries no data. `None`: the
    /// essence's index is named instead.
    pub input: Option<String>,
}

pub type OpenFn = Box<dyn FnMut(OpenRequest<'_>) -> OpenDecision + Send>;
pub type DeliverFn = Box<dyn Fn(FragmentReady) + Send>;

/// One open segment file.
struct Fragment {
    id: u32,
    mux: Mux,
    location: PathBuf,
    rebase: Option<Rebase>,
}

/// A fragment's muxing pipeline.
enum Mux {
    /// Not built yet: an essence has neither caps nor EOS, and a muxer built
    /// now would have no pad for it. It is built when the last essence
    /// delivers or ends, when the reference reaches `until_ns` while the
    /// fragment is the open one, when the fragment is finished (the lag limit
    /// or the next split once split off, a stop, teardown), or past
    /// [`MAX_HELD`] buffers of one essence, with the essences that have caps
    /// by then.
    Waiting {
        /// Running time of the reference at which the wait ends
        /// (`u64::MAX` with [`Skew::keep_closing`]).
        until_ns: u64,
        /// What was written to the fragment, as (essence, sample), in order.
        samples: Vec<(usize, gst::Sample)>,
        /// Buffers in `samples` per essence.
        count: Vec<usize>,
    },
    /// One `appsrc` per essence whose caps were known when it was built.
    Running {
        pipeline: gst::Pipeline,
        srcs: Vec<Option<gst_app::AppSrc>>,
    },
    /// It could not be built after the fragment had opened.
    Failed,
}

/// How a finished fragment's timestamps are put on the flow timeline.
#[derive(Debug, Clone, Copy)]
struct Rebase {
    /// Flow time (TAI, nanoseconds) of the fragment's first reference buffer.
    tai_start_ns: u64,
    /// MPEG-TS PID of the reference essence, when its pad was named.
    pid: Option<u16>,
}

/// A fragment that has been split off but waits for other essences to pass
/// the split.
struct Closing {
    fragment: Fragment,
    split_ns: u64,
    ready: Option<FragmentReady>,
}

struct Inner {
    reference: usize,
    caps: Vec<Option<gst::Caps>>,
    /// Latest running time seen per essence.
    pos: Vec<Option<u64>>,
    eos: Vec<bool>,
    /// Non-reference buffers waiting for the reference to decide a split.
    held: Vec<VecDeque<(u64, gst::Sample)>>,
    current: Option<Fragment>,
    /// Split-off fragments, oldest first; at most one with [`Skew::LIVE`].
    closing: VecDeque<Closing>,
    skew: Skew,
    pending_split: Option<u64>,
    next_fragment_id: u32,
    /// After a stop drain nothing more is written.
    stopped: bool,
    /// Reference buffers not written yet, in decode order, with their
    /// presentation interval in running time: a frame whose presentation
    /// leaves a hole before it (a P-frame ahead of its B-frames) waits until
    /// the hole is filled. A stop then never leaves a fragment that ends on a
    /// P-frame whose B-frames the encoder never delivered, so where its media
    /// ends (from presentation times) is what the file holds.
    reorder: VecDeque<(u64, u64, gst::Sample)>,
    /// End of the reference's written presentation, in running time.
    ref_end: Option<u64>,
    /// Held buffers at or past a split written to the fragment before it,
    /// because the reference lagged more than [`MAX_HOLD_NS`].
    late_flushes: u64,
    /// The reference has delivered a buffer (a keyframe or not).
    reference_seen: bool,
    /// Running time of the first non-reference buffer that arrived while the
    /// reference had delivered nothing: where the bounded wait began.
    wait_from: Option<u64>,
    /// The "reference has no data" warning was posted and the reference has
    /// not started recording since.
    empty_reference_warned: bool,
    on_open: OpenFn,
}

impl Inner {
    /// Every essence has caps or has ended, so a muxer built now has a pad for
    /// each essence that can still deliver.
    fn every_essence_known(&self) -> bool {
        self.caps
            .iter()
            .zip(&self.eos)
            .all(|(caps, eos)| caps.is_some() || *eos)
    }
}

/// Where a finished fragment goes: its pipeline is waited on and torn down on
/// a separate thread, then its [`FragmentReady`] (if any) is delivered.
struct FinishJob {
    pipeline: gst::Pipeline,
    location: PathBuf,
    rebase: Option<Rebase>,
    ready: Option<FragmentReady>,
    done: Option<mpsc::SyncSender<()>>,
}

pub struct Segmenter {
    label: String,
    muxer_factory: &'static str,
    mpegts: bool,
    media_end: Vec<Arc<PadMediaEnd>>,
    /// Per essence: muxer pad name and stream tags.
    mux_streams: Vec<MuxStream>,
    inner: Mutex<Inner>,
    finisher: Mutex<Option<mpsc::Sender<FinishJob>>>,
    /// Offline mode: called at end of stream (see [`Self::set_on_end`]).
    on_end: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Jobs handed to the finisher and not finished yet. It takes them one
    /// at a time, each up to [`FINISH_TIMEOUT`], so a stop drain waits for
    /// as many of them as are queued.
    finishing: Arc<AtomicUsize>,
    /// Every buffer routed to a fragment, muxed or not: (fragment id,
    /// essence, running time).
    #[cfg(test)]
    written: Mutex<Vec<(u32, usize, u64)>>,
    /// Every buffer handed to a fragment's muxer, in the same form.
    #[cfg(test)]
    muxed: Mutex<Vec<(u32, usize, u64)>>,
}

/// Running time of a sample's PTS (or DTS when it has none).
fn running_time_ns(sample: &gst::Sample) -> Option<u64> {
    let buf = sample.buffer()?;
    let ts = buf.pts().or(buf.dts())?;
    match sample.segment() {
        Some(seg) => seg
            .downcast_ref::<gst::ClockTime>()
            .and_then(|s| s.to_running_time(ts))
            .map(|t| t.nseconds()),
        None => Some(ts.nseconds()),
    }
}

impl Segmenter {
    /// One input per entry in `streams` (how that essence enters each
    /// fragment's muxer: a named pad, so a track keeps a fixed MPEG-TS PID even
    /// in a fragment that lacks an earlier track, and a language), of which
    /// `reference` decides the splits. One
    /// [`PadMediaEnd`] per essence in `media_end` tracks where the written
    /// media ends. `on_open` is called with the segmenter locked, on the
    /// reference's streaming thread; `deliver` on the finisher thread.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        label: String,
        muxer_factory: &'static str,
        mpegts: bool,
        streams: Vec<MuxStream>,
        reference: usize,
        media_end: Vec<Arc<PadMediaEnd>>,
        on_open: OpenFn,
        deliver: DeliverFn,
    ) -> Arc<Self> {
        let essences = streams.len();
        let (tx, rx) = mpsc::channel::<FinishJob>();
        let thread_label = label.clone();
        let finishing = Arc::new(AtomicUsize::new(0));
        let thread_finishing = finishing.clone();
        let spawned = std::thread::Builder::new()
            .name("tams-finish".into())
            .spawn(move || {
                for job in rx {
                    finish(&thread_label, job, &deliver);
                    let queued = thread_finishing.fetch_sub(1, Ordering::AcqRel) - 1;
                    debug!(
                        "TAMS {}: segment done, {} queued on the finisher",
                        thread_label, queued
                    );
                }
            });
        if let Err(e) = &spawned {
            error!("TAMS {}: cannot start the segment finisher: {}", label, e);
        }
        Arc::new(Self {
            label,
            muxer_factory,
            mpegts,
            media_end,
            mux_streams: streams,
            inner: Mutex::new(Inner {
                reference,
                caps: vec![None; essences],
                pos: vec![None; essences],
                eos: vec![false; essences],
                held: (0..essences).map(|_| VecDeque::new()).collect(),
                current: None,
                closing: VecDeque::new(),
                skew: Skew::LIVE,
                pending_split: None,
                next_fragment_id: 0,
                stopped: false,
                late_flushes: 0,
                reference_seen: false,
                wait_from: None,
                empty_reference_warned: false,
                reorder: VecDeque::new(),
                ref_end: None,
                on_open,
            }),
            finisher: Mutex::new(spawned.ok().map(|_| tx)),
            on_end: Mutex::new(None),
            finishing,
            #[cfg(test)]
            written: Mutex::new(Vec::new()),
            #[cfg(test)]
            muxed: Mutex::new(Vec::new()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How far apart the essences may run ([`Skew::LIVE`] until set). Set it
    /// before the first buffer.
    pub fn set_skew(&self, skew: Skew) {
        self.lock().skew = skew;
    }

    /// Fragments handed to the finisher and not delivered yet. Takes no lock.
    pub fn finishing(&self) -> usize {
        self.finishing.load(Ordering::Acquire)
    }

    /// Stand in for `queued` fragments on the finisher.
    #[cfg(test)]
    pub(crate) fn set_finishing(&self, queued: usize) {
        self.finishing.store(queued, Ordering::Release);
    }

    /// A buffer of essence `idx` arrived at the `appsink` `element`.
    pub fn push(&self, idx: usize, sample: gst::Sample, element: &gst::Element) {
        let mut g = self.lock();
        if g.stopped || idx >= g.caps.len() {
            return;
        }
        if let Some(caps) = sample.caps() {
            if g.caps[idx].as_ref().map(|c| c.as_ref()) != Some(caps) {
                g.caps[idx] = Some(caps.to_owned());
                self.start_waiting_muxers(&mut g);
            }
        }
        let Some(rt) = running_time_ns(&sample) else {
            return;
        };
        if idx == g.reference {
            g.reference_seen = true;
            self.push_reference(&mut g, sample, rt, element);
        } else {
            self.warn_if_reference_empty(&mut g, rt, element);
            self.push_other(&mut g, idx, sample, rt);
        }
    }

    /// The reference has delivered nothing while another essence's media
    /// spans [`REFERENCE_WAIT_NS`]: post one element warning naming the
    /// reference input (the flow keeps running, nothing is recorded), and log
    /// it. Recording starts by itself when the reference does (see
    /// `push_reference`).
    fn warn_if_reference_empty(&self, g: &mut Inner, rt: u64, element: &gst::Element) {
        if g.reference_seen || g.eos[g.reference] || g.empty_reference_warned {
            return;
        }
        let from = *g.wait_from.get_or_insert(rt);
        if rt.saturating_sub(from) < REFERENCE_WAIT_NS {
            return;
        }
        g.empty_reference_warned = true;
        let name = self.input_name(g.reference);
        let message = format!(
            "{} has no data, nothing is being recorded. Other inputs keep running; \
             recording starts when {} gets data.",
            name, name
        );
        warn!("TAMS {}: {}", self.label, message);
        gst::element_warning!(element.clone(), gst::StreamError::Failed, ("{}", message));
    }

    /// The block input name of essence `idx`, for messages.
    fn input_name(&self, idx: usize) -> String {
        self.mux_streams
            .get(idx)
            .and_then(|m| m.input.clone())
            .unwrap_or_else(|| format!("input {}", idx))
    }

    fn push_reference(&self, g: &mut Inner, sample: gst::Sample, rt: u64, element: &gst::Element) {
        let key = sample
            .buffer()
            .is_some_and(|b| !b.flags().contains(gst::BufferFlags::DELTA_UNIT));
        let r = g.reference;
        let split = match (&g.current, g.pending_split) {
            (None, _) => key,
            (Some(_), Some(at)) => key && rt >= at,
            (Some(_), None) => false,
        };
        if g.current.is_none() && !split {
            // Nothing can be decoded before the first keyframe.
            return;
        }
        if split {
            // Reference frames held back belong to the fragment this ends.
            self.release_reorder(g, true);
            // Held buffers before the split belong to the fragment it ends.
            self.release_held(g, Some(rt));
            let fragment_id = g.next_fragment_id;
            g.next_fragment_id += 1;
            let decision = (g.on_open)(OpenRequest {
                fragment_id,
                running_time_ns: rt,
                sample: &sample,
                element,
            });
            // A fragment still waiting on a lagging track is closed now,
            // unless the skew keeps it open.
            if !g.skew.keep_closing {
                while let Some(c) = g.closing.pop_front() {
                    self.finish_fragment(g, c.fragment, c.ready, None);
                }
            }
            if let Some(prev) = g.current.take() {
                g.closing.push_back(Closing {
                    fragment: prev,
                    split_ns: rt,
                    ready: decision.prev_ready,
                });
            } else if let Some(ready) = decision.prev_ready {
                // Its file never opened (see the error above), so there is
                // nothing to upload.
                warn!(
                    "TAMS {}: segment {} was not written",
                    self.label,
                    ready.path.display()
                );
            }
            g.pending_split = decision.next_split_ns;
            let rebase = decision.rebase_to_ns.map(|tai_start_ns| Rebase {
                tai_start_ns,
                pid: self.reference_pid(g),
            });
            match self.open_fragment(g, fragment_id, rt, &decision.location, rebase) {
                Ok(f) => g.current = Some(f),
                Err(e) => error!(
                    "TAMS {}: cannot open segment {}: {}",
                    self.label,
                    decision.location.display(),
                    e
                ),
            }
            // Held buffers from the split on start the new fragment; at the
            // first fragment, earlier ones are dropped. Those at or past the
            // new fragment's own split stay held for the fragment after it.
            if g.empty_reference_warned {
                g.empty_reference_warned = false;
                tracing::info!(
                    "TAMS {}: {} has data now, recording starts from here",
                    self.label,
                    self.input_name(g.reference)
                );
            }
            let start = rt;
            let next = g.pending_split;
            for idx in 0..g.held.len() {
                let held: Vec<_> = g.held[idx].drain(..).collect();
                for (t, s) in held {
                    if next.is_some_and(|n| t >= n) {
                        g.held[idx].push_back((t, s));
                    } else if t >= start {
                        self.write(g, idx, &s, None);
                    }
                }
            }
        }
        let duration = sample.buffer().and_then(|b| b.duration());
        match duration {
            Some(d) => {
                g.reorder
                    .push_back((rt, rt.saturating_add(d.nseconds()), sample));
                self.release_reorder(g, false);
            }
            None => {
                self.release_reorder(g, true);
                self.write(g, r, &sample, None);
            }
        }
        g.pos[r] = Some(rt);
        // The wait for an essence that has no caps yet is over.
        if let Some(f) = g.current.as_mut() {
            if matches!(&f.mux, Mux::Waiting { until_ns, .. } if rt >= *until_ns) {
                self.start_muxer(f, &g.caps, g.reference);
            }
        }
        if !split {
            // The next split is at a keyframe after this buffer.
            self.release_held(g, Some(rt));
        }
        self.check_closing(g, rt);
    }

    fn push_other(&self, g: &mut Inner, idx: usize, sample: gst::Sample, rt: u64) {
        g.pos[idx] = Some(g.pos[idx].map_or(rt, |p| p.max(rt)));
        let ref_pos = g.pos[g.reference];
        let ref_done = g.eos[g.reference];
        // The oldest split-off fragment whose split is past this buffer.
        if let Some(i) = g.closing.iter().position(|c| rt < c.split_ns) {
            self.write(g, idx, &sample, Some(i));
            let at = ref_pos.unwrap_or(rt);
            self.check_closing(g, at);
            return;
        }
        let hold = !ref_done
            && match (&g.current, g.pending_split) {
                // Before the first fragment: wait for the reference to start.
                (None, _) => true,
                (Some(_), Some(at)) => rt >= at && ref_pos.is_none_or(|r| rt >= r),
                (Some(_), None) => false,
            };
        if hold {
            g.held[idx].push_back((rt, sample));
            // Do not hold on for a reference that does not come. Before the
            // first fragment the reference may not have started yet (its
            // encoder is slower): only the number held is bounded then.
            let started = g.current.is_some();
            let max_hold_ns = g.skew.max_hold_ns;
            while let Some((t, _)) = g.held[idx].front() {
                let too_far = started && ref_pos.is_none_or(|r| *t > r.saturating_add(max_hold_ns));
                if g.held[idx].len() <= MAX_HELD && !too_far {
                    break;
                }
                if let Some((t, s)) = g.held[idx].pop_front() {
                    if g.current.is_some() {
                        if g.pending_split.is_some_and(|at| t >= at) {
                            g.late_flushes += 1;
                            if g.late_flushes == 1 || g.late_flushes.is_multiple_of(500) {
                                warn!(
                                    "TAMS {}: the reference track lags another by more \
                                     than {} s; that track's media past a split goes into \
                                     the segment before it ({} buffers so far)",
                                    self.label,
                                    max_hold_ns / 1_000_000_000,
                                    g.late_flushes
                                );
                            }
                        }
                        self.write(g, idx, &s, None);
                    }
                }
            }
        } else if g.current.is_some() {
            self.write(g, idx, &sample, None);
        }
        if let Some(r) = ref_pos {
            self.check_closing(g, r);
        }
    }

    /// Write the held-back reference frames to the open fragment, in decode
    /// order: all of them with `force`, else once their presentation leaves no
    /// hole after what was written (or too many are held).
    fn release_reorder(&self, g: &mut Inner, force: bool) {
        if g.reorder.is_empty() {
            return;
        }
        if !force && g.reorder.len() <= MAX_REORDER {
            let mut spans: Vec<(u64, u64)> = g.reorder.iter().map(|(s, e, _)| (*s, *e)).collect();
            spans.sort_unstable();
            let mut end = g.ref_end.unwrap_or(spans[0].0);
            for (s, e) in spans {
                // Half a frame of slack for rounded timestamps.
                if s > end.saturating_add((e - s) / 2) {
                    return;
                }
                end = end.max(e);
            }
        }
        let r = g.reference;
        let frames: Vec<_> = g.reorder.drain(..).collect();
        for (_, e, s) in frames {
            g.ref_end = Some(g.ref_end.map_or(e, |x| x.max(e)));
            self.write(g, r, &s, None);
        }
    }

    /// Write held buffers before `before` (all when `None`) to the open
    /// fragment.
    fn release_held(&self, g: &mut Inner, before: Option<u64>) {
        for idx in 0..g.held.len() {
            while let Some((t, _)) = g.held[idx].front() {
                if before.is_some_and(|b| *t >= b) {
                    break;
                }
                if let Some((_, s)) = g.held[idx].pop_front() {
                    self.write(g, idx, &s, None);
                }
            }
        }
    }

    /// Close each split-off fragment, oldest first, once every other essence
    /// has passed its split (or ended, or never started), or once the
    /// reference at `ref_rt` is the skew's lag past it. One that never started
    /// is waited for when [`Skew`] keeps fragments open for it, or while the
    /// fragment's muxer is still [`Mux::Waiting`] for its caps: finishing the
    /// fragment would build that muxer without a pad for it (#1755).
    fn check_closing(&self, g: &mut Inner, ref_rt: u64) {
        while let Some(c) = g.closing.front() {
            let wait_for_first =
                g.skew.keep_closing || matches!(c.fragment.mux, Mux::Waiting { .. });
            let passed = (0..g.pos.len())
                .filter(|&i| i != g.reference && !g.eos[i])
                .all(|i| g.pos[i].map_or(!wait_for_first, |p| p >= c.split_ns));
            if !passed {
                if ref_rt < c.split_ns.saturating_add(g.skew.max_lag_ns) {
                    return;
                }
                debug!(
                    "TAMS {}: closing a segment without waiting for a lagging track",
                    self.label
                );
            }
            if let Some(c) = g.closing.pop_front() {
                self.finish_fragment(g, c.fragment, c.ready, None);
            }
        }
    }

    /// Push one sample into the open fragment, or into the split-off one at
    /// index `closing`.
    fn write(&self, g: &mut Inner, idx: usize, sample: &gst::Sample, closing: Option<usize>) {
        let fragment = match closing {
            Some(i) => g.closing.get_mut(i).map(|c| &mut c.fragment),
            None => g.current.as_mut(),
        };
        let Some(fragment) = fragment else {
            return;
        };
        #[cfg(test)]
        if let Some(rt) = running_time_ns(sample) {
            self.written.lock().unwrap().push((fragment.id, idx, rt));
        }
        let full = match &mut fragment.mux {
            Mux::Running { srcs, .. } => {
                let Some(src) = srcs.get(idx).and_then(|s| s.as_ref()) else {
                    // The essence had no caps when the muxer was built: it
                    // starts in the next fragment.
                    return;
                };
                self.note_media_end(idx, sample);
                self.push_to_muxer(fragment.id, idx, src, sample);
                false
            }
            Mux::Waiting { samples, count, .. } => {
                // It has caps (`push` took them from it or from an earlier
                // one), so the muxer will have a pad for it.
                self.note_media_end(idx, sample);
                samples.push((idx, sample.clone()));
                count[idx] += 1;
                count[idx] > MAX_HELD
            }
            Mux::Failed => false,
        };
        if full {
            self.start_muxer(fragment, &g.caps, g.reference);
        }
    }

    /// Count a sample written to the open fragment into where its media ends.
    fn note_media_end(&self, idx: usize, sample: &gst::Sample) {
        let Some(end) = self.media_end.get(idx) else {
            return;
        };
        if let Some(seg) = sample.segment() {
            end.set_segment(seg);
        }
        if let Some(buf) = sample.buffer() {
            end.add_buffer(
                buf.pts().or(buf.dts()).map(|t| t.nseconds()),
                buf.duration().map_or(0, |d| d.nseconds()),
            );
        }
    }

    /// Hand one sample of essence `idx` to a fragment's `appsrc`.
    #[cfg_attr(not(test), allow(unused_variables))]
    fn push_to_muxer(
        &self,
        fragment_id: u32,
        idx: usize,
        src: &gst_app::AppSrc,
        sample: &gst::Sample,
    ) {
        #[cfg(test)]
        if let Some(rt) = running_time_ns(sample) {
            self.muxed.lock().unwrap().push((fragment_id, idx, rt));
        }
        if let Err(e) = src.push_sample(sample) {
            debug!(
                "TAMS {}: segment muxer refused a buffer: {:?}",
                self.label, e
            );
        }
    }

    /// Build the muxers that waited, once every essence has caps or has ended.
    fn start_waiting_muxers(&self, g: &mut Inner) {
        if !g.every_essence_known() {
            return;
        }
        let Inner {
            caps,
            reference,
            current,
            closing,
            ..
        } = g;
        let fragments = closing.iter_mut().map(|c| &mut c.fragment);
        for fragment in fragments.chain(current.as_mut()) {
            self.start_muxer(fragment, caps, *reference);
        }
    }

    /// Build a waiting fragment's muxer for the essences in `caps` and hand it
    /// what was written meanwhile. Does nothing to one that is not waiting.
    fn start_muxer(&self, fragment: &mut Fragment, caps: &[Option<gst::Caps>], reference: usize) {
        let Mux::Waiting { samples, .. } = &mut fragment.mux else {
            return;
        };
        let samples = std::mem::take(samples);
        fragment.mux = match self.build_muxer(caps, reference, &fragment.location) {
            Ok((pipeline, srcs)) => {
                for (idx, sample) in &samples {
                    if let Some(src) = srcs.get(*idx).and_then(|s| s.as_ref()) {
                        self.push_to_muxer(fragment.id, *idx, src, sample);
                    }
                }
                Mux::Running { pipeline, srcs }
            }
            Err(e) => {
                error!(
                    "TAMS {}: cannot open segment {}: {}",
                    self.label,
                    fragment.location.display(),
                    e
                );
                Mux::Failed
            }
        };
    }

    /// The MPEG-TS PID the reference essence is muxed to, from its pad name
    /// (`sink_<pid>`).
    fn reference_pid(&self, g: &Inner) -> Option<u16> {
        self.mux_streams
            .get(g.reference)?
            .pad_name
            .as_deref()?
            .strip_prefix("sink_")?
            .parse()
            .ok()
    }

    /// Open a new fragment that starts at the reference's running time
    /// `start_ns`, building its muxing pipeline now unless it has to wait for
    /// an essence ([`Mux::Waiting`]).
    fn open_fragment(
        &self,
        g: &Inner,
        id: u32,
        start_ns: u64,
        location: &std::path::Path,
        rebase: Option<Rebase>,
    ) -> Result<Fragment, String> {
        let mux = if !g.every_essence_known() {
            let until_ns = if g.skew.keep_closing {
                u64::MAX
            } else {
                start_ns.saturating_add(g.skew.max_lag_ns)
            };
            Mux::Waiting {
                until_ns,
                samples: Vec::new(),
                count: vec![0; g.caps.len()],
            }
        } else {
            let (pipeline, srcs) = self.build_muxer(&g.caps, g.reference, location)?;
            Mux::Running { pipeline, srcs }
        };
        Ok(Fragment {
            id,
            mux,
            location: location.to_path_buf(),
            rebase,
        })
    }

    /// Build and start a fragment's muxing pipeline, with one `appsrc` per
    /// essence in `caps`.
    fn build_muxer(
        &self,
        caps: &[Option<gst::Caps>],
        reference: usize,
        location: &std::path::Path,
    ) -> Result<(gst::Pipeline, Vec<Option<gst_app::AppSrc>>), String> {
        let pipeline = gst::Pipeline::new();
        // Outside the flow: threads picked from GStreamer's pool may still
        // carry a WebRTC session's priority and CPUs.
        crate::gst::thread_priority::reset_streaming_threads(&pipeline);
        let mux = gst::ElementFactory::make(self.muxer_factory)
            .build()
            .map_err(|e| e.to_string())?;
        if self.mpegts && mux.has_property("alignment") {
            mux.set_property("alignment", 7i32);
        }
        // The PCR goes on a PID of its own. By default it rides on the video,
        // so missing video frames leave a hole in it, and `tsdemux` then moves
        // every stream's timestamps behind the hole: the sound ended up to
        // 60 ms further behind the picture (#1727, docs/UPSTREAM_NOTES.md).
        // Read when a pad is requested, so set before that.
        if self.mpegts {
            mux.set_property(
                "prog-map",
                gst::Structure::builder("program_map")
                    .field("PCR_1", TS_PCR_PID)
                    .build(),
            );
        }
        let sink = gst::ElementFactory::make("filesink")
            .property("location", location.to_string_lossy().as_ref())
            .property("sync", false)
            .property("async", false)
            .build()
            .map_err(|e| e.to_string())?;
        pipeline
            .add_many([&mux, &sink])
            .map_err(|e| e.to_string())?;
        mux.link(&sink).map_err(|e| e.to_string())?;
        let mut srcs = Vec::with_capacity(caps.len());
        // The reference first, so that it gets the muxer's first pad.
        let mut order: Vec<usize> = (0..caps.len()).collect();
        order.sort_by_key(|&i| i != reference);
        srcs.resize_with(caps.len(), || None);
        for idx in order {
            let Some(caps) = &caps[idx] else {
                continue;
            };
            let src = gst_app::AppSrc::builder()
                .format(gst::Format::Time)
                .is_live(false)
                .max_bytes(0)
                .block(false)
                .caps(caps)
                .build();
            src.set_property("handle-segment-change", true);
            pipeline.add(&src).map_err(|e| e.to_string())?;
            // Request the pad by caps: an automatic link can pick the wrong
            // template (mp4mux offered an `audio_%u` pad to H.264).
            let tmpl = mux
                .pad_template_list()
                .into_iter()
                .find(|t| t.direction() == gst::PadDirection::Sink && t.caps().can_intersect(caps))
                .ok_or_else(|| format!("{} takes no {}", self.muxer_factory, caps))?;
            let stream = self.mux_streams.get(idx);
            let pad_name = stream.and_then(|s| s.pad_name.as_deref());
            let sink_pad = mux
                .request_pad(&tmpl, pad_name, None)
                .ok_or_else(|| format!("{}: no pad from {}", self.muxer_factory, tmpl.name()))?;
            src.static_pad("src")
                .ok_or("appsrc has no src pad")?
                .link(&sink_pad)
                .map_err(|e| e.to_string())?;
            if let Some(lang) = stream.and_then(|s| s.language.as_deref()) {
                // Queued by appsrc ahead of the first buffer.
                let mut tags = gst::TagList::new();
                tags.get_mut()
                    .expect("new tag list")
                    .add::<gst::tags::LanguageCode>(&lang, gst::TagMergeMode::Replace);
                src.send_event(gst::event::Tag::new(tags));
            }
            srcs[idx] = Some(src);
        }
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| e.to_string())?;
        debug!("TAMS {}: opened segment {}", self.label, location.display());
        Ok((pipeline, srcs))
    }

    /// End a fragment's streams and hand it to the finisher.
    fn finish_fragment(
        &self,
        g: &Inner,
        mut fragment: Fragment,
        ready: Option<FragmentReady>,
        done: Option<mpsc::SyncSender<()>>,
    ) {
        // One still waiting is muxed with the essences it has.
        self.start_muxer(&mut fragment, &g.caps, g.reference);
        let Mux::Running { pipeline, srcs } = fragment.mux else {
            // Its muxer could not be built (logged there): a hole.
            if let Some(ready) = ready {
                warn!(
                    "TAMS {}: segment {} was not written",
                    self.label,
                    ready.path.display()
                );
            }
            let _ = std::fs::remove_file(&fragment.location);
            if let Some(done) = done {
                let _ = done.try_send(());
            }
            return;
        };
        for src in srcs.iter().flatten() {
            let _ = src.end_of_stream();
        }
        let job = FinishJob {
            pipeline,
            location: fragment.location,
            rebase: fragment.rebase,
            ready,
            done,
        };
        let sender = self.finisher.lock().unwrap_or_else(|e| e.into_inner());
        match sender.as_ref() {
            Some(tx) => {
                self.finishing.fetch_add(1, Ordering::AcqRel);
                if let Err(mpsc::SendError(job)) = tx.send(job) {
                    self.finishing.fetch_sub(1, Ordering::AcqRel);
                    let _ = job.pipeline.set_state(gst::State::Null);
                }
            }
            None => {
                let _ = job.pipeline.set_state(gst::State::Null);
            }
        }
    }

    /// Essence `idx` reached EOS. Once all have, the open fragment is
    /// finished (it stays the tail, flushed by the uploader at teardown).
    pub fn eos(&self, idx: usize) {
        let mut g = self.lock();
        if idx >= g.eos.len() {
            return;
        }
        g.eos[idx] = true;
        self.start_waiting_muxers(&mut g);
        if idx == g.reference {
            // The encoder delivered everything: what is still held back has
            // a real hole before it.
            self.release_reorder(&mut g, true);
            self.release_held(&mut g, None);
        }
        if let Some(r) = g.pos[g.reference] {
            self.check_closing(&mut g, r);
        }
        if g.eos.iter().all(|e| *e) {
            self.close_all(&mut g, None);
            // Not after a stop drain: the file was cut short.
            if !g.stopped {
                self.end_stream(&mut g);
            }
        }
    }

    /// Make end of stream on every essence the end of this segmenter: call
    /// `on_end`, write nothing more, and let the finisher thread run out. That
    /// drops `deliver`, so the uploader's channel closes and the last segment
    /// is uploaded without waiting for a stop (#1619). Without this (live
    /// mode) a segmenter lives until the pipeline is torn down.
    pub fn set_on_end(&self, on_end: Box<dyn FnOnce() + Send>) {
        *self.on_end.lock().unwrap_or_else(|e| e.into_inner()) = Some(on_end);
    }

    fn end_stream(&self, g: &mut Inner) {
        let on_end = self.on_end.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(on_end) = on_end else {
            return;
        };
        g.stopped = true;
        on_end();
        // The jobs already queued are still finished and delivered.
        self.finisher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    fn close_all(&self, g: &mut Inner, done: Option<&mpsc::SyncSender<()>>) -> usize {
        // Reference frames still held back wait for frames that will not come
        // (a stop: the encoder is not drained); the fragment ends before them.
        g.reorder.clear();
        let mut n = 0;
        while let Some(c) = g.closing.pop_front() {
            self.finish_fragment(g, c.fragment, c.ready, done.cloned());
            n += 1;
        }
        self.release_held(g, None);
        if let Some(f) = g.current.take() {
            self.finish_fragment(g, f, None, done.cloned());
            n += 1;
        }
        n
    }

    /// Stop drain: finish every open fragment and wait, bounded, until their
    /// files are complete. Buffers that arrive afterwards are dropped. The
    /// last fragment stays the tail, which the uploader flushes at teardown.
    pub fn drain(&self) -> bool {
        let (tx, rx) = mpsc::sync_channel::<()>(4);
        let n = {
            let mut g = self.lock();
            g.stopped = true;
            self.close_all(&mut g, Some(&tx))
        };
        drop(tx);
        let deadline = Instant::now() + drain_wait(self.finishing.load(Ordering::Acquire).max(n));
        for _ in 0..n {
            let left = deadline.saturating_duration_since(Instant::now());
            if rx.recv_timeout(left).is_err() {
                warn!(
                    "TAMS {}: the last segment was not finished on stop; it may end short",
                    self.label
                );
                return false;
            }
        }
        true
    }
}

/// How long a stop drain waits when `queued` jobs are on the finisher: it
/// takes them one at a time, each up to [`FINISH_TIMEOUT`] (a fragment whose
/// muxer still waits for a lagging track), so one shared [`FINISH_TIMEOUT`]
/// would cut off the last fragment behind a slow one.
fn drain_wait(queued: usize) -> Duration {
    FINISH_TIMEOUT * queued as u32 + Duration::from_millis(500)
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        // Teardown without a stop drain: finish what is open, then let the
        // finisher run out, which closes the uploader's channel.
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.close_all(&mut g, None);
        drop(g);
        self.finisher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

/// Wait for a fragment's EOS (or error), tear its pipeline down and deliver
/// its [`FragmentReady`].
fn finish(label: &str, job: FinishJob, deliver: &DeliverFn) {
    let FinishJob {
        pipeline,
        location,
        rebase,
        ready,
        done,
    } = job;
    let mut ok = false;
    if let Some(bus) = pipeline.bus() {
        match bus.timed_pop_filtered(
            gst::ClockTime::from_nseconds(FINISH_TIMEOUT.as_nanos() as u64),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(msg) => match msg.view() {
                gst::MessageView::Eos(_) => ok = true,
                gst::MessageView::Error(e) => error!(
                    "TAMS {}: writing segment {} failed: {} ({:?})",
                    label,
                    location.display(),
                    e.error(),
                    e.debug()
                ),
                _ => {}
            },
            None => warn!(
                "TAMS {}: segment {} not finished within {:?}",
                label,
                location.display(),
                FINISH_TIMEOUT
            ),
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    conclude(label, &location, rebase, ok, ready, deliver);
    if let Some(done) = done {
        let _ = done.send(());
    }
}

/// What happens to a fragment's file once its muxer is done: the file is put
/// on the flow timeline, then delivered. Anything short of that deletes it.
/// Split out of [`finish`] so the decision can be tested without a pipeline.
fn conclude(
    label: &str,
    location: &std::path::Path,
    rebase: Option<Rebase>,
    mut ok: bool,
    ready: Option<FragmentReady>,
    deliver: &DeliverFn,
) {
    // An MP4 file has no such packet and is left as it is.
    if ok {
        if let Err(e) = crate::tams::ts_rebase::name_first_pcr(location, TS_PCR_PID as u16) {
            warn!(
                "TAMS {}: cannot fix the first PCR of segment {}: {}",
                label,
                location.display(),
                e
            );
        }
    }
    if let (true, Some(r)) = (ok, rebase) {
        // The file's timestamps become the flow time, which is what its
        // `ts_offset` (registered with it) is relative to. A file that could
        // not be rewritten must not be registered with that `ts_offset`, so it
        // is not a segment: a hole, as for a muxer that did not finish. That
        // includes a file with no PES packet (`NoTimestamps`): it carries no
        // media.
        if let Err(e) = crate::tams::ts_rebase::rebase_file(location, r.pid, r.tai_start_ns) {
            error!(
                "TAMS {}: cannot put segment {} on the flow timeline: {}",
                label,
                location.display(),
                e
            );
            ok = false;
        }
    }
    if ok {
        debug!("TAMS {}: segment closed {}", label, location.display());
        if let Some(r) = ready {
            deliver(r);
        }
    } else {
        // A file the muxer did not finish is not a segment: leave a hole.
        let _ = std::fs::remove_file(location);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The finisher takes the closing and the open fragment in turn, each up
    /// to FINISH_TIMEOUT: the stop drain must wait for both, not cut the last
    /// one off after one FINISH_TIMEOUT.
    #[test]
    fn drain_waits_for_every_queued_fragment_in_turn() {
        assert!(drain_wait(1) > FINISH_TIMEOUT);
        assert!(drain_wait(2) > FINISH_TIMEOUT * 2);
        assert!(drain_wait(3) > FINISH_TIMEOUT * 3);
    }

    const MS: u64 = 1_000_000;
    const SEG: u64 = 1000 * MS;

    fn available() -> bool {
        gst::init().is_ok() && gst::ElementFactory::find("mpegtsmux").is_some()
    }

    /// A segmenter for video (essence 0, the reference) and one audio track,
    /// splitting on a 1 s grid, writing into a fresh temp directory.
    fn segmenter() -> (Arc<Segmenter>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("strom-segmenter-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = dir.clone();
        let on_open = move |req: OpenRequest<'_>| OpenDecision {
            location: files.join(format!("seg_{}.ts", req.fragment_id)),
            prev_ready: None,
            next_split_ns: Some((req.running_time_ns / SEG + 1) * SEG),
            rebase_to_ns: None,
        };
        let seg = Segmenter::new(
            "test".into(),
            "mpegtsmux",
            true,
            vec![MuxStream::default(), MuxStream::default()],
            0,
            vec![Arc::default(), Arc::default()],
            Box::new(on_open),
            Box::new(|_| {}),
        );
        (seg, dir)
    }

    fn sample(video: bool, rt: u64, key: bool) -> gst::Sample {
        let caps = if video {
            gst::Caps::builder("video/x-h264")
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .build()
        } else {
            gst::Caps::builder("audio/mpeg")
                .field("mpegversion", 4i32)
                .field("stream-format", "adts")
                .build()
        };
        let mut buf = gst::Buffer::with_size(8).unwrap();
        {
            let b = buf.get_mut().unwrap();
            b.set_pts(gst::ClockTime::from_nseconds(rt));
            b.set_duration(gst::ClockTime::from_nseconds(20 * MS));
            if !key {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        gst::Sample::builder()
            .buffer(&buf)
            .caps(&caps)
            .segment(&segment)
            .build()
    }

    /// Video written, as running times in write order.
    fn video_written(seg: &Segmenter) -> Vec<u64> {
        seg.written
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, idx, _)| *idx == 0)
            .map(|(_, _, rt)| *rt)
            .collect()
    }

    /// With B-frames the encoder delivers a P-frame before the B-frames shown
    /// before it. A stop (the encoder is not drained) can come between them:
    /// the P-frame is then not written, so the fragment never claims media
    /// up to its end while frames before it are missing. Frames come out in
    /// decode order once complete.
    #[test]
    fn a_stop_leaves_no_p_frame_without_its_b_frames() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let f = |n: u64| n * 20 * MS;
        // Decode order: I0 P3 B1 B2 P6 B4 (B5 never comes).
        for (n, key) in [
            (0, true),
            (3, false),
            (1, false),
            (2, false),
            (6, false),
            (4, false),
        ] {
            let s = sample(true, f(n), key);
            seg.push(0, s, &el);
        }
        assert!(seg.drain());
        assert_eq!(video_written(&seg), vec![f(0), f(3), f(1), f(2)]);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// End of stream on every essence ends the segmenter and calls `on_end`
    /// (offline mode). After a stop drain it does not: the file was cut short,
    /// and the write must not be reported complete (#1619).
    #[test]
    fn end_of_stream_after_a_stop_drain_is_not_the_end_of_the_write() {
        use std::sync::atomic::AtomicBool;
        if !available() {
            return;
        }
        for stopped in [false, true] {
            let (seg, dir) = segmenter();
            let ended = Arc::new(AtomicBool::new(false));
            let flag = ended.clone();
            seg.set_on_end(Box::new(move || flag.store(true, Ordering::SeqCst)));
            if stopped {
                assert!(seg.drain());
            }
            seg.eos(0);
            seg.eos(1);
            assert_eq!(ended.load(Ordering::SeqCst), !stopped, "{}", stopped);
            drop(seg);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Audio written per fragment, as (fragment, running time).
    fn audio_written(seg: &Segmenter) -> Vec<(u32, u64)> {
        seg.written
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, idx, _)| *idx == 1)
            .map(|(f, _, rt)| (*f, *rt))
            .collect()
    }

    /// Audio that reaches the segmenter before the video's first keyframe
    /// (the video encoder is slower), but whose running time is at or after
    /// it, starts the first segment. It was dropped.
    #[test]
    fn audio_before_the_first_keyframe_starts_the_first_segment() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let audio: Vec<u64> = (0..30).map(|i| 60 * MS + i * 20 * MS).collect();
        for &rt in &audio {
            seg.push(1, sample(false, rt, true), &el);
        }
        for i in 0..10 {
            seg.push(0, sample(true, 100 * MS + i * 40 * MS, i == 0), &el);
        }
        let want: Vec<(u32, u64)> = audio
            .iter()
            .filter(|&&rt| rt >= 100 * MS)
            .map(|&rt| (0, rt))
            .collect();
        assert_eq!(audio_written(&seg), want);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Video that lags the audio by more than [`MAX_LAG_NS`] (an encoder with
    /// lookahead): audio past a split waits for the split, and goes into the
    /// segment its own running time belongs to. It went into the segment
    /// before.
    #[test]
    fn audio_goes_to_its_own_segment_when_video_lags() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let video = |seg: &Segmenter, from: u64| {
            for i in 0..25 {
                let rt = from + i * 40 * MS;
                seg.push(0, sample(true, rt, i == 0), &el);
            }
        };
        video(&seg, 0);
        // Audio 2 s ahead of the video.
        let audio: Vec<u64> = (0..150).map(|i| i * 20 * MS).collect();
        for &rt in &audio {
            seg.push(1, sample(false, rt, true), &el);
        }
        video(&seg, SEG);
        video(&seg, 2 * SEG);
        video(&seg, 3 * SEG);
        let want: Vec<(u32, u64)> = audio.iter().map(|&rt| ((rt / SEG) as u32, rt)).collect();
        let mut got = audio_written(&seg);
        got.sort_by_key(|&(_, rt)| rt);
        assert_eq!(got, want);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Unpaced essences (offline mode): the video is two segments ahead of the
    /// audio. Each audio buffer still goes into the segment its own running
    /// time belongs to. With one split-off fragment kept, the second split
    /// closed the first segment, and the rest of its audio went into the next.
    #[test]
    fn unpaced_audio_segments_behind_the_video_goes_to_its_own_segment() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        seg.set_skew(Skew::UNPACED);
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let video = |seg: &Segmenter, from: u64| {
            for i in 0..25 {
                let rt = from + i * 40 * MS;
                seg.push(0, sample(true, rt, i == 0), &el);
            }
        };
        let audio: Vec<u64> = (0..150).map(|i| i * 20 * MS).collect();
        for &rt in &audio[..10] {
            seg.push(1, sample(false, rt, true), &el);
        }
        video(&seg, 0);
        video(&seg, SEG);
        video(&seg, 2 * SEG);
        for &rt in &audio[10..] {
            seg.push(1, sample(false, rt, true), &el);
        }
        video(&seg, 3 * SEG);
        let want: Vec<(u32, u64)> = audio.iter().map(|&rt| ((rt / SEG) as u32, rt)).collect();
        let mut got = audio_written(&seg);
        got.sort_by_key(|&(_, rt)| rt);
        assert_eq!(got, want);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Buffers of essence `idx` handed to a muxer, as (fragment, running
    /// time).
    fn muxed(seg: &Segmenter, idx: usize) -> Vec<(u32, u64)> {
        seg.muxed
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, i, _)| *i == idx)
            .map(|(f, _, rt)| (*f, *rt))
            .collect()
    }

    /// Unpaced essences: the video's first keyframe can come before the first
    /// audio buffer (nothing paces the encoders). The audio still reaches the
    /// first segment's muxer. That muxer was built at the keyframe, with no
    /// audio pad, and the segment's audio was dropped (#1639).
    #[test]
    fn unpaced_audio_after_the_first_keyframe_is_muxed_into_the_first_segment() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        seg.set_skew(Skew::UNPACED);
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let times: Vec<u64> = (0..10).map(|i| i * 20 * MS).collect();
        for &rt in &times {
            seg.push(0, sample(true, rt, rt == 0), &el);
        }
        for &rt in &times {
            seg.push(1, sample(false, rt, true), &el);
        }
        let want: Vec<(u32, u64)> = times.iter().map(|&rt| (0, rt)).collect();
        assert_eq!(muxed(&seg, 1), want);
        assert_eq!(muxed(&seg, 0), want);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live essences: the video's first keyframe can come before the first
    /// audio buffer. The audio still reaches the first segment's muxer. That
    /// muxer was built at the keyframe, with no audio pad, and the whole
    /// segment was stored without audio (#1755). The video is in decode order,
    /// with B-frames.
    #[test]
    fn live_audio_after_the_first_keyframe_is_muxed_into_the_first_segment() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let f = |n: u64| n * 20 * MS;
        // I0 P3 B1 B2 P6 B4 B5.
        let video = [0, 3, 1, 2, 6, 4, 5];
        for n in video {
            seg.push(0, sample(true, f(n), n == 0), &el);
        }
        let audio: Vec<u64> = (0..7).map(f).collect();
        for &rt in &audio {
            seg.push(1, sample(false, rt, true), &el);
        }
        let want: Vec<(u32, u64)> = audio.iter().map(|&rt| (0, rt)).collect();
        assert_eq!(muxed(&seg, 1), want);
        let want: Vec<(u32, u64)> = video.iter().map(|&n| (0, f(n))).collect();
        assert_eq!(muxed(&seg, 0), want);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live essences: the wait for audio ends once the video is
    /// [`MAX_LAG_NS`] into the segment, so a silent input does not keep the
    /// segment in memory until it is closed.
    #[test]
    fn live_wait_for_audio_ends_at_the_lag_limit() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        // Delta frames past the split leave the first segment open.
        for i in 0..50 {
            seg.push(0, sample(true, i * 20 * MS, i == 0), &el);
        }
        assert!(muxed(&seg, 0).is_empty(), "built without the audio");
        seg.push(0, sample(true, MAX_LAG_NS, false), &el);
        assert_eq!(muxed(&seg, 0).len(), 51);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live essences: a keyframe just before a grid boundary and the next one
    /// on it leave a first segment shorter than the audio encoder's delay. The
    /// split does not end the first segment's wait, so audio that arrives
    /// after both keyframes still reaches its muxer (#1755).
    #[test]
    fn live_audio_after_a_split_is_muxed_into_the_segment_split_off() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        seg.push(0, sample(true, SEG - 20 * MS, true), &el);
        seg.push(0, sample(true, SEG, true), &el);
        for rt in [SEG - 20 * MS, SEG, SEG + 20 * MS] {
            seg.push(1, sample(false, rt, true), &el);
        }
        assert_eq!(
            muxed(&seg, 1),
            vec![(0, SEG - 20 * MS), (1, SEG), (1, SEG + 20 * MS)]
        );
        assert_eq!(muxed(&seg, 0), vec![(0, SEG - 20 * MS), (1, SEG)]);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live essences: a segment split off while it waits for audio that never
    /// comes is finished once the video is [`MAX_LAG_NS`] past the split.
    #[test]
    fn live_wait_for_audio_after_a_split_ends_at_the_lag_limit() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let first = SEG - 20 * MS;
        seg.push(0, sample(true, first, true), &el);
        seg.push(0, sample(true, SEG, true), &el);
        // Delta frames up to the limit.
        for i in 1..50 {
            seg.push(0, sample(true, SEG + i * 20 * MS, false), &el);
        }
        assert!(muxed(&seg, 0).is_empty(), "built without the audio");
        seg.push(0, sample(true, SEG + MAX_LAG_NS, false), &el);
        assert!(muxed(&seg, 0).contains(&(0, first)));
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Unpaced essences: a first segment that waits for audio which never
    /// comes is still written, at the audio's end of stream or at a stop.
    #[test]
    fn unpaced_video_waiting_for_audio_is_muxed_at_end_of_stream_or_stop() {
        if !available() {
            return;
        }
        for stop in [false, true] {
            let (seg, dir) = segmenter();
            seg.set_skew(Skew::UNPACED);
            let el = gst::ElementFactory::make("fakesink").build().unwrap();
            let times: Vec<u64> = (0..10).map(|i| i * 20 * MS).collect();
            for &rt in &times {
                seg.push(0, sample(true, rt, rt == 0), &el);
            }
            assert!(muxed(&seg, 0).is_empty(), "built without the audio");
            if stop {
                assert!(seg.drain());
            } else {
                seg.eos(1);
            }
            let want: Vec<(u32, u64)> = times.iter().map(|&rt| (0, rt)).collect();
            assert_eq!(muxed(&seg, 0), want, "stop: {}", stop);
            drop(seg);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Unpaced essences: the wait for audio keeps at most [`MAX_HELD`] video
    /// buffers; the next one builds the muxer without the audio.
    #[test]
    fn unpaced_wait_for_audio_is_bounded() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        seg.set_skew(Skew::UNPACED);
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        // All inside the first 1 s segment.
        let step = SEG / (MAX_HELD as u64 + 2);
        for i in 0..MAX_HELD as u64 {
            seg.push(0, sample(true, i * step, i == 0), &el);
        }
        assert!(muxed(&seg, 0).is_empty());
        seg.push(0, sample(true, MAX_HELD as u64 * step, false), &el);
        assert_eq!(muxed(&seg, 0).len(), MAX_HELD + 1);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Unpaced essences: audio that has not delivered anything when the video
    /// passes a split is waited for too, so that its first buffers are not put
    /// into a later segment, and they reach that segment's muxer.
    #[test]
    fn unpaced_audio_that_starts_late_is_not_moved_to_a_later_segment() {
        if !available() {
            return;
        }
        let (seg, dir) = segmenter();
        seg.set_skew(Skew::UNPACED);
        let el = gst::ElementFactory::make("fakesink").build().unwrap();
        let video = |seg: &Segmenter, from: u64| {
            for i in 0..25 {
                let rt = from + i * 40 * MS;
                seg.push(0, sample(true, rt, i == 0), &el);
            }
        };
        video(&seg, 0);
        video(&seg, SEG);
        let audio: Vec<u64> = (0..100).map(|i| i * 20 * MS).collect();
        for &rt in &audio {
            seg.push(1, sample(false, rt, true), &el);
        }
        let want: Vec<(u32, u64)> = audio.iter().map(|&rt| ((rt / SEG) as u32, rt)).collect();
        assert_eq!(muxed(&seg, 1), want);
        drop(seg);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One TS packet that starts a PES packet with a PTS, padded with an
    /// adaptation field (the layout of `ts_rebase::tests::pes`).
    fn ts_packet_with_pts(pid: u16) -> Vec<u8> {
        let mut p = vec![0u8; 188];
        p[0] = 0x47;
        p[1] = 0x40 | (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x30;
        let af_len = 188 - 5 - 14;
        p[4] = af_len as u8;
        let at = 5 + af_len;
        p[at..at + 4].copy_from_slice(&[0, 0, 1, 0xE0]);
        p[at + 6] = 0x80;
        p[at + 7] = 0x80;
        p[at + 8] = 5;
        // PTS 0, with its marker bits.
        p[at + 9..at + 14].copy_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]);
        p
    }

    /// What `conclude` did with a file: whether it still exists, and the
    /// fragments handed on for upload and registration.
    fn concluded(
        name: &str,
        content: &[u8],
        muxer_ok: bool,
        rebase: Option<Rebase>,
    ) -> (bool, Vec<Option<i64>>) {
        let dir = std::env::temp_dir().join(format!("strom-conclude-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let sink = delivered.clone();
        let deliver: DeliverFn = Box::new(move |r| sink.lock().unwrap().push(r.ts_offset_ns));
        let ready = FragmentReady {
            path: path.clone(),
            start_ns: 0,
            end_ns: 1,
            ts_offset_ns: Some(0),
        };
        conclude("test", &path, rebase, muxer_ok, Some(ready), &deliver);
        let exists = path.exists();
        let got = delivered.lock().unwrap().clone();
        let _ = std::fs::remove_dir_all(&dir);
        (exists, got)
    }

    const REBASE: Rebase = Rebase {
        tai_start_ns: 1_000_000_000,
        pid: Some(0x41),
    };

    /// Control: a file that can be rewritten is kept and delivered with its
    /// `ts_offset`.
    #[test]
    fn a_rewritten_file_is_delivered() {
        let (exists, got) = concluded("a.ts", &ts_packet_with_pts(0x41), true, Some(REBASE));
        assert!(exists);
        assert_eq!(got, vec![Some(0)]);
    }

    /// A file that cannot be rewritten (not a whole number of 188-byte
    /// packets) is deleted and not delivered. Without `ok = false` in
    /// `conclude` it would be delivered with a `ts_offset` that does not fit.
    #[test]
    fn a_file_that_cannot_be_rewritten_is_deleted_and_not_delivered() {
        let mut data = ts_packet_with_pts(0x41);
        data.truncate(187);
        let (exists, got) = concluded("b.ts", &data, true, Some(REBASE));
        assert!(!exists);
        assert!(got.is_empty(), "delivered with a ts_offset: {:?}", got);
    }

    /// A file with no PES packet carries no media: deleted, not delivered.
    #[test]
    fn a_file_with_no_pes_packet_is_deleted_and_not_delivered() {
        // One null packet (PID 0x1FFF), a whole packet that starts with 0x47.
        let mut data = vec![0xFFu8; 188];
        data[0] = 0x47;
        data[1] = 0x1F;
        data[2] = 0xFF;
        data[3] = 0x10;
        let (exists, got) = concluded("c.ts", &data, true, Some(REBASE));
        assert!(!exists);
        assert!(got.is_empty(), "delivered with a ts_offset: {:?}", got);
    }

    /// A file the muxer did not finish is deleted and not delivered, rebase or not.
    #[test]
    fn a_file_the_muxer_did_not_finish_is_deleted_and_not_delivered() {
        let (exists, got) = concluded("d.ts", &ts_packet_with_pts(0x41), false, Some(REBASE));
        assert!(!exists);
        assert!(got.is_empty());
    }
}
