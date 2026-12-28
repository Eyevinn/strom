//! Background segment uploader for the TAMS Output block.
//!
//! The segmenter ([`crate::tams::segmenter`]) writes complete, GOP-aligned
//! segment files to a temp directory. Each finished file, together with its
//! timerange, is handed to this task over a bounded channel. All HTTP and disk reads
//! happen here — never on the streaming thread — so the pipeline is never blocked by
//! the gateway or S3.
//!
//! Reliability:
//! - each segment is uploaded with a few short inline attempts (backoff +
//!   jitter) before being **parked** on disk for later; while the gateway keeps
//!   failing, new segments are parked at once, so an outage of any length costs
//!   no time per segment and the channel does not fill;
//! - a segment that finds the channel full is parked by the producer; one that
//!   cannot be parked (the disk is full) is dropped with an error;
//! - while failing, the uploader tries one fresh segment again every
//!   [`RECOVERY_SWEEP_INTERVAL`] to see whether the gateway is back;
//! - the uploader only uploads new segments. It never uploads a parked one, so
//!   a backlog never holds back the live edge: the server-wide drainer
//!   ([`crate::tams::drain`]) uploads parked segments, from server start and
//!   whether or not their flow runs, and pauses while a live uploader falls
//!   behind (see [`crate::tams::drain::LivePolicy`]);
//! - a parked segment keeps its bytes plus a `.meta` sidecar holding its TAI
//!   timerange and the gateway and TAMS flow it belongs to, and its directory
//!   a `park.json` manifest (see [`crate::tams::drain::Manifest`]) with what the
//!   drainer needs to register it when the flow is not running; a segment
//!   parked for another gateway or flow (the block's settings changed) is kept
//!   but never sent to the manifest's;
//! - the sidecar is written to a temporary file and renamed, so the drainer
//!   never reads one half written;
//! - what is parked can be capped in count and bytes per flow directory
//!   ([`ParkedLimits`], off unless set); past the cap the oldest segments are
//!   deleted, with an error event. Every segment is parked through
//!   [`crate::tams::park::Parking::park`], which also caps all parked segments
//!   of the server and keeps free space on the volume;
//! - a retry reuses the storage object an earlier try allocated (and uploaded
//!   to), so retries do not leave unused objects behind;
//! - a successfully registered segment (and its sidecar) is deleted;
//! - a definitively rejected segment (non-retryable 4xx) is dropped with an error,
//!   since retrying identical bytes can never succeed; but a 404 for the flow
//!   creates the flow again, and 401/403 park the segment until the credentials
//!   are fixed;
//! - a parked or retried segment is first looked up on the gateway, so one whose
//!   registration went through without an answer is not registered twice;
//! - segment files carry the id of their run ([`RunGuard`]), so a restarted flow
//!   never writes over a file an earlier run parked;
//! - when the flow stops, a stop drain sends EOS through the muxer so the current
//!   file is complete (see [`crate::tams::segmenter::Segmenter::drain`]), but no next fragment
//!   rotates it into a `FragmentReady`, so the last fragment is flushed here when
//!   the channel closes — see [`TailSlot`].

use crate::events::EventBroadcaster;
use crate::tams::client::{CollectionItem, FlowSpec, TamsClient};
use crate::tams::write_report::ChainWrite;
use gstreamer as gst;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use strom_types::{FlowId, StromEvent};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

/// Flow metadata detected from caps at runtime, read when the flow is created.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DetectedEssence {
    /// Codec label (e.g. `video/h264`); overrides the spec's fallback when set.
    pub codec: Option<String>,
    /// TAMS `essence_parameters`, merged over the spec's.
    pub essence_parameters: serde_json::Map<String, serde_json::Value>,
    /// Codec and parameters per track of a muxed flow (`video`, `audio-0`,
    /// ...), for the member flows it collects (`FlowSpec::collected`).
    pub tracks: BTreeMap<String, TrackEssence>,
}

/// What caps say about one track of a muxed flow.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TrackEssence {
    /// TAMS codec label, e.g. `audio/aac`.
    pub codec: String,
    /// TAMS `essence_parameters` of the track's member flow.
    pub essence_parameters: serde_json::Map<String, serde_json::Value>,
}

/// [`DetectedEssence`] shared between the caps probe and the uploader.
pub type SharedDetected = Arc<Mutex<DetectedEssence>>;

/// A finished segment file ready to be uploaded and registered.
#[derive(Debug)]
pub struct FragmentReady {
    /// Path to the complete segment file in the temp directory.
    pub path: PathBuf,
    /// Segment start on the flow timeline, in nanoseconds (TAI).
    pub start_ns: u64,
    /// Segment end (exclusive) on the flow timeline, in nanoseconds (TAI).
    pub end_ns: u64,
    /// TAMS `ts_offset` to register with (flow time minus object time, in
    /// nanoseconds): set when the file's timestamps are the flow time modulo
    /// 2^33 at 90 kHz (MPEG-TS, see `crate::tams::ts_rebase`). `None`: the file
    /// keeps its own timestamps (MP4, and segments parked before this was
    /// written), and no `ts_offset` is sent.
    pub ts_offset_ns: Option<i64>,
}

/// The currently-open (not-yet-rotated) fragment. The segmenter has opened this
/// file but it only becomes a `FragmentReady` when the *next* fragment opens. On
/// pipeline stop there is no "next" fragment, so the uploader flushes whatever is
/// here when its channel closes.
pub struct TailFragment {
    pub path: PathBuf,
    pub start_ns: u64,
    /// Running time of the fragment's first buffer (`start_ns` on the timeline).
    pub start_running_time_ns: u64,
    /// See [`FragmentReady::ts_offset_ns`].
    pub ts_offset_ns: Option<i64>,
}

/// Buffers a [`PadMediaEnd`] remembers. Buffers with B-frames arrive out of
/// presentation order, so the end is the latest of the recent ones.
const PAD_RING: usize = 64;

/// Where the media of one essence written to the open fragment ends, as
/// running time.
///
/// The segmenter reports each buffer it writes ([`Self::add_buffer`]), with
/// the running time from the essence's segment ([`Self::set_segment`]). Each
/// fragment muxer is drained by EOS before its file is used, so every buffer
/// reported is written.
///
/// Updated per buffer, so it holds only atomics.
#[derive(Debug)]
pub struct PadMediaEnd {
    seg_start_ns: AtomicU64,
    seg_base_ns: AtomicU64,
    /// The pad's segment is a forward TIME segment at rate 1.0.
    seg_ok: AtomicBool,
    /// End running time of entered buffer `n` at `ring[n % PAD_RING]`; 0 = not
    /// tracked (untracked segment).
    ring: [AtomicU64; PAD_RING],
    entered: AtomicU64,
}

impl Default for PadMediaEnd {
    fn default() -> Self {
        Self {
            seg_start_ns: AtomicU64::new(0),
            seg_base_ns: AtomicU64::new(0),
            seg_ok: AtomicBool::new(false),
            ring: std::array::from_fn(|_| AtomicU64::new(0)),
            entered: AtomicU64::new(0),
        }
    }
}

impl PadMediaEnd {
    /// A new segment event on the pad. Running time of a buffer in a forward,
    /// rate 1.0 segment is `pts - start - offset + base` (a negative pad offset
    /// arrives as the segment's `offset`); any other segment is not tracked.
    pub fn set_segment(&self, segment: &gst::Segment) {
        let ok = segment
            .downcast_ref::<gst::format::Time>()
            .filter(|seg| seg.rate() == 1.0)
            .map(|seg| {
                let start = seg.start().map_or(0, |t| t.nseconds())
                    + seg.offset().map_or(0, |t| t.nseconds());
                let base = seg.base().map_or(0, |t| t.nseconds());
                self.seg_start_ns.store(start, Ordering::Relaxed);
                self.seg_base_ns.store(base, Ordering::Relaxed);
            })
            .is_some();
        self.seg_ok.store(ok, Ordering::Relaxed);
    }

    /// A buffer with this PTS (`None`: none) and duration entered the pad.
    pub fn add_buffer(&self, pts_ns: Option<u64>, duration_ns: u64) {
        let start = self.seg_start_ns.load(Ordering::Relaxed);
        let end = match pts_ns {
            Some(pts) if self.seg_ok.load(Ordering::Relaxed) && pts >= start => {
                pts - start + self.seg_base_ns.load(Ordering::Relaxed) + duration_ns
            }
            _ => 0,
        };
        let n = self.entered.load(Ordering::Relaxed);
        self.ring[n as usize % PAD_RING].store(end, Ordering::Relaxed);
        self.entered.store(n + 1, Ordering::Release);
    }

    /// Latest end of the buffers written that are still in the ring.
    fn end_running_time_ns(&self) -> Option<u64> {
        let entered = self.entered.load(Ordering::Acquire);
        let from = entered.saturating_sub(PAD_RING as u64);
        (from..entered)
            .map(|n| self.ring[n as usize % PAD_RING].load(Ordering::Relaxed))
            .max()
            .filter(|&end| end > 0)
    }
}

/// The [`PadMediaEnd`] of every sink pad of one fragment muxer. Locked only
/// when a pad is added and when the uploader reads it.
pub type MediaEnd = Arc<Mutex<Vec<Arc<PadMediaEnd>>>>;

/// Latest end running time over all pads, `None` when no pad saw a buffer.
pub fn media_end_running_time_ns(end: &MediaEnd) -> Option<u64> {
    let pads = end.lock().unwrap_or_else(|e| e.into_inner());
    pads.iter().filter_map(|p| p.end_running_time_ns()).max()
}

/// Timerange end of the last fragment of a run, which no next fragment closes:
/// where its media ends, or `start + nominal_ns` when that is unknown (no buffer
/// seen, or an untracked segment).
fn tail_end_ns(
    tail: &TailFragment,
    media_end_running_time_ns: Option<u64>,
    nominal_ns: u64,
) -> u64 {
    match media_end_running_time_ns {
        Some(end) if end > tail.start_running_time_ns => tail
            .start_ns
            .saturating_add(end - tail.start_running_time_ns),
        _ => tail.start_ns.saturating_add(nominal_ns.max(1)),
    }
}

/// The shortest hole between where a fragment's media ends and where the
/// next fragment starts that ends the fragment at its media: a stall of the
/// input, not a frame or two missing at the split (or a buffer the media-end
/// tracking missed).
pub const STALL_NS: u64 = 200_000_000;

/// Timerange end of a fragment that the next fragment closes, given the end
/// `planned_end_ns` (TAI) the timeline gives it. If the input stalled before
/// the split, so that the next fragment's first buffer (running time
/// `next_running_time_ns`) comes more than [`STALL_NS`] (or `contiguous_ns`)
/// after where this fragment's media ends, it ends at its media: the stall
/// stays a hole in TAMS rather than a segment that claims seconds of media it
/// does not hold (seen live: a 6.248 s timerange over 0.9 s of video).
pub fn closed_end_ns(
    fragment: &TailFragment,
    planned_end_ns: u64,
    media_end_running_time_ns: Option<u64>,
    next_running_time_ns: u64,
    contiguous_ns: u64,
) -> u64 {
    match media_end_running_time_ns {
        Some(end)
            if end > fragment.start_running_time_ns
                && next_running_time_ns > end.saturating_add(contiguous_ns.max(STALL_NS)) =>
        {
            let media = fragment
                .start_ns
                .saturating_add(end - fragment.start_running_time_ns);
            planned_end_ns.min(media)
        }
        _ => planned_end_ns,
    }
}

/// Shared slot holding the current [`TailFragment`], written by the location signal
/// and read by the uploader on shutdown.
pub type TailSlot = Arc<Mutex<Option<TailFragment>>>;

pub fn new_tail_slot() -> TailSlot {
    Arc::new(Mutex::new(None))
}

/// Bounded channel capacity. When it is full, the producer parks the segment on
/// disk (see [`park_on_disk`]) instead of blocking the pipeline; the drainer
/// uploads it later.
pub const CHANNEL_CAPACITY: usize = 256;

/// Upload/registration attempts for a fresh segment before it is parked on disk
/// for the drainer. Few and short (1 s, 2 s backoff): a segment that waits
/// longer holds back every segment behind it.
const LIVE_ATTEMPTS: u32 = 3;

/// Attempts for a parked segment per turn. The drainer comes back to it.
pub(crate) const RECOVERY_ATTEMPTS: u32 = 1;

/// Upper bound on a single backoff step. The exponential 1,2,4,8,16,32s schedule is
/// clamped here so one attempt never stalls for minutes.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// While the gateway is failing, how often the uploader tries a fresh segment
/// to see whether it is back (the others are parked at once). Also the unit of
/// [`parked_backoff`].
pub(crate) const RECOVERY_SWEEP_INTERVAL: Duration = Duration::from_secs(10);

/// Suffix for the per-segment sidecar that persists a parked segment's timerange.
const SIDECAR_SUFFIX: &str = ".meta";

/// Suffix of the temporary file a sidecar is written to before it is renamed
/// into place.
const SIDECAR_TMP_SUFFIX: &str = ".tmp";

/// Longest wait before a parked segment that keeps failing is tried again.
pub(crate) const PARKED_MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Failed tries after which a parked segment is reported as stuck (once).
pub(crate) const PARKED_STUCK_FAILURES: u32 = 5;

/// How often refused credentials are reported while they stay refused.
const AUTH_REPORT_INTERVAL: Duration = Duration::from_secs(300);

/// Prefix of every segment file name.
const SEGMENT_PREFIX: &str = "seg_";

/// Create the fragment channel for one flow.
/// The drainer watches its queue (see [`crate::tams::drain::LiveBusy`]).
pub fn channel() -> (mpsc::Sender<FragmentReady>, mpsc::Receiver<FragmentReady>) {
    channel_with_capacity(CHANNEL_CAPACITY)
}

/// [`channel`] holding `capacity` fragments (offline mode, see
/// [`crate::tams::offline`]).
pub fn channel_with_capacity(
    capacity: usize,
) -> (mpsc::Sender<FragmentReady>, mpsc::Receiver<FragmentReady>) {
    let (tx, rx) = mpsc::channel(capacity);
    crate::tams::drain::live().watch(&tx);
    (tx, rx)
}

/// The gateway and TAMS flow a parked segment is meant for, stored in its
/// sidecar. The drainer only uploads segments parked for their manifest's target,
/// so changing a block's gateway or flow id never sends old segments to the
/// new one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParkTarget {
    /// Gateway URL without credentials, query or fragment.
    pub gateway: String,
    /// TAMS flow id.
    pub flow_id: String,
}

