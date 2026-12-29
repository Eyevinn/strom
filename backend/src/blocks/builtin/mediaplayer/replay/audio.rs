//! The replay player's audio: a store of decoded audio on the same TAI
//! timeline as the frame store, and the output that turns it into one audio
//! buffer per video tick.
//!
//! The audio is the camera's own, decoded to one fixed format: [`RATE`] Hz,
//! [`CHANNELS`] channels, interleaved F32. A segment's audio is kept as one
//! [`AudioClip`] placed by sample number on the absolute sample grid
//! (`sample_of(TAI)`), and evicted with the frames of the same segment.
//!
//! [`AudioOut`] is the output side. Per video tick it makes the audio of that
//! tick's running time span. The audio clock is the running time itself: a
//! tick's buffer starts at the sample after the last one pushed, so the audio
//! timestamps never have a hole or an overlap, whatever the video does.
//! The audio is heard only when the player runs forward at exactly 1x (and
//! the group's audio switch is on); otherwise the buffer is silence. The
//! edges are smoothed so nothing clicks: a few ms of fade where audio starts
//! or stops, a crossfade over a jump (seek, cue, loop), and a fade-out of the
//! audio that would have gone on when play leaves 1x.
//!
//! A segment can carry several audio tracks (one per audio pad of its
//! demuxer, at most [`MAX_TRACKS`]). Each track has its own clips; the output
//! sums the tracks at unity and passes the sum through a [`Limiter`], so
//! that several loud tracks never go beyond full scale. A track a segment
//! lacks is silent for that segment, with the same short fade as any other
//! edge of covered audio.
//!
//! Nothing here runs per buffer in a pad probe: it all runs on the player's
//! tick thread.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Sample rate of the stored and output audio.
pub const RATE: i64 = 48_000;
/// Channels of the stored and output audio.
pub const CHANNELS: usize = 2;
/// Audio tracks kept per source; further ones are discarded. The most an
/// `audio_tracks` index may name.
pub const MAX_TRACKS: usize = strom_types::replay::MAX_AUDIO_TRACKS;

/// The tracks that are heard: bit k is track k (`MAX_TRACKS` bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackMask(u8);

impl TrackMask {
    /// Every track.
    pub const ALL: Self = Self(u8::MAX);

    /// The mask of an `audio_tracks` choice: `None` is all tracks, a list
    /// is those tracks (an index at or above [`MAX_TRACKS`] names nothing).
    pub fn of(tracks: Option<&[u32]>) -> Self {
        match tracks {
            None => Self::ALL,
            Some(t) => Self(
                t.iter()
                    .filter(|k| (**k as usize) < MAX_TRACKS)
                    .fold(0u8, |m, k| m | (1 << k)),
            ),
        }
    }

    /// Whether track `k` is in the mask.
    pub fn has(self, k: usize) -> bool {
        k < MAX_TRACKS && self.0 & (1 << k) != 0
    }

    /// Track `k` alone when the mask has it, else no track.
    pub fn just(self, k: usize) -> Self {
        let bit: u8 = if k < MAX_TRACKS { 1 << k } else { 0 };
        Self(self.0 & bit)
    }

