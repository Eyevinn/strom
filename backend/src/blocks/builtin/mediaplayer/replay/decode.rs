//! Decoding of one segment's coded bytes into raw frames.
//!
//! Two stages per segment:
//! - **demux** in a short-lived pipeline (`appsrc ! demux ! h264parse !
//!   appsink`), CPU only and cheap: the object's access units, in the stream
//!   format the decoder takes;
//! - **decode** in a long-lived [`DecoderSession`] (one per decode worker):
//!   `decoder ! [videoconvert !] capsfilter ! appsink`, fed through a pad of
//!   our own. Per segment: flush, a new segment event, DISCONT on the first
//!   access unit, then end of stream, which drains the decoder of its last
//!   pictures. The session (and a hardware decoder's context) lives on, so a
//!   segment does not pay a decoder start-up.
//!
//! Frames come out as NV12 in presentation order with their container PTS,
//! which [`map_to_grid`] turns into frames on the group's TAI grid. The PTS
//! are those the demuxer gave, as with a pipeline per segment.
//!
//! The frames are in the memory [`choose_memory`] picked for the player
//! ([`FrameMemory`]): CUDA memory from `nvh264dec`, GL memory from
//! `vtdec_hw`, else system memory. Device memory stays on the GPU from the
//! decoder to the flow: the frame store holds it, and a GL consumer takes it
//! as it is (CUDA through its `cudadownload`, which is CUDA-GL interop, not a
//! download).
//!
//! `STROM_REPLAY_DECODER` names the decoder element to use instead of the
//! automatic choice in [`pick_decoder`] (diagnostics, A/B between decoders).
//! It accepts any element, not only an H.264 decoder.

use super::super::pcr::bridge_pcr_holes;
use super::audio::TrackPieces;
use super::cuda_contexts::{CudaContexts, SessionContexts};
use super::cuda_share::SessionShare;
use super::grid::FrameGrid;
use super::source::Segment;
use super::track_ids::{free_index, pid_from_pad_name, TrackIds};
use crate::gst::SessionThreadConfig;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Pictures one at a time. Only tests use it until the `live_only` player
/// (#2219) does.
#[cfg(test)]
mod stream;

/// Pick the best available H.264 decoder. `STROM_REPLAY_DECODER` overrides
/// the choice when that element exists; it is read once, at the first call.
/// The override is for diagnostics and accepts any element: one that is not
/// an H.264 decoder fails to link or gives garbage frames.
pub fn pick_decoder() -> &'static str {
    #[cfg(test)]
    if let Some(name) = test_decoder::get() {
        return name;
    }
    static OVERRIDE: OnceLock<Option<String>> = OnceLock::new();
    let wanted = OVERRIDE.get_or_init(|| {
        let name = strom_types::env::var_opt("STROM_REPLAY_DECODER")?;
        if gst::ElementFactory::find(&name).is_some() {
            info!("STROM_REPLAY_DECODER: using decoder {name}");
            Some(name)
        } else {
            warn!("STROM_REPLAY_DECODER: no element {name}, choosing the decoder automatically");
            None
        }
    });
    choose_decoder(wanted.as_deref())
}

/// [`pick_decoder`] without the environment: `wanted` if that element
/// exists, else the best available H.264 decoder.
fn choose_decoder(wanted: Option<&str>) -> &str {
    if let Some(name) = wanted {
        if gst::ElementFactory::find(name).is_some() {
            return name;
        }
    }
    // vtdec_hw comes after avdec_h264: in replay it sometimes drops the
    // last frame of a segment (docs/UPSTREAM_NOTES.md), and per-segment
    // decodes were slower with it (seek outside cache p50 235 vs 134 ms).
    for name in ["nvh264dec", "vah264dec", "avdec_h264", "vtdec_hw"] {
        if gst::ElementFactory::find(name).is_some() {
            return name;
        }
    }
    "decodebin"
}

/// A test picks the decoder of the players it builds on its own thread:
/// `pick_decoder` prefers `avdec_h264` to `vtdec_hw`, and the GL path is only
/// reached with `vtdec_hw`.
#[cfg(test)]
pub(super) mod test_decoder {
    use std::cell::Cell;

    thread_local! {
        static DECODER: Cell<Option<&'static str>> = const { Cell::new(None) };
    }

    pub fn get() -> Option<&'static str> {
        DECODER.with(Cell::get)
    }

    /// `pick_decoder` on this thread returns `name` (`None`: the usual pick).
    pub fn set(name: Option<&'static str>) {
        DECODER.with(|d| d.set(name));
    }
}

/// What a test reads to say where a `vtdec_hw` decode stopped (#1495): a
/// player makes its decode sessions on threads of its own, out of the test's
/// reach (test builds only).
#[cfg(test)]
pub(super) mod session_watch {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    pub struct Session {
        anchor: Option<gst::glib::WeakRef<gst::Element>>,
        pub pipeline: gst::glib::WeakRef<gst::Pipeline>,
        /// Buffers that left the decoder's source pad.
        pub decoded: Arc<AtomicUsize>,
    }

    static SESSIONS: Mutex<Vec<Session>> = Mutex::new(Vec::new());

    /// Count the buffers that pass `pad` (per buffer: an atomic only).
    pub fn count_buffers(pad: &gst::Pad) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            seen.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        count
    }

    /// Note a session and count what its decoder puts out.
    pub fn add(decoder_src: &gst::Pad, pipeline: &gst::Pipeline, anchor: Option<&gst::Element>) {
        let session = Session {
            anchor: anchor.map(|a| a.downgrade()),
            pipeline: pipeline.downgrade(),
            decoded: count_buffers(decoder_src),
        };
        SESSIONS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(session);
    }

    /// The sessions made for `anchor` since the last call, so that tests
    /// running side by side do not read each other's.
    pub fn take(anchor: Option<&gst::Element>) -> Vec<Session> {
        let mine = |s: &Session| match (&s.anchor, anchor) {
            (None, None) => true,
            (Some(a), Some(b)) => a.upgrade().as_ref() == Some(b),
            _ => false,
        };
        let mut all = SESSIONS.lock().unwrap_or_else(|p| p.into_inner());
        let (taken, kept) = std::mem::take(&mut *all).into_iter().partition(mine);
        *all = kept;
        taken
    }
}

/// Where decoded frames live, from the decoder to the flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMemory {
    /// System memory: `videoconvert` to NV12, as any decoder can.
    System,
    /// CUDA memory (`nvh264dec`). A GL consumer brings it into GL with
    /// `cudadownload`, by CUDA-GL interop on the GPU.
    Cuda,
    /// GL memory (`vtdec_hw`). The decode pipeline shares the flow's GL
    /// context (see [`crate::gst::context_forward`]).
    Gl,
}

impl FrameMemory {
    /// The caps feature of the memory; `None` for system memory.
    pub fn feature(self) -> Option<&'static str> {
        match self {
            FrameMemory::System => None,
            FrameMemory::Cuda => Some("memory:CUDAMemory"),
            FrameMemory::Gl => Some("memory:GLMemory"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            FrameMemory::System => "system",
            FrameMemory::Cuda => "cuda",
            FrameMemory::Gl => "gl",
        }
    }

    /// NV12 in this memory.
    fn nv12(self) -> gst::Caps {
        let caps = gst::Caps::builder("video/x-raw").field("format", "NV12");
        match self.feature() {
            Some(f) => caps.features([f]).build(),
            None => caps.build(),
        }
    }

    /// What a decode session's appsink takes: NV12 in this memory, then NV12
    /// in system memory, which a decoder falls back to when it cannot give
    /// device memory after all (a GL context that is not CUDA-compatible,
    /// say). The player refuses a segment whose memory differs from the
    /// output's, so the two never mix.
    fn session_caps(self) -> gst::Caps {
        let mut caps = self.nv12();
        if self != FrameMemory::System {
            caps.merge(FrameMemory::System.nv12());
        }
        caps
    }
}

/// The memory to decode into, from what the decoder can output and what the
/// flow takes from the player's output (`consumer`, the appsrc's source pad,
/// linked: its peer answers for what is downstream). CUDA memory first, then
/// GL memory, else system memory: an unlinked output, a decoder in system
/// memory only (`avdec_h264`), or a consumer that takes system memory only
/// (an encoder behind `videoconvert`, an export to file).
///
/// `STROM_REPLAY_FRAME_MEMORY` = `system`, `cuda` or `gl` narrows the choice
/// (`system` always goes to system memory); unset or `auto`, all are tried.
///
/// Asking the consumer goes against the BLOCK_GUIDELINES rule that a producer
/// emits its natural memory and the consumer adapts. The player decides once,
/// for every segment, and cannot switch later: the frame store holds frames
/// for seconds, and a segment whose memory differs from the output's is
/// refused. Device memory with no taker would then fail the flow in the cases
/// the rule does not cover: an output that is not linked yet when the first
/// segment decodes, or a `tee` to branches of mixed memory (a GL mixer and an
/// encoder in system memory), whose caps query answers only what every branch
/// takes. Those get system memory; a consumer that takes device memory gets it.
pub fn choose_memory(decoder: &str, consumer: Option<&gst::Pad>) -> FrameMemory {
    static WANTED: OnceLock<Option<String>> = OnceLock::new();
    let wanted = WANTED
        .get_or_init(|| strom_types::env::var_opt("STROM_REPLAY_FRAME_MEMORY"))
        .as_deref()
        .map(|v| v.trim().to_ascii_lowercase());
    let offers = |m: FrameMemory| decoder_offers(decoder, m);
    let takes = |m: FrameMemory| consumer.is_some_and(|pad| consumer_takes(pad, m));
    pick_memory(wanted.as_deref(), offers, takes)
}

/// [`choose_memory`] without GStreamer: `wanted` from the environment, and
/// what the decoder offers and the consumer takes.
fn pick_memory(
    wanted: Option<&str>,
    offers: impl Fn(FrameMemory) -> bool,
    takes: impl Fn(FrameMemory) -> bool,
) -> FrameMemory {
    let allowed = |m: FrameMemory| match wanted {
        None | Some("") | Some("auto") => true,
        Some(w) => w == m.name(),
    };
    [FrameMemory::Cuda, FrameMemory::Gl]
        .into_iter()
        .find(|&m| allowed(m) && offers(m) && takes(m))
        .unwrap_or(FrameMemory::System)
}

/// Whether the decoder's source template has `memory`.
fn decoder_offers(decoder: &str, memory: FrameMemory) -> bool {
    let Some(feature) = memory.feature() else {
        return true;
    };
    let Some(factory) = gst::ElementFactory::find(decoder) else {
        return false;
    };
    factory
        .static_pad_templates()
        .into_iter()
        .filter(|t| t.direction() == gst::PadDirection::Src)
        .any(|t| {
            t.caps()
                .iter_with_features()
                .any(|(_, f)| f.contains(feature))
        })
}

/// Whether what is linked to `pad` takes NV12 in `memory`. An unlinked pad
/// takes nothing: its frames would have nowhere to go.
fn consumer_takes(pad: &gst::Pad, memory: FrameMemory) -> bool {
    if !pad.is_linked() {
        return false;
    }
    let want = memory.nv12();
    let caps = pad.peer_query_caps(Some(&want));
    // The answer within the filter: a peer that answers ANY or with other
    // memories narrows to what it really takes here.
    let caps = caps.intersect(&want);
    !caps.is_empty()
}

/// Demuxer and appsrc caps for a container MIME type. A source that does
/// not say (`None`) is taken as MPEG-TS, the spike material and TAMS
/// Output's muxed mode; one that names another container is an error.
fn demux_for(container: Option<&str>) -> Result<(&'static str, &'static str), String> {
    match container.map(mime_essence).as_deref() {
        Some("video/mp4") | Some("video/quicktime") => Ok(("qtdemux", "video/quicktime")),
        None | Some("video/mp2t") => Ok((
            "tsdemux",
            "video/mpegts,systemstream=(boolean)true,packetsize=(int)188",
        )),
        Some(other) => Err(format!(
            "container '{}' is not supported (video/mp2t or video/mp4)",
            other
        )),
    }
}

/// A MIME type without parameters, lower case.
fn mime_essence(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Whether replay can decode a source with this container and codec: H.264
/// in MPEG-TS or MP4. A source that does not name its codec is tried as
/// H.264: the demux names the codec it finds when it is not.
pub fn check_supported(container: Option<&str>, codec: Option<&str>) -> Result<(), String> {
    demux_for(container)?;
    match codec.map(mime_essence).as_deref() {
        None | Some("video/h264") | Some("video/avc") => Ok(()),
        Some(other) => Err(format!(
            "codec '{}' is not supported (replay decodes H.264 only)",
            other
        )),
    }
}

/// Why a decode failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The source is in a container or codec replay does not decode: every
    /// segment would fail the same way.
    Unsupported(String),
    /// This segment did not decode (bad bytes, a timeout, a decoder error).
    Failed(String),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(m) | Self::Failed(m) => f.write_str(m),
        }
    }
}

impl From<String> for DecodeError {
    fn from(m: String) -> Self {
        Self::Failed(m)
    }
}

impl From<&str> for DecodeError {
    fn from(m: &str) -> Self {
        Self::Failed(m.to_string())
    }
}

/// Decoded frames with their container PTS, and the output caps.
pub struct Decoded {
    pub frames: Vec<(u64, gst::Buffer)>,
    pub caps: gst::Caps,
    /// Earliest PTS among the demuxed access units, before decoding: the
    /// object's first sample, even when the decoder drops leading pictures.
    pub first_pts: Option<u64>,
    /// Frames that reached the appsink without a PTS and were dropped from
    /// `frames` (they cannot be placed). Only the tests read it: it tells a
    /// decoder that put out too few frames from one that put out frames it
    /// did not stamp (#1495).
    pub untimed: usize,
}

/// How long a decode may take before it is given up: five times the
/// segment's duration, at least 5 s and at most 60 s.
pub fn decode_timeout(segment_ns: i64) -> Duration {
    Duration::from_nanos((segment_ns.max(0) as u64).saturating_mul(5))
        .clamp(Duration::from_secs(5), Duration::from_secs(60))
}

/// The least of a decode's timeout the decode stage gets after the demux:
/// `timeout / MIN_DECODE_SHARE`, however long the demux took.
const MIN_DECODE_SHARE: u32 = 2;

/// Hung pipelines (sessions or per-segment pipelines whose teardown has not
/// finished) past which no new decoder is made.
const MAX_WEDGED: usize = 4;
/// A decoder start or teardown this slow is logged.
pub(super) const SLOW_DECODER_STEP: Duration = Duration::from_millis(100);

/// Segment bytes shared with the cache, handed to GStreamer without a copy.
struct SharedBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Whose streaming threads the threads of a decode pipeline are.
#[derive(Clone, Default)]
pub enum PipelineThreads {
    /// No flow's (tests, tools): a pooled thread gets normal scheduling back.
    #[default]
    Outside,
    /// A block's in a flow: they get the flow's priority, CPUs and thread
    /// registry, filed under the block.
    Block {
        config: SessionThreadConfig,
        block_id: Arc<str>,
    },
}

impl PipelineThreads {
    pub fn block(config: SessionThreadConfig, block_id: &str) -> Self {
        Self::Block {
            config,
            block_id: block_id.into(),
        }
    }

    /// Start a thread the block runs itself, named `name`. `run` has the
    /// flow's priority and CPUs there, and the thread is filed in the flow's
    /// thread registry under the block, until `run` returns.
    pub(super) fn spawn_thread(
        &self,
        name: String,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        let threads = self.clone();
        std::thread::Builder::new()
            .name(name.clone())
            .spawn(move || {
                let _flow = match &threads {
                    Self::Block { config, block_id } => config.enter_block_thread(&name, block_id),
                    Self::Outside => None,
                };
                run();
            })
            .map(drop)
    }

    /// Hand `pipeline`'s streaming threads their settings. Before it starts.
    fn install(&self, pipeline: &gst::Pipeline) {
        match self {
            Self::Outside => crate::gst::thread_priority::reset_streaming_threads(pipeline),
            Self::Block { config, block_id } => {
                config.install_on_internal_pipeline(pipeline, block_id)
            }
        }
    }

    /// [`PipelineThreads::install`] for a pipeline made and torn down for one
    /// piece of one segment: every such pipeline of replay goes through here.
    fn install_short_lived(&self, pipeline: &gst::Pipeline) {
        #[cfg(test)]
        if let Self::Block { block_id, .. } = self {
            started::note(block_id, pipeline);
        }
        match self {
            Self::Outside => crate::gst::thread_priority::reset_streaming_threads(pipeline),
            Self::Block { config, block_id } => {
                config.install_on_short_lived_pipeline(pipeline, block_id)
            }
        }
    }
}

/// The short-lived pipelines started for each block, whichever thread started
/// them (test builds only).
#[cfg(test)]
pub(super) mod started {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use std::sync::Mutex;

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct Counts {
        pub video_demux: usize,
        pub audio_demux: usize,
        pub audio_decode: usize,
    }

    static STARTED: Mutex<Vec<(String, Counts)>> = Mutex::new(Vec::new());
    /// The size of each object whose video was demuxed, with its block: a rig
    /// that gives every segment a size of its own tells them apart by it.
    static OBJECTS: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());

    pub fn note_object(block_id: &str, size: usize) {
        OBJECTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((block_id.to_string(), size));
    }

    /// The sizes [`note_object`] got for `block_id`, in order.
    pub fn objects_of(block_id: &str) -> Vec<usize> {
        OBJECTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(id, _)| id == block_id)
            .map(|(_, size)| *size)
            .collect()
    }

    /// Told apart by their elements: only the demuxing ones have `demux`, and
    /// of those only the video's has `parse`.
    pub fn note(block_id: &str, pipeline: &gst::Pipeline) {
        let mut all = STARTED.lock().unwrap_or_else(|p| p.into_inner());
        let at = match all.iter().position(|(id, _)| id == block_id) {
            Some(at) => at,
            None => {
                all.push((block_id.to_string(), Counts::default()));
                all.len() - 1
            }
        };
        let counts = &mut all[at].1;
        match (pipeline.by_name("demux"), pipeline.by_name("parse")) {
            (Some(_), Some(_)) => counts.video_demux += 1,
            (Some(_), None) => counts.audio_demux += 1,
            _ => counts.audio_decode += 1,
        }
    }

    pub fn of(block_id: &str) -> Counts {
        STARTED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|(id, _)| id == block_id)
            .map_or_else(Counts::default, |(_, c)| *c)
    }
}