impl ParkTarget {
    pub fn new(gateway_url: &str, flow_id: &str) -> Self {
        Self {
            gateway: crate::client_auth::redact_url(gateway_url)
                .trim_end_matches('/')
                .to_string(),
            flow_id: flow_id.to_string(),
        }
    }
}

/// Cap on what one flow directory keeps parked. Past it, the oldest parked
/// segments are deleted.
///
/// The flow directories live under `STROM_TAMS_PARK_DIR` (default
/// `<data_dir>/tams-park`), one per TAMS flow; see `crate::tams::park`, which
/// also caps all parked segments of the server together. That cap deletes the
/// oldest of the whole server, so every flow keeps the same window back in
/// time; a per-flow cap would only shorten it, so there is none by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParkedLimits {
    pub max_bytes: u64,
    pub max_segments: usize,
}

impl ParkedLimits {
    /// `STROM_TAMS_PARKED_MAX_MB` and `STROM_TAMS_PARKED_MAX_SEGMENTS`; one
    /// that is not set does not cap.
    pub fn from_env() -> Self {
        fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
            std::env::var(name).ok()?.trim().parse().ok()
        }
        Self::new(
            env("STROM_TAMS_PARKED_MAX_MB"),
            env("STROM_TAMS_PARKED_MAX_SEGMENTS"),
        )
    }

    /// A cap of `max_mb` MiB and `max_segments` segments; `None` does not cap.
    pub fn new(max_mb: Option<u64>, max_segments: Option<usize>) -> Self {
        Self {
            max_bytes: max_mb.map_or(u64::MAX, |mb| mb.saturating_mul(1024 * 1024)),
            max_segments: max_segments.unwrap_or(usize::MAX),
        }
    }
}

// --- Runs ----------------------------------------------------------------------

/// Run ids whose uploader is still running in this process. Their segment files
/// are never cleared as orphans: the files may still be written or uploaded.
static LIVE_RUNS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// One run of a TAMS Output (one pipeline start). Every segment file of the run
/// carries its id (see [`segment_file_name`]), so a restarted flow never writes
/// over files that an earlier run parked, and the drainer never pairs one
/// run's bytes with another run's timerange. Live while the guard exists; the
/// uploader holds it until it has stopped.
pub struct RunGuard {
    id: String,
}

impl RunGuard {
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        LIVE_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

/// Start a new run with an id unique across runs and process restarts (wall
/// clock nanoseconds plus a counter).
pub fn new_run() -> RunGuard {
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let id = format!("{:x}{:x}", nanos, n);
    LIVE_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone());
    RunGuard { id }
}

/// Segment file name: `seg_<run>_<fragment>.<ext>`.
pub fn segment_file_name(run: &str, fragment_id: u32, ext: &str) -> String {
    format!("{}{}_{:05}.{}", SEGMENT_PREFIX, run, fragment_id, ext)
}

/// The run id in a segment file name, `None` for a name without one (written
/// before files carried it).
fn run_of(name: &str) -> Option<&str> {
    let (run, _) = name.strip_prefix(SEGMENT_PREFIX)?.split_once('_')?;
    Some(run)
}