    fn only(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    fn both(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl Default for TrackMask {
    fn default() -> Self {
        Self::ALL
    }
}
/// Fade at the edges of a span of audio and over a jump: 5 ms.
pub(super) const FADE: usize = 240;
/// Gaps up to this many samples between clips count as no gap.
const SEAM: i64 = 2;
/// A source position within this many samples of where the last chunk ended
/// is the same run (2 ms): a re-anchor of the cursor is not a jump.
const CONTINUE_TOLERANCE: i64 = 96;
/// A chunk longer than this many samples (200 ms) is not made up for: the
/// audio clock restarts at the tick instead (a long stall, a pause).
const MAX_CATCH_UP: i64 = 9_600;

/// Absolute sample number of a TAI instant, ns.
pub fn sample_of(ns: i64) -> i64 {
    ((ns as i128 * RATE as i128 + 500_000_000).div_euclid(1_000_000_000)) as i64
}

/// The instant of a sample number, ns.
pub fn ns_of(sample: i64) -> i64 {
    ((sample as i128 * 1_000_000_000 + RATE as i128 / 2).div_euclid(RATE as i128)) as i64
}

/// One segment's decoded audio: interleaved F32, from `start` (absolute
/// sample number).
#[derive(Debug, Clone)]
pub struct AudioClip {
    /// The track: the k-th audio pad of the segment's demuxer.
    pub track: usize,
    /// The segment's start (its key in the frame store), for eviction.
    pub seg: i64,
    pub start: i64,
    pub data: Arc<Vec<f32>>,
}

impl AudioClip {
    /// Sample frames in the clip.
    pub fn frames(&self) -> i64 {
        (self.data.len() / CHANNELS) as i64
    }

    pub fn end(&self) -> i64 {
        self.start + self.frames()
    }

    pub fn bytes(&self) -> u64 {
        (self.data.len() * 4) as u64
    }
}

/// Build a segment's clip from decoded pieces `(TAI ns of the piece's first
/// sample, interleaved samples)`, each placed by its time (a gap between
/// pieces stays silent), keeping `[lo_ns, hi_ns)` only. `None` when nothing
/// is left.
pub fn assemble(
    seg: i64,
    track: usize,
    pieces: &[(i64, Vec<f32>)],
    lo_ns: i64,
    hi_ns: i64,
) -> Option<AudioClip> {
    let (lo, hi) = (sample_of(lo_ns), sample_of(hi_ns));
    let placed: Vec<(i64, &Vec<f32>)> = pieces
        .iter()
        .map(|(t, d)| (sample_of(*t), d))
        .filter(|(s, d)| *s + (d.len() / CHANNELS) as i64 > lo && *s < hi)
        .collect();
    let start = placed.iter().map(|(s, _)| *s).min()?.max(lo);
    let end = placed
        .iter()
        .map(|(s, d)| *s + (d.len() / CHANNELS) as i64)
        .max()?
        .min(hi);
    if end <= start {
        return None;
    }
    let mut data = vec![0.0f32; (end - start) as usize * CHANNELS];
    for (s, d) in placed {
        let from = start.max(s);
        let to = end.min(s + (d.len() / CHANNELS) as i64);
        if to <= from {
            continue;
        }
        let src = &d[(from - s) as usize * CHANNELS..(to - s) as usize * CHANNELS];
        data[(from - start) as usize * CHANNELS..(to - start) as usize * CHANNELS]
            .copy_from_slice(src);
    }
    Some(AudioClip {
        track,
        seg,
        start,
        data: Arc::new(data),
    })
}

/// The decoded pieces of one track: `(TAI ns of the first sample, samples)`.
pub type TrackPieces = Vec<(i64, Vec<f32>)>;

/// A segment's clips, one per track that has audio: `tracks[k]` are the
/// decoded pieces of the k-th audio track (see [`assemble`]). A track that
/// leaves nothing gets no clip, and the others keep their track number.
pub fn assemble_tracks(seg: i64, tracks: &[TrackPieces], lo_ns: i64, hi_ns: i64) -> Vec<AudioClip> {
    tracks
        .iter()
        .take(MAX_TRACKS)
        .enumerate()
        .filter_map(|(k, pieces)| assemble(seg, k, pieces, lo_ns, hi_ns))
        .collect()
}

/// The clips of one track, by position.
#[derive(Default)]
struct TrackClips {
    /// By first sample.
    clips: BTreeMap<i64, AudioClip>,
}

/// Decoded audio by track and position, kept and evicted with the frames of
/// the same segments.
#[derive(Default)]
pub struct AudioStore {
    tracks: BTreeMap<usize, TrackClips>,
}

impl AudioStore {
    /// Add a clip, replacing the one its segment had on its track.
    pub fn insert(&mut self, clip: AudioClip) {
        self.tracks.entry(clip.track).or_default().insert(clip);
    }

    /// Make the clips of a segment its audio: whatever it had, on any track,
    /// is replaced (a segment decoded again may have another track count).
    pub fn replace_seg(&mut self, seg: i64, clips: Vec<AudioClip>) {
        for t in self.tracks.values_mut() {
            t.remove_seg(seg);
        }
        for c in clips {
            self.tracks.entry(c.track).or_default().insert(c);
        }
        self.tracks.retain(|_, t| !t.clips.is_empty());
    }

    /// Drop the clips of the segments not in `keep`.
    pub fn evict_except(&mut self, keep: &HashSet<i64>) {
        for t in self.tracks.values_mut() {
            t.evict_except(keep);
        }
        self.tracks.retain(|_, t| !t.clips.is_empty());
    }

    /// Bytes held by the clips of the segment, all tracks, 0 if none.
    pub fn bytes_of(&self, seg: i64) -> u64 {
        self.tracks.values().map(|t| t.bytes_of(seg)).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// The tracks that hold audio.
    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// The stretches `[a, b)` (samples) that the tracks in `mask` cover
    /// together, in order, clips that abut or overlap merged.
    pub(super) fn coverage(&self, mask: TrackMask) -> Vec<(i64, i64)> {
        merge_spans(
            self.tracks
                .iter()
                .filter(|(k, _)| mask.has(**k))
                .flat_map(|(_, t)| t.clips.values().map(|c| (c.start, c.end())))
                .collect(),
        )
    }

    /// The sum at unity of the audio of the tracks in `mask` at
    /// `[from, from + out.len()/CHANNELS)`, with the edge fades of each
    /// track; `out` is zeroed by the caller. Whether any of them had audio
    /// there. A track in `mask` that the store lacks adds nothing.
    pub(super) fn read_faded(&self, from: i64, mask: TrackMask, out: &mut [f32]) -> bool {
        let mut any = false;
        let mut first = true;
        let mut scratch: Vec<f32> = Vec::new();
        for (_, t) in self.tracks.iter().filter(|(k, _)| mask.has(**k)) {
            if first {
                first = false;
                any |= read_faded(t, from, out);
            } else {
                scratch.clear();
                scratch.resize(out.len(), 0.0);
                any |= read_faded(t, from, &mut scratch);
                for (o, s) in out.iter_mut().zip(&scratch) {
                    *o += *s;
                }
            }
        }
        any
    }
}

impl TrackClips {
    /// Add a segment's clip (replacing the one it had).
    fn insert(&mut self, clip: AudioClip) {
        self.remove_seg(clip.seg);
        self.clips.insert(clip.start, clip);
    }

    fn remove_seg(&mut self, seg: i64) {
        self.clips.retain(|_, c| c.seg != seg);
    }

    fn evict_except(&mut self, keep: &HashSet<i64>) {
        self.clips.retain(|_, c| keep.contains(&c.seg));
    }

    fn bytes_of(&self, seg: i64) -> u64 {
        self.clips
            .values()
            .filter(|c| c.seg == seg)
            .map(AudioClip::bytes)
            .sum()
    }

    /// The covered spans `[a, b)` (samples) that touch `[from, to)`, with
    /// clips that abut or overlap merged.
    fn spans(&self, from: i64, to: i64) -> Vec<(i64, i64)> {
        let mut spans: Vec<(i64, i64)> = Vec::new();
        for c in self.clips.range(..to).map(|(_, c)| c).rev().take(8) {
            if c.end() > from {
                spans.push((c.start, c.end()));
            }
        }
        merge_spans(spans)
    }

    /// Copy the audio at `[from, from + out.len()/CHANNELS)` into `out`
    /// (which the caller has zeroed): what is not covered stays as it is.
    fn read(&self, from: i64, out: &mut [f32]) {
        let to = from + (out.len() / CHANNELS) as i64;
        for c in self.clips.range(..to).map(|(_, c)| c).rev().take(8) {
            let a = from.max(c.start);
            let b = to.min(c.end());
            if b <= a {
                continue;
            }
            let src = &c.data[(a - c.start) as usize * CHANNELS..(b - c.start) as usize * CHANNELS];
            out[(a - from) as usize * CHANNELS..(b - from) as usize * CHANNELS]
                .copy_from_slice(src);
        }
        self.bridge(from, out);
    }

    /// Fill the holes of at most [`SEAM`] samples between two clips, in a line
    /// from the one to the other. Such a hole comes from placing each clip on
    /// the sample grid by its own time, and counts as no gap (see
    /// [`merge_spans`]), so nothing fades there: left at zero it clicks.
    fn bridge(&self, from: i64, out: &mut [f32]) {
        let to = from + (out.len() / CHANNELS) as i64;
        let mut next: Option<&AudioClip> = None;
        for c in self.clips.range(..to + SEAM).map(|(_, c)| c).rev().take(9) {
            if let Some(n) = next.replace(c) {
                let hole = n.start - c.end();
                if hole <= 0 || hole > SEAM || c.frames() == 0 || n.frames() == 0 {
                    continue;
                }
                let last = &c.data[c.data.len() - CHANNELS..];
                for s in c.end().max(from)..n.start.min(to) {
                    let w = (s - c.end() + 1) as f32 / (hole + 1) as f32;
                    let at = (s - from) as usize * CHANNELS;
                    for ch in 0..CHANNELS {
                        out[at + ch] = last[ch] + (n.data[ch] - last[ch]) * w;
                    }
                }
            }
        }
    }
}

/// Spans `[a, b)` (samples) sorted, with those that abut or overlap merged.
pub(super) fn merge_spans(mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (a, b) in spans {
        match merged.last_mut() {
            Some(last) if a <= last.1 + SEAM => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

/// Multiply a run of interleaved samples (starting at sample frame `at` of
/// the buffer) by a ramp `gain(i)`.
fn ramp(buf: &mut [f32], at: usize, len: usize, gain: impl Fn(usize) -> f32) {
    let frames = buf.len() / CHANNELS;
    for i in 0..len {
        let f = at + i;
        if f >= frames {
            break;
        }
        let g = gain(i);
        for c in 0..CHANNELS {
            buf[f * CHANNELS + c] *= g;
        }
    }
}

/// One tick's audio, made by [`AudioOut::chunk`].
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// Running time of the first sample, ns.
    pub pts_ns: i64,
    /// Length, ns.
    pub duration_ns: i64,
    /// Interleaved F32, `CHANNELS` per sample frame.
    pub samples: Vec<f32>,
    /// Whether the chunk carries any audio (not only silence).
    pub audible: bool,
}

/// What a tick asks of the audio.
#[derive(Debug, Clone, Copy)]
pub struct Want {
    /// The group's time at the tick's running time, in this source's own
    /// time (TAI ns); `None` when the tick has no time.
    pub source_ns: Option<i64>,
    /// Audio is to be heard: the audio switch is on, forward at exactly 1x,
    /// and the player is showing its own source.
    pub active: bool,
    /// The tracks that are heard (the group's `audio_tracks`).
    pub tracks: TrackMask,
}

/// Time the limiter takes to give the gain back, s.
const LIMITER_RELEASE_S: f64 = 0.05;

/// A peak limiter on the output: plain Rust, on the tick thread, no
/// look-ahead. A sample (any channel) beyond full scale takes the gain down at
/// once so that the output stays within [-1.0, 1.0]; the gain comes back to 1
/// over [`LIMITER_RELEASE_S`]. While no sample goes beyond full scale the gain
/// is exactly 1 and the audio passes sample for sample.
#[derive(Debug, Clone, Copy)]
pub struct Limiter {
    gain: f64,
}

impl Default for Limiter {
    fn default() -> Self {
        Self { gain: 1.0 }
    }
}

impl Limiter {
    /// Whether the gain is still coming back from a peak.
    pub fn is_limiting(&self) -> bool {
        self.gain < 1.0
    }

    /// Limit interleaved samples in place; the gain carries over to the next
    /// call. A sample that is not finite becomes silence.
    pub fn process(&mut self, buf: &mut [f32]) {
        let release = 1.0 - (-1.0 / (LIMITER_RELEASE_S * RATE as f64)).exp();
        let (frames, _) = buf.as_chunks_mut::<CHANNELS>();
        for frame in frames {
            let mut peak = 0.0f32;
            for v in frame.iter_mut() {
                if !v.is_finite() {
                    *v = 0.0;
                }
                peak = peak.max(v.abs());
            }
            self.gain += (1.0 - self.gain) * release;
            if self.gain > 0.999_999 {
                self.gain = 1.0;
            }
            if peak > 1.0 {
                self.gain = self.gain.min(1.0 / peak as f64);
            }
            if self.gain < 1.0 {
                let g = self.gain as f32;
                for v in frame.iter_mut() {
                    *v = (*v * g).clamp(-1.0, 1.0);
                }
            }
        }
    }
}

/// The audio clock and the state between ticks.
#[derive(Default)]
pub struct AudioOut {
    /// The next sample to push, on the running-time sample clock.
    clock: Option<i64>,
    /// The source sample the next chunk continues with, while audio plays.
    next_src: Option<i64>,
    /// The tracks the last chunk with audio was made from.
    tracks: TrackMask,
    limiter: Limiter,
    /// Leave the limiter out.
    unlimited: bool,
}

impl AudioOut {
    pub fn new() -> Self {
        Self::default()
    }

    /// An output without the limiter, for one track on its own: nothing is
    /// summed, so it goes out at unity as decoded.
    pub fn unlimited() -> Self {
        Self {
            unlimited: true,
            ..Self::default()
        }
    }

    /// The audio for the tick that spans running time `[rt, rt + period)`.
    /// `None` when the clock is already past the tick's end (nothing to
    /// make).
    pub fn chunk(
        &mut self,
        store: &AudioStore,
        rt_ns: i64,
        period_ns: i64,
        want: Want,
    ) -> Option<Chunk> {
        self.chunk_shaped(store, rt_ns, period_ns, want, |_, _| false)
    }

    /// [`Self::chunk`] with `shape` run on the samples before the limiter. It
    /// gets the running-time sample number of the first one and returns
    /// whether it changed any (see [`super::transition`]).
    pub fn chunk_shaped(
        &mut self,
        store: &AudioStore,
        rt_ns: i64,
        period_ns: i64,
        want: Want,
        shape: impl FnOnce(i64, &mut [f32]) -> bool,
    ) -> Option<Chunk> {
        let tick_start = sample_of(rt_ns.max(0));
        let tick_end = sample_of((rt_ns + period_ns).max(0));
        let first = match self.clock {
            Some(c) if (tick_start - c).abs() <= MAX_CATCH_UP => c,
            _ => tick_start,
        };
        let n = tick_end - first;
        if n <= 0 {
            return None;
        }
        self.clock = Some(tick_end);
        let n = n as usize;
        let mut samples = vec![0.0f32; n * CHANNELS];
        let mut audible = false;
        // Where the source is for the chunk's first sample.
        let src_start = want.source_ns.map(|t| sample_of(t) + (first - tick_start));
        match (want.active, src_start) {
            (true, Some(src)) => {
                let continues = self
                    .next_src
                    .is_some_and(|ns| (src - ns).abs() <= CONTINUE_TOLERANCE);
                let start = if continues {
                    self.next_src.unwrap()
                } else {
                    src
                };
                let mask = want.tracks;
                let before = self.tracks;
                if continues && before != mask {
                    // The choice changed between ticks: tracks that stay go
                    // on, the ones that join fade in and the ones that leave
                    // fade out, over the same short ramp as any other edge.
                    audible = store.read_faded(start, mask.both(before), &mut samples);
                    let mut joining = vec![0.0f32; n * CHANNELS];
                    audible |= store.read_faded(start, mask.only(before), &mut joining);
                    ramp(&mut joining, 0, FADE.min(n), |i| {
                        (i + 1) as f32 / FADE as f32
                    });
                    let mut leaving = vec![0.0f32; FADE.min(n) * CHANNELS];
                    store.read_faded(start, before.only(mask), &mut leaving);
                    let len = leaving.len() / CHANNELS;
                    ramp(&mut leaving, 0, len, |i| 1.0 - (i + 1) as f32 / FADE as f32);
                    audible |= leaving.iter().any(|v| *v != 0.0);
                    for (s, j) in samples.iter_mut().zip(&joining) {
                        *s += *j;
                    }
                    for (s, l) in samples.iter_mut().zip(&leaving) {
                        *s += *l;
                    }
                } else {
                    audible = store.read_faded(start, mask, &mut samples);
                }
                self.tracks = mask;
                if !continues {
                    // A jump: the new audio fades in over the old one
                    // fading out, or from silence when none was playing.
                    ramp(&mut samples, 0, FADE.min(n), |i| {
                        (i + 1) as f32 / FADE as f32
                    });
                    if let Some(old) = self.next_src {
                        let mut tail = vec![0.0f32; FADE.min(n) * CHANNELS];
                        store.read_faded(old, before, &mut tail);
                        let len = tail.len() / CHANNELS;
                        ramp(&mut tail, 0, len, |i| 1.0 - (i + 1) as f32 / FADE as f32);
                        for (s, t) in samples.iter_mut().zip(&tail) {
                            *s += *t;
                        }
                        audible |= tail.iter().any(|v| *v != 0.0);
                    }
                }
                self.next_src = Some(start + n as i64);
            }
            _ => {
                // Silence. Audio that was playing fades out over what it
                // would have gone on with.
                if let Some(old) = self.next_src.take() {
                    let len = FADE.min(n);
                    let mut tail = vec![0.0f32; len * CHANNELS];
                    store.read_faded(old, self.tracks, &mut tail);
                    ramp(&mut tail, 0, len, |i| 1.0 - (i + 1) as f32 / FADE as f32);
                    samples[..tail.len()].copy_from_slice(&tail);
                    audible = tail.iter().any(|v| *v != 0.0);
                }
            }
        }
        if shape(first, &mut samples) {
            audible = samples.iter().any(|v| *v != 0.0);
        }
        // The sum of the tracks (and of a crossfade or a mix) is kept within
        // full scale.
        if !self.unlimited {
            self.limiter.process(&mut samples);
        }
        Some(Chunk {
            pts_ns: ns_of(first),
            duration_ns: ns_of(first + n as i64) - ns_of(first),
            samples,
            audible,
        })
    }
}

/// Read `out.len()/CHANNELS` samples from `from`, with a fade where covered
/// audio starts or ends inside the span (a gap, the edge of what is
/// decoded). Whether any audio was found.
///
/// The fades are functions of the absolute position, so the chunks on both
/// sides of a boundary fade consistently. A span that ends right after the
/// chunk is faded out inside it: the next chunk would be silent, and what
/// was already pushed cannot be changed.
fn read_faded(store: &TrackClips, from: i64, out: &mut [f32]) -> bool {
    let n = out.len() / CHANNELS;
    store.read(from, out);
    let to = from + n as i64;
    let spans = store.spans(from - FADE as i64, to + FADE as i64);
    let mut any = false;
    for (a, b) in spans {
        if b <= from || a >= to {
            continue;
        }
        any = true;
        // Fade in after the start of the span.
        if a > from - FADE as i64 {
            let at = (a - from).max(0) as usize;
            let done = (from - a).max(0) as usize;
            ramp(out, at, FADE.saturating_sub(done), |i| {
                ((done + i + 1) as f32 / FADE as f32).min(1.0)
            });
        }
        // Fade out before the end of the span.
        if b < to + FADE as i64 {
            let begin = b - FADE as i64;
            let at = (begin - from).max(0) as usize;
            let skip = (from - begin).max(0) as usize;
            let len = (b - from).max(0) as usize - at;
            ramp(out, at, len.min(n), |i| {
                1.0 - ((skip + i + 1) as f32 / FADE as f32).min(1.0)
            });
        }
    }
    any
}

/// Floor of a level, dBFS: silence and anything below.
pub const LEVEL_FLOOR_DB: f32 = -120.0;
/// How fast the peak falls: 20 dB in 300 ms.
const PEAK_FALL_DB_PER_NS: f32 = 20.0 / 300_000_000.0;

fn to_db(lin: f32) -> f32 {
    if lin.is_finite() && lin > 1e-6 {
        (20.0 * lin.log10()).clamp(LEVEL_FLOOR_DB, 6.0)
    } else {
        LEVEL_FLOOR_DB
    }
}

/// A player's audio level, per channel, in dBFS, of the audio it pushed:
/// the peak (with a decay) and the RMS of the last tick. Written by the tick
/// thread only; read by the state builder. Atomics (f32 bits), no locks and
/// no allocation.
#[derive(Debug)]
pub struct AudioLevels {
    peak: [AtomicU32; CHANNELS],
    rms: [AtomicU32; CHANNELS],
}

impl Default for AudioLevels {
    fn default() -> Self {
        let f = || AtomicU32::new(LEVEL_FLOOR_DB.to_bits());
        Self {
            peak: [f(), f()],
            rms: [f(), f()],
        }
    }
}

impl AudioLevels {
    /// Take one tick's pushed audio (`None`: nothing was pushed, which is
    /// silence) of `duration_ns`.
    pub fn update(&self, samples: Option<&[f32]>, duration_ns: i64) {
        let fall = PEAK_FALL_DB_PER_NS * duration_ns.max(0) as f32;
        for ch in 0..CHANNELS {
            let (mut peak, mut sum, mut n) = (0f32, 0f64, 0usize);
            if let Some(s) = samples {
                for v in s.iter().skip(ch).step_by(CHANNELS) {
                    let v = if v.is_finite() { *v } else { 0.0 };
                    peak = peak.max(v.abs());
                    sum += (v as f64) * (v as f64);
                    n += 1;
                }
            }
            let rms = if n > 0 {
                (sum / n as f64).sqrt() as f32
            } else {
                0.0
            };
            let held = f32::from_bits(self.peak[ch].load(Ordering::Relaxed)) - fall;
            let peak_db = to_db(peak).max(held).max(LEVEL_FLOOR_DB);
            self.peak[ch].store(peak_db.to_bits(), Ordering::Relaxed);
            self.rms[ch].store(to_db(rms).to_bits(), Ordering::Relaxed);
        }
    }

    /// `(peak, rms)` per channel, dBFS.
    pub fn read(&self) -> ([f32; CHANNELS], [f32; CHANNELS]) {
        let g = |a: &[AtomicU32; CHANNELS]| {
            let mut o = [LEVEL_FLOOR_DB; CHANNELS];
            for (o, a) in o.iter_mut().zip(a) {
                let v = f32::from_bits(a.load(Ordering::Relaxed));
                *o = if v.is_finite() {
                    v.max(LEVEL_FLOOR_DB)
                } else {
                    LEVEL_FLOOR_DB
                };
            }
            o
        };
        (g(&self.peak), g(&self.rms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_silence_is_the_floor() {
        let l = AudioLevels::default();
        l.update(Some(&vec![0.0; 1920]), 20_000_000);
        assert_eq!(l.read(), ([-120.0; 2], [-120.0; 2]));
        l.update(None, 20_000_000);
        assert_eq!(l.read(), ([-120.0; 2], [-120.0; 2]));
    }

    #[test]
    fn levels_full_scale_sine() {
        let l = AudioLevels::default();
        let mut s = Vec::new();
        for i in 0..4800 {
            let v = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48000.0).sin();
            s.push(v);
            s.push(0.0); // right is silent
        }
        l.update(Some(&s), 100_000_000);
        let (p, r) = l.read();
        assert!(p[0] > -0.1 && p[0] <= 0.0, "{p:?}");
        assert!((r[0] + 3.01).abs() < 0.1, "{r:?}");
        assert_eq!((p[1], r[1]), (-120.0, -120.0));
    }

    #[test]
    fn levels_peak_decays_20db_in_300ms_and_rms_does_not_hold() {
        let l = AudioLevels::default();
        l.update(Some(&vec![1.0; 1920]), 20_000_000);
        assert!(l.read().0[0] > -0.1);
        for _ in 0..15 {
            l.update(None, 20_000_000);
        }
        let (p, r) = l.read();
        assert!((p[0] + 20.0).abs() < 0.5, "{p:?}");
        assert_eq!(r[0], -120.0);
        for _ in 0..1000 {
            l.update(None, 20_000_000);
        }
        assert_eq!(l.read().0, [-120.0; 2]);
    }

    #[test]
    fn levels_never_nan() {
        let l = AudioLevels::default();
        l.update(Some(&[f32::NAN, f32::INFINITY, 0.5, -0.5]), 20_000_000);
        let (p, r) = l.read();
        assert!(p.iter().chain(&r).all(|v| v.is_finite() && *v >= -120.0));
    }

    fn track_clip(track: usize, seg: i64, start: i64, frames: usize, v: f32) -> AudioClip {
        AudioClip {
            track,
            ..clip(seg, start, frames, v)
        }
    }

    /// One chunk of 960 samples that starts at sample `from` of the source.
    fn chunk_at(store: &AudioStore, from: i64) -> Chunk {
        AudioOut::new()
            .chunk(store, 0, period_ns(), play(ns_of(from)))
            .unwrap()
    }

    fn want_tracks(src_ns: i64, tracks: Option<&[u32]>) -> Want {
        Want {
            tracks: TrackMask::of(tracks),
            ..play(src_ns)
        }
    }

    /// Three tracks of constant 0.25, 0.125 and 0.0625 over a second.
    fn three_tracks() -> AudioStore {
        let mut s = AudioStore::default();
        for (k, v) in [0.25f32, 0.125, 0.0625].into_iter().enumerate() {
            s.insert(track_clip(k, 1, 0, 48_000, v));
        }
        s
    }

    fn mid_value(tracks: Option<&[u32]>) -> f32 {
        let s = three_tracks();
        let c = AudioOut::new()
            .chunk(&s, 0, period_ns(), want_tracks(ns_of(5_000), tracks))
            .unwrap();
        c.samples[600 * CHANNELS]
    }

    #[test]
    fn audio_tracks_absent_is_all_empty_is_silence_a_subset_is_summed() {
        assert!((mid_value(None) - 0.4375).abs() < 1e-6);
        assert!((mid_value(Some(&[0, 1, 2])) - 0.4375).abs() < 1e-6);
        assert!((mid_value(Some(&[0, 2])) - 0.3125).abs() < 1e-6);
        assert!(
            (mid_value(Some(&[1, 1])) - 0.125).abs() < 1e-6,
            "a repeat counts once"
        );
        let s = three_tracks();
        let c = AudioOut::new()
            .chunk(&s, 0, period_ns(), want_tracks(ns_of(5_000), Some(&[])))
            .unwrap();
        assert!(!c.audible && c.samples.iter().all(|v| *v == 0.0));
    }

    #[test]
    fn an_index_the_player_lacks_plays_nothing() {
        // Two tracks only: 5 adds nothing, and is not an error.
        let mut s = AudioStore::default();
        s.insert(track_clip(0, 1, 0, 48_000, 0.25));
        s.insert(track_clip(1, 1, 0, 48_000, 0.125));
        let at = |tracks: &[u32]| {
            AudioOut::new()
                .chunk(&s, 0, period_ns(), want_tracks(ns_of(5_000), Some(tracks)))
                .unwrap()
        };
        let c = at(&[1, 5]);
        assert!((c.samples[600 * CHANNELS] - 0.125).abs() < 1e-6);
        let c = at(&[5]);
        assert!(!c.audible && c.samples.iter().all(|v| *v == 0.0));
        // An index at or above the cap names nothing.
        assert_eq!(
            TrackMask::of(Some(&[MAX_TRACKS as u32])),
            TrackMask::of(Some(&[]))
        );
    }

    #[test]
    fn a_selection_change_between_ticks_crossfades() {
        let s = three_tracks();
        let mut out = AudioOut::new();
        let c1 = out
            .chunk(&s, 0, period_ns(), want_tracks(ns_of(5_000), Some(&[0])))
            .unwrap();
        assert!((c1.samples[600 * CHANNELS] - 0.25).abs() < 1e-6);
        // The next tick continues the source, with track 1 instead of 0.
        let c2 = out
            .chunk(
                &s,
                period_ns(),
                period_ns(),
                want_tracks(ns_of(5_000) + period_ns(), Some(&[1])),
            )
            .unwrap();
        assert!(c2.audible);
        let v = |i: usize| c2.samples[i * CHANNELS];
        assert!(
            (v(0) - 0.25).abs() < 0.01,
            "starts where the old track was: {}",
            v(0)
        );
        for i in 1..FADE {
            let step = (v(i) - v(i - 1)).abs();
            assert!(step < 0.002, "no click at {i}: {step}");
        }
        assert!(v(FADE / 2) < v(0) && v(FADE / 2) > 0.125, "in between");
        assert!(
            (v(FADE + 10) - 0.125).abs() < 1e-6,
            "then only the new track"
        );
        assert!((v(900) - 0.125).abs() < 1e-6);
    }

    #[test]
    fn two_tracks_are_summed_at_unity() {
        let mut s = AudioStore::default();
        s.insert(track_clip(0, 1, 0, 4800, 0.25));
        s.insert(track_clip(1, 1, 0, 4800, 0.125));
        let c = chunk_at(&s, 1000);
        // Past the fade-in at the start of the chunk.
        let mid = 600;
        assert!((c.samples[mid * CHANNELS] - 0.375).abs() < 1e-6);
        assert!((c.samples[mid * CHANNELS + 1] - 0.375).abs() < 1e-6);
        assert_eq!(s.track_count(), 2);
    }

    #[test]
    fn four_tracks_are_summed_at_unity() {
        let mut s = AudioStore::default();
        for (k, v) in [0.0625f32, 0.125, 0.25, 0.0625].into_iter().enumerate() {
            s.insert(track_clip(k, 1, 0, 4800, v));
        }
        let c = chunk_at(&s, 1000);
        assert!((c.samples[600 * CHANNELS] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_single_track_passes_sample_for_sample() {
        // The signal of one track, below full scale, is what it was before
        // the tracks and the limiter: the stored samples, with the 5 ms
        // fade-in where the audio starts.
        let data: Vec<f32> = (0..4800)
            .flat_map(|i| [(i as f32 * 0.37).sin() * 0.9; CHANNELS])
            .collect();
        let mut s = AudioStore::default();
        s.insert(AudioClip {
            track: 0,
            seg: 1,
            start: 0,
            data: Arc::new(data.clone()),
        });
        let c = chunk_at(&s, 1000);
        for i in 0..960 {
            let fade = if i < FADE {
                (i + 1) as f32 / FADE as f32
            } else {
                1.0
            };
            let want = data[(1000 + i) * CHANNELS] * fade;
            assert_eq!(c.samples[i * CHANNELS], want, "sample {i}");
            assert_eq!(c.samples[i * CHANNELS + 1], want, "sample {i}");
        }
    }

    #[test]
    fn loud_tracks_stay_within_full_scale() {
        let mut s = AudioStore::default();
        for k in 0..4 {
            s.insert(track_clip(k, 1, 0, 9600, 0.9));
        }
        let mut out = AudioOut::new();
        let mut peak = 0.0f32;
        for k in 0..4 {
            let c = out
                .chunk(
                    &s,
                    k * period_ns(),
                    period_ns(),
                    play(ns_of(1000) + k * period_ns()),
                )
                .unwrap();
            assert!(c.samples.iter().all(|v| (-1.0..=1.0).contains(v)));
            peak = c.samples.iter().fold(peak, |m, v| m.max(v.abs()));
        }
        assert!(peak > 0.99, "limited, not silenced: {peak}");
    }

    #[test]
    fn the_limiter_leaves_quiet_audio_alone_and_gives_the_gain_back() {
        let mut l = Limiter::default();
        let mut loud = vec![2.0f32; 480 * CHANNELS];
        l.process(&mut loud);
        assert!(loud.iter().all(|v| v.abs() <= 1.0));
        // After a peak, quiet audio is back to unity within the release.
        let quiet = vec![0.25f32; 48_000 * CHANNELS];
        let mut q = quiet.clone();
        l.process(&mut q);
        assert!(q[0] < 0.25, "still releasing");
        assert_eq!(&q[q.len() - 100..], &quiet[quiet.len() - 100..]);
        // Not finite is silence.
        let mut bad = vec![f32::NAN, f32::INFINITY];
        l.process(&mut bad);
        assert_eq!(bad, vec![0.0, 0.0]);
    }

    #[test]
    fn a_track_that_ends_with_its_segment_fades_out_and_the_others_go_on() {
        // Segment 1 has two tracks, segment 2 (right after it) one.
        let mut s = AudioStore::default();
        s.insert(track_clip(0, 1, 0, 48_000, 0.25));
        s.insert(track_clip(1, 1, 0, 48_000, 0.25));
        s.insert(track_clip(0, 2, 48_000, 48_000, 0.25));
        let mut out = AudioOut::new();
        let c1 = out.chunk(&s, 0, period_ns(), play(ns_of(47_040))).unwrap();
        let c2 = out
            .chunk(&s, period_ns(), period_ns(), play(ns_of(48_000)))
            .unwrap();
        assert!((c1.samples[600 * CHANNELS] - 0.5).abs() < 1e-6, "both");
        let last = c1.samples[959 * CHANNELS];
        assert!((last - 0.25).abs() < 1e-6, "the second track faded out");
        assert!(c1.samples[800 * CHANNELS] > c1.samples[900 * CHANNELS]);
        assert!(c2.samples.iter().all(|v| (v - 0.25).abs() < 1e-6));
    }

    #[test]
    fn a_track_that_appears_fades_in_and_the_others_go_on() {
        let mut s = AudioStore::default();
        s.insert(track_clip(0, 1, 0, 96_000, 0.25));
        s.insert(track_clip(1, 2, 48_000, 48_000, 0.25));
        let c = chunk_at(&s, 48_000);
        assert!(c.samples[0] < 0.26, "starts inside the fade-in");
        assert!(c.samples[100 * CHANNELS] < c.samples[200 * CHANNELS]);
        assert!((c.samples[500 * CHANNELS] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_segment_decoded_again_replaces_its_tracks() {
        let mut s = AudioStore::default();
        let a = track_clip(0, 1, 0, 100, 0.5);
        let b = track_clip(1, 1, 0, 100, 0.5);
        s.replace_seg(1, vec![a.clone(), b]);
        assert_eq!(s.track_count(), 2);
        s.replace_seg(1, vec![a]);
        assert_eq!(s.track_count(), 1);
        assert_eq!(s.bytes_of(1), 100 * CHANNELS as u64 * 4);
        s.evict_except(&HashSet::new());
        assert!(s.is_empty());
    }

    #[test]
    fn tracks_beyond_the_limit_are_not_assembled() {
        let pieces: Vec<TrackPieces> = (0..MAX_TRACKS + 2)
            .map(|_| vec![(0, vec![0.5; 100 * CHANNELS])])
            .collect();
        let clips = assemble_tracks(1, &pieces, -1_000_000, 1_000_000_000);
        assert_eq!(clips.len(), MAX_TRACKS);
        assert_eq!(clips.last().map(|c| c.track), Some(MAX_TRACKS - 1));
    }

    fn clip(seg: i64, start: i64, frames: usize, v: f32) -> AudioClip {
        AudioClip {
            track: 0,
            seg,
            start,
            data: Arc::new(vec![v; frames * CHANNELS]),
        }
    }

    fn period_ns() -> i64 {
        20_000_000
    }

    fn play(src_ns: i64) -> Want {
        Want {
            source_ns: Some(src_ns),
            active: true,
            tracks: TrackMask::ALL,
        }
    }

    #[test]
    fn sample_numbers_round_trip() {
        for t in [0, 1_000_000_000, 1_795_526_557_010_000_000i64] {
            assert!((ns_of(sample_of(t)) - t).abs() <= 21_000);
        }
        assert_eq!(sample_of(1_000_000_000), RATE);
    }

    /// Clips whose starts round to a sample or two after the end of the one
    /// before leave no zero samples between them (#1976).
    #[test]
    fn a_hole_of_a_sample_or_two_between_clips_is_bridged() {
        let mut s = AudioStore::default();
        s.insert(clip(1, 0, 1000, 0.25));
        // One sample missing at 1000, two at 2000 and 2001.
        s.insert(clip(2, 1001, 999, 0.25));
        s.insert(clip(3, 2002, 998, 0.25));
        // Each hole inside a read, at its start and at its end.
        for (from, len) in [
            (900, 200),
            (1000, 100),
            (901, 100),
            (1950, 100),
            (2001, 100),
            (1901, 100),
        ] {
            let mut out = vec![0.0f32; len * CHANNELS];
            assert!(s.read_faded(from, TrackMask::ALL, &mut out));
            assert!(
                out.iter().all(|v| (v - 0.25).abs() < 1e-6),
                "a hole in the {len} samples from {from}"
            );
        }
    }

    #[test]
    fn pieces_are_placed_by_their_time_with_gaps_left_silent() {
        let one = vec![1.0f32; 100 * CHANNELS];
        let two = vec![2.0f32; 100 * CHANNELS];
        let t0 = ns_of(1000);
        let c = assemble(7, 0, &[(t0, one), (ns_of(1150), two)], 0, ns_of(100_000)).unwrap();
        assert_eq!(c.start, 1000);
        assert_eq!(c.frames(), 250);
        assert_eq!(c.data[0], 1.0);
        assert_eq!(c.data[120 * CHANNELS], 0.0, "the gap");
        assert_eq!(c.data[249 * CHANNELS], 2.0);
    }

    #[test]
    fn assemble_keeps_only_the_range() {
        let d = vec![1.0f32; 1000 * CHANNELS];
        let c = assemble(1, 0, &[(ns_of(0), d)], ns_of(200), ns_of(700)).unwrap();
        assert_eq!((c.start, c.frames()), (200, 500));
        assert!(assemble(1, 0, &[], 0, 10).is_none());
    }

    #[test]
    fn the_store_reads_across_clips_and_evicts_with_its_segments() {
        let mut s = AudioStore::default();
        s.insert(clip(1, 0, 1000, 0.5));
        s.insert(clip(2, 1000, 1000, 0.25));
        let mut out = vec![0.0f32; 200 * CHANNELS];
        s.tracks[&0].read(900, &mut out);
        assert_eq!(out[0], 0.5);
        assert_eq!(out[199 * CHANNELS], 0.25);
        assert_eq!(
            s.tracks[&0].spans(0, 2000),
            vec![(0, 2000)],
            "abutting clips are one span"
        );
        s.evict_except(&HashSet::from([2]));
        let mut out = vec![0.0f32; 10 * CHANNELS];
        s.tracks[&0].read(0, &mut out);
        assert_eq!(out[0], 0.0);
        assert_eq!(s.bytes_of(1), 0);
        assert!(s.bytes_of(2) > 0);
    }

    #[test]
    fn a_running_clock_gives_contiguous_chunks_of_the_right_length() {
        let mut s = AudioStore::default();
        s.insert(clip(1, 0, 48_000, 0.5));
        let mut out = AudioOut::new();
        let mut end = None;
        let mut total = 0;
        // 29.97 fps: 1601.6 samples a tick.
        let fd = 33_366_667i64;
        for k in 0..30 {
            let rt = k * fd;
            let c = out.chunk(&s, rt, fd, play(10_000_000 + rt)).unwrap();
            if let Some(e) = end {
                assert_eq!(sample_of(c.pts_ns), e, "no hole, no overlap");
            }
            end = Some(sample_of(c.pts_ns) + (c.samples.len() / CHANNELS) as i64);
            total += c.samples.len() / CHANNELS;
        }
        assert_eq!(total as i64, sample_of(30 * fd));
    }

    #[test]
    fn audio_at_1x_continues_and_is_the_stored_signal() {
        let mut s = AudioStore::default();
        // A ramp, to see which samples come out.
        let data: Vec<f32> = (0..48_000)
            .flat_map(|i| [i as f32 / 48_000.0; CHANNELS])
            .collect();
        s.insert(AudioClip {
            track: 0,
            seg: 1,
            start: 0,
            data: Arc::new(data),
        });
        let mut out = AudioOut::new();
        let c1 = out.chunk(&s, 0, period_ns(), play(ns_of(10_000))).unwrap();
        let c2 = out
            .chunk(
                &s,
                period_ns(),
                period_ns(),
                play(ns_of(10_000) + period_ns()),
            )
            .unwrap();
        assert!(c1.audible && c2.audible);
        // Past the fade at the start of the first chunk it is the signal.
        let mid = 500;
        assert!((c1.samples[mid * CHANNELS] - (10_000 + mid) as f32 / 48_000.0).abs() < 1e-3);
        assert!((c2.samples[0] - (10_960) as f32 / 48_000.0).abs() < 1e-3);
    }

    #[test]
    fn leaving_1x_is_silence_after_a_short_fade_out() {
        let mut s = AudioStore::default();
        s.insert(clip(1, 0, 48_000, 0.5));
        let mut out = AudioOut::new();
        out.chunk(&s, 0, period_ns(), play(ns_of(5_000))).unwrap();
        let silent = Want {
            source_ns: Some(ns_of(5_960)),
            active: false,
            tracks: TrackMask::ALL,
        };
        let c = out.chunk(&s, period_ns(), period_ns(), silent).unwrap();
        assert_eq!(
            c.samples.len(),
            960 * CHANNELS,
            "silence is a buffer, not a hole"
        );
        assert!(c.samples[0] > 0.4, "the audio goes on, fading");
        assert_eq!(c.samples[FADE * CHANNELS + 2], 0.0);
        let c = out.chunk(&s, 2 * period_ns(), period_ns(), silent).unwrap();
        assert!(!c.audible && c.samples.iter().all(|v| *v == 0.0));
    }

    #[test]
    fn a_jump_crossfades_instead_of_clicking() {
        let mut s = AudioStore::default();
        s.insert(clip(1, 0, 96_000, 0.5));
        let mut out = AudioOut::new();
        out.chunk(&s, 0, period_ns(), play(ns_of(5_000))).unwrap();
        // The source jumps by a second.
        let c = out
            .chunk(&s, period_ns(), period_ns(), play(ns_of(50_000)))
            .unwrap();
        assert!(
            (c.samples[0] - 0.5).abs() < 0.05,
            "starts where the old audio was"
        );
        assert!((c.samples[600 * CHANNELS] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn missing_audio_is_silence_with_faded_edges() {
        let mut s = AudioStore::default();
        // 10 ms of audio, then nothing.
        s.insert(clip(1, 0, 480, 0.5));
        let mut out = AudioOut::new();
        let c = out.chunk(&s, 0, period_ns(), play(0)).unwrap();
        assert!(c.audible);
        assert_eq!(c.samples[600 * CHANNELS], 0.0);
        // Faded out before its end, not cut at 0.5.
        assert!(c.samples[479 * CHANNELS] < 0.01);
        // Nothing at all: silence.
        let c = out
            .chunk(&AudioStore::default(), period_ns(), period_ns(), play(0))
            .unwrap();
        assert!(!c.audible);
    }

    #[test]
    fn a_tick_that_would_repeat_the_clock_makes_nothing() {
        let s = AudioStore::default();
        let mut out = AudioOut::new();
        assert!(out.chunk(&s, 0, period_ns(), play(0)).is_some());
        assert!(out.chunk(&s, 0, period_ns(), play(0)).is_none());
    }

    #[test]
    fn a_long_stall_restarts_the_clock_at_the_tick() {
        let s = AudioStore::default();
        let mut out = AudioOut::new();
        out.chunk(&s, 0, period_ns(), play(0)).unwrap();
        let c = out.chunk(&s, 10_000_000_000, period_ns(), play(0)).unwrap();
        assert_eq!(c.samples.len(), 960 * CHANNELS);
        assert_eq!(c.pts_ns, 10_000_000_000);
    }
}