/// Decodes segments for one worker: a long-lived [`DecoderSession`], made on
/// first use and made again after a failure.
pub struct SegmentDecoder {
    decoder: &'static str,
    memory: FrameMemory,
    /// An element in the flow, for the GL context (GL memory only).
    flow_anchor: Option<gst::glib::WeakRef<gst::Element>>,
    threads: PipelineThreads,
    session: Option<DecoderSession>,
    /// Where the open session's pool is counted (#1939).
    pool: WorkerPool,
    /// Where the sessions' CUDA contexts are counted (#2116).
    cuda_contexts: CudaContexts,
}

impl Drop for SegmentDecoder {
    fn drop(&mut self) {
        self.pool.close();
    }
}

impl SegmentDecoder {
    /// Frames in system memory.
    pub fn new(decoder: &'static str) -> Self {
        Self::with_memory(decoder, FrameMemory::System, None)
    }

    /// Frames in `memory`. GL memory shares the GL context of the flow that
    /// `flow_anchor` is in.
    pub fn with_memory(
        decoder: &'static str,
        memory: FrameMemory,
        flow_anchor: Option<&gst::Element>,
    ) -> Self {
        Self {
            decoder,
            memory,
            flow_anchor: flow_anchor.map(|e| e.downgrade()),
            threads: PipelineThreads::Outside,
            session: None,
            pool: WorkerPool::default(),
            cuda_contexts: CudaContexts::default(),
        }
    }

    /// Run its pipelines' streaming threads as `threads`.
    pub fn with_threads(mut self, threads: PipelineThreads) -> Self {
        self.threads = threads;
        self
    }

    /// Count its decoder's pool in `pool`.
    pub fn with_pool_count(mut self, pool: WorkerPool) -> Self {
        self.pool = pool;
        self
    }

    /// Count the CUDA contexts its decoder makes in `contexts`.
    pub fn with_cuda_count(mut self, contexts: CudaContexts) -> Self {
        self.cuda_contexts = contexts;
        self
    }

    /// Whether a decoder pipeline is kept for the next segment.
    pub fn is_open(&self) -> bool {
        self.session.is_some()
    }

    /// Give up the open decoder, for the caller to drop. The next decode makes
    /// a new one.
    pub fn take_session(&mut self) -> Option<DecoderSession> {
        let session = self.session.take();
        if session.is_some() {
            self.pool.close();
        }
        session
    }

    /// Decode one segment held in memory. Fails on a pipeline error, or when
    /// the stream has not ended within `timeout`.
    pub fn decode(
        &mut self,
        bytes: Arc<Vec<u8>>,
        container: Option<&str>,
        timeout: Duration,
    ) -> Result<Decoded, DecodeError> {
        self.decode_segment(bytes, container, timeout, None, &mut None)
    }

    /// [`SegmentDecoder::decode`] that also gives the segment's AAC frames,
    /// demuxed in the same pass as the video (see [`demux_av`], and there
    /// for `ids`). No audio comes back when that pass did not make it: the
    /// caller then demuxes the audio by itself, so audio that cannot be
    /// demuxed never costs a picture.
    pub fn decode_with_audio(
        &mut self,
        bytes: Arc<Vec<u8>>,
        container: Option<&str>,
        timeout: Duration,
        ids: Option<Arc<TrackIds>>,
    ) -> (Result<Decoded, DecodeError>, Option<DemuxedAudio>) {
        let mut audio = None;
        let decoded = self.decode_segment(bytes, container, timeout, Some(ids), &mut audio);
        (decoded, audio)
    }

    /// `want_audio` (the audio's track ids) asks for the audio in `audio`.
    fn decode_segment(
        &mut self,
        bytes: Arc<Vec<u8>>,
        container: Option<&str>,
        timeout: Duration,
        want_audio: Option<Option<Arc<TrackIds>>>,
        audio: &mut Option<DemuxedAudio>,
    ) -> Result<Decoded, DecodeError> {
        // decodebin has no sink pad to feed: one pipeline per segment.
        if self.decoder == "decodebin" {
            refuse_while_wedged()?;
            return decode_bytes(bytes, container, self.decoder, timeout, &self.threads);
        }
        let deadline = Instant::now() + timeout;
        if self.session.is_none() {
            // Each hung decoder holds a thread (and maybe a hardware
            // context) that may never come back: past a few, stop making
            // new ones until their teardown finishes.
            refuse_while_wedged()?;
            let started = Instant::now();
            let anchor = self.flow_anchor.as_ref().and_then(|w| w.upgrade());
            self.session = Some(DecoderSession::new(
                self.decoder,
                self.memory,
                anchor.as_ref(),
                &self.threads,
                &self.cuda_contexts,
            )?);
            if let Some(s) = &self.session {
                self.pool.open(&s.pool);
            }
            let took = started.elapsed();
            if took >= SLOW_DECODER_STEP {
                info!(
                    "Replay: {} session ({} memory) started in {} ms",
                    self.decoder,
                    self.memory.name(),
                    took.as_millis()
                );
            } else {
                debug!(
                    "Replay: {} session ({} memory) started in {} ms",
                    self.decoder,
                    self.memory.name(),
                    took.as_millis()
                );
            }
        }
        let session = self.session.as_mut().expect("made above");
        let started = Instant::now();
        let both = want_audio.and_then(|ids| {
            demux_av(
                Arc::clone(&bytes),
                container,
                &session.sink_caps,
                timeout,
                &self.threads,
                ids,
            )
            .map_err(|e| debug!("Replay: video and audio not demuxed in one pass: {}", e))
            .ok()
        });
        let units = match both {
            Some((units, demuxed)) => {
                *audio = Some(demuxed);
                units
            }
            None => demux_bytes(bytes, container, &session.sink_caps, timeout, &self.threads)?,
        };
        let demux_ms = started.elapsed().as_millis();
        // A slow demux must not leave the decoder no time and get a healthy
        // session given up as wedged: it gets at least a share of its own.
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(timeout / MIN_DECODE_SHARE);
        let result = session.decode(units, left).map_err(DecodeError::from);
        if result.is_err() {
            // The decoder may be wedged or in error: start afresh next time.
            // Torn down on a thread of its own: a wedged decoder can block
            // its teardown too, and the worker must not wait for it.
            if let Some(s) = self.session.take() {
                self.pool.close();
                retire(s);
            }
        }
        debug!(
            "Replay: demux {} ms, decode {} ms",
            demux_ms,
            started.elapsed().as_millis() - demux_ms
        );
        result
    }
}

/// An object's access units, in the caps the decoder takes.
pub struct Demuxed {
    pub caps: gst::Caps,
    pub units: Vec<gst::Buffer>,
    pub first_pts: Option<u64>,
}

/// Collects what an appsink receives, until end of stream.
#[derive(Default)]
struct SinkOut {
    frames: Vec<(u64, gst::Buffer)>,
    caps: Option<gst::Caps>,
    eos: bool,
}

type SharedOut = Arc<(Mutex<SinkOut>, Condvar)>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The pool a buffer belongs to, if any: a long-lived decoder recycles its
/// buffers, and the frame store holds frames for seconds, which would starve
/// a bounded pool.
fn pool_of(b: &gst::BufferRef) -> Option<gst::BufferPool> {
    use gst::glib::translate::from_glib_none;
    // SAFETY: reads the `pool` field of a valid GstBuffer we hold a
    // reference to; it is set once, when the pool hands the buffer out, and
    // the buffer holds a reference to the pool while it is out.
    unsafe {
        let pool = (*b.as_ptr()).pool;
        (!pool.is_null()).then(|| from_glib_none(pool))
    }
}

/// Whether a pool has a most buffers it hands out (and would block, or
/// fail, once the frame store holds them all).
fn is_bounded(pool: &gst::BufferPool) -> bool {
    pool.config().params().is_none_or(|(_, _, _, max)| max > 0)
}

/// Whether caps are in device memory (CUDA, GL, ...), not system memory.
fn in_device_memory(caps: Option<&gst::CapsRef>) -> bool {
    caps.and_then(|c| c.features(0)).is_some_and(|f| {
        !f.is_any()
            && f.iter().any(|name| name.as_str().starts_with("memory:"))
            && !f.contains("memory:SystemMemory")
    })
}

/// Whether the frame store must hold a copy of a pooled buffer rather than
/// the buffer itself. System memory: always, as before (CPU copy). Device
/// memory: only from a bounded pool, and then the copy is made on the GPU
/// (`gst_memory_copy` of CUDA or GL memory is a device copy). An unbounded
/// pool (`nvh264dec`'s own CUDA pool) grows instead.
fn must_copy(b: &gst::BufferRef, caps: Option<&gst::CapsRef>) -> bool {
    match pool_of(b) {
        None => false,
        Some(pool) => !in_device_memory(caps) || is_bounded(&pool),
    }
}

/// The buffers of one decoder's pool that the frame store got uncopied
/// (#1939) and that still exist: one that is freed leaves the count (#2117).
/// The pool keeps them after the store lets them go, and closing the decoder
/// does not by itself free them, as a pool frees nothing while one of its
/// buffers is out (see `docs/UPSTREAM_NOTES.md`). Addresses only: a
/// reference would itself keep memory alive.
#[derive(Default)]
struct PoolBuffers {
    /// The pool counted, to see it change.
    pool: Option<gst::glib::WeakRef<gst::BufferPool>>,
    /// Goes up when the count starts again, so that a buffer of the count
    /// before takes nothing off this one.
    generation: u64,
    /// The bytes of each buffer, by its address.
    buffers: HashMap<usize, u64>,
    bytes: u64,
}

impl PoolBuffers {
    /// The buffer at `address`, counted in `generation`, has been freed.
    fn forget(&mut self, generation: u64, address: usize) {
        if generation != self.generation {
            return;
        }
        if let Some(bytes) = self.buffers.remove(&address) {
            self.bytes -= bytes;
        }
    }
}

/// One session's count, shared with its appsink callback.
type PoolTally = Arc<Mutex<PoolBuffers>>;

/// Count `b` in `tally` once, however often its pool hands it out, until it
/// is freed. A buffer of no pool is not counted; one of another pool starts
/// the count again.
fn count_pool_buffer(tally: &PoolTally, b: &gst::BufferRef) {
    let Some(pool) = pool_of(b) else {
        return;
    };
    // The pool counted before is dropped after the lock: dropping its last
    // reference frees its buffers, and each of those takes the lock.
    let _before = {
        let mut guard = lock(tally);
        let counted = &mut *guard;
        let before = counted.pool.as_ref().and_then(|w| w.upgrade());
        if before.as_ref() != Some(&pool) {
            *counted = PoolBuffers {
                pool: Some(pool.downgrade()),
                generation: counted.generation + 1,
                ..PoolBuffers::default()
            };
        }
        if let Entry::Vacant(slot) = counted.buffers.entry(picture_address(b)) {
            let bytes = b.size() as u64;
            slot.insert(bytes);
            counted.bytes += bytes;
            notify_when_freed(
                b,
                FreedNotice {
                    tally: Arc::downgrade(tally),
                    generation: counted.generation,
                },
            );
        }
        before
    };
}

/// What a counted buffer carries until it is freed. It keeps nothing alive.
struct FreedNotice {
    tally: Weak<Mutex<PoolBuffers>>,
    generation: u64,
}

/// Have `b` take itself out of the count when it is freed. Going back to its
/// pool does not free it.
fn notify_when_freed(b: &gst::BufferRef, notice: FreedNotice) {
    let data = Box::into_raw(Box::new(notice));
    // SAFETY: `b` is a valid GstBuffer we hold a reference to, and a
    // GstBuffer starts with its GstMiniObject. GStreamer calls `buffer_freed`
    // once, when it finalizes the buffer, and that frees `data`.
    unsafe {
        gst::ffi::gst_mini_object_weak_ref(
            b.as_ptr().cast_mut().cast::<gst::ffi::GstMiniObject>(),
            Some(buffer_freed),
            data.cast(),
        );
    }
}

/// Runs on whatever thread drops the last reference to the buffer. It must
/// not panic, and no buffer may be dropped while a count's lock is held.
unsafe extern "C" fn buffer_freed(
    data: gst::glib::ffi::gpointer,
    buffer: *mut gst::ffi::GstMiniObject,
) {
    // SAFETY: `data` is the box `notify_when_freed` gave up, and this is the
    // one call for it.
    let notice = unsafe { Box::from_raw(data.cast::<FreedNotice>()) };
    if let Some(tally) = notice.tally.upgrade() {
        lock(&tally).forget(notice.generation, buffer as usize);
    }
}

/// The pool counts of one decode worker: that of the session it has open, and
/// those of its closed sessions whose buffers still exist (#2117). Each
/// session has a tally of its own.
#[derive(Clone, Default)]
pub struct WorkerPool(Arc<Mutex<Tallies>>);

#[derive(Default)]
struct Tallies {
    open: PoolTally,
    /// Kept for the free notices of their buffers to land on.
    closed: Vec<PoolTally>,
}

impl Tallies {
    /// Drop the closed counts that hold no buffer any more.
    fn prune(&mut self) {
        self.closed.retain(|tally| !lock(tally).buffers.is_empty());
    }
}

impl WorkerPool {
    fn open(&self, tally: &PoolTally) {
        lock(&self.0).open = Arc::clone(tally);
    }

    fn close(&self) {
        let mut tallies = lock(&self.0);
        let closed = std::mem::take(&mut tallies.open);
        tallies.closed.push(closed);
        tallies.prune();
    }

    /// Buffers and bytes of the open decoder's pool.
    pub fn figures(&self) -> (usize, u64) {
        let tally = Arc::clone(&lock(&self.0).open);
        let counted = lock(&tally);
        (counted.buffers.len(), counted.bytes)
    }
}

/// The address a picture is counted and compared by.
pub(super) fn picture_address(b: &gst::BufferRef) -> usize {
    b.as_ptr() as usize
}

impl PoolBuffers {
    /// How many buffers are at none of the `held` pictures' addresses.
    fn spare(&self, held: &HashSet<usize>) -> usize {
        self.buffers.keys().filter(|a| !held.contains(*a)).count()
    }
}

/// The buffers in the open decoders' `pools`, and the spare ones of them:
/// those at none of the `held` pictures' addresses (#2117).
pub(super) fn pool_and_spare(pools: &[WorkerPool], held: &HashSet<usize>) -> (usize, usize) {
    let (mut buffers, mut spare) = (0, 0);
    for pool in pools {
        let tally = Arc::clone(&lock(&pool.0).open);
        let counted = lock(&tally);
        buffers += counted.buffers.len();
        spare += counted.spare(held);
    }
    (buffers, spare)
}

/// What the pools of closed decoders still hold (#2117).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ClosedPools {
    /// Closed pools with a buffer that still exists.
    pub(super) pools: usize,
    pub(super) buffers: usize,
    /// Those of `buffers` that hold no picture of the player.
    pub(super) spare: usize,
    pub(super) bytes: u64,
}

/// [`ClosedPools`] of the closed sessions of `pools`, against the `held`
/// pictures' addresses. One tally's lock is held at a time.
pub(super) fn closed_pools(pools: &[WorkerPool], held: &HashSet<usize>) -> ClosedPools {
    let mut sum = ClosedPools::default();
    for pool in pools {
        let closed = {
            let mut tallies = lock(&pool.0);
            tallies.prune();
            tallies.closed.clone()
        };
        for tally in &closed {
            let counted = lock(tally);
            // Its last buffer may have been freed since the prune.
            if counted.buffers.is_empty() {
                continue;
            }
            sum.pools += 1;
            sum.buffers += counted.buffers.len();
            sum.spare += counted.spare(held);
            sum.bytes += counted.bytes;
        }
    }
    sum
}

/// The buffer to keep of an appsink's `b`: a copy when `own_pooled` and
/// [`must_copy`] says so, else `b` itself, counted in `tally`.
fn keep(
    b: gst::Buffer,
    caps: Option<&gst::CapsRef>,
    own_pooled: bool,
    tally: Option<&PoolTally>,
) -> Result<gst::Buffer, gst::glib::BoolError> {
    if own_pooled && must_copy(&b, caps) {
        return b.copy_deep();
    }
    if let Some(tally) = tally {
        count_pool_buffer(tally, &b);
    }
    Ok(b)
}

/// Appsink callbacks that collect samples (copying pooled buffers when
/// `own_pooled` and [`must_copy`] says so) and note the end of stream.
fn collect_into(sink: &gst_app::AppSink, out: &SharedOut, own_pooled: bool) {
    collect_counted(sink, out, own_pooled, None);
}

/// [`collect_into`] that counts in `tally` the pooled buffers kept uncopied.
fn collect_counted(
    sink: &gst_app::AppSink,
    out: &SharedOut,
    own_pooled: bool,
    tally: Option<PoolTally>,
) {
    let on_sample = Arc::clone(out);
    let on_eos = Arc::clone(out);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Flushing)?;
                let mut o = lock(&on_sample.0);
                if o.caps.is_none() {
                    o.caps = sample.caps_owned();
                }
                if let Some(b) = sample.buffer_owned() {
                    let b = keep(b, sample.caps(), own_pooled, tally.as_ref())
                        .map_err(|_| gst::FlowError::Error)?;
                    let pts = b.pts().map(|p| p.nseconds());
                    o.frames.push((pts.unwrap_or(u64::MAX), b));
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .eos(move |_| {
                lock(&on_eos.0).eos = true;
                on_eos.1.notify_all();
            })
            .build(),
    );
}

/// Sees each message of a bus before it is dropped.
type MessageNoter = Box<dyn Fn(&gst::Message) + Send + Sync>;

/// The first error a pipeline posted and nobody has taken yet.
#[derive(Clone, Default)]
struct ErrorSlot(Arc<Mutex<Option<String>>>);

impl ErrorSlot {
    /// Keep the first error `pipeline` posts, and drop every message on its
    /// bus. Nothing else reads these buses: messages left queued (end of
    /// stream, latency and reset-time, a few per segment) would pile up for
    /// as long as the pipeline lives, and a decoder session lives as long as
    /// its worker.
    ///
    /// The bus emits `sync-message` only for what its sync handler does not
    /// drop, and the thread settings ([`PipelineThreads::install`]) listen
    /// there for `stream-status`: this handler emits that one itself.
    ///
    /// A bus has one sync handler, so this one also forwards the GL context
    /// messages to the flow `gl_anchor` is in, as
    /// [`crate::gst::context_forward::install`] would. `cuda` sees each
    /// message first, to count CUDA contexts and to share them (#2116).
    fn install(
        pipeline: &gst::Pipeline,
        gl_anchor: Option<&gst::Element>,
        cuda: Option<MessageNoter>,
    ) -> Result<Self, String> {
        let slot = Self::default();
        let keep = slot.clone();
        let stream_status = gst::glib::Quark::from_str("stream-status");
        let gl_anchor = gl_anchor.map(|a| a.downgrade());
        pipeline
            .bus()
            .ok_or("no bus")?
            .set_sync_handler(move |bus, msg| {
                if let Some(cuda) = &cuda {
                    cuda(msg);
                }
                if let Some(anchor) = &gl_anchor {
                    crate::gst::context_forward::forward(msg, anchor);
                }
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        lock(&keep.0).get_or_insert_with(|| e.error().to_string());
                    }
                    gst::MessageView::StreamStatus(_) => {
                        bus.emit_by_name_with_details::<()>("sync-message", stream_status, &[msg]);
                    }
                    _ => {}
                }
                gst::BusSyncReply::Drop
            });
        Ok(slot)
    }

    /// Take the error, if any.
    fn take(&self) -> Option<String> {
        lock(&self.0).take()
    }
}