/// Remove orphan segment files from `temp_dir`: `seg_*` files with no `.meta`
/// sidecar whose run is not live. Their timerange is lost, so they cannot be
/// registered (a fragment mid-write when the process was killed, or one already
/// uploaded but not yet deleted). Parked segments (with a sidecar) are kept for
/// the drainer, also across a restart, and so are the files of a run
/// whose uploader still runs (a previous run of a restarted flow flushing its
/// last segment). Returns how many files were removed.
pub fn clear_orphans(temp_dir: &Path) -> u32 {
    let Ok(entries) = std::fs::read_dir(temp_dir) else {
        return 0;
    };
    let live = LIVE_RUNS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !name.starts_with(SEGMENT_PREFIX) || name.ends_with(SIDECAR_SUFFIX) {
            continue;
        }
        if run_of(name).is_some_and(|run| live.contains(run)) || sidecar_path(&path).exists() {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Parked segments the drainer is uploading, or a cap is deleting, right now. A
/// claim keeps a segment from being uploaded twice, and from being deleted for
/// space while it is uploaded.
static CLAIMED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// A claim on a parked segment, released on drop.
pub(crate) struct Claim(PathBuf);

impl Claim {
    pub(crate) fn take(path: &Path) -> Option<Self> {
        let mut claimed = CLAIMED.lock().unwrap_or_else(|e| e.into_inner());
        claimed
            .insert(path.to_path_buf())
            .then(|| Claim(path.to_path_buf()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        CLAIMED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// Storage objects allocated for segments whose upload or registration
/// failed, by segment path, reused when the segment is tried again. Global, so
/// the drainer reuses the object the live uploader allocated before parking.
static ALLOCATIONS: LazyLock<Mutex<HashMap<PathBuf, Allocation>>> = LazyLock::new(Default::default);

fn allocations() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Allocation>> {
    ALLOCATIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Forget the object allocated for `segment` (uploaded, or deleted), and what
/// is known of its registration.
pub(crate) fn forget_allocation(segment: &Path) {
    allocations().remove(segment);
    known_history().remove(segment);
}

/// Parked segments whose registration history this process knows in full: it
/// parked them itself, or asked the store and heard it does not have them.
/// Every try of such a segment that could have registered it kept its object
/// in [`ALLOCATIONS`], and the next try registers that same object again,
/// which the store takes as the same segment (TAMS gateway: one document per
/// flow, start and object; same `X-Idempotency-Key`). So the next try need not
/// first ask the store whether it has the segment: that listing is a round
/// trip per segment, and a slow one on a store with a long flow. A segment
/// parked before a restart is not in it and is asked about once.
static KNOWN_HISTORY: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

fn known_history() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    KNOWN_HISTORY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a try of the parked `segment` must first ask the store whether it
/// has it already (see [`KNOWN_HISTORY`]).
pub(crate) fn maybe_registered(segment: &Path) -> bool {
    !known_history().contains(segment)
}

pub(crate) fn mark_history_known(segment: &Path) {
    known_history().insert(segment.to_path_buf());
}

// --- Uploader task ---------------------------------------------------------------

/// Spawn the uploader task for one TAMS flow.
///
/// `content_type` is the MIME of the segment files (`video/mp4` or `video/mp2t`).
/// `temp_dir` is the per-flow directory of segment files, where the uploader
/// keeps the park manifest for the drainer. The TAMS flow is created lazily on the first segment, so an idle block
/// never touches the gateway. `detected_codec` is filled in by the caps probe once
/// the encoded format is known (codec, e.g. `video/h264`, and video essence parameters); by the time the first segment
/// completes, caps have always arrived, so the stored codec reflects the real
/// essence. `flow_spec.codec` is only a fallback. `tail` is flushed on shutdown
/// with a timerange that ends where its media ends (`media_end`), or one
/// `tail_segment_ns` after its start when that is unknown. `run` stays live
/// until the task ends. `retention_s` (0: none) goes into the park manifest, so
/// the drainer does not upload parked segments older than the window. `write`
/// is set in offline mode: a segment that cannot be uploaded then ends the write
/// instead of being parked (see [`crate::tams::write_report`]).
#[allow(clippy::too_many_arguments)]
pub fn spawn_uploader(
    client: TamsClient,
    mut flow_spec: FlowSpec,
    detected_codec: SharedDetected,
    content_type: String,
    temp_dir: PathBuf,
    strom_flow_id: FlowId,
    block_id: String,
    events: EventBroadcaster,
    mut rx: mpsc::Receiver<FragmentReady>,
    tail: TailSlot,
    media_end: MediaEnd,
    tail_segment_ns: u64,
    run: RunGuard,
    retention_s: u64,
    write: Option<Arc<ChainWrite>>,
) {
    // Counted from now, so a teardown that has stopped the pipeline waits for
    // the queue and the final segment before it frees the TAMS flow ids.
    let writer = crate::tams::flow_claims::Writer::new(strom_flow_id);
    tokio::spawn(async move {
        let _run = run;
        let _writer = writer;
        let tams_flow_id = flow_spec.flow_id.clone();
        let mut registered: Option<DetectedEssence> = None;
        let mut segments_registered: u64 = 0;

        info!(
            "TAMS {}: uploader started for flow {} ({})",
            block_id, tams_flow_id, flow_spec.format
        );

        // Credentials the drainer may use for this flow's parked segments,
        // held in memory only.
        crate::tams::drain::remember_client(&tams_flow_id, &client);
        let mut ctx = UploadCtx {
            client: &client,
            registered: &mut registered,
            flow_spec: &mut flow_spec,
            detected_codec: &detected_codec,
            content_type: &content_type,
            events: &events,
            strom_flow_id,
            block_id: &block_id,
            segments_registered: &mut segments_registered,
            failing: false,
            next_probe: None,
            auth_reported_at: None,
            auth_refused: false,
            manifest: Some(ManifestState {
                dir: temp_dir.clone(),
                retention_s,
                written: None,
            }),
            write: write.as_deref(),
        };
        // Written now, so the drainer can upload what the streaming side parks
        // (a full channel) even after this flow stops.
        write_manifest(&mut ctx).await;

        // Only new segments: the drainer uploads parked ones, and pauses while
        // segments wait in this uploader's queue.
        while let Some(frag) = rx.recv().await {
            write_fragment(&mut ctx, frag).await;
        }

        // Channel closed: the pipeline is tearing down. The segmenter has finalized
        // the last file by now, but it was never rotated into a FragmentReady, so
        // flush it as the final segment.
        if let Some(tf) = tail.lock().ok().and_then(|mut t| t.take()) {
            if tokio::fs::try_exists(&tf.path).await.unwrap_or(false) {
                debug!("TAMS {}: flushing final segment on shutdown", block_id);
                let end_ns =
                    tail_end_ns(&tf, media_end_running_time_ns(&media_end), tail_segment_ns);
                let frag = FragmentReady {
                    path: tf.path,
                    start_ns: tf.start_ns,
                    end_ns,
                    ts_offset_ns: tf.ts_offset_ns,
                };
                write_fragment(&mut ctx, frag).await;
            }
        }
        if let Some(write) = &write {
            write.uploads_done(&events, strom_flow_id, segments_registered);
        }

        info!(
            "TAMS {}: uploader stopped for flow {}",
            block_id, tams_flow_id
        );
    });
}

/// [`process_fragment`] for the uploader's own segments. A failed offline
/// write takes no more of them: they are deleted.
async fn write_fragment(ctx: &mut UploadCtx<'_>, frag: FragmentReady) {
    let Some(write) = ctx.write else {
        process_fragment(ctx, frag).await;
        return;
    };
    if write.report.failed() {
        discard_segment(&frag.path).await;
        return;
    }
    let (start_ns, end_ns) = (frag.start_ns, frag.end_ns);
    if process_fragment(ctx, frag).await == Outcome::Registered {
        write.report.registered(start_ns, end_ns);
    }
}

/// Shared mutable state for one uploader task, threaded through the fragment and
/// recovery paths (avoids a dozen-argument function each).
pub(crate) struct UploadCtx<'a> {
    pub(crate) client: &'a TamsClient,
    /// What the flow was last registered with (`None`: not yet, or it has to be
    /// created again).
    pub(crate) registered: &'a mut Option<DetectedEssence>,
    pub(crate) flow_spec: &'a mut FlowSpec,
    pub(crate) detected_codec: &'a SharedDetected,
    pub(crate) content_type: &'a str,
    pub(crate) events: &'a EventBroadcaster,
    pub(crate) strom_flow_id: FlowId,
    pub(crate) block_id: &'a str,
    pub(crate) segments_registered: &'a mut u64,
    /// The gateway or storage failed the last segment (network, 5xx, auth).
    /// New segments are parked at once, without the inline backoff, so an
    /// outage costs no time per segment and the channel never fills.
    pub(crate) failing: bool,
    /// While failing: when a fresh segment is next tried instead of parked.
    pub(crate) next_probe: Option<Instant>,
    /// When refused credentials were last reported (error log and event);
    /// `None` once a segment goes through again.
    pub(crate) auth_reported_at: Option<Instant>,
    /// The last segment parked was parked because the gateway refused the
    /// credentials (401/403), not for a transient failure. The drainer backs
    /// off that flow alone, not the gateway: credentials are per flow.
    pub(crate) auth_refused: bool,
    /// The live uploader keeps its directory's park manifest up to date; the
    /// drainer (`None`) does not write it.
    pub(crate) manifest: Option<ManifestState>,
    /// The offline write this uploader is part of; `None` in live mode and in
    /// the drainer.
    pub(crate) write: Option<&'a ChainWrite>,
}

/// The park manifest a live uploader writes, and what it last wrote.
pub(crate) struct ManifestState {
    dir: PathBuf,
    /// The writer's retention window (s, 0: none), for the drainer.
    retention_s: u64,
    written: Option<String>,
}

impl UploadCtx<'_> {
    /// End the offline write as failed. `false` in live mode, where a failed
    /// segment is kept instead.
    fn fail_write(&self, reason: &str) -> bool {
        let Some(write) = self.write else {
            return false;
        };
        write.report.fail(self.events, self.strom_flow_id, reason);
        true
    }

    fn set_failing(&mut self, failing: bool) {
        // An offline write parks nothing, so it has no outage to ride out.
        if failing == self.failing || self.write.is_some() {
            return;
        }
        self.failing = failing;
        if failing {
            self.next_probe = Some(Instant::now() + RECOVERY_SWEEP_INTERVAL);
            warn!(
                "TAMS {}: gateway failing; parking segments on disk until it recovers \
                 (checked every {} s)",
                self.block_id,
                RECOVERY_SWEEP_INTERVAL.as_secs()
            );
        } else {
            self.auth_reported_at = None;
            self.next_probe = None;
            info!(
                "TAMS {}: gateway back; parked segments are uploaded in the background",
                self.block_id
            );
        }
    }

    /// Whether refused credentials should be reported now: the first time,
    /// then every [`AUTH_REPORT_INTERVAL`] while they stay refused.
    fn should_report_auth(&mut self) -> bool {
        let now = Instant::now();
        if self
            .auth_reported_at
            .is_some_and(|at| now.duration_since(at) < AUTH_REPORT_INTERVAL)
        {
            return false;
        }
        self.auth_reported_at = Some(now);
        true
    }
}

/// A storage object allocated for one segment, kept across tries so a retry
/// does not allocate (and leave unused) a new one.
#[derive(Debug, Clone)]
pub(crate) struct Allocation {
    object: crate::tams::client::AllocatedObject,
    /// The segment's bytes are in the object already; only the registration
    /// is left.
    uploaded: bool,
    /// Idempotency round of the registration: moved on after the store
    /// answered a try with a failure, so the next try is not answered from
    /// the store's cache of the first (see `segment_idempotency_key`).
    key_round: u32,
}

/// Failed tries of one parked segment.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Retry {
    pub(crate) failures: u32,
    pub(crate) next: Instant,
}

/// Wait before a parked segment that failed `failures` times is tried again:
/// two sweep intervals, doubling per failure, up to [`PARKED_MAX_BACKOFF`].
pub(crate) fn parked_backoff(failures: u32) -> Duration {
    let sweeps = 1u32 << failures.clamp(1, 8);
    (RECOVERY_SWEEP_INTERVAL * sweeps).min(PARKED_MAX_BACKOFF)
}

/// Delete the oldest parked segments until what is parked fits `limits`, with
/// an error event for `strom_flow_id`/`block_id`. A segment an uploader is busy
/// with is left alone.
pub(crate) async fn enforce_parked_limits(
    events: &EventBroadcaster,
    strom_flow_id: FlowId,
    block_id: &str,
    limits: &ParkedLimits,
    parked: &mut VecDeque<Parked>,
) {
    let mut count = parked.len();
    let mut bytes: u64 = parked.iter().map(|p| p.bytes).sum();
    if count <= limits.max_segments && bytes <= limits.max_bytes {
        return;
    }
    let (mut dropped, mut dropped_bytes) = (0usize, 0u64);
    let mut kept = VecDeque::with_capacity(parked.len());
    while let Some(p) = parked.pop_front() {
        let over = count > limits.max_segments || bytes > limits.max_bytes;
        if over {
            if let Some(_claim) = Claim::take(&p.path) {
                discard_segment(&p.path).await;
                count -= 1;
                bytes = bytes.saturating_sub(p.bytes);
                dropped += 1;
                dropped_bytes += p.bytes;
                continue;
            }
        }
        kept.push_back(p);
    }
    *parked = kept;
    if dropped > 0 {
        let msg = format!(
            "parked segments over the cap ({} segments, {} MiB): deleted the {} oldest \
             ({} MiB); they are lost from the store",
            limits.max_segments,
            limits.max_bytes / (1024 * 1024),
            dropped,
            dropped_bytes / (1024 * 1024)
        );
        warn!("TAMS {}: {}", block_id, msg);
        emit_error(events, strom_flow_id, block_id, msg);
    }
}

/// Ensure the flow exists on the gateway, preferring the codec detected from caps
/// over the fallback. The flow is registered again whenever the detected codec or
/// essence parameters change (caps that arrive late or renegotiate, a frame rate
/// estimated from timestamps), so it never stays registered with what was known
/// at the first segment, and when it was found gone (see [`Failure::FlowGone`]).
/// It is also registered again while a member flow it collects is missing
/// (one whose registration failed), so the member is tried again at the next
/// segment rather than only when the essence changes. Returns whether the flow
/// is present.
async fn ensure_flow(ctx: &mut UploadCtx<'_>, mut attempts: u32) -> bool {
    let detected = ctx
        .detected_codec
        .lock()
        .map(|d| d.clone())
        .unwrap_or_default();
    if ctx.registered.as_ref() == Some(&detected) {
        if members_complete(ctx.flow_spec, &detected) {
            return true;
        }
        // Only a member is missing, and the flow is there: one try per
        // segment, so a member that keeps failing does not hold up the
        // segments with backoff.
        attempts = 1;
    }
    let exists = ctx.registered.is_some();
    if let Some(codec) = &detected.codec {
        ctx.flow_spec.codec = Some(codec.clone());
    }
    for (k, v) in &detected.essence_parameters {
        ctx.flow_spec
            .essence_parameters
            .insert(k.clone(), v.clone());
    }
    if !ctx.flow_spec.collected.is_empty() {
        ctx.flow_spec.flow_collection = register_collected(ctx, &detected, attempts).await;
    }
    match retry(attempts, || ctx.client.ensure_flow(ctx.flow_spec)).await {
        Ok(()) => {
            info!(
                "TAMS {}: flow {} {} (codec {:?}, essence_parameters {})",
                ctx.block_id,
                ctx.flow_spec.flow_id,
                if exists { "updated" } else { "created" },
                ctx.flow_spec.codec,
                serde_json::Value::Object(ctx.flow_spec.essence_parameters.clone())
            );
            let params = &ctx.flow_spec.essence_parameters;
            if params.contains_key("frame_width") && !params.contains_key("frame_rate") {
                warn!(
                    "TAMS {}: flow {} has no frame_rate yet",
                    ctx.block_id, ctx.flow_spec.flow_id
                );
            }
            *ctx.registered = Some(detected);
            true
        }
        Err(e) if exists => {
            // The flow is there; the update is tried again at the next segment.
            warn!(
                "TAMS {}: flow {} not updated yet: {:#}",
                ctx.block_id, ctx.flow_spec.flow_id, e
            );
            true
        }
        Err(e) => {
            warn!(
                "TAMS {}: flow {} not created yet: {:#}",
                ctx.block_id, ctx.flow_spec.flow_id, e
            );
            false
        }
    }
}

/// Whether every member flow whose track's essence is known is in the flow's
/// collection, i.e. none failed to register (see [`register_collected`]).
fn members_complete(spec: &FlowSpec, detected: &DetectedEssence) -> bool {
    let known = spec
        .collected
        .iter()
        .filter(|m| detected.tracks.contains_key(&m.track))
        .count();
    spec.flow_collection.len() >= known
}

/// Register the member flows a muxed flow collects (one per track whose
/// essence is known), before the flow itself, since a collection lists flows
/// that are already registered. Returns the collection items of the members
/// that were registered: those not yet known are left out until their essence
/// is, and those that failed until a later segment registers them (see
/// [`members_complete`]).
async fn register_collected(
    ctx: &UploadCtx<'_>,
    detected: &DetectedEssence,
    attempts: u32,
) -> Vec<CollectionItem> {
    let mut items = Vec::new();
    for member in &ctx.flow_spec.collected {
        let Some(track) = detected.tracks.get(&member.track) else {
            continue;
        };
        let mut spec = member.spec.clone();
        spec.codec = Some(track.codec.clone());
        if member.inherit_parameters {
            spec.essence_parameters = detected.essence_parameters.clone();
        }
        for (k, v) in &track.essence_parameters {
            spec.essence_parameters.insert(k.clone(), v.clone());
        }
        let mut mapping = member.container_mapping.clone();
        // All channels of the track belong to the member.
        if let Some(n) = track
            .essence_parameters
            .get("channels")
            .and_then(|c| c.as_u64())
            .filter(|n| *n > 0)
        {
            mapping.insert(
                "audio_track".into(),
                serde_json::json!({ "channel_range": format!("0_{}", n - 1) }),
            );
        }
        match retry(attempts, || ctx.client.ensure_flow(&spec)).await {
            Ok(()) => {
                info!(
                    "TAMS {}: member flow {} ({}) registered: codec {}, essence_parameters {}",
                    ctx.block_id,
                    spec.flow_id,
                    member.role,
                    track.codec,
                    serde_json::Value::Object(spec.essence_parameters.clone())
                );
                items.push(CollectionItem {
                    id: spec.flow_id.clone(),
                    role: member.role.clone(),
                    container_mapping: mapping,
                });
            }
            Err(e) => warn!(
                "TAMS {}: member flow {} ({}) not registered yet: {:#}",
                ctx.block_id, spec.flow_id, member.role, e
            ),
        }
    }
    items
}

/// What became of one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Registered,
    /// Kept on disk with a sidecar for the drainer.
    Parked,
    /// Rejected for good, or could not be parked; deleted.
    Dropped,
    /// Its file is gone; left to the caller.
    Unreadable,
    /// Its file could not be read for another reason (`EIO`, `EMFILE`, ...),
    /// which may pass; kept, left to the caller.
    ReadFailed,
}

/// Why an upload failed, and so what to do with the segment.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The gateway does not know the flow (404): it was deleted behind our
    /// back. Create it again and retry.
    FlowGone,
    /// 401/403: the credentials are wrong or expired. Someone has to fix them;
    /// the segment is parked until then, not thrown away.
    Auth,
    /// Storage refused the presigned PUT (401/403/404): the signature expired,
    /// e.g. an allocation kept for a parked segment across a long outage. A
    /// new allocation fixes it; the gateway's credentials are fine.
    StorageRefused,
    /// Any other 4xx: the request itself is wrong and will fail the same way.
    Rejected,
    /// Network error, timeout, 5xx, 408, 429, and a registration still in
    /// flight under its idempotency key (409, see `RegistrationInFlight`).
    Transient,
}

fn classify(e: &anyhow::Error) -> Failure {
    let Some(h) = e.downcast_ref::<crate::tams::client::HttpStatusError>() else {
        return Failure::Transient;
    };
    // The presigned PUT goes to storage, not the gateway: a 404 there is no
    // missing flow, and a 401/403 there is an expired signature, which a new
    // allocation fixes. Neither says anything about the gateway's credentials.
    let gateway = !h.context.starts_with("presigned");
    match h.status.as_u16() {
        401 | 403 | 404 if !gateway => Failure::StorageRefused,
        404 => Failure::FlowGone,
        401 | 403 => Failure::Auth,
        _ if !h.is_retryable() => Failure::Rejected,
        _ => Failure::Transient,
    }
}

/// Upload and register one segment, making `attempts` tries with backoff. On a
/// transient or auth failure the segment is parked on disk for the drainer;
/// on a definitive rejection it is dropped with an error. With
/// `maybe_registered` (a parked segment, whose earlier try may have succeeded
/// without us hearing it), the gateway is asked first whether it already has
/// the segment; every retry asks too.
pub(crate) async fn upload_segment(
    ctx: &mut UploadCtx<'_>,
    frag: &FragmentReady,
    attempts: u32,
    mut maybe_registered: bool,
) -> Outcome {
    let bytes = match tokio::fs::read(&frag.path).await {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("reading segment {}: {}", frag.path.display(), e);
            error!("TAMS {}: {}", ctx.block_id, msg);
            emit_error(ctx.events, ctx.strom_flow_id, ctx.block_id, msg);
            if ctx.fail_write(&format!("a segment file could not be read: {}", e)) {
                discard_segment(&frag.path).await;
                return Outcome::Dropped;
            }
            return if e.kind() == std::io::ErrorKind::NotFound {
                Outcome::Unreadable
            } else {
                Outcome::ReadFailed
            };
        }
    };
    debug!(
        "TAMS {}: uploading segment {} ({} bytes) to flow {}",
        ctx.block_id,
        frag.path.display(),
        bytes.len(),
        ctx.flow_spec.flow_id
    );

    let mut recreated = false;
    let mut reallocated = false;
    // The object an earlier try of this segment allocated, if any.
    let slot = Mutex::new(allocations().remove(&frag.path));
    loop {
        if !ensure_flow(ctx, attempts).await {
            ctx.set_failing(true);
            return park_kept(ctx, frag, slot, "flow not created").await;
        }
        let tams_flow_id = ctx.flow_spec.flow_id.clone();
        let client = ctx.client;
        let content_type = ctx.content_type;
        let mut check = maybe_registered;
        let result = retry(attempts, || {
            let c = check;
            check = true;
            upload_one(client, &tams_flow_id, content_type, frag, &bytes, c, &slot)
        })
        .await;
        let e = match result {
            Ok((object_id, timerange)) => {
                on_registered(ctx, &frag.path, object_id, timerange).await;
                ctx.set_failing(false);
                return Outcome::Registered;
            }
            Err(e) => e,
        };
        match classify(&e) {
            Failure::FlowGone if !recreated => {
                warn!(
                    "TAMS {}: flow {} is gone from the gateway ({:#}); creating it again",
                    ctx.block_id, tams_flow_id, e
                );
                *ctx.registered = None;
                recreated = true;
                // A new flow has none of our segments, nor their objects.
                maybe_registered = false;
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                // The objects of this flow's other segments (one directory per
                // TAMS flow) are gone with it.
                if let Some(dir) = frag.path.parent() {
                    allocations().retain(|p, _| p.parent() != Some(dir));
                }
            }
            Failure::StorageRefused if !reallocated => {
                // `upload_one` dropped the allocation: try once more at once
                // with a new one.
                debug!(
                    "TAMS {}: storage refused the upload ({:#}); allocating again",
                    ctx.block_id, e
                );
                reallocated = true;
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            Failure::Auth => {
                let msg = if ctx.write.is_some() {
                    format!("gateway refused the credentials: {:#}", e)
                } else {
                    format!(
                        "gateway refused the credentials, segment parked until they are fixed: {:#}",
                        e
                    )
                };
                // Reported once, then every few minutes: the drainer tries again
                // every few seconds while they stay refused.
                if ctx.should_report_auth() {
                    error!("TAMS {}: {}", ctx.block_id, msg);
                    emit_error(ctx.events, ctx.strom_flow_id, ctx.block_id, msg);
                } else {
                    debug!("TAMS {}: {}", ctx.block_id, msg);
                }
                ctx.set_failing(true);
                ctx.auth_refused = true;
                return park_kept(ctx, frag, slot, "credentials refused").await;
            }
            Failure::Rejected => {
                // A register whose answer was lost but that went through comes
                // back as a rejection (overlap): it is not lost.
                if let Ok(Some(object_id)) = registered_object(client, &tams_flow_id, frag).await {
                    let timerange =
                        crate::tams::client::format_timerange(frag.start_ns, frag.end_ns);
                    on_registered(ctx, &frag.path, object_id, timerange).await;
                    return Outcome::Registered;
                }
                // Identical bytes will be rejected the same way forever — give up.
                let msg = format!(
                    "segment rejected ({} bytes), discarding: {:#}",
                    bytes.len(),
                    e
                );
                error!("TAMS {}: {}", ctx.block_id, msg);
                emit_error(ctx.events, ctx.strom_flow_id, ctx.block_id, msg);
                ctx.fail_write(&format!("the gateway rejected a segment: {:#}", e));
                discard_segment(&frag.path).await;
                return Outcome::Dropped;
            }
            Failure::FlowGone | Failure::StorageRefused | Failure::Transient => {
                if !ctx.failing {
                    emit_error(
                        ctx.events,
                        ctx.strom_flow_id,
                        ctx.block_id,
                        if ctx.write.is_some() {
                            format!("segment upload failed: {:#}", e)
                        } else {
                            format!("segment upload failed, parked for retry: {:#}", e)
                        },
                    );
                }
                ctx.set_failing(true);
                ctx.auth_refused = false;
                return park_kept(ctx, frag, slot, &format!("{:#}", e)).await;
            }
        }
    }
}

/// Park a segment that failed, keeping the object allocated for it (in
/// `slot`) for its next try. The object is handed over before the segment is
/// parked: once parked, the drainer may take the segment at once, and must
/// find the object, or it allocates (and uploads to) a second one. When the
/// segment cannot be parked, `park_segment` discards it and forgets the
/// object.
async fn park_kept(
    ctx: &mut UploadCtx<'_>,
    frag: &FragmentReady,
    slot: Mutex<Option<Allocation>>,
    reason: &str,
) -> Outcome {
    if ctx.fail_write(&format!("a segment could not be uploaded: {}", reason)) {
        discard_segment(&frag.path).await;
        return Outcome::Dropped;
    }
    if let Some(a) = slot.into_inner().unwrap_or_else(|e| e.into_inner()) {
        allocations().insert(frag.path.clone(), a);
    }
    park_segment(ctx, frag, reason).await
}

/// Upload and register several parked segments of one TAMS flow (in time
/// order) together, for the drainer: one listing asks which ones the store has
/// already, one request allocates the objects, the bytes go up in parallel, and
/// one request registers them all, in time order. A segment the batch could not
/// finish (unreadable, a failed PUT, refused by the store, or a request of the
/// batch failed) then goes the single-segment way ([`upload_segment`], with its
/// error handling), in time order; once one of those is parked (the gateway
/// fails), the rest are left parked without a try. One outcome per fragment,
/// in order.
pub(crate) async fn upload_batch(
    ctx: &mut UploadCtx<'_>,
    frags: &[FragmentReady],
    attempts: u32,
) -> Vec<Outcome> {
    let mut outcomes: Vec<Option<Outcome>> = vec![None; frags.len()];
    if frags.len() > 1 {
        batch_requests(ctx, frags, &mut outcomes).await;
    }
    let mut parked = false;
    for (frag, outcome) in frags.iter().zip(outcomes.iter_mut()) {
        if outcome.is_none() {
            *outcome = Some(if parked {
                Outcome::Parked
            } else {
                upload_segment(ctx, frag, attempts, maybe_registered(&frag.path)).await
            });
            parked = *outcome == Some(Outcome::Parked);
        }
    }
    outcomes
        .into_iter()
        .map(|o| o.unwrap_or(Outcome::Parked))
        .collect()
}

/// The batched requests of [`upload_batch`], one try each. Sets the outcome of
/// each segment it registers (or finds registered); leaves the others `None`,
/// with any object allocated for them kept for their next try.
async fn batch_requests(
    ctx: &mut UploadCtx<'_>,
    frags: &[FragmentReady],
    outcomes: &mut [Option<Outcome>],
) {
    use crate::tams::client::format_timerange;
    let started = Instant::now();
    let mut timing = Timing::default();
    let reads =
        futures::future::join_all(frags.iter().map(|f| tokio::fs::read(f.path.clone()))).await;
    // Unreadable ones are left to the single path, which reports them.
    let bytes: Vec<Option<Vec<u8>>> = reads.into_iter().map(Result::ok).collect();
    let mut todo: Vec<usize> = (0..frags.len()).filter(|&i| bytes[i].is_some()).collect();
    if todo.is_empty() || !ensure_flow(ctx, 1).await {
        return;
    }
    let client: &TamsClient = ctx.client;
    let flow_id = ctx.flow_spec.flow_id.clone();
    let timerange = |i: usize| format_timerange(frags[i].start_ns, frags[i].end_ns);

    // Which of them the store has already (an earlier try registered it, but
    // its answer was lost), for those whose history is not known. A listing
    // cut short leaves them all to the single path, which asks one by one.
    let unknown: Vec<usize> = todo
        .iter()
        .copied()
        .filter(|&i| maybe_registered(&frags[i].path))
        .collect();
    if !unknown.is_empty() {
        let t = Instant::now();
        let span = format_timerange(
            unknown
                .iter()
                .map(|&i| frags[i].start_ns)
                .min()
                .unwrap_or(0),
            unknown.iter().map(|&i| frags[i].end_ns).max().unwrap_or(0),
        );
        let query = crate::tams::client::SegmentQuery {
            timerange: Some(span),
            limit: Some(((unknown.len() * 2).max(100)) as u32),
            reverse_order: false,
            ..Default::default()
        };
        let listed = match client.list_segments_paged(&flow_id, &query, 4).await {
            Ok((listed, false)) => listed,
            Ok((_, true)) => return,
            Err(e) => {
                debug!(
                    "TAMS {}: batch check on flow {} failed, segment by segment instead: {:#}",
                    ctx.block_id, flow_id, e
                );
                return;
            }
        };
        timing.check = Some(t.elapsed());
        let have: HashMap<(i64, i64), String> = listed
            .into_iter()
            .filter_map(|s| {
                let t = strom_types::tams::parse_timerange(&s.timerange)?.half_open()?;
                Some((t, s.object_id))
            })
            .collect();
        let mut found = Vec::new();
        for &i in &unknown {
            match have.get(&(frags[i].start_ns as i64, frags[i].end_ns as i64)) {
                Some(object_id) => found.push((i, object_id.clone())),
                None => mark_history_known(&frags[i].path),
            }
        }
        todo.retain(|i| !found.iter().any(|(f, _)| f == i));
        for (i, object_id) in found {
            on_registered(ctx, &frags[i].path, object_id, timerange(i)).await;
            outcomes[i] = Some(Outcome::Registered);
        }
    }

    // Objects: those an earlier try allocated, the others in one request.
    let mut allocs: Vec<Option<Allocation>> = todo
        .iter()
        .map(|&i| allocations().remove(&frags[i].path))
        .collect();
    let need = allocs.iter().filter(|a| a.is_none()).count();
    if need > 0 {
        let t = Instant::now();
        match client
            .allocate_objects(&flow_id, ctx.content_type, need)
            .await
        {
            Ok(objects) => {
                timing.alloc = Some(t.elapsed());
                let mut objects = objects.into_iter();
                for a in allocs.iter_mut().filter(|a| a.is_none()) {
                    *a = objects.next().map(|object| Allocation {
                        object,
                        uploaded: false,
                        key_round: 0,
                    });
                }
            }
            Err(e) => debug!(
                "TAMS {}: batch allocation of {} objects on flow {} failed: {:#}",
                ctx.block_id, need, flow_id, e
            ),
        }
    }

    // The bytes, in parallel.
    let t = Instant::now();
    let puts = futures::future::join_all(todo.iter().zip(allocs.iter()).map(|(&i, a)| {
        let body = bytes[i].clone().unwrap_or_default();
        async move {
            match a {
                Some(a) if !a.uploaded => Some(
                    client
                        .upload_object(&a.object.put_url, &a.object.content_type, body)
                        .await,
                ),
                Some(_) => Some(Ok(())),
                None => None,
            }
        }
    }))
    .await;
    timing.put = Some(t.elapsed());
    let mut uploaded = Vec::new();
    for (k, put) in puts.into_iter().enumerate() {
        match put {
            Some(Ok(())) => {
                if let Some(a) = allocs[k].as_mut() {
                    a.uploaded = true;
                }
                uploaded.push(k);
            }
            Some(Err(e)) => {
                // As in `upload_one`: storage refusing the PUT (an expired
                // signature) needs a new object.
                if classify(&e) != Failure::Transient {
                    allocs[k] = None;
                }
                debug!(
                    "TAMS {}: batch PUT of {} failed: {:#}",
                    ctx.block_id,
                    frags[todo[k]].path.display(),
                    e
                );
            }
            None => {}
        }
    }

    // One registration for all, in time order.
    let mut registered = 0usize;
    let segments: Vec<(usize, String, String)> = uploaded
        .iter()
        .filter_map(|&k| {
            let a = allocs[k].as_ref()?;
            Some((k, a.object.object_id.clone(), timerange(todo[k])))
        })
        .collect();
    if !segments.is_empty() {
        // Each segment's idempotency round goes into the batch key: a segment
        // the store answered as failed moves to its next round, so a batch
        // that is tried again is not answered from the store's cache.
        let pairs: Vec<(String, String, u32, Option<String>)> = segments
            .iter()
            .map(|(k, o, t)| {
                let round = allocs[*k].as_ref().map_or(0, |a| a.key_round);
                let ts_offset = frags[todo[*k]]
                    .ts_offset_ns
                    .map(strom_types::tams::format_timestamp_signed);
                (o.clone(), t.clone(), round, ts_offset)
            })
            .collect();
        let next_round = |allocs: &mut Vec<Option<Allocation>>, k: usize| {
            if let Some(a) = allocs[k].as_mut() {
                a.key_round += 1;
            }
        };
        let t = Instant::now();
        match client.register_segments(&flow_id, &pairs).await {
            Ok(failed) => {
                timing.register = Some(t.elapsed());
                let failed: HashSet<String> = failed.into_iter().map(|(o, _)| o).collect();
                for (k, object_id, tr) in segments {
                    if failed.contains(&object_id) {
                        next_round(&mut allocs, k);
                        continue;
                    }
                    let i = todo[k];
                    allocs[k] = None;
                    on_registered(ctx, &frags[i].path, object_id, tr).await;
                    outcomes[i] = Some(Outcome::Registered);
                    registered += 1;
                }
            }
            Err(e) => {
                if crate::tams::client::needs_new_idempotency_key(&e) {
                    for (k, _, _) in &segments {
                        next_round(&mut allocs, *k);
                    }
                }
                debug!(
                    "TAMS {}: batch registration of {} segments on flow {} failed: {:#}",
                    ctx.block_id,
                    pairs.len(),
                    flow_id,
                    e
                )
            }
        }
    }
    if registered > 0 {
        ctx.set_failing(false);
    }
    // What is left keeps its object for the single path.
    for (k, a) in allocs.into_iter().enumerate() {
        if let Some(a) = a {
            allocations().insert(frags[todo[k]].path.clone(), a);
        }
    }
    debug!(
        "TAMS {}: batch of {} parked segments on flow {}: {} registered, {} found \
         registered already ({}, total {} ms)",
        ctx.block_id,
        frags.len(),
        flow_id,
        registered,
        outcomes.iter().filter(|o| o.is_some()).count() - registered,
        timing,
        started.elapsed().as_millis()
    );
}

/// Upload and register one freshly-rotated fragment, or park it at once while
/// the gateway is failing.
async fn process_fragment(ctx: &mut UploadCtx<'_>, frag: FragmentReady) -> Outcome {
    let attempts = if ctx.failing {
        // One fresh segment per interval checks whether the gateway is back,
        // with a single attempt; the others are parked at once.
        let now = Instant::now();
        if ctx.next_probe.is_some_and(|at| now < at) {
            return park_segment(ctx, &frag, "gateway failing").await;
        }
        ctx.next_probe = Some(now + RECOVERY_SWEEP_INTERVAL);
        1
    } else {
        LIVE_ATTEMPTS
    };
    // An unreadable fresh file is a local problem, unlikely to fix itself; it
    // is reported and left in place rather than deleting unverified data.
    upload_segment(ctx, &frag, attempts, false).await
}

/// A segment parked on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Parked {
    pub(crate) path: PathBuf,
    pub(crate) start_ns: u64,
    pub(crate) end_ns: u64,
    /// Size of the segment file.
    pub(crate) bytes: u64,
    /// Where it is meant to go; `None` for a sidecar written before sidecars
    /// carried it.
    pub(crate) target: Option<ParkTarget>,
    /// `None` for a sidecar written before the segment's timestamps followed
    /// the flow time: such a segment is registered without `ts_offset`.
    pub(crate) ts_offset_ns: Option<i64>,
}

/// Record a successful registration: emit the event, bump the counter, delete the
/// segment file and any sidecar.
async fn on_registered(
    ctx: &mut UploadCtx<'_>,
    segment: &Path,
    object_id: String,
    timerange: String,
) {
    ctx.events.broadcast(StromEvent::TamsSegmentRegistered {
        flow_id: ctx.strom_flow_id,
        block_id: ctx.block_id.to_string(),
        tams_flow_id: ctx.flow_spec.flow_id.clone(),
        object_id,
        timerange,
    });
    *ctx.segments_registered += 1;
    // Surface progress at info so a healthy uploader is visible without debug
    // logging: the first segment, then every 30th thereafter.
    if *ctx.segments_registered == 1 || ctx.segments_registered.is_multiple_of(30) {
        info!(
            "TAMS {}: {} segments registered on flow {}",
            ctx.block_id, *ctx.segments_registered, ctx.flow_spec.flow_id
        );
    }
    discard_segment(segment).await;
}

/// Park a segment on disk for the drainer: keep its bytes and write a `.meta`
/// sidecar with the timerange so it can be re-registered later (even after a restart).
/// When it cannot be parked (over the server's cap or short of free space even
/// after deleting older parked segments, or the sidecar cannot be written), the
/// segment cannot be recovered: it is deleted, to free the space, with an error.
async fn park_segment(ctx: &mut UploadCtx<'_>, frag: &FragmentReady, reason: &str) -> Outcome {
    let target = ParkTarget::new(ctx.client.base_url(), &ctx.flow_spec.flow_id);
    let frag_owned = FragmentReady {
        path: frag.path.clone(),
        start_ns: frag.start_ns,
        end_ns: frag.end_ns,
        ts_offset_ns: frag.ts_offset_ns,
    };
    // The live uploader's own segment; the drainer's was parked before.
    let own = ctx.manifest.is_some();
    let written = tokio::task::spawn_blocking(move || park_on_disk_as(&frag_owned, &target, own))
        .await
        .unwrap_or_else(|e| {
            Err(crate::tams::park::ParkError::Io(std::io::Error::other(
                e.to_string(),
            )))
        });
    if let Err(e) = written {
        let msg = format!(
            "could not park segment {} ({}), dropping it: {}",
            frag.path.display(),
            reason,
            e
        );
        error!("TAMS {}: {}", ctx.block_id, msg);
        emit_error(ctx.events, ctx.strom_flow_id, ctx.block_id, msg);
        discard_segment(&frag.path).await;
        return Outcome::Dropped;
    }
    debug!(
        "TAMS {}: parked segment {} for retry ({})",
        ctx.block_id,
        frag.path.display(),
        reason
    );
    // What the flow is registered with may have changed since the manifest
    // was written (caps detected after the start).
    write_manifest(ctx).await;
    crate::tams::drain::wake();
    Outcome::Parked
}

/// Write the park manifest of the uploader's directory, when it changed since
/// it was last written. Not for the drainer (`ctx.manifest` is `None`).
async fn write_manifest(ctx: &mut UploadCtx<'_>) {
    let Some(state) = ctx.manifest.as_ref() else {
        return;
    };
    let detected = ctx
        .detected_codec
        .lock()
        .map(|d| d.clone())
        .unwrap_or_default();
    let manifest = crate::tams::drain::Manifest::new(
        ctx.client,
        ctx.flow_spec,
        detected,
        ctx.content_type,
        ctx.strom_flow_id,
        ctx.block_id,
    )
    .with_retention(state.retention_s);
    let json = match serde_json::to_string_pretty(&manifest) {
        Ok(j) => j,
        Err(e) => {
            warn!("TAMS {}: park manifest not written: {}", ctx.block_id, e);
            return;
        }
    };
    if state.written.as_deref() == Some(json.as_str()) {
        return;
    }
    let dir = state.dir.clone();
    let contents = json.clone();
    let written = tokio::task::spawn_blocking(move || {
        crate::tams::drain::write_manifest_file(&dir, &contents)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
    match written {
        Ok(()) => {
            if let Some(state) = ctx.manifest.as_mut() {
                state.written = Some(json);
            }
        }
        Err(e) => warn!(
            "TAMS {}: park manifest not written in {}: {}",
            ctx.block_id,
            state.dir.display(),
            e
        ),
    }
}

/// Park a finished segment on disk from outside the uploader (the streaming
/// side, when the uploader's channel is full or closed): write its sidecar so
/// the drainer uploads it to `target`, whether or not the flow still runs.
/// Blocking: a small write and a sync to disk, and older parked segments may
/// be deleted to make room (see [`crate::tams::park::Parking::park`]); from a
/// streaming thread, call it through [`crate::tams::park::park_off_thread`].
/// On an error (over the server's cap or short of free space, or the disk is
/// full) the caller drops the segment.
pub fn park_on_disk(
    frag: &FragmentReady,
    target: &ParkTarget,
) -> Result<(), crate::tams::park::ParkError> {
    park_on_disk_as(frag, target, true)
}

/// [`park_on_disk`]; with `own`, the segment was made by this process and every
/// try of it is known (see [`KNOWN_HISTORY`]). The drainer parks again a
/// segment it failed with, and keeps what was known of it.
fn park_on_disk_as(
    frag: &FragmentReady,
    target: &ParkTarget,
    own: bool,
) -> Result<(), crate::tams::park::ParkError> {
    crate::tams::park::parking().park(
        &frag.path,
        frag.start_ns,
        &sidecar_contents(frag.start_ns, frag.end_ns, target, frag.ts_offset_ns),
    )?;
    if own {
        mark_history_known(&frag.path);
    }
    #[cfg(test)]
    tests::on_parked(&frag.path);
    Ok(())
}

/// Run an async operation up to `attempts` times, with jittered exponential backoff.
async fn retry<T, F, Fut>(attempts: u32, mut op: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let mut last_err = None;
    for attempt in 0..attempts {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                // A non-retryable HTTP status (e.g. 413 Payload Too Large, 401
                // Unauthorized) will fail identically on every attempt — give up
                // now rather than sleeping through the whole backoff schedule.
                // (A 401 from a stale OSC SAT has already been retried once with
                // a new SAT inside `TamsClient`; one that still fails is real.)
                if !is_retryable(&e) {
                    return Err(e);
                }
                if attempt + 1 < attempts {
                    tokio::time::sleep(backoff_with_jitter(attempt)).await;
                }
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("operation failed")))
}

/// Exponential backoff (1,2,4,8,16,32s) clamped to [`MAX_BACKOFF`], plus up to ~1s of
/// jitter so many uploaders don't retry in lockstep against an already-stressed
/// gateway (thundering herd).
fn backoff_with_jitter(attempt: u32) -> Duration {
    let base = Duration::from_secs(1u64 << attempt.min(5)).min(MAX_BACKOFF);
    base + Duration::from_millis(jitter_ms(1000))
}

/// Cheap, dependency-free jitter in `0..=max_ms`, seeded from the wall-clock subsec
/// nanos. Not cryptographic — only needs to de-correlate concurrent retriers.
fn jitter_ms(max_ms: u64) -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    u64::from(nanos) % (max_ms + 1)
}

/// Whether an error is worth retrying. A gateway/storage HTTP 4xx (except
/// 408/429) cannot succeed on retry; everything else (network errors, 5xx) can.
fn is_retryable(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::tams::client::HttpStatusError>()
        .map(|h| h.is_retryable())
        .unwrap_or(true)
}

/// The object of a segment the flow already has with exactly this timerange,
/// if any. A store that cannot answer the query (a 4xx other than 404) is taken
/// to have none.
async fn registered_object(
    client: &TamsClient,
    tams_flow_id: &str,
    frag: &FragmentReady,
) -> anyhow::Result<Option<String>> {
    let timerange = crate::tams::client::format_timerange(frag.start_ns, frag.end_ns);
    let query = crate::tams::client::SegmentQuery {
        timerange: Some(timerange),
        limit: Some(10),
        reverse_order: false,
        ..Default::default()
    };
    let listed = match client.list_segments(tams_flow_id, &query, 1).await {
        Ok(l) => l,
        Err(e) if classify(&e) == Failure::Rejected => return Ok(None),
        Err(e) => return Err(e),
    };
    let want = (frag.start_ns as i64, frag.end_ns as i64);
    Ok(listed
        .into_iter()
        .find(|s| {
            strom_types::tams::parse_timerange(&s.timerange).and_then(|t| t.half_open())
                == Some(want)
        })
        .map(|s| s.object_id))
}

/// Allocate, upload and register a single fragment (bytes already read by the
/// caller). Returns the registered `(object_id, timerange)` on success. With
/// `check_existing`, a segment the flow already has with this timerange (an
/// earlier try registered it, but its answer was lost) counts as success
/// instead of being registered a second time.
///
/// `slot` holds the object an earlier try allocated: it is used again rather
/// than allocating a new one, and its upload is skipped when the bytes are in
/// it already. Storage refusing the presigned PUT (an expired signature)
/// clears it, so the next try allocates afresh.
async fn upload_one(
    client: &TamsClient,
    tams_flow_id: &str,
    content_type: &str,
    frag: &FragmentReady,
    bytes: &[u8],
    check_existing: bool,
    slot: &Mutex<Option<Allocation>>,
) -> anyhow::Result<(String, String)> {
    let lock = || slot.lock().unwrap_or_else(|e| e.into_inner());
    let timerange = crate::tams::client::format_timerange(frag.start_ns, frag.end_ns);
    let ts_offset = frag
        .ts_offset_ns
        .map(strom_types::tams::format_timestamp_signed);
    let mut timing = Timing::default();
    if check_existing {
        let t = Instant::now();
        let existing = registered_object(client, tams_flow_id, frag).await?;
        timing.check = Some(t.elapsed());
        if existing.is_none() {
            mark_history_known(&frag.path);
        }
        if let Some(object_id) = existing {
            debug!(
                "TAMS: segment {} already registered on flow {} as {}",
                timerange, tams_flow_id, object_id
            );
            return Ok((object_id, timerange));
        }
    }
    let cached = lock().clone();
    let alloc = match cached {
        Some(a) => a,
        None => {
            let t = Instant::now();
            let object = client.allocate_object(tams_flow_id, content_type).await?;
            timing.alloc = Some(t.elapsed());
            let a = Allocation {
                object,
                uploaded: false,
                key_round: 0,
            };
            *lock() = Some(a.clone());
            a
        }
    };
    let obj = &alloc.object;
    if !alloc.uploaded {
        let t = Instant::now();
        let put = client
            .upload_object(&obj.put_url, &obj.content_type, bytes.to_vec())
            .await;
        timing.put = Some(t.elapsed());
        if let Err(e) = put {
            if classify(&e) != Failure::Transient {
                *lock() = None;
            }
            return Err(e);
        }
        if let Some(a) = lock().as_mut() {
            a.uploaded = true;
        }
    }
    let t = Instant::now();
    if let Err(e) = client
        .register_segment(
            tams_flow_id,
            &obj.object_id,
            &timerange,
            ts_offset.as_deref(),
            alloc.key_round,
        )
        .await
    {
        if crate::tams::client::needs_new_idempotency_key(&e) {
            if let Some(a) = lock().as_mut() {
                a.key_round += 1;
            }
        }
        return Err(e);
    }
    timing.register = Some(t.elapsed());

    debug!(
        "TAMS: registered segment {} {} ({} bytes) on flow {} ({})",
        obj.object_id,
        timerange,
        bytes.len(),
        tams_flow_id,
        timing
    );
    Ok((alloc.object.object_id, timerange))
}

/// How long the requests of one segment upload took, for the debug log. A step
/// that was skipped (an object or upload reused from an earlier try) is `None`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Timing {
    /// Asking the store whether it has the segment already.
    pub(crate) check: Option<Duration>,
    pub(crate) alloc: Option<Duration>,
    pub(crate) put: Option<Duration>,
    pub(crate) register: Option<Duration>,
}

impl std::fmt::Display for Timing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |d: Option<Duration>| d.map_or("-".to_string(), |d| d.as_millis().to_string());
        write!(
            f,
            "check {} ms, alloc {} ms, put {} ms, register {} ms",
            ms(self.check),
            ms(self.alloc),
            ms(self.put),
            ms(self.register)
        )
    }
}

fn emit_error(events: &EventBroadcaster, flow_id: FlowId, block_id: &str, error: String) {
    events.broadcast(StromEvent::TamsError {
        flow_id,
        block_id: block_id.to_string(),
        error,
    });
}

// --- Parked-segment sidecars -------------------------------------------------

/// Sidecar path for a segment: `seg_00001.ts` -> `seg_00001.ts.meta`.
pub(crate) fn sidecar_path(segment: &Path) -> PathBuf {
    let mut s = segment.as_os_str().to_owned();
    s.push(SIDECAR_SUFFIX);
    PathBuf::from(s)
}

/// Temporary file a sidecar is written to before it is renamed into place.
pub(crate) fn sidecar_tmp_path(segment: &Path) -> PathBuf {
    let mut s = sidecar_path(segment).into_os_string();
    s.push(SIDECAR_TMP_SUFFIX);
    PathBuf::from(s)
}

/// Sidecar contents: the timerange, the target and the `ts_offset` (when the
/// segment has one), as JSON. A sidecar without `ts_offset_ns` means the
/// segment has none: it was parked before the file's timestamps followed the
/// flow time, so none is derived for it later.
pub(crate) fn sidecar_contents(
    start_ns: u64,
    end_ns: u64,
    target: &ParkTarget,
    ts_offset_ns: Option<i64>,
) -> String {
    let mut v = serde_json::json!({
        "start_ns": start_ns,
        "end_ns": end_ns,
        "gateway": target.gateway,
        "flow_id": target.flow_id,
    });
    if let Some(o) = ts_offset_ns {
        v["ts_offset_ns"] = o.into();
    }
    v.to_string()
}