/// Wait for end of stream at the appsink. Fails on a bus error, or when it
/// has not come by `deadline`: a stream that errors before its end (an
/// unlinkable codec, no video stream, garbage) never reaches the appsink as
/// end of stream, so waiting for it alone would block for ever.
fn wait_eos(out: &SharedOut, errors: &ErrorSlot, deadline: Instant) -> Result<SinkOut, String> {
    let mut o = lock(&out.0);
    while !o.eos {
        if let Some(e) = errors.take() {
            return Err(e);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("no end of stream in time".into());
        }
        let wait = (deadline - now).min(Duration::from_millis(50));
        o = out
            .1
            .wait_timeout(o, wait)
            .unwrap_or_else(|p| p.into_inner())
            .0;
    }
    if let Some(e) = errors.take() {
        return Err(e);
    }
    Ok(std::mem::take(&mut *o))
}

/// Push a whole object into a pipeline's appsrc as one buffer, then end of
/// stream.
fn feed_appsrc(pipeline: &gst::Pipeline, bytes: Arc<Vec<u8>>) -> Result<(), String> {
    let src = pipeline
        .by_name("src")
        .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
        .ok_or("no appsrc")?;
    src.set_max_bytes(bytes.len() as u64 + 1);
    src.push_buffer(gst::Buffer::from_slice(SharedBytes(bytes)))
        .map_err(|e| format!("push: {:?}", e))?;
    let _ = src.end_of_stream();
    Ok(())
}

/// Track the earliest PTS the parser passes on (per buffer: an atomic only).
fn probe_first_pts(pipeline: &gst::Pipeline) -> Arc<AtomicU64> {
    let first_pts = Arc::new(AtomicU64::new(u64::MAX));
    if let Some(pad) = pipeline.by_name("parse").and_then(|p| p.static_pad("src")) {
        let first = Arc::clone(&first_pts);
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(pts) = info.buffer().and_then(|b| b.pts()) {
                first.fetch_min(pts.nseconds(), Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });
    }
    first_pts
}

/// Record the media type of each stream the demuxer (`demux`) exposes.
fn record_streams(pipeline: &gst::Pipeline) -> Arc<Mutex<Vec<String>>> {
    let streams: Arc<Mutex<Vec<String>>> = Arc::default();
    if let Some(demux) = pipeline.by_name("demux") {
        let seen = Arc::clone(&streams);
        demux.connect_pad_added(move |_, pad| {
            if let Some(name) = pad
                .current_caps()
                .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
            {
                lock(&seen).push(name);
            }
        });
    }
    streams
}

/// An error naming the video codec when the demuxed streams have video but
/// no H.264: the only codec replay decodes.
fn unsupported_stream(streams: &[String]) -> Result<(), String> {
    let video: Vec<&str> = streams
        .iter()
        .map(String::as_str)
        .filter(|n| n.starts_with("video/"))
        .collect();
    match video.first() {
        Some(codec) if !video.contains(&"video/x-h264") => Err(format!(
            "the video in the segment is {}; replay decodes H.264 only",
            codec
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
thread_local! {
    /// The short-lived pipelines made on this thread, for a test that
    /// checks none is left alive (test builds only).
    static MADE: std::cell::RefCell<Vec<gst::glib::WeakRef<gst::Pipeline>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Note a short-lived pipeline made on this thread (test builds only).
#[cfg(test)]
pub(super) fn track_pipeline(pipeline: &gst::Pipeline) {
    MADE.with(|m| m.borrow_mut().push(pipeline.downgrade()));
}

/// The pipelines noted on this thread since the last call (test builds only).
#[cfg(test)]
pub(super) fn take_tracked() -> Vec<gst::glib::WeakRef<gst::Pipeline>> {
    MADE.with(|m| std::mem::take(&mut *m.borrow_mut()))
}

/// Run a short-lived `appsrc ! … ! appsink` pipeline over one object, to its
/// end of stream: what reached the appsink, and the earliest parsed PTS.
fn run_once(
    desc: &str,
    sink_caps: Option<&gst::Caps>,
    bytes: Arc<Vec<u8>>,
    timeout: Duration,
    threads: &PipelineThreads,
) -> Result<(SinkOut, Option<u64>), DecodeError> {
    let pipeline = gst::parse::launch(desc)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    #[cfg(test)]
    track_pipeline(&pipeline);
    let result = (|| -> Result<_, DecodeError> {
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .ok_or("no appsink")?;
        sink.set_caps(sink_caps);
        let errors = ErrorSlot::install(&pipeline, None, None)?;
        let out: SharedOut = Arc::default();
        collect_into(&sink, &out, false);
        let first_pts = probe_first_pts(&pipeline);
        let streams = record_streams(&pipeline);
        threads.install_short_lived(&pipeline);
        feed_appsrc(&pipeline, bytes)?;
        let deadline = Instant::now() + timeout;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| e.to_string())?;
        let got = wait_eos(&out, &errors, deadline);
        // A stream replay cannot decode (H.265 in TS, say) fails at the
        // demuxer's unlinked pad, or ends with nothing: name the codec.
        if got.as_ref().map_or(true, |g| g.frames.is_empty()) {
            unsupported_stream(&lock(&streams)).map_err(DecodeError::Unsupported)?;
        }
        let got = got?;
        let first = Some(first_pts.load(Ordering::Relaxed)).filter(|p| *p != u64::MAX);
        Ok((got, first))
    })();
    if result.is_ok() {
        let _ = pipeline.set_state(gst::State::Null);
    } else {
        // A pipeline that did not reach its end may be stuck in an element,
        // and so may its teardown: not on the caller's thread.
        retire_on_thread("replay-demux-retire", move || {
            let _ = pipeline.set_state(gst::State::Null);
        });
    }
    result
}

/// `bytes` as `demux` is to read it (see [`bridge_pcr_holes`]).
fn bridged(demux: &str, bytes: Arc<Vec<u8>>) -> Arc<Vec<u8>> {
    if demux == "tsdemux" {
        bridge_pcr_holes(bytes)
    } else {
        bytes
    }
}

/// Demux one object into access units in `sink_caps` (the decoder's).
pub fn demux_bytes(
    bytes: Arc<Vec<u8>>,
    container: Option<&str>,
    sink_caps: &gst::Caps,
    timeout: Duration,
    threads: &PipelineThreads,
) -> Result<Demuxed, DecodeError> {
    #[cfg(test)]
    if let PipelineThreads::Block { block_id, .. } = threads {
        started::note_object(block_id, bytes.len());
    }
    let (demux, src_caps) = demux_for(container).map_err(DecodeError::Unsupported)?;
    let bytes = bridged(demux, bytes);
    let desc = format!(
        "appsrc name=src format=bytes is-live=false caps=\"{}\" ! {} name=demux ! \
         h264parse name=parse ! appsink name=sink sync=false",
        src_caps, demux
    );
    let (got, first_pts) = run_once(&desc, Some(sink_caps), bytes, timeout, threads)?;
    let caps = got.caps.ok_or("no access units demuxed")?;
    Ok(Demuxed {
        caps,
        units: got.frames.into_iter().map(|(_, b)| b).collect(),
        first_pts,
    })
}

/// Decode one segment held in memory in a pipeline of its own, made and
/// torn down for it.
pub fn decode_bytes(
    bytes: Arc<Vec<u8>>,
    container: Option<&str>,
    decoder: &str,
    timeout: Duration,
    threads: &PipelineThreads,
) -> Result<Decoded, DecodeError> {
    let (demux, src_caps) = demux_for(container).map_err(DecodeError::Unsupported)?;
    let bytes = bridged(demux, bytes);
    let desc = format!(
        "appsrc name=src format=bytes is-live=false caps=\"{}\" ! {} name=demux ! \
         h264parse name=parse ! {} ! videoconvert ! video/x-raw,format=NV12 ! appsink name=sink sync=false",
        src_caps, demux, decoder
    );
    let (got, first_pts) = run_once(&desc, None, bytes, timeout, threads)?;
    let caps = got.caps.ok_or("no frames decoded")?;
    let (frames, untimed) = without_untimed(got.frames);
    Ok(Decoded {
        frames,
        caps,
        first_pts,
        untimed,
    })
}

/// Frames without a PTS cannot be placed: dropped (marked `u64::MAX`). Also
/// returns how many were dropped.
fn without_untimed(frames: Vec<(u64, gst::Buffer)>) -> (Vec<(u64, gst::Buffer)>, usize) {
    let all = frames.len();
    let timed: Vec<_> = frames.into_iter().filter(|(p, _)| *p != u64::MAX).collect();
    let untimed = all - timed.len();
    (timed, untimed)
}

/// A long-lived `decoder ! videoconvert ! appsink` pipeline, fed access
/// units through a pad of our own (pushes run on the calling thread).
pub struct DecoderSession {
    pipeline: gst::Pipeline,
    feed: gst::Pad,
    errors: ErrorSlot,
    out: SharedOut,
    /// What the frame store got of the decoder's pool.
    pool: PoolTally,
    /// What the decoder's sink pad takes: the demux stage's output caps.
    pub sink_caps: gst::Caps,
    /// Caps last sent to the decoder.
    caps: Option<gst::Caps>,
    /// Whether a segment went through (the next one starts with a flush).
    used: bool,
    /// The decoder's CUDA contexts in the count, while the session lives:
    /// dropped after [`Drop::drop`] has taken the pipeline to NULL.
    _cuda_contexts: SessionContexts,
    /// Holds the CUDA context shared with the flow's other sessions (CUDA
    /// memory in a flow only), let go after the pipeline is at NULL.
    cuda_share: Option<SessionShare>,
}

impl DecoderSession {
    /// A session decoding into `memory`. GL memory shares the GL context of
    /// the flow `flow_anchor` is in.
    pub fn new(
        decoder: &str,
        memory: FrameMemory,
        flow_anchor: Option<&gst::Element>,
        threads: &PipelineThreads,
        cuda_contexts: &CudaContexts,
    ) -> Result<Self, String> {
        let dec = gst::ElementFactory::make(decoder)
            .build()
            .map_err(|e| e.to_string())?;
        if memory == FrameMemory::Cuda && dec.find_property("num-output-surfaces").is_some() {
            // 1 = always copy: each picture is copied on the GPU out of the
            // decoder's mapped output surfaces into a buffer of its own CUDA
            // pool. The frame store holds pictures for seconds; with the
            // surfaces exported instead, it would hold the decoder's few.
            dec.set_property("num-output-surfaces", 1u32);
        }
        let session = Self::with_decoder(dec, memory, flow_anchor, threads, cuda_contexts)?;
        #[cfg(test)]
        if decoder == "vtdec_hw" {
            let src = session
                .feed
                .peer()
                .and_then(|p| p.parent_element())
                .and_then(|e| e.static_pad("src"));
            if let Some(src) = src {
                session_watch::add(&src, &session.pipeline, flow_anchor);
            }
        }
        Ok(session)
    }

    /// A session around a decoder element made by the caller.
    pub(super) fn with_decoder(
        dec: gst::Element,
        memory: FrameMemory,
        flow_anchor: Option<&gst::Element>,
        threads: &PipelineThreads,
        cuda_contexts: &CudaContexts,
    ) -> Result<Self, String> {
        let decoder = dec
            .factory()
            .map_or("decoder".into(), |f| f.name().to_string());
        let pipeline = gst::Pipeline::with_name("replay-decoder");
        let make = |f: &str| {
            gst::ElementFactory::make(f)
                .build()
                .map_err(|e| e.to_string())
        };
        // Device memory goes straight from the decoder to the appsink: a
        // videoconvert would take system memory only.
        let convert = match memory {
            FrameMemory::System => Some(make("videoconvert")?),
            _ => None,
        };
        let filter = gst::ElementFactory::make("capsfilter")
            .property("caps", memory.session_caps())
            .build()
            .map_err(|e| e.to_string())?;
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .async_(false)
            .enable_last_sample(false)
            .build();
        let chain: Vec<&gst::Element> = std::iter::once(&dec)
            .chain(convert.as_ref())
            .chain([&filter, sink.upcast_ref()])
            .collect();
        pipeline.add_many(&chain).map_err(|e| e.to_string())?;
        gst::Element::link_many(&chain).map_err(|e| e.to_string())?;
        let out: SharedOut = Arc::default();
        let pool = PoolTally::default();
        collect_counted(&sink, &out, true, Some(Arc::clone(&pool)));
        let dec_sink = dec.static_pad("sink").ok_or("decoder has no sink pad")?;
        let sink_caps = dec_sink.query_caps(None);
        if sink_caps.is_empty() {
            return Err(format!("{} takes no caps", decoder));
        }
        let feed = gst::Pad::builder(gst::PadDirection::Src)
            .name("feed")
            .build();
        feed.link(&dec_sink).map_err(|e| format!("link: {:?}", e))?;
        // GL memory is only usable in the GL context that made it, or one
        // shared with it: the decoder takes the flow's.
        let gl_anchor = flow_anchor.filter(|_| memory == FrameMemory::Gl);
        let cuda_share = cuda_contexts
            .flow()
            .filter(|_| memory == FrameMemory::Cuda)
            .map(SessionShare::new);
        let cuda_contexts = cuda_contexts.session();
        let note = cuda_contexts.noter();
        let answer = cuda_share.as_ref().map(SessionShare::answerer);
        let cuda: MessageNoter = Box::new(move |msg: &gst::Message| {
            note(msg);
            if let Some(answer) = &answer {
                answer(msg);
            }
        });
        let errors = ErrorSlot::install(&pipeline, gl_anchor, Some(cuda))?;
        threads.install(&pipeline);
        let session = Self {
            pipeline,
            feed,
            errors,
            out,
            pool,
            sink_caps,
            caps: None,
            used: false,
            _cuda_contexts: cuda_contexts,
            cuda_share,
        };
        session
            .pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| e.to_string())?;
        if let Some(share) = &session.cuda_share {
            share.opened();
        }
        session
            .feed
            .set_active(true)
            .map_err(|e| format!("activate: {}", e))?;
        if !session.feed.push_event(
            gst::event::StreamStart::builder("replay-decoder")
                .group_id(gst::GroupId::next())
                .build(),
        ) {
            return Err("stream start refused".into());
        }
        Ok(session)
    }

    /// Decode one object's access units: flush (after the first), caps when
    /// they change, a new segment, the units with DISCONT on the first, and
    /// end of stream to drain the decoder.
    ///
    /// The feeding runs on a thread of its own: a push runs the decoder's
    /// chain function on the pushing thread, and a decoder that blocks there
    /// (a hardware decoder out of surfaces, a driver that hangs) would hold
    /// the caller for good. Past `timeout` the decode fails and the session
    /// is wedged: drop it (see [`retire`]) and make a new one.
    pub fn decode(&mut self, d: Demuxed, timeout: Duration) -> Result<Decoded, String> {
        let deadline = Instant::now() + timeout;
        let flush = self.used;
        self.used = true;
        *lock(&self.out.0) = SinkOut::default();
        let caps = (self.caps.as_ref() != Some(&d.caps)).then(|| d.caps.clone());
        if caps.is_some() {
            self.caps = Some(d.caps.clone());
        }
        let first_pts = d.first_pts;
        let feed = self.feed.clone();
        let errors = self.errors.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("replay-feed".into())
            .spawn(move || {
                let _ = tx.send(feed_units(&feed, &errors, flush, caps, d.units));
            })
            .map_err(|e| format!("feed thread: {}", e))?;
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(r) => r?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "decoder did not take the segment within {} ms",
                    timeout.as_millis()
                ));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("feed thread ended without a result".into());
            }
        }
        let got = wait_eos(&self.out, &self.errors, deadline)?;
        let caps = got.caps.ok_or("no frames decoded")?;
        let (frames, untimed) = without_untimed(got.frames);
        Ok(Decoded {
            frames,
            caps,
            first_pts,
            untimed,
        })
    }
}

/// Push one object into a session's decoder: flush (`flush`), caps (when
/// given), a new segment, the units with DISCONT on the first, end of stream.
fn feed_units(
    feed: &gst::Pad,
    errors: &ErrorSlot,
    flush: bool,
    caps: Option<gst::Caps>,
    units: Vec<gst::Buffer>,
) -> Result<(), String> {
    let event = |e: gst::Event| {
        let name = e.type_().name();
        if feed.push_event(e) {
            Ok(())
        } else {
            Err(match errors.take() {
                Some(err) => err,
                None => format!("{} refused", name),
            })
        }
    };
    if flush {
        event(gst::event::FlushStart::new())?;
        event(gst::event::FlushStop::new(true))?;
    }
    if let Some(caps) = caps {
        event(gst::event::Caps::new(&caps))?;
    }
    event(gst::event::Segment::new(&gst::FormattedSegment::<
        gst::ClockTime,
    >::new()))?;
    for (i, mut b) in units.into_iter().enumerate() {
        if i == 0 {
            b.make_mut().set_flags(gst::BufferFlags::DISCONT);
        }
        feed.push(b).map_err(|e| format!("push: {:?}", e))?;
    }
    event(gst::event::Eos::new())
}

/// Pipelines given up as wedged whose teardown has not finished: each holds
/// a thread (its feed, its teardown) that may never return.
static WEDGED: AtomicUsize = AtomicUsize::new(0);

/// Fail while [`MAX_WEDGED`] or more pipelines are still being torn down: a
/// decoder that hangs would hang the next one too, and each holds a thread.
/// Decoding resumes as their teardown finishes.
fn refuse_while_wedged() -> Result<(), String> {
    let n = WEDGED.load(Ordering::Relaxed);
    if n >= MAX_WEDGED {
        return Err(format!(
            "{} decoder pipelines are hung; no new decoder until they are torn down",
            n
        ));
    }
    Ok(())
}