/// What a sidecar holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SidecarMeta {
    pub(crate) start_ns: u64,
    pub(crate) end_ns: u64,
    /// `None` for a sidecar written before sidecars carried it.
    pub(crate) target: Option<ParkTarget>,
    /// `None`: no `ts_offset` is registered.
    pub(crate) ts_offset_ns: Option<i64>,
}

/// Parse a sidecar: the JSON of [`sidecar_contents`], or `"<start_ns> <end_ns>"`
/// as written before sidecars carried their target.
pub(crate) fn parse_sidecar(s: &str) -> Option<SidecarMeta> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
        let start = v.get("start_ns")?.as_u64()?;
        let end = v.get("end_ns")?.as_u64()?;
        let target = ParkTarget {
            gateway: v.get("gateway")?.as_str()?.to_string(),
            flow_id: v.get("flow_id")?.as_str()?.to_string(),
        };
        return Some(SidecarMeta {
            start_ns: start,
            end_ns: end,
            target: Some(target),
            ts_offset_ns: v.get("ts_offset_ns").and_then(|o| o.as_i64()),
        });
    }
    let mut it = s.split_whitespace();
    let start = it.next()?.parse().ok()?;
    let end = it.next()?.parse().ok()?;
    it.next().is_none().then_some(SidecarMeta {
        start_ns: start,
        end_ns: end,
        target: None,
        ts_offset_ns: None,
    })
}

/// Scan `temp_dir` for parked segments (a `.meta` sidecar plus its segment file),
/// oldest first. A sidecar whose segment is gone, or that cannot be parsed, is
/// cleaned up here. Empty when the directory can't be read. On the blocking
/// pool; see [`collect_parked_blocking`].
#[cfg(test)]
pub(crate) async fn collect_parked(temp_dir: &Path) -> VecDeque<Parked> {
    let dir = temp_dir.to_path_buf();
    tokio::task::spawn_blocking(move || collect_parked_blocking(&dir))
        .await
        .unwrap_or_default()
}

/// [`collect_parked`], blocking: one task per directory rather than one per
/// file.
pub(crate) fn collect_parked_blocking(temp_dir: &Path) -> VecDeque<Parked> {
    let mut parked = Vec::new();
    let Ok(entries) = std::fs::read_dir(temp_dir) else {
        return VecDeque::new();
    };
    for entry in entries.flatten() {
        let sidecar = entry.path();
        let Some(segment) = sidecar
            .to_str()
            .and_then(|s| s.strip_suffix(SIDECAR_SUFFIX))
            .map(PathBuf::from)
        else {
            continue;
        };
        let range = std::fs::read_to_string(&sidecar)
            .ok()
            .and_then(|s| parse_sidecar(&s));
        let size = std::fs::metadata(&segment).ok().map(|m| m.len());
        match (range, size) {
            (Some(meta), Some(bytes)) => {
                parked.push(Parked {
                    path: segment,
                    start_ns: meta.start_ns,
                    end_ns: meta.end_ns,
                    bytes,
                    target: meta.target,
                    ts_offset_ns: meta.ts_offset_ns,
                });
            }
            _ => {
                // Orphan/corrupt sidecar (no segment, or unparseable): clean it
                // up, unless another uploader is busy with its segment.
                if let Some(_claim) = Claim::take(&segment) {
                    let _ = std::fs::remove_file(&sidecar);
                }
            }
        }
    }
    // Stable order so segments recover roughly in capture order.
    parked.sort_by_key(|p| p.start_ns);
    parked.into()
}

/// Delete a segment file and its sidecar (if any). Used on success and on giving up.
pub(crate) async fn discard_segment(segment: &Path) {
    crate::tams::park::parking().forget(segment);
    forget_allocation(segment);
    if let Err(e) = tokio::fs::remove_file(segment).await {
        if e.kind() != std::io::ErrorKind::NotFound {
            warn!(
                "TAMS: could not remove segment {}: {}",
                segment.display(),
                e
            );
        }
    }
    let _ = tokio::fs::remove_file(sidecar_path(segment)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time_segment(start_ns: u64, base_ns: u64) -> gst::Segment {
        let mut seg = gst::FormattedSegment::<gst::ClockTime>::new();
        seg.set_start(gst::ClockTime::from_nseconds(start_ns));
        seg.set_base(gst::ClockTime::from_nseconds(base_ns));
        seg.upcast()
    }

    /// The last fragment of a run ends where its last frame ends, not one full
    /// segment after its start.
    #[test]
    fn tail_ends_at_the_last_frame() {
        gst::init().unwrap();
        const FRAME: u64 = 20_000_000;
        let pad = Arc::new(PadMediaEnd::default());
        // PTS 1000 s + running time, as after an encoder with a PTS offset.
        pad.set_segment(&time_segment(1_000_000_000_000, 0));
        let first_rt = 40 * 1_000_000_000;
        for n in 0..7 {
            pad.add_buffer(Some(1_000_000_000_000 + first_rt + n * FRAME), FRAME);
        }
        let end: MediaEnd = Arc::new(Mutex::new(vec![pad]));
        let tail = TailFragment {
            path: PathBuf::new(),
            start_ns: 1_800_000_000_000_000_000,
            start_running_time_ns: first_rt,
            ts_offset_ns: None,
        };
        let rt = media_end_running_time_ns(&end);
        assert_eq!(rt, Some(first_rt + 7 * FRAME));
        assert_eq!(
            tail_end_ns(&tail, rt, 1_000_000_000),
            tail.start_ns + 7 * FRAME
        );
    }

    /// A negative pad offset upstream (the Audio Encoder block's delay
    /// compensation, #1701) reaches the segment as `offset`, which moves the
    /// running time of every buffer earlier.
    #[test]
    fn media_end_counts_the_segment_offset() {
        gst::init().unwrap();
        const FRAME: u64 = 21_000_000;
        const OFFSET: u64 = 33_000_000;
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(gst::ClockTime::from_nseconds(1_000_000_000));
        segment.set_offset(gst::ClockTime::from_nseconds(OFFSET));
        let pad = Arc::new(PadMediaEnd::default());
        pad.set_segment(&segment.upcast());
        pad.add_buffer(Some(2_000_000_000), FRAME);
        let end: MediaEnd = Arc::new(Mutex::new(vec![pad]));
        assert_eq!(
            media_end_running_time_ns(&end),
            Some(1_000_000_000 - OFFSET + FRAME)
        );
    }

    /// With a muxer that reports consumed buffers, buffers still queued in it
    /// when the pipeline stops are not counted: they are never written.
    #[test]
    fn a_fragment_before_a_stall_ends_at_its_media() {
        let frag = TailFragment {
            path: PathBuf::new(),
            start_ns: 10_000_000_000,
            start_running_time_ns: 1_000_000_000,
            ts_offset_ns: None,
        };
        let frame = 21_000_000;
        // 0.9 s of media, then 5.3 s without input: ends at its media.
        assert_eq!(
            closed_end_ns(
                &frag,
                16_200_000_000,
                Some(1_900_000_000),
                7_200_000_000,
                frame
            ),
            10_900_000_000
        );
        // Contiguous, or a frame or two missing at the split: as planned.
        assert_eq!(
            closed_end_ns(
                &frag,
                11_000_000_000,
                Some(2_000_000_000),
                2_000_000_000,
                frame
            ),
            11_000_000_000
        );
        assert_eq!(
            closed_end_ns(
                &frag,
                11_000_000_000,
                Some(1_940_000_000),
                2_000_000_000,
                frame
            ),
            11_000_000_000
        );
        // Media end unknown, stale, or past the next start (running time went
        // back): as planned.
        for media in [None, Some(900_000_000), Some(8_000_000_000)] {
            assert_eq!(
                closed_end_ns(&frag, 16_200_000_000, media, 7_200_000_000, frame),
                16_200_000_000
            );
        }
        // Never later than planned (a backward jump cut it short).
        assert_eq!(
            closed_end_ns(
                &frag,
                10_500_000_000,
                Some(1_900_000_000),
                7_200_000_000,
                frame
            ),
            10_500_000_000
        );
    }

    #[test]
    fn tail_without_media_end_falls_back_to_nominal() {
        gst::init().unwrap();
        let tail = TailFragment {
            path: PathBuf::new(),
            start_ns: 5_000,
            start_running_time_ns: 100,
            ts_offset_ns: None,
        };
        assert_eq!(tail_end_ns(&tail, None, 1_000), 6_000);
        // Media that ends at or before the start (stale) is not trusted.
        assert_eq!(tail_end_ns(&tail, Some(100), 1_000), 6_000);
        // A pad that saw no buffer reports nothing.
        let pad = PadMediaEnd::default();
        pad.set_segment(&time_segment(0, 0));
        assert_eq!(pad.end_running_time_ns(), None);
        pad.add_buffer(Some(500), 20);
        assert_eq!(pad.end_running_time_ns(), Some(520));
        // Several pads: the latest end wins.
        let a = Arc::new(PadMediaEnd::default());
        let b = Arc::new(PadMediaEnd::default());
        a.set_segment(&time_segment(0, 0));
        b.set_segment(&time_segment(0, 1_000));
        a.add_buffer(Some(300), 20);
        b.add_buffer(Some(10), 10);
        assert_eq!(
            media_end_running_time_ns(&Arc::new(Mutex::new(vec![a, b]))),
            Some(1_020)
        );
    }

    #[test]
    fn sidecar_path_appends_meta() {
        let seg = PathBuf::from("/tmp/x/seg_r1_00007.ts");
        assert_eq!(
            sidecar_path(&seg),
            PathBuf::from("/tmp/x/seg_r1_00007.ts.meta")
        );
    }

    #[tokio::test]
    async fn parked_segment_is_collected_and_discarded() {
        let dir =
            std::env::temp_dir().join(format!("strom-tams-uploader-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let seg = dir.join("seg_r1_00001.ts");
        std::fs::write(&seg, b"segment-bytes").unwrap();
        let frag = FragmentReady {
            path: seg.clone(),
            start_ns: 12_000_000_000,
            end_ns: 14_000_000_000,
            ts_offset_ns: None,
        };
        let target = ParkTarget::new("http://gw", "flow-1");
        park_on_disk(&frag, &target).unwrap();

        let parked = collect_parked(&dir).await;
        assert_eq!(
            parked,
            VecDeque::from([Parked {
                path: seg.clone(),
                start_ns: 12_000_000_000,
                end_ns: 14_000_000_000,
                bytes: 13,
                target: Some(target),
                ts_offset_ns: None,
            }])
        );

        // discard removes both the segment and its sidecar.
        discard_segment(&seg).await;
        assert!(!seg.exists());
        assert!(!sidecar_path(&seg).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn collect_parked_cleans_orphan_sidecar() {
        let dir =
            std::env::temp_dir().join(format!("strom-tams-uploader-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Sidecar with no matching segment file.
        let orphan = dir.join("seg_r1_00002.ts.meta");
        std::fs::write(&orphan, b"1 2").unwrap();

        assert!(collect_parked(&dir).await.is_empty());
        assert!(!orphan.exists(), "orphan sidecar should be cleaned up");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two runs of one block never share a segment file name, and clearing
    /// orphans at the start of a run keeps parked segments and the files of a
    /// run that is still live. With shared names, a restart would truncate
    /// parked bytes, and recovery would upload the new run's file under the
    /// old run's timerange.
    #[test]
    fn runs_have_their_own_segment_files() {
        let dir =
            std::env::temp_dir().join(format!("strom-tams-uploader-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = new_run();
        let new = new_run();
        assert_ne!(old.id(), new.id());
        let old_parked = dir.join(segment_file_name(old.id(), 0, "ts"));
        let new_first = dir.join(segment_file_name(new.id(), 0, "ts"));
        assert_ne!(old_parked, new_first);
        assert_eq!(
            run_of(&segment_file_name(old.id(), 7, "ts")),
            Some(old.id())
        );
        assert_eq!(run_of("seg_00001.ts"), None);

        std::fs::write(&old_parked, b"old").unwrap();
        park_on_disk(
            &FragmentReady {
                path: old_parked.clone(),
                start_ns: 1,
                end_ns: 2,
                ts_offset_ns: None,
            },
            &ParkTarget::new("http://gw", "flow-1"),
        )
        .unwrap();
        let old_unparked = dir.join(segment_file_name(old.id(), 1, "ts"));
        std::fs::write(&old_unparked, b"old, not parked").unwrap();
        let legacy = dir.join("seg_00003.ts");
        std::fs::write(&legacy, b"legacy").unwrap();
        std::fs::write(&new_first, b"new").unwrap();

        // The old run's uploader still runs: only the legacy orphan goes.
        assert_eq!(clear_orphans(&dir), 1);
        assert!(!legacy.exists());
        assert!(old_unparked.exists() && old_parked.exists() && new_first.exists());

        // The old run is over: its unparked file is an orphan, its parked one is kept.
        drop(old);
        assert_eq!(clear_orphans(&dir), 1);
        assert!(!old_unparked.exists());
        assert!(old_parked.exists() && new_first.exists());
        assert_eq!(std::fs::read(&old_parked).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backoff_is_clamped_and_jittered() {
        // A high attempt index would overflow the exponential; it must clamp to
        // MAX_BACKOFF and add at most ~1s of jitter.
        let d = backoff_with_jitter(10);
        assert!(d >= MAX_BACKOFF);
        assert!(d <= MAX_BACKOFF + Duration::from_millis(1000));
        // Early attempts follow the exponential (1s) plus jitter.
        let d0 = backoff_with_jitter(0);
        assert!(d0 >= Duration::from_secs(1));
        assert!(d0 <= Duration::from_secs(1) + Duration::from_millis(1000));
    }

    /// A gateway that answers every request with 201 and keeps the bodies of
    /// the flow PUTs it got.
    async fn fake_gateway() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let puts = Arc::new(Mutex::new(Vec::new()));
        let seen = puts.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    loop {
                        let mut request_line = String::new();
                        if stream.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut len = 0usize;
                        loop {
                            let mut line = String::new();
                            stream.read_line(&mut line).await.unwrap();
                            let line = line.trim_end();
                            if line.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    len = v.trim().parse().unwrap();
                                }
                            }
                        }
                        let mut body = vec![0; len];
                        stream.read_exact(&mut body).await.unwrap();
                        if request_line.starts_with("PUT /flows/") {
                            seen.lock()
                                .unwrap()
                                .push(serde_json::from_slice(&body).unwrap());
                        }
                        stream
                            .get_mut()
                            .write_all(b"HTTP/1.1 201 Created\r\ncontent-length: 0\r\n\r\n")
                            .await
                            .unwrap();
                    }
                });
            }
        });
        (format!("http://{}", addr), puts)
    }

    /// The flow is registered again when the detected essence changes (a frame
    /// rate that is only known after the first segment), and not otherwise.
    #[tokio::test]
    async fn flow_is_updated_when_the_essence_changes() {
        let (url, puts) = fake_gateway().await;
        let client = TamsClient::new(url, crate::client_auth::AuthMethod::None).unwrap();
        let mut spec = FlowSpec {
            flow_id: "flow-1".into(),
            source_id: "src-1".into(),
            format: crate::tams::client::FORMAT_VIDEO.into(),
            codec: Some("video/h264".into()),
            container: Some("video/mp2t".into()),
            label: None,
            description: None,
            tags: vec![],
            flow_collection: vec![],
            collected: vec![],
            essence_parameters: Default::default(),
        };
        let detected: SharedDetected = Arc::default();
        detected
            .lock()
            .unwrap()
            .essence_parameters
            .insert("frame_width".into(), 1280.into());
        let events = EventBroadcaster::default();
        let mut registered = None;
        let mut segments = 0;
        let mut ctx = UploadCtx {
            client: &client,
            registered: &mut registered,
            flow_spec: &mut spec,
            detected_codec: &detected,
            content_type: "video/mp2t",
            events: &events,
            strom_flow_id: FlowId::new_v4(),
            block_id: "t",
            segments_registered: &mut segments,
            failing: false,
            next_probe: None,
            auth_reported_at: None,
            auth_refused: false,
            manifest: None,
            write: None,
        };
        assert!(ensure_flow(&mut ctx, 1).await);
        assert!(ensure_flow(&mut ctx, 1).await);
        assert_eq!(puts.lock().unwrap().len(), 1);

        detected.lock().unwrap().essence_parameters.insert(
            "frame_rate".into(),
            serde_json::json!({ "numerator": 30, "denominator": 1 }),
        );
        assert!(ensure_flow(&mut ctx, 1).await);
        assert!(ensure_flow(&mut ctx, 1).await);
        let puts = puts.lock().unwrap();
        assert_eq!(puts.len(), 2);
        assert_eq!(puts[0]["essence_parameters"]["frame_width"], 1280);
        assert!(puts[0]["essence_parameters"].get("frame_rate").is_none());
        assert_eq!(puts[1]["essence_parameters"]["frame_rate"]["numerator"], 30);
        assert_eq!(puts[1]["essence_parameters"]["frame_width"], 1280);
    }

    /// A member flow that fails to register is tried again at the next
    /// segment, although the essence stays the same, and the muxed flow is
    /// registered again with it in its collection.
    #[tokio::test]
    async fn failed_member_flow_is_tried_again() {
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        type Puts = Arc<Mutex<Vec<(String, serde_json::Value)>>>;
        let puts: Puts = Arc::default();
        // The first PUT of member `m1` fails; every other PUT succeeds.
        let failed_once = Arc::new(AtomicBool::new(false));
        let app = axum::Router::new()
            .route(
                "/flows/{id}",
                axum::routing::put(
                    |State((puts, failed_once)): State<(Puts, Arc<AtomicBool>)>,
                     Path(id): Path<String>,
                     axum::Json(body): axum::Json<serde_json::Value>| async move {
                        if id == "m1" && !failed_once.swap(true, Ordering::SeqCst) {
                            return StatusCode::SERVICE_UNAVAILABLE;
                        }
                        puts.lock().unwrap().push((id, body));
                        StatusCode::CREATED
                    },
                ),
            )
            .with_state((puts.clone(), failed_once));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = TamsClient::new(url, crate::client_auth::AuthMethod::None).unwrap();
        let member = |id: &str, track: &str| crate::tams::client::CollectedFlow {
            track: track.into(),
            role: id.into(),
            spec: FlowSpec {
                flow_id: id.into(),
                source_id: format!("{}-src", id),
                format: crate::tams::client::FORMAT_AUDIO.into(),
                ..spec()
            },
            container_mapping: Default::default(),
            inherit_parameters: false,
        };
        let mut spec = FlowSpec {
            collected: vec![member("m0", "audio-0"), member("m1", "audio-1")],
            ..spec()
        };
        let detected: SharedDetected = Arc::default();
        for track in ["audio-0", "audio-1"] {
            detected
                .lock()
                .unwrap()
                .tracks
                .insert(track.into(), TrackEssence::default());
        }
        let events = EventBroadcaster::default();
        let mut registered = None;
        let mut segments = 0;
        let mut ctx = UploadCtx {
            client: &client,
            registered: &mut registered,
            flow_spec: &mut spec,
            detected_codec: &detected,
            content_type: "video/mp2t",
            events: &events,
            strom_flow_id: FlowId::new_v4(),
            block_id: "t",
            segments_registered: &mut segments,
            failing: false,
            next_probe: None,
            auth_reported_at: None,
            auth_refused: false,
            manifest: None,
            write: None,
        };
        let collection = |body: &serde_json::Value| -> Vec<String> {
            body["flow_collection"]
                .as_array()
                .map(|a| a.iter().map(|m| m["id"].as_str().unwrap().into()).collect())
                .unwrap_or_default()
        };
        // First segment: m1 fails, the flow is created without it.
        assert!(ensure_flow(&mut ctx, 1).await);
        {
            let puts = puts.lock().unwrap();
            let ids: Vec<_> = puts.iter().map(|(id, _)| id.as_str()).collect();
            assert_eq!(ids, ["m0", "flow-1"]);
            assert_eq!(collection(&puts[1].1), ["m0"]);
        }
        // Next segment, same essence: m1 is tried again and collected.
        assert!(ensure_flow(&mut ctx, 1).await);
        {
            let puts = puts.lock().unwrap();
            let last = puts.iter().rev().find(|(id, _)| id == "flow-1").unwrap();
            assert!(puts.iter().any(|(id, _)| id == "m1"), "m1 not tried again");
            assert_eq!(collection(&last.1), ["m0", "m1"]);
        }
        // Complete: nothing more is registered.
        let before = puts.lock().unwrap().len();
        assert!(ensure_flow(&mut ctx, 1).await);
        assert_eq!(puts.lock().unwrap().len(), before);
    }

    /// A TAMS gateway stub whose answers the test sets: the status of each
    /// storage allocation and registration (taken in order, then 2xx), and the
    /// segments the flow already has.
    #[derive(Clone, Default)]
    struct Stub {
        base: Arc<Mutex<String>>,
        storage: Arc<Mutex<VecDeque<u16>>>,
        register: Arc<Mutex<VecDeque<u16>>>,
        listed: Arc<Mutex<Vec<serde_json::Value>>>,
        /// Status of each presigned PUT, taken in order, then 200.
        puts: Arc<Mutex<VecDeque<u16>>>,
        flow_puts: Arc<AtomicU64>,
        allocations: Arc<AtomicU64>,
        registrations: Arc<Mutex<Vec<String>>>,
        /// The `X-Idempotency-Key` of each registration try, in order.
        keys: Arc<Mutex<Vec<String>>>,
        /// Answer a key seen before with its first answer, as OpenTAMS does.
        cache_by_key: bool,
        answered: Arc<Mutex<HashMap<String, u16>>>,
    }

    async fn start_stub(stub: Stub) -> String {
        use axum::extract::State;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::{get, post, put};
        use axum::{Json, Router};
        fn status(q: &Mutex<VecDeque<u16>>) -> Option<StatusCode> {
            q.lock()
                .unwrap()
                .pop_front()
                .map(|c| StatusCode::from_u16(c).unwrap())
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        *stub.base.lock().unwrap() = base.clone();
        let app = Router::new()
            .route(
                "/flows/{id}",
                put(|State(s): State<Stub>| async move {
                    s.flow_puts.fetch_add(1, Ordering::SeqCst);
                    StatusCode::CREATED
                }),
            )
            .route(
                "/flows/{id}/storage",
                post(|State(s): State<Stub>| async move {
                    s.allocations.fetch_add(1, Ordering::SeqCst);
                    if let Some(code) = status(&s.storage) {
                        return (code, Json(serde_json::json!({}))).into_response();
                    }
                    let base = s.base.lock().unwrap().clone();
                    Json(serde_json::json!({ "media_objects": [{
                        "object_id": "obj-new",
                        "put_url": { "url": format!("{}/upload", base), "content-type": "video/mp2t" }
                    }]}))
                    .into_response()
                }),
            )
            .route(
                "/upload",
                put(|State(s): State<Stub>| async move {
                    status(&s.puts).unwrap_or(StatusCode::OK)
                }),
            )
            .route(
                "/flows/{id}/segments",
                get(|State(s): State<Stub>| async move {
                    Json(serde_json::Value::Array(s.listed.lock().unwrap().clone()))
                })
                .post(
                    |State(s): State<Stub>,
                     headers: axum::http::HeaderMap,
                     Json(body): Json<serde_json::Value>| async move {
                        let key = headers
                            .get("x-idempotency-key")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        s.keys.lock().unwrap().push(key.clone());
                        if s.cache_by_key {
                            if let Some(code) = s.answered.lock().unwrap().get(&key) {
                                return StatusCode::from_u16(*code).unwrap();
                            }
                        }
                        let code = status(&s.register).unwrap_or_else(|| {
                            let tr = body["timerange"].as_str().unwrap_or_default().to_string();
                            s.registrations.lock().unwrap().push(tr);
                            StatusCode::CREATED
                        });
                        s.answered.lock().unwrap().insert(key, code.as_u16());
                        code
                    },
                ),
            )
            .with_state(stub);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        base
    }
    fn spec() -> FlowSpec {
        FlowSpec {
            flow_id: "flow-1".into(),
            source_id: "src-1".into(),
            format: crate::tams::client::FORMAT_VIDEO.into(),
            codec: Some("video/h264".into()),
            container: Some("video/mp2t".into()),
            label: None,
            description: None,
            tags: vec![],
            flow_collection: vec![],
            collected: vec![],
            essence_parameters: Default::default(),
        }
    }

    /// Upload one segment file through [`upload_segment`] against `stub`, with
    /// the flow already registered. Returns the outcome, whether the uploader
    /// is now failing, and the segment file.
    async fn upload_with(stub: &Stub, maybe_registered: bool) -> (Outcome, bool, PathBuf) {
        upload_as(stub, maybe_registered, None).await
    }

    /// As [`upload_with`]; with `Some(failing)`, as a fresh fragment of an
    /// uploader in that state.
    async fn upload_as(
        stub: &Stub,
        maybe_registered: bool,
        fresh: Option<bool>,
    ) -> (Outcome, bool, PathBuf) {
        upload_tries(stub, maybe_registered, fresh, 1).await
    }

    /// As [`upload_as`], with `attempts` tries of the upload.
    async fn upload_tries(
        stub: &Stub,
        maybe_registered: bool,
        fresh: Option<bool>,
        attempts: u32,
    ) -> (Outcome, bool, PathBuf) {
        let url = start_stub(stub.clone()).await;
        let client = TamsClient::new(url, crate::client_auth::AuthMethod::None).unwrap();
        let mut spec = spec();
        let detected: SharedDetected = Arc::default();
        let events = EventBroadcaster::default();
        let mut registered = Some(DetectedEssence::default());
        let mut segments = 0;
        let mut ctx = UploadCtx {
            client: &client,
            registered: &mut registered,
            flow_spec: &mut spec,
            detected_codec: &detected,
            content_type: "video/mp2t",
            events: &events,
            strom_flow_id: FlowId::new_v4(),
            block_id: "t",
            segments_registered: &mut segments,
            failing: fresh.unwrap_or(false),
            // A failing uploader that probed just now.
            next_probe: fresh
                .filter(|f| *f)
                .map(|_| Instant::now() + RECOVERY_SWEEP_INTERVAL),
            auth_reported_at: None,
            auth_refused: false,
            manifest: None,
            write: None,
        };
        let dir =
            std::env::temp_dir().join(format!("strom-tams-uploader-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("seg_r1_00000.ts");
        std::fs::write(&path, b"bytes").unwrap();
        let frag = FragmentReady {
            path: path.clone(),
            start_ns: 10_000_000_000,
            end_ns: 12_000_000_000,
            ts_offset_ns: None,
        };
        let outcome = match fresh {
            Some(_) => process_fragment(&mut ctx, frag).await,
            None => upload_segment(&mut ctx, &frag, attempts, maybe_registered).await,
        };
        (outcome, ctx.failing, path)
    }

    /// While the gateway is failing, a fresh segment is parked at once, without
    /// a request or backoff, so a long outage does not back up the channel.
    /// Retrying each one inline (about 61 s per segment) would fill it in
    /// minutes and then drop segments. A healthy uploader uploads it.
    #[tokio::test]
    async fn failing_gateway_parks_fresh_segments_at_once() {
        let stub = Stub::default();
        let started = std::time::Instant::now();
        let (outcome, failing, path) = upload_as(&stub, false, Some(true)).await;
        assert_eq!(outcome, Outcome::Parked);
        assert!(failing);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(stub.allocations.load(Ordering::SeqCst), 0);
        assert!(path.exists() && sidecar_path(&path).exists());

        let stub = Stub::default();
        let (outcome, failing, _) = upload_as(&stub, false, Some(false)).await;
        assert_eq!(outcome, Outcome::Registered);
        assert!(!failing);
    }

    /// While failing, a fresh segment is tried again once the probe is due,
    /// and its success ends the failing state.
    #[tokio::test]
    async fn failing_uploader_probes_with_a_fresh_segment() {
        let stub = Stub::default();
        let mut f = Fixture::new(start_stub(stub.clone()).await);
        let dir = temp_dir();
        let path = dir.join("seg_r1_00000.ts");
        std::fs::write(&path, b"bytes").unwrap();
        let mut ctx = f.ctx();
        ctx.failing = true;
        let frag = FragmentReady {
            path: path.clone(),
            start_ns: 10_000_000_000,
            end_ns: 12_000_000_000,
            ts_offset_ns: None,
        };
        assert_eq!(process_fragment(&mut ctx, frag).await, Outcome::Registered);
        assert!(!ctx.failing && ctx.next_probe.is_none());
        assert_eq!(stub.registrations.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A flow deleted on the gateway (404) is created again and the segment
    /// registered, instead of every later segment being thrown away.
    #[tokio::test]
    async fn missing_flow_is_created_again() {
        let stub = Stub::default();
        stub.storage.lock().unwrap().push_back(404);
        let (outcome, failing, path) = upload_with(&stub, false).await;
        assert_eq!(outcome, Outcome::Registered);
        assert!(!failing);
        assert_eq!(
            stub.flow_puts.load(Ordering::SeqCst),
            1,
            "flow not re-created"
        );
        assert_eq!(stub.registrations.lock().unwrap().len(), 1);
        assert!(!path.exists());
    }

    /// Refused credentials park the segment (bytes and sidecar kept) until
    /// they are fixed; they do not discard it.
    #[tokio::test]
    async fn refused_credentials_park_the_segment() {
        for code in [401, 403] {
            let stub = Stub::default();
            stub.storage.lock().unwrap().push_back(code);
            let (outcome, failing, path) = upload_with(&stub, false).await;
            assert_eq!(outcome, Outcome::Parked, "{}", code);
            assert!(failing);
            assert!(path.exists() && sidecar_path(&path).exists());
        }
    }

    /// Storage refusing the presigned PUT (an expired signature, e.g. an
    /// allocation kept across a long outage) gets a new allocation at once.
    /// It is no credential failure: the segment is not parked and the
    /// uploader is not marked failing.
    #[tokio::test]
    async fn refused_presigned_put_allocates_again() {
        for code in [401, 403, 404] {
            let stub = Stub::default();
            stub.puts.lock().unwrap().push_back(code);
            let (outcome, failing, path) = upload_with(&stub, false).await;
            assert_eq!(outcome, Outcome::Registered, "{}", code);
            assert!(!failing, "{}", code);
            assert_eq!(stub.allocations.load(Ordering::SeqCst), 2, "{}", code);
            assert!(!path.exists());
        }
        // Refused again with the new allocation: parked for later, still
        // without a credential error.
        let stub = Stub::default();
        stub.puts.lock().unwrap().extend([403, 403]);
        let (outcome, _, path) = upload_with(&stub, false).await;
        assert_eq!(outcome, Outcome::Parked);
        assert!(path.exists() && sidecar_path(&path).exists());
    }

    /// A parked segment the gateway already has (its registration went
    /// through, but the answer was lost) is not registered a second time.
    #[tokio::test]
    async fn already_registered_segment_is_not_registered_again() {
        let stub = Stub::default();
        stub.listed.lock().unwrap().push(serde_json::json!({
            "object_id": "obj-old",
            "timerange": "[10:0_12:0)",
        }));
        let (outcome, _, path) = upload_with(&stub, true).await;
        assert_eq!(outcome, Outcome::Registered);
        assert_eq!(stub.allocations.load(Ordering::SeqCst), 0);
        assert!(stub.registrations.lock().unwrap().is_empty());
        assert!(!path.exists());
    }

    /// A registration rejected because the segment is there already (its
    /// first try went through unheard) counts as registered, not discarded.
    #[tokio::test]
    async fn rejected_registration_of_a_present_segment_counts_as_registered() {
        let stub = Stub::default();
        stub.register.lock().unwrap().push_back(400);
        stub.listed.lock().unwrap().push(serde_json::json!({
            "object_id": "obj-old",
            "timerange": "[10:0_12:0)",
        }));
        let (outcome, _, _) = upload_with(&stub, false).await;
        assert_eq!(outcome, Outcome::Registered);
        // Without it, the rejection discards the segment.
        let stub = Stub::default();
        stub.register.lock().unwrap().push_back(400);
        let (outcome, _, path) = upload_with(&stub, false).await;
        assert_eq!(outcome, Outcome::Dropped);
        assert!(!path.exists());
    }

    /// A registration the store answered with a 200 partial failure is
    /// retried under a new idempotency key. A store that caches the answer
    /// per key (OpenTAMS) would otherwise replay the failure to every retry.
    #[tokio::test]
    async fn partial_failure_is_retried_with_a_new_idempotency_key() {
        let stub = Stub {
            cache_by_key: true,
            ..Stub::default()
        };
        stub.register.lock().unwrap().push_back(200);
        let (outcome, _, path) = upload_tries(&stub, false, None, 2).await;
        assert_eq!(outcome, Outcome::Registered);
        assert!(!path.exists());
        let keys = stub.keys.lock().unwrap().clone();
        assert_eq!(keys.len(), 2, "{:?}", keys);
        assert_ne!(keys[0], keys[1]);
        // The same object is registered; only the key changes.
        assert_eq!(stub.allocations.load(Ordering::SeqCst), 1);

        // A try whose outcome is unknown (a 5xx) keeps the key.
        let stub = Stub::default();
        stub.register.lock().unwrap().push_back(503);
        let (outcome, _, _) = upload_tries(&stub, false, None, 2).await;
        assert_eq!(outcome, Outcome::Registered);
        let keys = stub.keys.lock().unwrap().clone();
        assert_eq!(keys.len(), 2, "{:?}", keys);
        assert_eq!(keys[0], keys[1]);
    }

    /// A registration answered with 409 (OpenTAMS: an earlier try with the
    /// same key is still in flight, e.g. after our request timed out) is
    /// retried with the same key. It is not a rejection that discards the
    /// segment while the store may still be registering it.
    #[tokio::test]
    async fn in_flight_registration_is_retried_with_the_same_key() {
        let stub = Stub::default();
        stub.register.lock().unwrap().push_back(409);
        let (outcome, _, path) = upload_tries(&stub, false, None, 2).await;
        assert_eq!(outcome, Outcome::Registered);
        assert!(!path.exists());
        let keys = stub.keys.lock().unwrap().clone();
        assert_eq!(keys.len(), 2, "{:?}", keys);
        assert_eq!(keys[0], keys[1]);
        assert_eq!(stub.allocations.load(Ordering::SeqCst), 1);

        // Still in flight after every try: parked for the sweep, not dropped.
        let stub = Stub::default();
        stub.register.lock().unwrap().extend([409, 409]);
        let (outcome, _, path) = upload_tries(&stub, false, None, 2).await;
        assert_eq!(outcome, Outcome::Parked);
        assert!(path.exists());
    }

    /// What an [`UploadCtx`] borrows, against a gateway at `url`.
    struct Fixture {
        client: TamsClient,
        spec: FlowSpec,
        detected: SharedDetected,
        events: EventBroadcaster,
        registered: Option<DetectedEssence>,
        segments: u64,
    }

    impl Fixture {
        fn new(url: String) -> Self {
            Self {
                client: TamsClient::new(url, crate::client_auth::AuthMethod::None).unwrap(),
                spec: spec(),
                detected: Arc::default(),
                events: EventBroadcaster::default(),
                registered: Some(DetectedEssence::default()),
                segments: 0,
            }
        }

        fn ctx(&mut self) -> UploadCtx<'_> {
            UploadCtx {
                client: &self.client,
                registered: &mut self.registered,
                flow_spec: &mut self.spec,
                detected_codec: &self.detected,
                content_type: "video/mp2t",
                events: &self.events,
                strom_flow_id: FlowId::new_v4(),
                block_id: "t",
                segments_registered: &mut self.segments,
                failing: false,
                next_probe: None,
                auth_reported_at: None,
                auth_refused: false,
                manifest: None,
                write: None,
            }
        }

        fn target(&self) -> ParkTarget {
            ParkTarget::new(self.client.base_url(), &self.spec.flow_id)
        }
    }

    fn temp_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("strom-tams-uploader-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Park a segment file of `len` bytes starting at `start_s` seconds.
    fn park(dir: &Path, n: u32, start_s: u64, len: usize, target: &ParkTarget) -> PathBuf {
        let path = dir.join(segment_file_name("r1", n, "ts"));
        std::fs::write(&path, vec![0u8; len]).unwrap();
        let frag = FragmentReady {
            path: path.clone(),
            start_ns: start_s * 1_000_000_000,
            end_ns: (start_s + 1) * 1_000_000_000,
            ts_offset_ns: None,
        };
        park_on_disk(&frag, target).unwrap();
        path
    }

    fn no_limits() -> ParkedLimits {
        ParkedLimits {
            max_bytes: u64::MAX,
            max_segments: usize::MAX,
        }
    }

    /// A stop before end of stream closes the uploader's channel with no end
    /// of stream. The segments still queued are uploaded: when they go through
    /// nothing is said about the write, and one that fails still reports
    /// `failed` and is deleted, not parked (#1619).
    #[tokio::test]
    async fn a_stop_before_end_of_stream_reports_only_a_failed_upload() {
        use crate::tams::write_report::WriteReport;
        use strom_types::events::TamsWriteResult;
        use tokio::sync::broadcast::error::RecvError;

        for refused in [false, true] {
            let stub = Stub::default();
            if refused {
                stub.storage.lock().unwrap().push_back(401);
            }
            let url = start_stub(stub).await;
            let client = TamsClient::new(url, crate::client_auth::AuthMethod::None).unwrap();
            let events = EventBroadcaster::with_capacity(16);
            let mut seen = events.subscribe();
            let report = WriteReport::new("t".into(), "src-1".into(), "flow-1".into(), 1);
            let chain = ChainWrite::new(report);
            chain.segment_opened();
            let dir = temp_dir();
            let path = dir.join(segment_file_name("r1", 0, "ts"));
            std::fs::write(&path, b"bytes").unwrap();
            let (tx, rx) = channel();
            let queued = tx.try_send(FragmentReady {
                path: path.clone(),
                start_ns: 10_000_000_000,
                end_ns: 12_000_000_000,
                ts_offset_ns: None,
            });
            assert!(queued.is_ok());
            drop(tx);
            spawn_uploader(
                client,
                spec(),
                Arc::default(),
                "video/mp2t".into(),
                dir.clone(),
                FlowId::new_v4(),
                "t".into(),
                events,
                rx,
                new_tail_slot(),
                Arc::default(),
                2_000_000_000,
                new_run(),
                0,
                Some(chain),
            );

            // The task holds the only broadcaster: the channel closes when it ends.
            let mut results = Vec::new();
            let mut registered = 0;
            loop {
                let event = tokio::time::timeout(Duration::from_secs(20), seen.recv())
                    .await
                    .expect("the uploader ended");
                match event {
                    Ok(StromEvent::TamsWriteFinished { result, .. }) => results.push(result),
                    Ok(StromEvent::TamsSegmentRegistered { .. }) => registered += 1,
                    Ok(_) => {}
                    Err(RecvError::Closed) => break,
                    Err(e) => panic!("event channel: {:?}", e),
                }
            }
            if refused {
                assert_eq!(results, [TamsWriteResult::Failed]);
                assert_eq!(registered, 0);
            } else {
                assert!(results.is_empty(), "{:?}", results);
                assert_eq!(registered, 1);
            }
            assert!(!path.exists() && !sidecar_path(&path).exists());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// No per-flow cap unless one is set.
    #[test]
    fn tams_per_flow_cap_is_off_unless_set() {
        assert_eq!(ParkedLimits::new(None, None), no_limits());
        assert_eq!(
            ParkedLimits::new(Some(2), Some(7)),
            ParkedLimits {
                max_bytes: 2 * 1024 * 1024,
                max_segments: 7,
            }
        );
    }

    /// A parked segment that keeps failing waits longer each time, up to a cap.
    #[test]
    fn parked_backoff_grows_to_a_cap() {
        assert!(parked_backoff(1) >= RECOVERY_SWEEP_INTERVAL * 2);
        assert!(parked_backoff(2) > parked_backoff(1));
        assert_eq!(parked_backoff(30), PARKED_MAX_BACKOFF);
    }

    /// Past the cap in count or bytes, the oldest parked segments are deleted
    /// and an error event is sent.
    #[tokio::test]
    async fn parked_segments_are_capped() {
        let f = Fixture::new("http://127.0.0.1:9".into());
        let mut events = f.events.subscribe();
        let dir = temp_dir();
        let target = f.target();
        let paths: Vec<_> = (0..4)
            .map(|n| park(&dir, n, 10 + n as u64, 100, &target))
            .collect();
        let capped = |limits: ParkedLimits| {
            let dir = dir.clone();
            let events = f.events.clone();
            async move {
                let mut all = collect_parked(&dir).await;
                enforce_parked_limits(&events, FlowId::new_v4(), "t", &limits, &mut all).await;
                all
            }
        };

        let limits = ParkedLimits {
            max_bytes: u64::MAX,
            max_segments: 3,
        };
        let backlog = capped(limits).await;
        assert_eq!(backlog.len(), 3);
        assert!(!paths[0].exists() && !sidecar_path(&paths[0]).exists());
        assert!(paths[1..].iter().all(|p| p.exists()));
        assert!(matches!(
            events.try_recv(),
            Ok(StromEvent::TamsError { .. })
        ));

        let limits = ParkedLimits {
            max_bytes: 150,
            max_segments: usize::MAX,
        };
        let backlog = capped(limits).await;
        assert_eq!(backlog.len(), 1);
        assert_eq!(backlog[0].path, paths[3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sidecar is written through a temporary file, holds the target, and
    /// the old two-number form still parses.
    #[test]
    fn sidecar_is_written_whole_with_its_target() {
        let dir = temp_dir();
        let path = dir.join("seg_r1_00000.ts");
        std::fs::write(&path, b"x").unwrap();
        let target = ParkTarget::new("https://user:pw@gw.example/tams/?token=s", "flow-1");
        assert_eq!(target.gateway, "https://gw.example/tams");
        park_on_disk(
            &FragmentReady {
                path: path.clone(),
                start_ns: 1,
                end_ns: 2,
                ts_offset_ns: None,
            },
            &target,
        )
        .unwrap();
        assert!(!sidecar_tmp_path(&path).exists());
        let contents = std::fs::read_to_string(sidecar_path(&path)).unwrap();
        assert!(!contents.contains("pw") && !contents.contains("token"));
        assert_eq!(
            parse_sidecar(&contents),
            Some(SidecarMeta {
                start_ns: 1,
                end_ns: 2,
                target: Some(target.clone()),
                ts_offset_ns: None,
            })
        );
        // A sidecar carries `ts_offset_ns` when the segment has one.
        let with = sidecar_contents(1, 2, &target, Some(-5));
        assert_eq!(parse_sidecar(&with).and_then(|m| m.ts_offset_ns), Some(-5));
        // One written before it did not: the segment has none.
        let old = r#"{"start_ns":1,"end_ns":2,"gateway":"http://gw","flow_id":"flow-1"}"#;
        assert_eq!(parse_sidecar(old).map(|m| m.ts_offset_ns), Some(None));
        assert_eq!(
            parse_sidecar("3 4"),
            Some(SidecarMeta {
                start_ns: 3,
                end_ns: 4,
                target: None,
                ts_offset_ns: None,
            })
        );
        assert_eq!(parse_sidecar("3"), None);
        assert_eq!(parse_sidecar("{\"start_ns\":3}"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A retry after a failed registration reuses the object already allocated
    /// and uploaded to, instead of allocating a new one per try.
    #[tokio::test]
    async fn a_retry_reuses_the_allocated_object() {
        let stub = Stub::default();
        stub.register.lock().unwrap().push_back(500);
        let mut f = Fixture::new(start_stub(stub.clone()).await);
        let dir = temp_dir();
        let path = dir.join("seg_r1_00000.ts");
        std::fs::write(&path, b"bytes").unwrap();
        let frag = FragmentReady {
            path: path.clone(),
            start_ns: 10_000_000_000,
            end_ns: 12_000_000_000,
            ts_offset_ns: None,
        };
        let mut ctx = f.ctx();
        assert_eq!(
            upload_segment(&mut ctx, &frag, 1, false).await,
            Outcome::Parked
        );
        assert!(allocations().get(&path).is_some_and(|a| a.uploaded));
        assert_eq!(
            upload_segment(&mut ctx, &frag, 1, true).await,
            Outcome::Registered
        );
        assert_eq!(stub.allocations.load(Ordering::SeqCst), 1);
        assert_eq!(stub.registrations.lock().unwrap().len(), 1);
        assert!(!allocations().contains_key(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What [`ALLOCATIONS`] held for each segment the moment it was parked,
    /// that is, when the drainer could first take it: whether its bytes were
    /// uploaded, `None` without an allocation.
    static AT_PARK: LazyLock<Mutex<HashMap<PathBuf, Option<bool>>>> =
        LazyLock::new(Default::default);

    pub(super) fn on_parked(segment: &Path) {
        let held = allocations().get(segment).map(|a| a.uploaded);
        AT_PARK.lock().unwrap().insert(segment.to_path_buf(), held);
    }

    /// A segment whose bytes are uploaded but whose registration failed is
    /// parked with its object already handed over, so a drainer that takes it
    /// at once reuses the object instead of allocating another.
    #[tokio::test]
    async fn the_allocation_is_handed_over_before_the_segment_is_parked() {
        let stub = Stub::default();
        stub.register.lock().unwrap().push_back(500);
        let mut f = Fixture::new(start_stub(stub.clone()).await);
        let dir = temp_dir();
        let path = dir.join("seg_r1_00000.ts");
        std::fs::write(&path, b"bytes").unwrap();
        let frag = FragmentReady {
            path: path.clone(),
            start_ns: 10_000_000_000,
            end_ns: 12_000_000_000,
            ts_offset_ns: None,
        };
        let mut ctx = f.ctx();
        assert_eq!(
            upload_segment(&mut ctx, &frag, 1, false).await,
            Outcome::Parked
        );
        assert_eq!(AT_PARK.lock().unwrap().get(&path), Some(&Some(true)));
        forget_allocation(&path);
        crate::tams::park::parking().forget(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Refused credentials are reported once, then only every few minutes,
    /// not at every sweep; a success resets that.
    #[tokio::test]
    async fn refused_credentials_are_reported_once_per_interval() {
        let mut f = Fixture::new("http://127.0.0.1:9".into());
        let mut ctx = f.ctx();
        assert!(ctx.should_report_auth());
        assert!(!ctx.should_report_auth());
        ctx.auth_reported_at = Some(Instant::now() - AUTH_REPORT_INTERVAL);
        assert!(ctx.should_report_auth());
        ctx.failing = true;
        ctx.set_failing(false);
        assert!(ctx.should_report_auth());
    }
}