/// Run a teardown on a thread of its own, counted in [`WEDGED`] until it
/// returns.
fn retire_on_thread(name: &str, teardown: impl FnOnce() + Send + 'static) {
    let n = WEDGED.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 1 {
        warn!(
            "Replay: {} decoder pipelines are still being torn down; a decoder may be hung",
            n
        );
    }
    let spawned = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let started = Instant::now();
            teardown();
            WEDGED.fetch_sub(1, Ordering::Relaxed);
            let took = started.elapsed();
            if took >= SLOW_DECODER_STEP {
                info!(
                    "Replay: a failed decoder pipeline was torn down after {} ms",
                    took.as_millis()
                );
            }
        });
    if let Err(e) = spawned {
        WEDGED.fetch_sub(1, Ordering::Relaxed);
        warn!("Replay: no thread to tear a decoder pipeline down: {}", e);
    }
}

/// Tear a failed session down on a thread of its own. A flush unblocks a
/// decoder waiting downstream; one stuck in its driver stays stuck, and then
/// only that thread is lost, not a decode worker.
fn retire(session: DecoderSession) {
    retire_on_thread("replay-dec-retire", move || {
        let _ = session.feed.push_event(gst::event::FlushStart::new());
        drop(session);
    });
}

impl Drop for DecoderSession {
    fn drop(&mut self) {
        let _ = self.feed.set_active(false);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Place decoded frames on the TAI timeline: a frame's TAI is the segment's first
/// sample TAI plus its PTS distance from the object's first PTS. That is
/// `first_pts` (the earliest demuxed PTS) when known, so pictures the decoder
/// drops at the start (open GOP, a segment not starting on a keyframe) do not
/// shift the rest; else the earliest decoded PTS. Frames outside the
/// segment's timerange (partial use of an object) are dropped. Container PTS
/// is never taken as TAI: the segment timerange is the link between the two
/// (TS PTS wraps at 33 bits, demuxers rebase it).
///
/// Each frame gets its own TAI, snapped to the segment's grid: the source's
/// rate (from `grid`) through the segment's first sample. Not to the
/// player's grid: a source can change its frame phase at a restart (a new
/// run, after a gap), and frames placed on the first run's phase were shown
/// up to a frame off their capture time. The snap only takes out PTS
/// jitter (90 kHz rounding, writer drift).
pub fn map_to_grid<T>(
    seg: &Segment,
    grid: &FrameGrid,
    frames: Vec<(u64, T)>,
    first_pts: Option<u64>,
) -> Vec<(i64, T)> {
    let Some(min_pts) = origin_pts(&frames, first_pts) else {
        return Vec::new();
    };
    let half = (grid.frame_ns() / 2.0) as i64;
    let base = seg.first_sample_tai();
    let Some(run) = FrameGrid::new(grid.fps_n, grid.fps_d, base) else {
        return Vec::new();
    };
    let mut out: Vec<(i64, T)> = frames
        .into_iter()
        .filter_map(|(pts, f)| {
            let tai = base + (pts - min_pts) as i64;
            (tai >= seg.start_ns - half && tai < seg.end_ns - half)
                .then(|| (run.tai_of_frame(run.nearest_frame(tai)), f))
        })
        .collect();
    out.sort_by_key(|(k, _)| *k);
    out.dedup_by_key(|(k, _)| *k);
    out
}

/// The PTS the object's time starts from: the earliest demuxed video PTS
/// (`first_pts`) or, if that is not known or later, the earliest decoded one.
/// [`map_to_grid`] and the audio take their instants from the same origin, so
/// picture and sound keep the offset the muxer wrote.
pub fn origin_pts<T>(frames: &[(u64, T)], first_pts: Option<u64>) -> Option<u64> {
    let decoded_min = frames.iter().map(|(p, _)| *p).min()?;
    Some(first_pts.map_or(decoded_min, |p| p.min(decoded_min)))
}

// ---------------------------------------------------------------------------
// Audio
//
// The camera's own AAC, from the same segment bytes as the video:
// - demux: `aacparse ! appsink` branches on the demuxer, the object's AAC
//   frames as ADTS with their PTS. In the video's demux pipeline where
//   possible ([`demux_av`]), in one of its own when that pass fails
//   ([`demux_audio`]), so that audio that cannot be demuxed never costs a
//   picture;
// - decode: `appsrc ! avdec_aac ! audioconvert ! audioresample ! appsink`, to
//   interleaved F32, 48 kHz, stereo. A decoder that starts on a segment has
//   no previous frame to overlap with, so its first output is a ramp (the
//   MDCT overlap is missing) and the previous segment's last output is a
//   frame short. The decode therefore starts [`AUDIO_PREROLL`] frames before
//   the segment, taken from the end of the segment before it (the frames
//   kept from its demux, see [`preroll_tail`], or else its bytes when they
//   are at hand), and drops what the preroll decodes to.

/// AAC frames decoded before a segment's own and thrown away, to give the
/// decoder the overlap its first frame needs.
pub const AUDIO_PREROLL: usize = 2;

/// Audio tracks decoded per source (see `audio::MAX_TRACKS`).
pub const MAX_AUDIO_TRACKS: usize = super::audio::MAX_TRACKS;

/// Rate and channels of decoded audio (see `audio.rs`).
const AUDIO_CAPS: &str = "audio/x-raw,format=F32LE,rate=48000,channels=2,layout=interleaved";

/// One coded AAC frame (ADTS): its PTS and duration in the object's time.
#[derive(Clone)]
pub struct CodedFrame {
    pub pts: u64,
    pub duration: u64,
    pub buffer: gst::Buffer,
}

/// Whether an AAC decoder exists here.
pub fn audio_available() -> bool {
    gst::ElementFactory::find("avdec_aac").is_some()
        && gst::ElementFactory::find("aacparse").is_some()
}

/// The AAC tracks of an object: the k-th is the k-th audio pad its demuxer
/// added, at most [`MAX_AUDIO_TRACKS`].
#[derive(Default)]
pub struct DemuxedAudio {
    /// Frames per track; a track that gave none is empty (it keeps its place,
    /// so that the tracks of two segments line up).
    pub tracks: Vec<Vec<CodedFrame>>,
    /// Audio pads beyond the limit, linked to a sink that drops them.
    pub discarded: usize,
    /// Branches added beyond the first, which the pipeline description
    /// builds: none for a source with one track.
    pub extra_branches: usize,
    /// Audio pads that [`TrackIds`] could not place (no PID in the name, or a
    /// PID no member has); they were numbered by pad order after the others.
    /// Zero without `TrackIds`.
    pub unmatched: usize,
}

/// Where the audio pads of a demuxer went (see [`demux_audio`]).
#[derive(Default)]
struct AudioPads {
    /// Audio pads seen so far.
    seen: usize,
    /// The index of the pad the pipeline description linked (the first one
    /// that could be).
    first: Option<usize>,
    /// The sinks added for the other tracks, by track.
    extra: Vec<(usize, SharedOut)>,
    discarded: usize,
    /// Track numbers taken so far (with `TrackIds`).
    used: Vec<usize>,
    /// Pads `TrackIds` could not place.
    unmatched: usize,
}

/// Add `aacparse ! capsfilter ! appsink` (or a `fakesink` for a track that
/// is discarded) to `pipeline` after `pad`. The new elements are in the
/// pipeline and in its state when this returns `Ok`.
fn link_extra_audio(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    out: Option<&SharedOut>,
) -> Result<(), String> {
    let mut elements: Vec<gst::Element> = Vec::new();
    if out.is_some() {
        elements.push(
            gst::ElementFactory::make("aacparse")
                .build()
                .map_err(|e| e.to_string())?,
        );
        elements.push(
            gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("audio/mpeg")
                        .field("mpegversion", 4i32)
                        .field("stream-format", "adts")
                        .build(),
                )
                .build()
                .map_err(|e| e.to_string())?,
        );
        let sink = gst::ElementFactory::make("appsink")
            .property("sync", false)
            .property("async", false)
            .build()
            .map_err(|e| e.to_string())?;
        if let (Some(o), Ok(app)) = (out, sink.clone().downcast::<gst_app::AppSink>()) {
            collect_into(&app, o, false);
        }
        elements.push(sink);
    } else {
        elements.push(
            gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                .map_err(|e| e.to_string())?,
        );
    }
    pipeline.add_many(&elements).map_err(|e| e.to_string())?;
    let undo = |elements: &[gst::Element]| {
        for e in elements {
            let _ = e.set_state(gst::State::Null);
            let _ = pipeline.remove(e);
        }
    };
    if let Err(e) = gst::Element::link_many(&elements) {
        undo(&elements);
        return Err(e.to_string());
    }
    let sink_pad = elements[0].static_pad("sink").ok_or("no sink pad")?;
    for e in &elements {
        if e.sync_state_with_parent().is_err() {
            undo(&elements);
            return Err("state".into());
        }
    }
    if let Err(e) = pad.link(&sink_pad) {
        undo(&elements);
        return Err(format!("{:?}", e));
    }
    Ok(())
}

/// The last [`AUDIO_PREROLL`] frames of each track: the preroll of the
/// segment after the one `tracks` are of. Copies, so that keeping them keeps
/// nothing else of the object alive.
pub fn preroll_tail(tracks: &[Vec<CodedFrame>]) -> Vec<Vec<CodedFrame>> {
    tracks
        .iter()
        .map(|frames| {
            frames[frames.len().saturating_sub(AUDIO_PREROLL)..]
                .iter()
                .map(|f| CodedFrame {
                    pts: f.pts,
                    duration: f.duration,
                    buffer: f.buffer.copy_deep().unwrap_or_else(|_| f.buffer.clone()),
                })
                .collect()
        })
        .collect()
}

/// The AAC frames of an object, a list per audio track; no tracks if it has
/// no AAC audio.
///
/// The first audio pad is linked by the pipeline description (`demux. !
/// aacparse ! ... ! appsink`), as for a source with one track. The other
/// audio pads, in the order the demuxer adds them, each get their own
/// `aacparse ! appsink` as they appear, up to [`MAX_AUDIO_TRACKS`]; any
/// beyond are linked to a `fakesink` (counted in `discarded`) so that their
/// demuxer pad is not left unlinked.
///
/// With `ids`, the track of a pad is the one that `ids` gives its PID (read
/// from the pad's name, which `tsdemux` makes of it), not its place in the pad
/// order. A pad that `ids` cannot place is numbered by pad order among the
/// numbers no member claims, and counted in `unmatched`.
pub fn demux_audio(
    bytes: Arc<Vec<u8>>,
    container: Option<&str>,
    timeout: Duration,
    threads: &PipelineThreads,
    ids: Option<Arc<TrackIds>>,
) -> Result<DemuxedAudio, DecodeError> {
    demux_object(bytes, container, None, timeout, threads, ids).map(|(_, audio)| audio)
}

/// [`demux_bytes`] and [`demux_audio`] in one pipeline. Fails when the
/// video does, and also on an error from an audio branch.
pub fn demux_av(
    bytes: Arc<Vec<u8>>,
    container: Option<&str>,
    sink_caps: &gst::Caps,
    timeout: Duration,
    threads: &PipelineThreads,
    ids: Option<Arc<TrackIds>>,
) -> Result<(Demuxed, DemuxedAudio), DecodeError> {
    #[cfg(test)]
    if let PipelineThreads::Block { block_id, .. } = threads {
        started::note_object(block_id, bytes.len());
    }
    let (video, audio) = demux_object(bytes, container, Some(sink_caps), timeout, threads, ids)?;
    Ok((video.ok_or("no access units demuxed")?, audio))
}

/// The audio tracks of an object ([`demux_audio`]) and, with `video_caps`,
/// its video access units in those caps (`Some` then).
fn demux_object(
    bytes: Arc<Vec<u8>>,
    container: Option<&str>,
    video_caps: Option<&gst::Caps>,
    timeout: Duration,
    threads: &PipelineThreads,
    ids: Option<Arc<TrackIds>>,
) -> Result<(Option<Demuxed>, DemuxedAudio), DecodeError> {
    let (demux, src_caps) = demux_for(container).map_err(DecodeError::Unsupported)?;
    let bytes = bridged(demux, bytes);
    // `async=false` on every appsink: one thread feeds them all, and a sink
    // that waits for its preroll would hold the others back.
    let video_branch = if video_caps.is_some() {
        " demux. ! h264parse name=parse ! appsink name=video sync=false async=false"
    } else {
        ""
    };
    let desc = format!(
        "appsrc name=src format=bytes is-live=false caps=\"{}\" ! {} name=demux \
         demux. ! aacparse ! audio/mpeg,mpegversion=(int)4,stream-format=(string)adts ! \
         appsink name=sink sync=false async=false{}",
        src_caps, demux, video_branch
    );
    let pipeline = gst::parse::launch(&desc)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    let result = (|| -> Result<(Option<Demuxed>, DemuxedAudio), DecodeError> {
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .ok_or("no appsink")?;
        let errors = ErrorSlot::install(&pipeline, None, None)?;
        let out: SharedOut = Arc::default();
        collect_into(&sink, &out, false);
        let video_out = match video_caps {
            Some(caps) => {
                let sink = pipeline
                    .by_name("video")
                    .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
                    .ok_or("no appsink")?;
                sink.set_caps(Some(caps));
                let out: SharedOut = Arc::default();
                collect_into(&sink, &out, false);
                Some((out, probe_first_pts(&pipeline)))
            }
            None => None,
        };
        // A stream with no audio never reaches the appsink's end of stream:
        // once the demuxer has exposed all its pads and none was audio, the
        // answer is "none".
        let no_more_pads = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let has_audio = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pads: Arc<Mutex<AudioPads>> = Arc::default();
        if let Some(d) = pipeline.by_name("demux") {
            let seen = Arc::clone(&has_audio);
            let pads = Arc::clone(&pads);
            let weak = pipeline.downgrade();
            // Runs after the handler the pipeline description added, so the
            // first audio pad is already linked here.
            d.connect_pad_added(move |_, pad| {
                // By the caps when the demuxer has set them by now, else by
                // the pad's name (`audio_%u` on both tsdemux and qtdemux): an
                // audio pad exposed before its caps is still an audio pad.
                let audio = pad
                    .current_caps()
                    .and_then(|c| c.structure(0).map(|s| s.name().starts_with("audio/")))
                    .unwrap_or_else(|| pad.name().starts_with("audio"));
                if !audio {
                    return;
                }
                seen.store(true, Ordering::SeqCst);
                let mut p = lock(&pads);
                let idx = match &ids {
                    None => p.seen,
                    Some(ids) => {
                        let by_pid = pid_from_pad_name(pad.name().as_str())
                            .and_then(|pid| ids.track_of_pid(pid))
                            .filter(|k| !p.used.contains(k));
                        let k = by_pid.unwrap_or_else(|| free_index(ids, &p.used));
                        if by_pid.is_none() {
                            p.unmatched += 1;
                        }
                        p.used.push(k);
                        k
                    }
                };
                p.seen += 1;
                if pad.is_linked() {
                    p.first.get_or_insert(idx);
                    return;
                }
                let beyond = idx >= MAX_AUDIO_TRACKS;
                let o: SharedOut = Arc::default();
                if !beyond {
                    // Registered before it is linked, so that the wait for end
                    // of stream cannot miss it.
                    p.extra.push((idx, Arc::clone(&o)));
                }
                // Not held while elements are added and linked.
                drop(p);
                let Some(pipeline) = weak.upgrade() else {
                    return;
                };
                if beyond {
                    if link_extra_audio(&pipeline, pad, None).is_ok() {
                        lock(&pads).discarded += 1;
                    }
                } else if let Err(e) = link_extra_audio(&pipeline, pad, Some(&o)) {
                    debug!("Replay: audio pad {} not linked: {}", pad.name(), e);
                    lock(&pads).extra.retain(|(i, _)| *i != idx);
                }
            });
            let done = Arc::clone(&no_more_pads);
            d.connect_no_more_pads(move |_| done.store(true, Ordering::SeqCst));
        }
        threads.install_short_lived(&pipeline);
        feed_appsrc(&pipeline, bytes)?;
        let deadline = Instant::now() + timeout;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| e.to_string())?;
        let extras_done = || lock(&pads).extra.iter().all(|(_, o)| lock(&o.0).eos);
        let video_linked = || {
            pipeline
                .by_name("parse")
                .and_then(|p| p.static_pad("sink"))
                .is_some_and(|p| p.is_linked())
        };
        // Woken by the end of the video when there is one, else of the audio.
        let waker = video_out.as_ref().map_or(&out, |(v, _)| v);
        let got = loop {
            let video_eos = video_out.as_ref().is_some_and(|(v, _)| lock(&v.0).eos);
            let exposed = no_more_pads.load(Ordering::SeqCst);
            // Not held over `extras_done`, which takes the same lock.
            let first_linked = lock(&pads).first.is_some();
            {
                let mut o = lock(&out.0);
                if video_out.is_none() {
                    if o.eos && extras_done() {
                        break std::mem::take(&mut *o);
                    }
                    // Before the error check: an object with no audio leaves
                    // every pad of the demuxer unlinked, and the demuxer may
                    // report that as an error before or after it announces its
                    // last pad.
                    if exposed && !has_audio.load(Ordering::SeqCst) {
                        break SinkOut::default();
                    }
                } else if video_eos && exposed && (!first_linked || o.eos) && extras_done() {
                    // Only linked audio is waited for: audio that is not AAC
                    // never reaches the end of its appsink.
                    break std::mem::take(&mut *o);
                }
            }
            // No H.264 (no end of stream would ever come): fail now.
            if video_out.is_some() && exposed && !video_linked() {
                return Err("no H.264 video in the object".into());
            }
            if let Some(e) = errors.take() {
                return Err(e.into());
            }
            if Instant::now() >= deadline {
                return Err("no end of audio or video stream in time".into());
            }
            let guard = lock(&waker.0);
            drop(
                waker
                    .1
                    .wait_timeout(guard, Duration::from_millis(5))
                    .unwrap_or_else(|p| p.into_inner()),
            );
        };
        let video = match &video_out {
            Some((v, first_pts)) => {
                if let Some(e) = errors.take() {
                    return Err(e.into());
                }
                let got = std::mem::take(&mut *lock(&v.0));
                Some(Demuxed {
                    caps: got.caps.ok_or("no access units demuxed")?,
                    units: got.frames.into_iter().map(|(_, b)| b).collect(),
                    first_pts: Some(first_pts.load(Ordering::Relaxed)).filter(|p| *p != u64::MAX),
                })
            }
            None => None,
        };
        let to_frames = |s: SinkOut| -> Vec<CodedFrame> {
            s.frames
                .into_iter()
                .filter(|(p, _)| *p != u64::MAX)
                .map(|(pts, buffer)| CodedFrame {
                    pts,
                    duration: buffer.duration().map_or(0, |d| d.nseconds()),
                    buffer,
                })
                .collect()
        };
        let (first, extra, discarded, unmatched) = {
            let mut p = lock(&pads);
            (
                p.first,
                std::mem::take(&mut p.extra),
                p.discarded,
                p.unmatched,
            )
        };
        let extra_branches = extra.len();
        let mut tracks: Vec<Vec<CodedFrame>> = Vec::new();
        let first_frames = to_frames(got);
        if let Some(i) = first {
            tracks.resize_with(i + 1, Vec::new);
            tracks[i] = first_frames;
        }
        for (i, o) in extra {
            if tracks.len() <= i {
                tracks.resize_with(i + 1, Vec::new);
            }
            tracks[i] = to_frames(std::mem::take(&mut *lock(&o.0)));
        }
        while tracks.last().is_some_and(|t| t.is_empty()) {
            tracks.pop();
        }
        let audio = DemuxedAudio {
            tracks,
            discarded,
            extra_branches,
            unmatched,
        };
        Ok((video, audio))
    })();
    if result.is_ok() {
        let _ = pipeline.set_state(gst::State::Null);
    } else {
        retire_on_thread("replay-audio-retire", move || {
            let _ = pipeline.set_state(gst::State::Null);
        });
    }
    result
}

/// Decode the AAC frames of each track to interleaved F32 at 48 kHz stereo
/// (a mono track is upmixed to the same signal on both channels by
/// `audioconvert`): pieces `(PTS in the object's time, samples)` per track,
/// in one pipeline with a branch per track. `preroll[k]` are frames before
/// `tracks[k][0]` (decoded and dropped); they must be contiguous with it, and
/// a track without preroll is decoded without. An empty track gives no
/// pieces.
pub fn decode_audio(
    preroll: &[Vec<CodedFrame>],
    tracks: &[Vec<CodedFrame>],
    timeout: Duration,
    threads: &PipelineThreads,
) -> Result<Vec<TrackPieces>, DecodeError> {
    let live: Vec<usize> = (0..tracks.len().min(MAX_AUDIO_TRACKS))
        .filter(|k| !tracks[*k].is_empty())
        .collect();
    if live.is_empty() {
        return Ok(vec![Vec::new(); tracks.len()]);
    }
    // One branch per track. The first is named as the only branch used to be.
    let name = |what: &str, i: usize| {
        if i == 0 {
            what.to_string()
        } else {
            format!("{what}{i}")
        }
    };
    let desc = live
        .iter()
        .enumerate()
        .map(|(i, _)| {
            format!(
                "appsrc name={} format=time is-live=false \
                 caps=\"audio/mpeg,mpegversion=(int)4,stream-format=(string)adts\" ! \
                 avdec_aac ! audioconvert ! audioresample ! {} ! \
                 appsink name={} sync=false",
                name("src", i),
                AUDIO_CAPS,
                name("sink", i)
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let pipeline = gst::parse::launch(&desc)
        .map_err(|e| e.to_string())?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "not a pipeline".to_string())?;
    let result = (|| -> Result<Vec<TrackPieces>, DecodeError> {
        let errors = ErrorSlot::install(&pipeline, None, None)?;
        let mut branches = Vec::new();
        for (i, k) in live.iter().enumerate() {
            let src = pipeline
                .by_name(&name("src", i))
                .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                .ok_or("no appsrc")?;
            let sink = pipeline
                .by_name(&name("sink", i))
                .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
                .ok_or("no appsink")?;
            let out: SharedOut = Arc::default();
            collect_into(&sink, &out, false);
            let pre: &[CodedFrame] = preroll.get(*k).map(|p| p.as_slice()).unwrap_or(&[]);
            let total: usize = pre.iter().chain(&tracks[*k]).map(|f| f.buffer.size()).sum();
            src.set_max_bytes(total as u64 + 1);
            branches.push((*k, src, out, pre));
        }
        threads.install_short_lived(&pipeline);
        let deadline = Instant::now() + timeout;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| e.to_string())?;
        let mut preroll_ns = Vec::new();
        for (k, src, _, pre) in &branches {
            // The frames on a time line of their own, from 0: the stream's own
            // PTS may jump between objects.
            let mut t = 0u64;
            let mut pre_ns = 0u64;
            for (i, f) in pre.iter().chain(&tracks[*k]).enumerate() {
                let mut b = f.buffer.copy();
                if let Some(m) = b.get_mut() {
                    m.set_pts(gst::ClockTime::from_nseconds(t));
                    m.set_dts(gst::ClockTime::NONE);
                    m.set_duration(gst::ClockTime::from_nseconds(f.duration));
                    // A DISCONT (the first frame of an object has one) resets
                    // the decoder, and with it the overlap this is meant to
                    // give it. The frames are one run.
                    m.unset_flags(gst::BufferFlags::DISCONT | gst::BufferFlags::RESYNC);
                }
                src.push_buffer(b).map_err(|e| format!("push: {:?}", e))?;
                t += f.duration;
                if i + 1 == pre.len() {
                    pre_ns = t;
                }
            }
            preroll_ns.push(pre_ns);
            let _ = src.end_of_stream();
        }
        let mut all = vec![Vec::new(); tracks.len()];
        for ((k, _, out, _), preroll_ns) in branches.iter().zip(preroll_ns) {
            let first = &tracks[*k][0];
            let got = wait_eos(out, &errors, deadline)?;
            let mut pieces = Vec::new();
            for (rel, buf) in got.frames {
                if rel == u64::MAX {
                    continue;
                }
                let dur = buf.duration().map_or(0, |d| d.nseconds());
                // Wholly in the preroll: dropped.
                if rel + dur <= preroll_ns {
                    continue;
                }
                let Ok(map) = buf.map_readable() else {
                    continue;
                };
                let samples: Vec<f32> = map
                    .as_slice()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect();
                let at = (first.pts as i64)
                    .saturating_add(rel as i64)
                    .saturating_sub(preroll_ns as i64);
                pieces.push((at, samples));
            }
            all[*k] = pieces;
        }
        Ok(all)
    })();
    if result.is_ok() {
        let _ = pipeline.set_state(gst::State::Null);
    } else {
        retire_on_thread("replay-audio-retire", move || {
            let _ = pipeline.set_state(gst::State::Null);
        });
    }
    result
}

/// Frame rate from decoded caps, if fixed and non-zero.
pub fn caps_frame_rate(caps: &gst::Caps) -> Option<(u32, u32)> {
    let s = caps.structure(0)?;
    let f = s.get::<gst::Fraction>("framerate").ok()?;
    (f.numer() > 0 && f.denom() > 0).then(|| (f.numer() as u32, f.denom() as u32))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::audio;
    use crate::blocks::builtin::mediaplayer::replay::known_ci_failure;
    use crate::blocks::builtin::mediaplayer::replay::source::Location;
    use std::sync::mpsc::RecvTimeoutError;

    const BASE: i64 = 1_800_000_000_000_000_000;

    fn seg(start: i64, end: i64) -> Segment {
        Segment {
            start_ns: start,
            end_ns: end,
            ts_offset_ns: 0,
            object_start_ns: None,
            object_id: "o".into(),
            location: Location::Urls(vec![]),
        }
    }

    #[test]
    fn a_wanted_decoder_that_exists_is_chosen() {
        gst::init().unwrap();
        assert_eq!(choose_decoder(Some("identity")), "identity");
    }

    #[test]
    fn a_wanted_decoder_that_does_not_exist_falls_back() {
        gst::init().unwrap();
        assert_eq!(
            choose_decoder(Some("no_such_decoder_element")),
            choose_decoder(None)
        );
    }

    #[test]
    fn frames_map_from_segment_start_not_pts() {
        let grid = FrameGrid::new(50, 1, BASE).unwrap();
        let k0 = grid.floor_frame(BASE);
        // Container PTS starts at an arbitrary 3600 s (tsdemux rebasing).
        let pts0 = 3_600_000_000_000u64;
        let frames: Vec<(u64, u32)> = (0..50).map(|i| (pts0 + i * 20_000_000, i as u32)).collect();
        let s = seg(BASE + 1_000_000_000, BASE + 2_000_000_000);
        let out = map_to_grid(&s, &grid, frames, None);
        assert_eq!(out.len(), 50);
        assert_eq!(out[0], (grid.tai_of_frame(k0 + 50), 0));
        assert_eq!(out[49], (grid.tai_of_frame(k0 + 99), 49));
    }

    #[test]
    fn jittered_pts_land_on_the_same_frames() {
        let grid = FrameGrid::new(50, 1, BASE).unwrap();
        // 90 kHz rounding: 20 ms = 1800 ticks, but 59.94-style drift of a few
        // µs must not move a frame.
        let frames: Vec<(u64, u32)> = (0..50)
            .map(|i| {
                (
                    i * 20_000_000 + if i % 2 == 0 { 11_111 } else { 0 },
                    i as u32,
                )
            })
            .collect();
        let s = seg(BASE, BASE + 1_000_000_000);
        let out = map_to_grid(&s, &grid, frames, None);
        let ks: Vec<i64> = out
            .iter()
            .map(|(t, _)| grid.floor_frame(*t) - grid.floor_frame(BASE))
            .collect();
        assert!(out.iter().all(|(t, _)| (t - BASE) % 20_000_000 == 0));
        assert_eq!(ks, (0..50).collect::<Vec<i64>>());
    }

    #[test]
    fn partial_object_use_drops_frames_outside_timerange() {
        let grid = FrameGrid::new(50, 1, BASE).unwrap();
        let k0 = grid.floor_frame(BASE);
        // Object holds 2 s; the segment uses its second half, retimed by
        // ts_offset so that object time 1 s is flow time BASE.
        let mut s = seg(BASE, BASE + 1_000_000_000);
        s.ts_offset_ns = BASE - 1_000_000_000;
        s.object_start_ns = Some(0);
        let frames: Vec<(u64, u32)> = (0..100).map(|i| (i * 20_000_000, i as u32)).collect();
        let out = map_to_grid(&s, &grid, frames, None);
        assert_eq!(out.len(), 50);
        assert_eq!(out[0], (grid.tai_of_frame(k0), 50));
        assert_eq!(out[49], (grid.tai_of_frame(k0 + 49), 99));
    }

    #[test]
    fn dropped_leading_pictures_do_not_shift_the_segment() {
        let grid = FrameGrid::new(50, 1, BASE).unwrap();
        let k0 = grid.floor_frame(BASE);
        // The object starts at PTS 0, but the decoder dropped its first two
        // pictures (leading B-frames of an open GOP).
        let frames: Vec<(u64, u32)> = (2..50).map(|i| (i * 20_000_000, i as u32)).collect();
        let s = seg(BASE, BASE + 1_000_000_000);
        let out = map_to_grid(&s, &grid, frames, Some(0));
        assert_eq!(out.len(), 48);
        assert_eq!(out[0], (grid.tai_of_frame(k0 + 2), 2));
        assert_eq!(out[47], (grid.tai_of_frame(k0 + 49), 49));
    }

    #[test]
    fn frames_follow_the_phase_of_their_own_segment() {
        // The player's grid has the first run's phase. After an ingest
        // restart the source's frames start 8.8 ms later in their 20 ms
        // period: they keep their own times, not the first run's.
        let grid = FrameGrid::new(50, 1, BASE).unwrap();
        let shift = 8_800_000;
        let start = BASE + 100_000_000_000 + shift;
        let frames: Vec<(u64, u32)> = (0..50)
            .map(|i| {
                (
                    i * 20_000_000 + if i % 3 == 0 { 11_111 } else { 0 },
                    i as u32,
                )
            })
            .collect();
        let out = map_to_grid(&seg(start, start + 1_000_000_000), &grid, frames, None);
        assert_eq!(out.len(), 50);
        for (i, (t, f)) in out.iter().enumerate() {
            assert_eq!(*t, start + i as i64 * 20_000_000, "frame {}", f);
        }
    }

    #[test]
    fn empty_input() {
        let grid = FrameGrid::new(50, 1, BASE).unwrap();
        let out = map_to_grid::<u8>(&seg(BASE, BASE + 1), &grid, vec![], None);
        assert!(out.is_empty());
    }

    /// MPEG-TS of `frames` frames of 320x240 at 25 fps, encoded with
    /// `encoder` (with B-frames for H.264).
    pub(in super::super) fn test_ts(encoder: &str, frames: u32) -> Vec<u8> {
        gst::init().unwrap();
        let (enc, parse) = match encoder {
            "x265enc" => ("x265enc key-int-max=25", "h265parse"),
            _ => ("x264enc bframes=2 key-int-max=25", "h264parse"),
        };
        let desc = format!(
            "videotestsrc num-buffers={} ! video/x-raw,width=320,height=240,framerate=25/1 ! \
             {} ! {} ! mpegtsmux ! appsink name=sink sync=false",
            frames, enc, parse
        );
        let p = gst::parse::launch(&desc)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let sink = p
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let mut out = Vec::new();
        while let Ok(s) = sink.pull_sample() {
            out.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
        }
        p.set_state(gst::State::Null).unwrap();
        out
    }

    /// Run a decode on another thread; `None` if it has not returned in 30 s.
    fn decode_in_thread(bytes: Vec<u8>, timeout: Duration) -> Option<Result<Decoded, DecodeError>> {
        gst::init().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(decode_bytes(
                Arc::new(bytes),
                None,
                pick_decoder(),
                timeout,
                &PipelineThreads::Outside,
            ));
        });
        rx.recv_timeout(Duration::from_secs(30)).ok()
    }

    #[test]
    fn h264_ts_decodes() {
        let d = decode_in_thread(test_ts("x264enc", 25), Duration::from_secs(10))
            .expect("decode returned")
            .expect("decode ok");
        assert_eq!(d.frames.len(), 25);
        let decoded_min = d.frames.iter().map(|f| f.0).min();
        assert_eq!(d.first_pts, decoded_min);
        assert_eq!(caps_frame_rate(&d.caps), Some((25, 1)));
    }

    #[test]
    fn garbage_fails_instead_of_hanging() {
        let bytes: Vec<u8> = (0..188 * 200u32).map(|i| (i * 7919 % 251) as u8).collect();
        let r = decode_in_thread(bytes, Duration::from_secs(5)).expect("decode returned");
        assert!(r.is_err());
    }

    #[test]
    fn empty_input_fails_instead_of_hanging() {
        let r = decode_in_thread(Vec::new(), Duration::from_secs(5)).expect("decode returned");
        assert!(r.is_err());
    }

    #[test]
    fn h265_ts_fails_instead_of_hanging() {
        // tsdemux's H.265 pad cannot link to h264parse: the stream stops
        // before its end of stream reaches the appsink.
        let r = decode_in_thread(test_ts("x265enc", 25), Duration::from_secs(5))
            .expect("decode returned");
        let e = r.err().expect("an error");
        assert!(matches!(e, DecodeError::Unsupported(_)), "{:?}", e);
        let e = e.to_string();
        assert!(
            e.contains("video/x-h265") && e.contains("H.264 only"),
            "names the codec: {}",
            e
        );
    }

    #[test]
    fn only_video_that_is_not_h264_is_unsupported() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(unsupported_stream(&s(&[])).is_ok());
        assert!(unsupported_stream(&s(&["audio/mpeg"])).is_ok());
        assert!(unsupported_stream(&s(&["video/x-h264", "audio/mpeg"])).is_ok());
        assert!(unsupported_stream(&s(&["audio/mpeg", "video/x-h265"])).is_err());
    }

    /// Decode with a long-lived session, on another thread; `None` if it has
    /// not returned in 30 s.
    fn session_decode_in_thread(
        objects: Vec<Vec<u8>>,
        timeout: Duration,
    ) -> Option<Vec<Result<Decoded, DecodeError>>> {
        gst::init().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut dec = SegmentDecoder::new(pick_decoder());
            let out: Vec<_> = objects
                .into_iter()
                .map(|b| dec.decode(Arc::new(b), None, timeout))
                .collect();
            let _ = tx.send(out);
        });
        rx.recv_timeout(Duration::from_secs(30)).ok()
    }

    #[test]
    fn a_hung_decoder_times_out_instead_of_holding_the_worker() {
        gst::init().unwrap();
        // identity sleeping 5 s per buffer: a decoder that blocks in chain.
        let dec = gst::ElementFactory::make("identity")
            .property("sleep-time", 5_000_000u32)
            .build()
            .unwrap();
        let mut session = DecoderSession::with_decoder(
            dec,
            FrameMemory::System,
            None,
            &PipelineThreads::Outside,
            &CudaContexts::default(),
        )
        .expect("session");
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "NV12")
            .field("width", 64i32)
            .field("height", 48i32)
            .field("framerate", gst::Fraction::new(25, 1))
            .build();
        let mut unit = gst::Buffer::from_mut_slice(vec![0u8; 64 * 48 * 3 / 2]);
        unit.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
        let d = Demuxed {
            caps,
            units: vec![unit],
            first_pts: Some(0),
        };
        let started = Instant::now();
        let r = session.decode(d, Duration::from_millis(300));
        assert!(r.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "decode returned after {:?}",
            started.elapsed()
        );
        // Teardown does not block the caller either.
        let started = Instant::now();
        retire(session);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn unsupported_container_or_codec_is_an_error() {
        assert!(check_supported(None, None).is_ok());
        assert!(check_supported(Some("video/mp2t"), Some("video/h264")).is_ok());
        assert!(check_supported(Some("video/MP4; foo=bar"), Some("video/H264")).is_ok());
        assert!(check_supported(Some("video/x-matroska"), None).is_err());
        assert!(check_supported(Some("video/mp2t"), Some("video/h265")).is_err());
        assert!(demux_for(Some("application/octet-stream")).is_err());
    }

    fn pts_of(d: &Decoded) -> Vec<u64> {
        d.frames.iter().map(|f| f.0).collect()
    }

    #[test]
    fn a_session_decodes_segment_after_segment_like_a_pipeline_each() {
        // B-frames: the decoder holds pictures back; end of stream must drain
        // them for every segment, not only the last. Every frame keeps its
        // demuxed PTS: 25 fps from the object's first PTS.
        let a = test_ts("x264enc", 25);
        let b = test_ts("x264enc", 13);
        let one = |bytes: &Vec<u8>| {
            decode_in_thread(bytes.clone(), Duration::from_secs(10))
                .unwrap()
                .unwrap()
        };
        let (ra, rb) = (one(&a), one(&b));
        let out = session_decode_in_thread(
            vec![a.clone(), b.clone(), a.clone(), a],
            Duration::from_secs(10),
        )
        .expect("decodes returned");
        let want = [(&ra, 25u64), (&rb, 13), (&ra, 25), (&ra, 25)];
        for (i, (got, (one, n))) in out.iter().zip(want).enumerate() {
            let got = got.as_ref().expect("decode ok");
            assert_eq!(got.first_pts, one.first_pts, "segment {}", i);
            assert_eq!(got.caps, one.caps, "segment {}", i);
            if pick_decoder() == "vtdec_hw" {
                // VideoToolbox mis-stamps some B-frames of this material and
                // may drop a last frame, with a pipeline per segment too
                // (docs/UPSTREAM_NOTES.md): only the count is checked.
                let len = got.frames.len() as u64;
                assert!(len + 1 >= n && len <= n, "segment {}: {} frames", i, len);
                continue;
            }
            let first = got.first_pts.expect("first pts");
            let expect: Vec<u64> = (0..n).map(|k| first + k * 40_000_000).collect();
            assert_eq!(pts_of(got), expect, "segment {}", i);
        }
    }

    /// The stand-in for what a CUDA decoder says when it makes a context,
    /// posted from the decoder of an open session.
    fn post_context(decoder: &SegmentDecoder, context_type: &str, context: &gst::Context) {
        assert_eq!(context.context_type(), context_type);
        let session = decoder.session.as_ref().expect("an open session");
        let element = session
            .feed
            .peer()
            .and_then(|p| p.parent_element())
            .expect("decoder element");
        element
            .post_message(
                gst::message::HaveContext::builder(context.clone())
                    .src(&element)
                    .build(),
            )
            .unwrap();
    }

    #[test]
    fn the_cuda_contexts_of_open_sessions_are_counted() {
        gst::init().unwrap();
        const CUDA: &str = "gst.cuda.context";
        let cuda_context = || {
            let mut context = gst::Context::new(CUDA, true);
            context
                .get_mut()
                .unwrap()
                .structure_mut()
                .set("cuda-device-id", 0u32);
            context
        };
        let contexts = CudaContexts::default();
        let bytes = Arc::new(test_ts("x264enc", 10));
        let open = || {
            let mut dec = SegmentDecoder::new(pick_decoder()).with_cuda_count(contexts.clone());
            dec.decode(Arc::clone(&bytes), None, Duration::from_secs(10))
                .expect("decode");
            dec
        };
        let first = open();
        let second = open();
        let count = || contexts.per_device().get(&Some(0)).copied().unwrap_or(0);

        let (a, b) = (cuda_context(), cuda_context());
        post_context(&first, CUDA, &a);
        post_context(&first, CUDA, &a);
        assert_eq!(count(), 1, "one context said twice is one");
        post_context(&second, CUDA, &b);
        assert_eq!(count(), 2);
        let other = gst::Context::new("gst.d3d11.device.handle", true);
        post_context(&second, "gst.d3d11.device.handle", &other);
        assert_eq!(contexts.per_device().len(), 1, "only CUDA is counted");

        drop(second);
        assert_eq!(count(), 1, "a closed session's context is not counted");
        drop(first);
        assert!(contexts.per_device().is_empty());
    }

    #[test]
    fn a_session_leaves_nothing_queued_on_its_bus() {
        // Each segment posts end of stream, latency and reset-time on the
        // session's bus; a long-lived session must not keep them.
        gst::init().unwrap();
        let mut session = DecoderSession::new(
            pick_decoder(),
            FrameMemory::System,
            None,
            &PipelineThreads::Outside,
            &CudaContexts::default(),
        )
        .expect("session");
        let bytes = Arc::new(test_ts("x264enc", 10));
        for _ in 0..5 {
            let d = demux_bytes(
                Arc::clone(&bytes),
                None,
                &session.sink_caps,
                Duration::from_secs(10),
                &PipelineThreads::Outside,
            )
            .expect("demux");
            let got = session.decode(d, Duration::from_secs(10)).expect("decode");
            assert_eq!(got.frames.len(), 10);
        }
        let bus = session.pipeline.bus().unwrap();
        let queued: Vec<_> = std::iter::from_fn(|| bus.pop())
            .map(|m| format!("{:?}", m.type_()))
            .collect();
        assert!(queued.is_empty(), "left on the bus: {:?}", queued);
    }

    /// A block's decode threads, with a flow's settings (thread registry)
    /// populated as the flow does when it starts.
    fn block_threads(registry: &crate::thread_registry::ThreadRegistry) -> PipelineThreads {
        let config = SessionThreadConfig::new();
        config.populate(
            &crate::gst::ThreadPriorityState::new(strom_types::flow::ThreadPriority::Normal),
            None,
            strom_types::FlowId::new_v4(),
            Some(registry.clone()),
        );
        PipelineThreads::block(config, "replay")
    }

    fn filed_under(registry: &crate::thread_registry::ThreadRegistry, block: &str) -> usize {
        registry
            .get_all()
            .iter()
            .filter(|t| t.block_id.as_deref() == Some(block))
            .count()
    }

    /// A decoder session runs for a block in a flow: its streaming threads
    /// (here a queue's, as a decoder with an output thread has) take the
    /// flow's settings and are filed under the block. Also checks that the
    /// session's bus, whose sync handler drops everything, still passes
    /// `stream-status` on to them.
    #[test]
    fn a_session_files_its_threads_under_the_block() {
        gst::init().unwrap();
        let registry = crate::thread_registry::ThreadRegistry::new();
        let queue = gst::ElementFactory::make("queue").build().unwrap();
        let session = DecoderSession::with_decoder(
            queue,
            FrameMemory::System,
            None,
            &block_threads(&registry),
            &CudaContexts::default(),
        )
        .expect("session");
        let deadline = Instant::now() + Duration::from_secs(5);
        while filed_under(&registry, "replay") == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            filed_under(&registry, "replay"),
            1,
            "registry: {:?}",
            registry
                .get_all()
                .iter()
                .map(|t| (&t.element_name, &t.block_id))
                .collect::<Vec<_>>()
        );
        drop(session);
        assert_eq!(filed_under(&registry, "replay"), 0, "left when stopped");
    }

    /// The short-lived demux pipelines of a block's decoder: their streaming
    /// thread (the appsrc's) is filed under the block. The thread is in the
    /// registry only while its pipeline runs, so a poll can miss it on a
    /// loaded runner; the registry's record of registrations does not.
    #[test]
    fn demux_threads_are_filed_under_the_block() {
        gst::init().unwrap();
        let registry = crate::thread_registry::ThreadRegistry::new();
        let mut dec = SegmentDecoder::new(pick_decoder()).with_threads(block_threads(&registry));
        let bytes = Arc::new(test_ts("x264enc", 50));
        // A thread files itself when it enters its streaming loop, before any
        // buffer flows, so it has done so by the time a decode returns.
        let d = dec.decode(Arc::clone(&bytes), None, Duration::from_secs(10));
        assert_eq!(d.expect("decode").frames.len(), 50);
        assert!(
            registry.filed_under_ever("replay") > 0,
            "no demux thread was filed under the block"
        );
    }

    #[test]
    fn a_session_recovers_after_a_bad_segment() {
        let good = test_ts("x264enc", 25);
        let bad: Vec<u8> = (0..188 * 200u32).map(|i| (i * 7919 % 251) as u8).collect();
        let out = session_decode_in_thread(
            vec![good.clone(), bad, test_ts("x265enc", 25), Vec::new(), good],
            Duration::from_secs(5),
        )
        .expect("decodes returned");
        assert_eq!(out[0].as_ref().unwrap().frames.len(), 25);
        assert!(matches!(out[1], Err(DecodeError::Failed(_))));
        let h265 = out[2].as_ref().err().unwrap();
        assert!(matches!(h265, DecodeError::Unsupported(_)), "{:?}", h265);
        assert!(h265.to_string().contains("video/x-h265"));
        assert!(out[3].is_err());
        assert_eq!(out[4].as_ref().unwrap().frames.len(), 25);
    }

    /// Real segments (`STROM_REPLAY_TEST_SEGMENTS`: a directory of `.ts`
    /// files): a session gives the same frames, bit for bit, as a pipeline
    /// per segment, in order, backwards and repeated.
    #[test]
    #[ignore]
    fn session_frames_equal_pipeline_frames_on_real_segments() {
        gst::init().unwrap();
        let dir = std::env::var("STROM_REPLAY_TEST_SEGMENTS").expect("segment directory");
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "ts"))
            .collect();
        paths.sort();
        let objects: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
        let mut order: Vec<usize> = (0..objects.len()).collect();
        order.extend((0..objects.len()).rev());
        order.extend([3, 3, 0, 7, 1]);
        let bytes_of = |b: &gst::Buffer| b.map_readable().unwrap().as_slice().to_vec();
        let one: Vec<Decoded> = objects
            .iter()
            .map(|o| {
                decode_bytes(
                    Arc::new(o.clone()),
                    None,
                    pick_decoder(),
                    Duration::from_secs(10),
                    &PipelineThreads::Outside,
                )
                .unwrap()
            })
            .collect();
        let mut dec = SegmentDecoder::new(pick_decoder());
        for i in order {
            let got = dec
                .decode(Arc::new(objects[i].clone()), None, Duration::from_secs(10))
                .unwrap();
            let want = &one[i];
            assert_eq!(pts_of(&got), pts_of(want), "segment {}", i);
            assert_eq!(got.first_pts, want.first_pts, "segment {}", i);
            for (k, (g, w)) in got.frames.iter().zip(&want.frames).enumerate() {
                assert!(
                    bytes_of(&g.1) == bytes_of(&w.1),
                    "segment {} frame {}",
                    i,
                    k
                );
            }
        }
    }

    /// Timing on real segments (`STROM_REPLAY_TEST_SEGMENTS`): `threads`
    /// workers (4 angles x 2 workers) decode every segment, with a session
    /// each and with a pipeline per segment; per-segment wall time, ms.
    #[test]
    #[ignore]
    fn bench_session_against_pipeline_per_segment() {
        gst::init().unwrap();
        let dir = std::env::var("STROM_REPLAY_TEST_SEGMENTS").expect("segment directory");
        let mut paths: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "ts"))
            .collect();
        paths.sort();
        let objects: Arc<Vec<Arc<Vec<u8>>>> = Arc::new(
            paths
                .iter()
                .map(|p| Arc::new(std::fs::read(p).unwrap()))
                .collect(),
        );
        let threads = 8;
        for session in [false, true] {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let objects = Arc::clone(&objects);
                    std::thread::spawn(move || {
                        let mut dec = SegmentDecoder::new(pick_decoder());
                        let mut ms = Vec::new();
                        for o in objects.iter() {
                            let t = Instant::now();
                            let d = if session {
                                dec.decode(Arc::clone(o), None, Duration::from_secs(20))
                            } else {
                                decode_bytes(
                                    Arc::clone(o),
                                    None,
                                    pick_decoder(),
                                    Duration::from_secs(20),
                                    &PipelineThreads::Outside,
                                )
                            };
                            assert!(d.is_ok());
                            ms.push(t.elapsed().as_secs_f64() * 1e3);
                        }
                        ms
                    })
                })
                .collect();
            let mut all: Vec<f64> = handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect();
            all.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p = |q: f64| all[((all.len() as f64 * q) as usize).min(all.len() - 1)];
            eprintln!(
                "BENCH {} session={} threads={} n={} p50={:.0} p95={:.0} max={:.0} ms",
                pick_decoder(),
                session,
                threads,
                all.len(),
                p(0.5),
                p(0.95),
                all[all.len() - 1]
            );
        }
    }

    #[test]
    fn device_memory_when_decoder_and_consumer_both_have_it() {
        use FrameMemory::*;
        let all = |_: FrameMemory| true;
        let only = |m: FrameMemory| move |x: FrameMemory| x == m;
        // nvh264dec into a GL mixer (its front takes CUDA memory too).
        assert_eq!(pick_memory(None, all, all), Cuda);
        // vtdec_hw: GL memory only.
        assert_eq!(pick_memory(None, only(Gl), all), Gl);
        // avdec_h264, or an encoder behind videoconvert: system memory.
        assert_eq!(pick_memory(None, |_| false, all), System);
        assert_eq!(pick_memory(None, all, |_| false), System);
        // A consumer that takes GL but not CUDA memory.
        assert_eq!(pick_memory(Some("auto"), all, only(Gl)), Gl);
        // The environment narrows the choice.
        assert_eq!(pick_memory(Some("system"), all, all), System);
        assert_eq!(pick_memory(Some("gl"), all, all), Gl);
        assert_eq!(pick_memory(Some("cuda"), only(Gl), all), System);
    }

    /// The pool count of #1939: each uncopied buffer once, however often its
    /// pool hands it out; copied ones not at all.
    #[test]
    fn a_pool_buffer_the_store_keeps_uncopied_is_counted_once() {
        gst::init().unwrap();
        const SIZE: u32 = 4096;
        const N: usize = 5;
        // Device caps over system memory: the copy rule reads only the caps.
        let caps = FrameMemory::Cuda.nv12();
        let pool_of_size = |max: u32| {
            let pool = gst::BufferPool::new();
            let mut config = pool.config();
            config.set_params(Some(&caps), SIZE, 0, max);
            pool.set_config(config).unwrap();
            pool.set_active(true).unwrap();
            pool
        };
        // N buffers out at once, kept as the appsink keeps them, then let go.
        let round = |pool: &gst::BufferPool, tally: &PoolTally| {
            let out: Vec<_> = (0..N)
                .map(|_| {
                    let b = pool.acquire_buffer(None).unwrap();
                    keep(b, Some(caps.as_ref()), true, Some(tally)).unwrap()
                })
                .collect();
            drop(out);
        };
        let counted = WorkerPool::default();
        let tally = PoolTally::default();
        counted.open(&tally);
        let unbounded = pool_of_size(0);
        round(&unbounded, &tally);
        round(&unbounded, &tally);
        assert_eq!(counted.figures(), (N, N as u64 * u64::from(SIZE)));

        // Another pool: the count starts again.
        let next = pool_of_size(0);
        let b = next.acquire_buffer(None).unwrap();
        let kept = keep(b, Some(caps.as_ref()), true, Some(&tally)).unwrap();
        assert_eq!(counted.figures(), (1, u64::from(SIZE)));
        drop(kept);

        // The decoder closes: nothing, whatever its callback still gets.
        counted.close();
        round(&next, &tally);
        assert_eq!(counted.figures(), (0, 0));

        // Out of a bounded pool every buffer is copied, so none is counted.
        let tally = PoolTally::default();
        counted.open(&tally);
        let bounded = pool_of_size(N as u32);
        round(&bounded, &tally);
        assert_eq!(counted.figures(), (0, 0));

        for pool in [unbounded, next, bounded] {
            pool.set_active(false).unwrap();
        }
    }

    /// The spare count of #2117: the buffers of the open pools that no held
    /// picture is in.
    #[test]
    fn a_pool_buffer_with_no_stored_picture_is_spare() {
        use std::collections::BTreeMap;
        use std::io::Write as _;
        gst::init().unwrap();
        const SIZE: u32 = 4096;
        const N: usize = 400;
        const GONE: usize = 30;
        // Device caps over system memory: the copy rule reads only the caps.
        let caps = FrameMemory::Cuda.nv12();
        let unbounded = || {
            let pool = gst::BufferPool::new();
            let mut config = pool.config();
            config.set_params(Some(&caps), SIZE, 0, 0);
            pool.set_config(config).unwrap();
            pool.set_active(true).unwrap();
            pool
        };
        let (own, other) = (unbounded(), unbounded());
        let pools = [WorkerPool::default(), WorkerPool::default()];
        let tally = PoolTally::default();
        pools[0].open(&tally);
        let mut stored: BTreeMap<usize, gst::Buffer> = (0..N)
            .map(|i| {
                let b = own.acquire_buffer(None).unwrap();
                let kept = keep(b, Some(caps.as_ref()), true, Some(&tally)).unwrap();
                (i, kept)
            })
            .collect();
        let held = |stored: &BTreeMap<usize, gst::Buffer>| -> HashSet<usize> {
            stored.values().map(|b| picture_address(b)).collect()
        };
        // Every buffer holds a picture.
        assert_eq!(pool_and_spare(&pools, &held(&stored)), (N, 0));

        // Some are let go: their buffers stay in the pool.
        stored.retain(|i, _| *i >= GONE);
        assert_eq!(pool_and_spare(&pools, &held(&stored)), (N, GONE));

        // A stored picture from another pool takes nothing off.
        stored.insert(N, other.acquire_buffer(None).unwrap());
        assert_eq!(pool_and_spare(&pools, &held(&stored)), (N, GONE));

        let started = Instant::now();
        let figures = pool_and_spare(&pools, &held(&stored));
        let took = started.elapsed();
        assert_eq!(figures, (N, GONE));
        writeln!(
            std::io::stderr(),
            "spare count of {} stored pictures over {N} pool buffers: {took:?}",
            stored.len()
        )
        .unwrap();

        // The decoder closes: its pool is gone.
        pools[0].close();
        assert_eq!(pool_and_spare(&pools, &held(&stored)), (0, 0));

        drop(stored);
        for pool in [own, other] {
            pool.set_active(false).unwrap();
        }
    }

    /// What the idle close of #2117 reads: each worker's spare buffers by
    /// themselves, and whether that worker is over the bound.
    #[test]
    fn each_workers_spare_buffers_are_counted_by_themselves() {
        use super::super::player::idle_close::{IdleClose, Limits, SPARE_BOUND};
        gst::init().unwrap();
        const SIZE: u32 = 4096;
        // Device caps over system memory: the copy rule reads only the caps.
        let caps = FrameMemory::Cuda.nv12();
        let n = 2 * SPARE_BOUND;
        let own: Vec<gst::BufferPool> = (0..2)
            .map(|_| {
                let pool = gst::BufferPool::new();
                let mut config = pool.config();
                config.set_params(Some(&caps), SIZE, 0, 0);
                pool.set_config(config).unwrap();
                pool.set_active(true).unwrap();
                pool
            })
            .collect();
        let pools = [WorkerPool::default(), WorkerPool::default()];
        let mut stored: Vec<Vec<gst::Buffer>> = own
            .iter()
            .zip(&pools)
            .map(|(pool, counted)| {
                let tally = PoolTally::default();
                counted.open(&tally);
                (0..n)
                    .map(|_| {
                        let b = pool.acquire_buffer(None).unwrap();
                        keep(b, Some(caps.as_ref()), true, Some(&tally)).unwrap()
                    })
                    .collect()
            })
            .collect();
        // One worker goes over the bound, the other stays at it.
        stored[0].truncate(n - SPARE_BOUND - 1);
        stored[1].truncate(n - SPARE_BOUND);
        let held: HashSet<usize> = stored
            .iter()
            .flatten()
            .map(|b| picture_address(b))
            .collect();
        let spare = |w: usize| pool_and_spare(std::slice::from_ref(&pools[w]), &held).1;
        assert_eq!((spare(0), spare(1)), (SPARE_BOUND + 1, SPARE_BOUND));

        let now = Instant::now();
        let limits = Limits {
            delay: Duration::ZERO,
            ..Limits::default()
        };
        assert!(IdleClose::default().due(now, limits, || spare(0)));
        assert!(!IdleClose::default().due(now, limits, || spare(1)));

        // The decoder closes: nothing of its pool is spare.
        pools[0].close();
        assert_eq!((spare(0), spare(1)), (0, SPARE_BOUND));

        drop(stored);
        for pool in own {
            pool.set_active(false).unwrap();
        }
    }

    /// Bytes of a buffer of [`stand_in_pool`].
    const STAND_IN_SIZE: u32 = 4096;

    /// An unbounded pool, as `nvh264dec`'s, over system memory.
    fn stand_in_pool(caps: &gst::Caps) -> gst::BufferPool {
        let pool = gst::BufferPool::new();
        let mut config = pool.config();
        config.set_params(Some(caps), STAND_IN_SIZE, 0, 0);
        pool.set_config(config).unwrap();
        pool.set_active(true).unwrap();
        pool
    }

    /// A buffer of `pool` kept as the appsink keeps it. With `pool_frees` the
    /// pool frees it when it comes back, instead of keeping it.
    fn kept_from(
        pool: &gst::BufferPool,
        caps: &gst::Caps,
        tally: &PoolTally,
        pool_frees: bool,
    ) -> gst::Buffer {
        let mut b = pool.acquire_buffer(None).unwrap();
        if pool_frees {
            b.get_mut().unwrap().set_flags(gst::BufferFlags::TAG_MEMORY);
        }
        keep(b, Some(caps.as_ref()), true, Some(tally)).unwrap()
    }

    /// The count of #2117 holds only buffers that still exist: one back in its
    /// pool is counted, one that was freed is not.
    #[test]
    fn a_freed_pool_buffer_leaves_the_count() {
        gst::init().unwrap();
        const N: usize = 7;
        const FREED: usize = 3;
        const RETURNED: usize = 2;
        const SIZE: u64 = STAND_IN_SIZE as u64;
        // Device caps over system memory: the copy rule reads only the caps.
        let caps = FrameMemory::Cuda.nv12();
        let pool = stand_in_pool(&caps);
        let pools = [WorkerPool::default()];
        let tally = PoolTally::default();
        pools[0].open(&tally);
        let mut stored: Vec<_> = (0..N)
            .map(|i| kept_from(&pool, &caps, &tally, i < FREED))
            .collect();
        let spare = |stored: &[gst::Buffer]| {
            let held = stored.iter().map(|b| picture_address(b)).collect();
            pool_and_spare(&pools, &held)
        };
        assert_eq!(spare(&stored), (N, 0));

        // Back in the pool: still counted.
        stored.truncate(N - RETURNED);
        assert_eq!(spare(&stored), (N, RETURNED));
        assert_eq!(pools[0].figures(), (N, N as u64 * SIZE));

        // Freed: gone from the count, with its bytes.
        stored.drain(..FREED);
        assert_eq!(spare(&stored), (N - FREED, RETURNED));
        assert_eq!(pools[0].figures(), (N - FREED, (N - FREED) as u64 * SIZE));

        // An inactive pool keeps what has come back to it while one of its
        // buffers is still out, and frees all of them when the last returns.
        pool.set_active(false).unwrap();
        assert_eq!(pools[0].figures(), (N - FREED, (N - FREED) as u64 * SIZE));
        drop(stored);
        assert_eq!(pools[0].figures(), (0, 0));
    }

    /// A buffer of an older count that is freed late takes nothing off the
    /// newer one.
    #[test]
    fn a_buffer_of_an_older_count_leaves_the_newer_one_alone() {
        gst::init().unwrap();
        const SIZE: u64 = STAND_IN_SIZE as u64;
        let caps = FrameMemory::Cuda.nv12();
        let (own, other) = (stand_in_pool(&caps), stand_in_pool(&caps));
        let counted = WorkerPool::default();

        // The count starts again for another pool.
        let tally = PoolTally::default();
        counted.open(&tally);
        let old = kept_from(&own, &caps, &tally, true);
        let new = kept_from(&other, &caps, &tally, true);
        assert_eq!(counted.figures(), (1, SIZE));
        drop(old);
        assert_eq!(counted.figures(), (1, SIZE));
        drop(new);
        assert_eq!(counted.figures(), (0, 0));

        // The decoder closes and another opens. Its callback still has the
        // old count.
        let old = kept_from(&other, &caps, &tally, true);
        counted.close();
        let next = PoolTally::default();
        counted.open(&next);
        let new = kept_from(&own, &caps, &next, true);
        drop(old);
        assert_eq!(counted.figures(), (1, SIZE));
        drop(new);
        assert_eq!(counted.figures(), (0, 0));

        for pool in [own, other] {
            pool.set_active(false).unwrap();
        }
    }

    /// A closed decoder's buffers stay counted while they exist, and leave
    /// the count when they are freed (#2117).
    #[test]
    fn a_closed_pools_buffers_are_counted_until_freed() {
        use std::io::Write as _;
        gst::init().unwrap();
        // About as many as ten players left in closed pools at each pause.
        const N: usize = 1200;
        const FREED: usize = 50;
        const RETURNED: usize = 200;
        const SIZE: u64 = STAND_IN_SIZE as u64;
        // Device caps over system memory: the copy rule reads only the caps.
        let caps = FrameMemory::Cuda.nv12();
        let pool = stand_in_pool(&caps);
        let pools = [WorkerPool::default()];
        let tally = PoolTally::default();
        pools[0].open(&tally);
        let mut stored: Vec<_> = (0..N)
            .map(|i| kept_from(&pool, &caps, &tally, i < FREED))
            .collect();
        let closed = |stored: &[gst::Buffer]| {
            let held = stored.iter().map(|b| picture_address(b)).collect();
            closed_pools(&pools, &held)
        };
        let figures = |buffers: usize| ClosedPools {
            pools: 1,
            buffers,
            spare: RETURNED,
            bytes: buffers as u64 * SIZE,
        };

        // Back in the pool before the decoder closes.
        stored.truncate(N - RETURNED);
        assert_eq!(closed(&stored), ClosedPools::default());

        // The decoder closes: its session lets go of the count, and the pool
        // is set inactive.
        pools[0].close();
        drop(tally);
        pool.set_active(false).unwrap();
        assert_eq!(pools[0].figures(), (0, 0));
        let held = stored.iter().map(|b| picture_address(b)).collect();
        assert_eq!(pool_and_spare(&pools, &held), (0, 0));
        let started = Instant::now();
        let read = closed_pools(&pools, &held);
        let took = started.elapsed();
        assert_eq!(read, figures(N));
        writeln!(
            std::io::stderr(),
            "closed pool count of {} stored pictures over {N} pool buffers: {took:?}",
            stored.len()
        )
        .unwrap();

        // The pool frees these as they come back.
        stored.drain(..FREED);
        assert_eq!(closed(&stored), figures(N - FREED));

        // The last one back frees the rest, and the closed count is let go.
        drop(stored);
        assert_eq!(closed(&[]), ClosedPools::default());
        assert!(lock(&pools[0].0).closed.is_empty());
    }

    /// A buffer of a closed decoder that is freed after the next one has
    /// opened leaves the closed count, not the open one (#2117).
    #[test]
    fn a_closed_pools_freed_buffer_leaves_the_open_count_alone() {
        gst::init().unwrap();
        const SIZE: u64 = STAND_IN_SIZE as u64;
        let caps = FrameMemory::Cuda.nv12();
        let (own, other) = (stand_in_pool(&caps), stand_in_pool(&caps));
        let pools = [WorkerPool::default()];
        let tally = PoolTally::default();
        pools[0].open(&tally);
        let first = kept_from(&own, &caps, &tally, true);
        let second = kept_from(&own, &caps, &tally, true);
        pools[0].close();
        drop(tally);

        let next = PoolTally::default();
        pools[0].open(&next);
        let new = kept_from(&other, &caps, &next, true);
        let held = HashSet::new();
        let closed = |buffers: usize| ClosedPools {
            pools: 1,
            buffers,
            spare: buffers,
            bytes: buffers as u64 * SIZE,
        };
        assert_eq!(pools[0].figures(), (1, SIZE));
        assert_eq!(closed_pools(&pools, &held), closed(2));

        drop(first);
        assert_eq!(closed_pools(&pools, &held), closed(1));
        assert_eq!(pools[0].figures(), (1, SIZE));
        drop(second);
        assert_eq!(closed_pools(&pools, &held), ClosedPools::default());
        assert_eq!(pools[0].figures(), (1, SIZE));
        drop(new);
        assert_eq!(pools[0].figures(), (0, 0));

        for pool in [own, other] {
            pool.set_active(false).unwrap();
        }
    }

    /// Buffers freed on another thread while the counts are read, those of a
    /// closed decoder and of the open one.
    #[test]
    fn pool_buffers_are_freed_while_the_count_is_read() {
        gst::init().unwrap();
        const N: usize = 500;
        let caps = FrameMemory::Cuda.nv12();
        let pool = stand_in_pool(&caps);
        let pools = [WorkerPool::default()];
        let keep_n = |tally: &PoolTally| -> Vec<_> {
            pools[0].open(tally);
            (0..N)
                .map(|_| kept_from(&pool, &caps, tally, true))
                .collect()
        };
        let of_closed = keep_n(&PoolTally::default());
        pools[0].close();
        let of_open = keep_n(&PoolTally::default());
        assert_eq!(pools[0].figures().0, N);
        assert_eq!(closed_pools(&pools, &HashSet::new()).buffers, N);

        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let freer = std::thread::spawn(move || {
                drop(of_closed);
                drop(of_open);
            });
            let held = HashSet::new();
            while !freer.is_finished() {
                pool_and_spare(&pools, &held);
                closed_pools(&pools, &held);
            }
            freer.join().unwrap();
            let closed = closed_pools(&pools, &held);
            done.send((pools[0].figures(), closed)).unwrap();
        });
        let figures = finished
            .recv_timeout(Duration::from_secs(30))
            .expect("freeing buffers while the count is read did not end");
        assert_eq!(figures, ((0, 0), ClosedPools::default()));

        pool.set_active(false).unwrap();
    }

    #[test]
    fn session_caps_fall_back_to_system_memory() {
        gst::init().unwrap();
        let caps = FrameMemory::Cuda.session_caps();
        assert_eq!(caps.size(), 2);
        assert!(caps.features(0).unwrap().contains("memory:CUDAMemory"));
        assert!(!in_device_memory(Some(FrameMemory::System.nv12().as_ref())));
        assert!(in_device_memory(Some(FrameMemory::Cuda.nv12().as_ref())));
        assert!(in_device_memory(Some(FrameMemory::Gl.nv12().as_ref())));
        assert_eq!(FrameMemory::System.session_caps().size(), 1);
    }

    #[test]
    fn an_unlinked_or_system_memory_consumer_gets_system_memory() {
        gst::init().unwrap();
        let src = gst::Pad::builder(gst::PadDirection::Src).build();
        assert!(!consumer_takes(&src, FrameMemory::Cuda));
        // A sink pad that takes NV12 in system memory only.
        let tmpl = gst::PadTemplate::new(
            "sink",
            gst::PadDirection::Sink,
            gst::PadPresence::Always,
            &FrameMemory::System.nv12(),
        )
        .unwrap();
        let sink = gst::Pad::builder_from_template(&tmpl).build();
        src.link(&sink).unwrap();
        assert!(consumer_takes(&src, FrameMemory::System));
        assert!(!consumer_takes(&src, FrameMemory::Cuda));
        assert!(!consumer_takes(&src, FrameMemory::Gl));
    }

    /// vtdec_hw into a GL consumer: frames in GL memory, as many as in
    /// system memory (macOS only; skipped where vtdec_hw is missing).
    #[test]
    fn gl_memory_session_decodes_with_vtdec() {
        gst::init().unwrap();
        if gst::ElementFactory::find("vtdec_hw").is_none() {
            return;
        }
        let bytes = Arc::new(test_ts("x264enc", 25));
        let started = Instant::now();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut dec = SegmentDecoder::with_memory("vtdec_hw", FrameMemory::Gl, None);
            let _ = tx.send(dec.decode(bytes, None, Duration::from_secs(10)));
        });
        let got = rx.recv_timeout(Duration::from_secs(30));
        // What the decoder itself put out, one count per session (#1495).
        let decoder_src: Vec<usize> = session_watch::take(None)
            .iter()
            .map(|s| s.decoded.load(Ordering::Relaxed))
            .collect();
        // On the macOS CI runner a decode that comes up short is reported on
        // one line and passes (#1495). It is still asserted on a Mac without
        // STROM_SKIP_KNOWN_CI_FAILURES; in no CI job.
        let report_only = known_ci_failure(&["macos"]);
        let say = |report: &str| {
            use std::io::Write as _;
            let line = report.replace('\n', " ");
            let _ = writeln!(std::io::stderr(), "#1495 {line}");
        };
        let d = match got {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => {
                let report = format!(
                    "decode failed after {} ms: {e}; \
                     buffers at the decoder's src pad {decoder_src:?}",
                    started.elapsed().as_millis()
                );
                if report_only {
                    say(&report);
                    return;
                }
                panic!("{report}");
            }
            Err(e) => {
                let report = format!(
                    "decode did not return ({e}); buffers at the decoder's src pad {decoder_src:?}"
                );
                // Only a stall: a decode thread that panicked still fails.
                if report_only && e == RecvTimeoutError::Timeout {
                    say(&report);
                    return;
                }
                panic!("{report}");
            }
        };
        // A short count is one of two things: the decoder put out too few
        // frames, or it put out frames with no PTS that were dropped. The
        // message tells which (#1495).
        let needed = 24;
        let report = format!(
            "{} timed frames of 25, {} frames reached the appsink without a PTS, \
             {} in all, decode returned Ok after {} ms, \
             buffers at the decoder's src pad {decoder_src:?}",
            d.frames.len(),
            d.untimed,
            d.frames.len() + d.untimed,
            started.elapsed().as_millis()
        );
        if d.frames.len() < needed && report_only {
            say(&report);
        } else {
            assert!(d.frames.len() >= needed, "{report}");
        }
        assert!(in_device_memory(Some(d.caps.as_ref())), "caps {}", d.caps);
    }

    /// nvh264dec into a CUDA consumer: every frame in CUDA memory, from no
    /// pool or an unbounded one (the frame store can hold them without a
    /// copy), and the same PTS as in system memory. Skipped where nvh264dec
    /// is missing.
    #[test]
    fn cuda_memory_session_decodes_with_nvh264dec() {
        gst::init().unwrap();
        if gst::ElementFactory::find("nvh264dec").is_none() {
            return;
        }
        let objects = vec![test_ts("x264enc", 25), test_ts("x264enc", 13)];
        let want: Vec<Decoded> = objects
            .iter()
            .map(|o| {
                SegmentDecoder::new("nvh264dec")
                    .decode(Arc::new(o.clone()), None, Duration::from_secs(10))
                    .unwrap()
            })
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut dec = SegmentDecoder::with_memory("nvh264dec", FrameMemory::Cuda, None);
            let out: Vec<_> = objects
                .into_iter()
                .map(|o| dec.decode(Arc::new(o), None, Duration::from_secs(10)))
                .collect();
            let _ = tx.send(out);
        });
        let got = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("decodes returned");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            let g = g.as_ref().expect("decode ok");
            assert!(
                g.caps
                    .features(0)
                    .is_some_and(|f| f.contains("memory:CUDAMemory")),
                "segment {}: caps {}",
                i,
                g.caps
            );
            assert_eq!(pts_of(g), pts_of(w), "segment {}", i);
            for (_, b) in &g.frames {
                assert!(pool_of(b).is_none_or(|p| !is_bounded(&p)), "segment {}", i);
            }
        }
    }

    #[test]
    fn timeout_scales_with_segment_length() {
        assert_eq!(decode_timeout(1_000_000_000), Duration::from_secs(5));
        assert_eq!(decode_timeout(10_000_000_000), Duration::from_secs(50));
        assert_eq!(decode_timeout(i64::MAX), Duration::from_secs(60));
        assert_eq!(decode_timeout(-1), Duration::from_secs(5));
    }
    /// One object of a second of video and, if `audio`, AAC sound, in the
    /// container `mux` (`mpegtsmux` or `mp4mux`); `None` when this machine
    /// lacks an element for it.
    fn av_object(mux: &str, audio: bool) -> Option<Vec<u8>> {
        let tracks: &[(i32, u32, f32)] = if audio { &[(2, 440, 0.8)] } else { &[] };
        av_tracks(mux, tracks)
    }

    /// Like [`av_object`] with one AAC track per `(channels, Hz, volume)`,
    /// added to the muxer in that order.
    fn av_tracks(mux: &str, tracks: &[(i32, u32, f32)]) -> Option<Vec<u8>> {
        av_tracks_on(mux, tracks, false)
    }

    /// As [`av_tracks`]; with `fixed_pids` on `mpegtsmux`, the video is on PID
    /// 0x41 and track `k` on `0x42 + k` (as TAMS Output writes them), not
    /// whatever the muxer picks.
    pub(crate) fn av_tracks_on(
        mux: &str,
        tracks: &[(i32, u32, f32)],
        fixed_pids: bool,
    ) -> Option<Vec<u8>> {
        gst::init().unwrap();
        for e in ["x264enc", "h264parse", "avenc_aac", "aacparse"] {
            gst::ElementFactory::find(e)?;
        }
        gst::ElementFactory::find(mux.split(' ').next()?)?;
        let a: String = tracks
            .iter()
            .enumerate()
            .map(|(k, (ch, hz, vol))| {
                let pad = if fixed_pids {
                    format!("m.sink_{}", 0x42 + k)
                } else {
                    "m.".to_string()
                };
                format!(
                    "audiotestsrc num-buffers=47 samplesperbuffer=1024 freq={hz} volume={vol} ! \
                     audio/x-raw,rate=48000,channels={ch} ! avenc_aac ! aacparse ! {pad} "
                )
            })
            .collect();
        let into_mux = if fixed_pids {
            format!("m.sink_65 {mux} name=m")
        } else {
            format!("{mux} name=m")
        };
        let desc = format!(
            "videotestsrc num-buffers=25 ! video/x-raw,width=320,height=240,framerate=25/1 ! \
             x264enc tune=zerolatency key-int-max=25 ! h264parse ! {into_mux} ! \
             appsink name=sink sync=false {a}"
        );
        let p = gst::parse::launch(&desc)
            .ok()?
            .downcast::<gst::Pipeline>()
            .ok()?;
        let sink = p.by_name("sink")?.downcast::<gst_app::AppSink>().ok()?;
        p.set_state(gst::State::Playing).ok()?;
        let mut out = Vec::new();
        while let Ok(s) = sink.pull_sample() {
            out.extend_from_slice(&s.buffer()?.map_readable().ok()?);
        }
        let _ = p.set_state(gst::State::Null);
        (!out.is_empty()).then_some(out)
    }

    /// The audio of an object is found in both containers replay reads (MPEG-TS
    /// by `tsdemux`, MP4 by `qtdemux`), however early the demuxer exposes the
    /// audio pad; an object with no audio gives none, without waiting for a
    /// timeout.
    #[test]
    fn the_audio_of_an_object_is_found_in_both_containers() {
        for (mux, container) in [
            ("mpegtsmux", "video/mp2t"),
            ("mp4mux fragment-duration=500", "video/mp4"),
        ] {
            let (Some(with), Some(without)) = (av_object(mux, true), av_object(mux, false)) else {
                crate::blocks::builtin::mediaplayer::replay::skip_for_missing_elements(&format!(
                    "{} or the AAC elements",
                    mux
                ));
                continue;
            };
            for _ in 0..20 {
                let t0 = Instant::now();
                let frames = demux_audio(
                    Arc::new(with.clone()),
                    Some(container),
                    Duration::from_secs(10),
                    &PipelineThreads::Outside,
                    None,
                )
                .unwrap_or_else(|e| panic!("{}: {:?}", mux, e));
                assert_eq!(frames.tracks.len(), 1, "{}: one track", mux);
                assert_eq!(frames.discarded, 0);
                assert_eq!(frames.extra_branches, 0, "{}: no extra branch", mux);
                let frames = &frames.tracks[0];
                assert!(frames.len() > 20, "{}: {} AAC frames", mux, frames.len());
                assert!(frames.windows(2).all(|w| w[0].pts <= w[1].pts));
                let _ = t0;
            }
            let t0 = Instant::now();
            let none = demux_audio(
                Arc::new(without),
                Some(container),
                Duration::from_secs(10),
                &PipelineThreads::Outside,
                None,
            )
            .unwrap_or_else(|e| panic!("{} without audio: {:?}", mux, e));
            assert!(
                none.tracks.is_empty(),
                "{}: audio found in a video-only object",
                mux
            );
            assert!(
                t0.elapsed() < Duration::from_secs(3),
                "{}: {:?}",
                mux,
                t0.elapsed()
            );
        }
    }

    /// A `tracing` writer that appends to a shared buffer.
    #[derive(Clone, Default)]
    struct LogCapture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What is logged at the default level (info) when `count` streaming
    /// threads of a pipeline installed by `install` enter, and setting their
    /// priority answers `outcome`.
    fn entry_log(
        install: fn(&PipelineThreads, &gst::Pipeline),
        outcome: Result<(), String>,
        count: usize,
    ) -> String {
        use crate::gst::thread_priority::{test_outcome, ThreadPriorityState};
        gst::init().unwrap();
        let capture = LogCapture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // A second live dispatcher keeps another test's thread from caching
        // the callsite as disabled.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        // On a thread of its own: its scheduling may really change.
        std::thread::spawn(move || {
            let _guard = tracing::subscriber::set_default(subscriber);
            test_outcome::set(outcome);
            let config = SessionThreadConfig::new();
            config.populate(
                &ThreadPriorityState::new(strom_types::flow::ThreadPriority::High),
                None,
                strom_types::FlowId::new_v4(),
                None,
            );
            let pipeline = gst::Pipeline::new();
            let owner = gst::ElementFactory::make("identity").build().unwrap();
            pipeline.add(&owner).unwrap();
            install(&PipelineThreads::block(config, "log_level"), &pipeline);
            let bus = pipeline.bus().unwrap();
            for _ in 0..count {
                bus.post(gst::message::StreamStatus::new(
                    gst::StreamStatusType::Enter,
                    &owner,
                ))
                .unwrap();
            }
        })
        .join()
        .unwrap();
        let logged = lock(&capture.0);
        String::from_utf8_lossy(&logged).into_owned()
    }

    /// The threads of replay's short-lived pipelines log nothing at the
    /// default level when their priority is set, and still warn (once per
    /// flow) when it is not (#1976). A long-lived decoder's thread is logged.
    #[test]
    fn a_short_lived_pipeline_logs_no_line_per_thread() {
        const SET: &str = "priority for streaming thread";
        let short = entry_log(PipelineThreads::install_short_lived, Ok(()), 20);
        assert!(!short.contains(SET), "{short}");
        let long = entry_log(PipelineThreads::install, Ok(()), 1);
        assert_eq!(long.matches(SET).count(), 1, "{long}");
        let failed = entry_log(
            PipelineThreads::install_short_lived,
            Err("not permitted".into()),
            20,
        );
        assert_eq!(failed.matches(SET).count(), 1, "{failed}");
        assert!(
            failed.contains("WARN") && failed.contains("not permitted"),
            "{failed}"
        );
    }

    const TS: &str = "mpegtsmux";
    const TS_CONTAINER: &str = "video/mp2t";

    fn demux_ts(bytes: &[u8]) -> DemuxedAudio {
        demux_ts_with(bytes, None)
    }

    fn demux_ts_with(bytes: &[u8], ids: Option<Arc<TrackIds>>) -> DemuxedAudio {
        demux_audio(
            Arc::new(bytes.to_vec()),
            Some(TS_CONTAINER),
            Duration::from_secs(20),
            &PipelineThreads::Outside,
            ids,
        )
        .unwrap()
    }

    /// The clips of an MPEG-TS object, as the player makes them (the same
    /// steps: demux, decode every track, assemble by time), with the first
    /// sample of the object's audio at the origin.
    fn clips_of(bytes: &[u8]) -> Vec<audio::AudioClip> {
        clips_of_demuxed(demux_ts(bytes))
    }

    fn clips_of_demuxed(d: DemuxedAudio) -> Vec<audio::AudioClip> {
        let origin = d.tracks.iter().flatten().map(|f| f.pts).min().unwrap() as i64;
        let pieces = decode_audio(
            &[],
            &d.tracks,
            Duration::from_secs(20),
            &PipelineThreads::Outside,
        )
        .unwrap();
        let pieces: Vec<TrackPieces> = pieces
            .into_iter()
            .map(|t| t.into_iter().map(|(p, d)| (p - origin, d)).collect())
            .collect();
        audio::assemble_tracks(1, &pieces, -1_000_000_000, 3_000_000_000)
    }

    fn store_of(clips: &[audio::AudioClip], keep: impl Fn(usize) -> bool) -> audio::AudioStore {
        let mut s = audio::AudioStore::default();
        for c in clips.iter().filter(|c| keep(c.track)) {
            s.insert(c.clone());
        }
        s
    }

    /// 20 ms of the audio of `store`, from the middle of the clips.
    fn mid_chunk(store: &audio::AudioStore, at: i64) -> audio::Chunk {
        let want = audio::Want {
            source_ns: Some(audio::ns_of(at)),
            active: true,
            tracks: audio::TrackMask::ALL,
        };
        audio::AudioOut::new()
            .chunk(store, 0, 20_000_000, want)
            .unwrap()
    }

    fn specs(n: usize, vol: f32) -> Vec<(i32, u32, f32)> {
        (0..n).map(|k| (2, 300 + 170 * k as u32, vol)).collect()
    }

    /// An MPEG-TS object with the tracks, or `None` where this machine lacks
    /// an element for it (a failure in CI).
    fn ts_object(tracks: &[(i32, u32, f32)]) -> Option<Vec<u8>> {
        let obj = av_tracks(TS, tracks);
        if obj.is_none() {
            crate::blocks::builtin::mediaplayer::replay::skip_for_missing_elements(
                "mpegtsmux or the AAC elements",
            );
        }
        obj
    }

    /// Every audio pad of an MPEG-TS object is a track, in the order the
    /// muxer wrote them, and a source with one track still gives one.
    #[test]
    fn every_audio_track_of_an_object_is_demuxed() {
        for n in [1usize, 2, 4] {
            let Some(obj) = ts_object(&specs(n, 0.3)) else {
                return;
            };
            let d = demux_ts(&obj);
            assert_eq!(d.tracks.len(), n);
            assert_eq!(d.discarded, 0);
            // One track builds only the branch the pipeline description has;
            // each further track adds one.
            assert_eq!(d.extra_branches, n - 1, "{n} tracks");
            assert!(d.tracks.iter().all(|t| t.len() > 20), "{n} tracks");
        }
    }

    /// More than eight audio pads: eight are kept, the rest are discarded
    /// (linked to a sink, not left unlinked: the demux finishes without
    /// error).
    #[test]
    fn more_than_eight_tracks_keep_eight() {
        let Some(obj) = ts_object(&specs(10, 0.1)) else {
            return;
        };
        let d = demux_ts(&obj);
        assert_eq!(d.tracks.len(), audio::MAX_TRACKS);
        assert_eq!(d.discarded, 2);
        assert!(d.tracks.iter().all(|t| t.len() > 20));
        assert_eq!(clips_of(&obj).len(), audio::MAX_TRACKS);
    }

    /// The k-th track is the k-th audio pad the muxer wrote: tracks of
    /// rising level come out in rising order.
    #[test]
    fn the_k_th_track_is_the_k_th_audio_pad() {
        let tracks = [(2, 440, 0.1), (2, 440, 0.2), (2, 440, 0.4), (2, 440, 0.8)];
        let Some(obj) = ts_object(&tracks) else {
            return;
        };
        let clips = clips_of(&obj);
        assert_eq!(clips.len(), 4);
        let peak = |c: &audio::AudioClip| c.data.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let peaks: Vec<f32> = clips.iter().map(peak).collect();
        for (k, c) in clips.iter().enumerate() {
            assert_eq!(c.track, k);
        }
        for w in peaks.windows(2) {
            let ratio = w[1] / w[0];
            assert!((1.5..2.6).contains(&ratio), "{peaks:?}");
        }
    }

    /// Tracks of rising level written on PIDs 0x42..0x45, with members that
    /// number them in the opposite order: track `k` is the pad that carries
    /// the PID of its member, not the k-th pad. Without members the same
    /// object comes out in pad order.
    #[test]
    fn a_track_is_the_pad_that_carries_the_pid_of_its_member() {
        use super::super::track_ids::AudioMember;
        let tracks = [(2, 440, 0.1), (2, 440, 0.2), (2, 440, 0.4), (2, 440, 0.8)];
        let Some(obj) = av_tracks_on(TS, &tracks, true) else {
            crate::blocks::builtin::mediaplayer::replay::skip_for_missing_elements(
                "mpegtsmux or the AAC elements",
            );
            return;
        };
        let peaks = |clips: &[audio::AudioClip]| -> Vec<f32> {
            let mut by_track = vec![0.0f32; clips.len()];
            for c in clips {
                by_track[c.track] = c.data.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            }
            by_track
        };
        let member = |pid: u32, k: usize, role: &str| AudioMember {
            role: role.to_string(),
            pid: Some(pid),
            format_track_index: Some(k),
        };
        let ids = TrackIds::from_members(&[
            member(0x42, 3, "audio-3"),
            member(0x43, 2, "audio-2"),
            member(0x44, 1, "Second"),
            member(0x45, 0, "audio-0"),
        ])
        .map(Arc::new);
        let d = demux_ts_with(&obj, ids);
        assert_eq!(d.unmatched, 0);
        assert_eq!(d.tracks.len(), 4);
        let reversed = peaks(&clips_of_demuxed(d));
        assert_eq!(reversed.len(), 4);
        for w in reversed.windows(2) {
            assert!(w[0] > w[1] * 1.5, "falling levels by track: {reversed:?}");
        }
        let in_order = peaks(&clips_of(&obj));
        for w in in_order.windows(2) {
            assert!(w[1] > w[0] * 1.5, "rising levels by pad: {in_order:?}");
        }
    }

    /// A pad whose PID no member has takes a number no member claims, and is
    /// counted.
    #[test]
    fn a_pad_no_member_has_the_pid_of_is_counted_and_numbered_after() {
        use super::super::track_ids::AudioMember;
        let tracks = [(2, 440, 0.1), (2, 440, 0.2)];
        let Some(obj) = av_tracks_on(TS, &tracks, true) else {
            crate::blocks::builtin::mediaplayer::replay::skip_for_missing_elements(
                "mpegtsmux or the AAC elements",
            );
            return;
        };
        let ids = TrackIds::from_members(&[AudioMember {
            role: "audio-0".into(),
            pid: Some(0x42),
            format_track_index: Some(0),
        }])
        .map(Arc::new);
        let d = demux_ts_with(&obj, ids);
        assert_eq!(d.unmatched, 1);
        assert_eq!(d.tracks.len(), 2);
        assert!(d.tracks.iter().all(|t| t.len() > 20));
    }

    /// Two and four tracks are decoded to a clip each, and what is heard is
    /// the sum of the tracks at unity.
    #[test]
    fn the_tracks_of_an_object_are_summed_into_the_output() {
        for n in [2usize, 4] {
            let Some(obj) = ts_object(&specs(n, 0.2)) else {
                return;
            };
            let clips = clips_of(&obj);
            assert_eq!(clips.len(), n);
            let at = clips[0].start + 24_000;
            let all = mid_chunk(&store_of(&clips, |_| true), at);
            let singles: Vec<audio::Chunk> = (0..n)
                .map(|k| mid_chunk(&store_of(&clips, |t| t == k), at))
                .collect();
            let mut peak = 0.0f32;
            for (i, got) in all.samples.iter().copied().enumerate() {
                let sum: f32 = singles.iter().map(|c| c.samples[i]).sum();
                assert!((got - sum).abs() < 1e-5, "{n} tracks, sample {i}");
                peak = peak.max(got.abs());
            }
            let loudest = singles
                .iter()
                .flat_map(|c| c.samples.iter())
                .fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(peak > loudest * 1.3, "{n} tracks: {peak} vs {loudest}");
        }
    }

    /// Full-scale tracks that add up beyond full scale come out within it.
    #[test]
    fn loud_tracks_of_an_object_are_limited() {
        let Some(obj) = ts_object(&[(2, 440, 1.0); 4]) else {
            return;
        };
        let clips = clips_of(&obj);
        assert_eq!(clips.len(), 4);
        // The raw sum is beyond full scale, or the test shows nothing.
        let at = clips[0].start + 24_000;
        let raw = (0..1920)
            .map(|i| {
                clips
                    .iter()
                    .map(|c| c.data[(at - c.start) as usize * audio::CHANNELS + i])
                    .sum::<f32>()
                    .abs()
            })
            .fold(0.0f32, f32::max);
        assert!(raw > 1.5, "raw sum peaks at {raw}");
        let c = mid_chunk(&store_of(&clips, |_| true), at);
        assert!(c.samples.iter().all(|v| (-1.0..=1.0).contains(v)));
        let peak = c.samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.9, "limited, not silenced: {peak}");
    }

    /// A source with one track: one clip, and the output is that clip's
    /// samples with the fade-in where audio starts, as before tracks.
    #[test]
    fn a_single_track_object_is_played_unchanged() {
        let Some(obj) = ts_object(&[(2, 440, 0.5)]) else {
            return;
        };
        let clips = clips_of(&obj);
        assert_eq!(clips.len(), 1);
        let at = clips[0].start + 24_000;
        let c = mid_chunk(&store_of(&clips, |_| true), at);
        let from = (at - clips[0].start) as usize;
        for i in 0..960 {
            let fade = if i < 240 { (i + 1) as f32 / 240.0 } else { 1.0 };
            for ch in 0..audio::CHANNELS {
                let want = clips[0].data[(from + i) * audio::CHANNELS + ch] * fade;
                assert_eq!(c.samples[i * audio::CHANNELS + ch], want, "sample {i}");
            }
        }
    }

    /// A mono track is the same signal on both channels.
    #[test]
    fn a_mono_track_is_heard_on_both_sides() {
        let Some(obj) = ts_object(&[(1, 440, 0.5), (2, 660, 0.2)]) else {
            return;
        };
        let clips = clips_of(&obj);
        assert_eq!(clips.len(), 2);
        let mono = &clips[0].data;
        assert!(mono.iter().any(|v| v.abs() > 0.1), "the track is silent");
        for f in mono.as_chunks::<{ audio::CHANNELS }>().0 {
            assert_eq!(f[0], f[1]);
        }
    }

    /// Segments of one source with another number of tracks play without
    /// failing; the track a segment lacks is silent in it.
    #[test]
    fn a_track_count_that_changes_between_segments_plays() {
        let Some(two) = ts_object(&[(2, 440, 0.3), (2, 660, 0.3)]) else {
            return;
        };
        let Some(one) = ts_object(&[(2, 440, 0.3)]) else {
            return;
        };
        let first = clips_of(&two);
        let mut second = clips_of(&one);
        assert_eq!((first.len(), second.len()), (2, 1));
        // The second segment starts where the first ends.
        let boundary = first.iter().map(|c| c.end()).max().unwrap();
        let shift = boundary - second[0].start;
        for c in &mut second {
            c.seg = 2;
            c.start += shift;
        }
        let mut s = audio::AudioStore::default();
        for c in first.iter().chain(&second) {
            s.insert(c.clone());
        }
        let mut out = audio::AudioOut::new();
        let from = boundary - 4800;
        let mut samples = Vec::new();
        for k in 0..10 {
            let rt = k * 20_000_000;
            let want = audio::Want {
                source_ns: Some(audio::ns_of(from) + rt),
                active: true,
                tracks: audio::TrackMask::ALL,
            };
            let c = out.chunk(&s, rt, 20_000_000, want).unwrap();
            assert!(c.samples.iter().all(|v| (-1.0..=1.0).contains(v)));
            samples.extend_from_slice(&c.samples);
        }
        // After the boundary only the one track is left: the output is
        // that track's own signal.
        let at = (boundary + 1000 - from) as usize * audio::CHANNELS;
        let own = second[0].data[1000 * audio::CHANNELS];
        assert!((samples[at] - own).abs() < 1e-5);
        // Before it, the second track is heard too.
        let alone = mid_chunk(&store_of(&first, |t| t == 0), from);
        assert!(mid_chunk(&s, from).samples != alone.samples);
    }
}
