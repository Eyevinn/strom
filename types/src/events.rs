//! Events for real-time updates across clients.

use crate::element::PropertyValue;
use crate::flow::{BlockHealthCause, BlockHealthStatus};
use crate::system_monitor::SystemStats;
use crate::thread_stats::ThreadStats;
use crate::vision_mixer::{PipTransforms, Zone};
use crate::FlowId;
use serde::{Deserialize, Serialize};

#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// Event types that can be broadcast to all connected clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(tag = "type", content = "data")]
pub enum StromEvent {
    /// A flow was created
    FlowCreated {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
    },
    /// A flow was updated
    FlowUpdated {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
    },
    /// A flow was deleted
    FlowDeleted {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
    },
    /// A flow was started
    FlowStarted {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
    },
    /// A flow was stopped
    FlowStopped {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
    },
    /// A flow's state changed
    FlowStateChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        state: String,
    },
    /// Pipeline error occurred
    PipelineError {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        error: String,
        source: Option<String>,
    },
    /// Pipeline warning message
    PipelineWarning {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        warning: String,
        source: Option<String>,
        /// Present when the warning reports a contained failure: a part of the flow failed, was cut off so the rest keeps running, and stays off until the flow restarts. Absent for an ordinary warning.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        contained: Option<ContainedFailure>,
    },
    /// Pipeline info message
    PipelineInfo {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        message: String,
        source: Option<String>,
    },
    /// Pipeline reached end of stream
    PipelineEos {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
    },
    /// Element property was changed on a running pipeline
    PropertyChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        property_name: String,
        value: PropertyValue,
    },
    /// Pad property was changed on a running pipeline
    PadPropertyChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        pad_name: String,
        property_name: String,
        value: PropertyValue,
    },
    /// Ping event to keep connection alive
    Ping,
    /// Audio level meter data from GStreamer level element
    MeterData {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        /// RMS values in dB for each channel
        rms: Vec<f64>,
        /// Peak values in dB for each channel
        peak: Vec<f64>,
        /// Decay values in dB for each channel
        decay: Vec<f64>,
    },
    /// Audio spectrum analyzer data from GStreamer spectrum element
    SpectrumData {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        /// Magnitude values in dB per channel, each inner Vec is one channel's frequency bands
        magnitudes: Vec<Vec<f32>>,
    },
    /// EBU R128 loudness measurement data from GStreamer ebur128level element
    LoudnessData {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        /// Momentary loudness in LUFS (400ms window)
        momentary: f64,
        /// Short-term loudness in LUFS (3s window)
        shortterm: Option<f64>,
        /// Integrated (global) loudness in LUFS (from start)
        integrated: Option<f64>,
        /// Loudness range in LU
        loudness_range: Option<f64>,
        /// True peak per channel in dBTP
        true_peak: Vec<f64>,
    },
    /// Meter data from an Audio Processor block (`stromdsp-broadcastprocessor`).
    /// Silence reads -200.0, never NaN or infinity.
    AudioProcessorData {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        /// The block instance id.
        element_id: String,
        /// Input momentary loudness in LUFS (400 ms window)
        input_momentary: f64,
        /// Input short-term loudness in LUFS (3 s window)
        input_short_term: f64,
        /// Output momentary loudness in LUFS
        output_momentary: f64,
        /// Output short-term loudness in LUFS
        output_short_term: f64,
        /// Output integrated loudness in LUFS (gated BS.1770), since the start
        /// or the last reset
        output_integrated: f64,
        /// Input true peak in dBTP, the maximum since the previous message
        input_true_peak: f64,
        /// Output true peak in dBTP, the maximum since the previous message
        output_true_peak: f64,
        /// Gain the loudness AGC applies, in dB (positive = boost)
        agc_gain: f64,
        /// Gain reduction per active multiband band, in dB (positive = reduction)
        band_gain_reduction: Vec<f64>,
        /// Gain reduction of the true-peak limiter, in dB (positive = reduction)
        limiter_gain_reduction: f64,
        /// Spikes the spike guard removed since the previous message (0 while
        /// it is off)
        spike_events: u64,
        /// Downward expander attenuation per active band, in dB (positive =
        /// attenuation)
        band_expander_gain_reduction: Vec<f64>,
        /// Bass clipper reduction on the lowest band, in dB (positive =
        /// reduction), the largest since the previous message
        bass_clip_gain_reduction: f64,
        /// Energy the final clipper removed relative to its input since the
        /// previous message, in dB (-200.0 when nothing)
        clip_depth: f64,
        /// How far the output stays under the target with all of the
        /// governor's density used, in LU (>= 0)
        loudness_deficit: f64,
        /// How far the clipper's and limiter's work is over the clip budget at
        /// the target loudness, in dB of budget (>= 0)
        budget_excess: f64,
        /// What the clip budget governor is doing
        governor_state: crate::audioprocessor::AudioProcessorGovernorState,
    },
    /// Audio latency measurement data from GStreamer audiolatency element
    LatencyData {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        /// Last measured latency in microseconds
        last_latency_us: i64,
        /// Running average latency in microseconds (last 5 measurements)
        average_latency_us: i64,
    },
    /// System monitoring statistics (CPU and GPU)
    SystemStats(SystemStats),
    /// Thread CPU statistics for GStreamer streaming threads
    ThreadStats(ThreadStats),
    /// PTP clock statistics for a flow
    PtpStats {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        /// PTP domain
        domain: u8,
        /// Whether clock is synchronized
        synced: bool,
        /// Mean path delay to master in nanoseconds
        mean_path_delay_ns: Option<u64>,
        /// Clock offset/correction in nanoseconds
        clock_offset_ns: Option<i64>,
        /// R-squared (clock estimation quality, 0.0-1.0)
        r_squared: Option<f64>,
        /// Clock rate ratio (local vs master)
        clock_rate: Option<f64>,
        /// Grandmaster clock ID (EUI-64 identifier)
        grandmaster_id: Option<u64>,
        /// Master clock ID (EUI-64 identifier)
        master_id: Option<u64>,
    },
    /// A flow's published output became available (flow started)
    SourceOutputAvailable {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        source_flow_id: FlowId,
        output_name: String,
        channel_name: String,
    },
    /// A flow's published output became unavailable (flow stopped)
    SourceOutputUnavailable {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        source_flow_id: FlowId,
        output_name: String,
    },
    /// Subscription connection status changed
    SubscriptionStatusChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        consumer_flow_id: FlowId,
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        source_flow_id: FlowId,
        output_name: String,
        connected: bool,
    },
    /// A block stopped passing data, or resumed: a pad task in its element
    /// chain stopped, a WHIP Input slot stopped producing usable media, or a
    /// link from the block never formed.
    ///
    /// Emitted on a change of status, and on a change of `causes` while the
    /// block stays failed; not on every health poll.
    BlockHealthChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        /// Block instance ID, or element ID for a standalone element
        block_id: String,
        /// Whether the block is passing data or has stopped
        status: BlockHealthStatus,
        /// Element and pad whose task stopped, the WHIP slot that stalled, or
        /// the link that never formed (only its source where Strom inserted a
        /// tee); None when the block recovered
        detail: Option<String>,
        /// Structured reasons for the failure; empty when the block recovered
        /// or the failure has none. See `BlockHealth::causes`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        causes: Vec<BlockHealthCause>,
    },
    /// Quality of Service statistics (aggregated buffer drop info)
    QoSStats {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        /// Block ID if element is inside a block, None if standalone element
        block_id: Option<String>,
        /// Element ID (standalone element ID or block ID if element is in block)
        element_id: String,
        /// Full GStreamer element name (e.g., "block_id:element_type" or "element_id")
        element_name: String,
        /// Internal element type if part of a block (e.g., "videoconvert")
        internal_element_type: Option<String>,
        /// Number of QoS events in aggregation period
        event_count: u64,
        /// Average proportion (< 1.0 = falling behind)
        avg_proportion: f64,
        /// Minimum proportion seen
        min_proportion: f64,
        /// Maximum proportion seen
        max_proportion: f64,
        /// Average jitter in nanoseconds
        avg_jitter: i64,
        /// Total buffers processed
        total_processed: u64,
        /// Whether pipeline is falling behind (avg_proportion < 1.0)
        is_falling_behind: bool,
    },
    /// A new AES67 stream was discovered via SAP or mDNS
    StreamDiscovered {
        stream_id: String,
        name: String,
        /// Discovery source: "sap" or "mdns"
        source: String,
    },
    /// A discovered stream was updated (re-announced)
    StreamUpdated { stream_id: String },
    /// A discovered stream expired or was deleted
    StreamRemoved { stream_id: String },
    /// Media player position update (periodic)
    MediaPlayerPosition {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Current position in nanoseconds
        position_ns: u64,
        /// Total duration in nanoseconds
        duration_ns: u64,
        /// Current file index (0-based)
        current_file_index: usize,
        /// Total number of files in playlist
        total_files: usize,
    },
    /// Media player state changed
    MediaPlayerStateChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Playback state
        state: crate::mediaplayer::PlayerState,
        /// Current file path (if any)
        current_file: Option<String>,
    },
    /// A transition was triggered on a compositor block
    TransitionTriggered {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_instance_id: String,
        /// Input the take left (0-based). On a vision mixer this is what was
        /// on PGM, not the index in the request. A PiP has no input index, so
        /// when PGM held or received one, both fields carry the request's
        /// indices if it sent both, and otherwise the bus's inputs with `0`
        /// for the PiP. `VisionMixerStateChanged` names PiPs.
        from_input: usize,
        /// Input the take landed on (0-based). Same PiP rule as `from_input`.
        to_input: usize,
        transition_type: String,
        duration_ms: u64,
    },
    /// Audio analyzer waveform and vectorscope data from appsink
    AudioAnalyzerData {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        /// Waveform min values per column for L channel (base64-encoded i8 samples)
        waveform_l_min: String,
        /// Waveform max values per column for L channel (base64-encoded i8 samples)
        waveform_l_max: String,
        /// Waveform min values per column for R channel (base64-encoded i8 samples)
        waveform_r_min: String,
        /// Waveform max values per column for R channel (base64-encoded i8 samples)
        waveform_r_max: String,
        /// Vectorscope L channel samples (base64-encoded i8 samples)
        vectorscope_l: String,
        /// Vectorscope R channel samples (base64-encoded i8 samples)
        vectorscope_r: String,
    },
    /// Recorder block started writing a new file
    RecorderFileChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Full path to the file currently being written
        filename: String,
        /// Running time, in nanoseconds, of the file's t=0: a sample at file time
        /// `t` carries running time `start_running_time_ns + t`. Reported by the
        /// Live Recorder for MP4 and MKV files; `None` for MPEG-TS and from the
        /// Recorder block. An MKV file's t=0 is the earliest block in its first
        /// cluster. That can be before the time of the cluster its first keyframe
        /// starts, when audio from before the keyframe is written into that
        /// cluster.
        start_running_time_ns: Option<u64>,
        /// `start_running_time_ns` on the wall clock, in microseconds since the
        /// Unix epoch (UTC). Two recorders in one flow run map running time to
        /// UTC through the same anchor, so a sample at file time `t1` in one and
        /// `t2` in the other were captured together iff
        /// `start_utc_us_1 + t1 == start_utc_us_2 + t2`. The absolute value is as
        /// good as the host's clock. `None` when `start_running_time_ns` is.
        start_utc_us: Option<u64>,
    },
    /// Recorder block reached its configured max duration and requests the flow to stop
    RecorderAutoStop {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
    },
    /// TAMS Output block successfully uploaded and registered a media segment
    TamsSegmentRegistered {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// TAMS flow UUID the segment was registered on
        tams_flow_id: String,
        /// TAMS object id of the uploaded media object (`<bucket>/<key>`)
        object_id: String,
        /// TAMS timerange string `[<sec>:<ns>_<sec>:<ns>)`
        timerange: String,
    },
    /// TAMS Output block failed to upload or register a segment
    TamsError {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Human-readable error description
        error: String,
    },
    /// TAMS Output block in offline mode finished its write, complete or failed
    TamsWriteFinished {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// TAMS source id of what the block wrote
        tams_source_id: String,
        /// TAMS flow id of the block: its multi flow, or its only essence flow
        tams_flow_id: String,
        /// TAMS timerange covering the registered segments; absent when none was registered
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timerange: Option<String>,
        /// Whether the whole write is in the store
        result: TamsWriteResult,
        /// Why the write failed
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Buffer age warning (buffer is older than threshold)
    BufferAgeWarning {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        element_id: String,
        pad_name: String,
        /// Buffer age in milliseconds
        age_ms: u64,
        /// Threshold that was exceeded, in milliseconds
        threshold_ms: u64,
    },
    /// Manual buffer age probe measurement
    BufferAgeProbe {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        probe_id: String,
        element_id: String,
        pad_name: String,
        /// Buffer age in milliseconds
        age_ms: u64,
        /// Sequential sample number
        sample_number: u64,
    },
    /// A manual buffer age probe was activated
    BufferAgeProbeActivated {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        probe_id: String,
        element_id: String,
        pad_name: String,
    },
    /// A manual buffer age probe was deactivated
    BufferAgeProbeDeactivated {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        probe_id: String,
        /// Reason: "manual", "timeout", "flow_stopped"
        reason: String,
    },
    /// Vision mixer PVW/PGM state changed
    VisionMixerStateChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Current PVW input. `None` when PVW is a PiP source.
        preview_input: Option<usize>,
        /// Current PGM input. `None` when PGM is a PiP source.
        program_input: Option<usize>,
        /// PiP index on PVW, or `None` if PVW is an input.
        preview_pip: Option<usize>,
        /// PiP index on PGM, or `None` if PGM is an input.
        program_pip: Option<usize>,
    },
    /// Vision mixer PiP layout changed. Carries the values now in effect, after
    /// rects and crops were clamped, not the values the caller sent.
    VisionMixerPipChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Index of the PiP that changed.
        pip_index: usize,
        /// Background input of the PiP, or `None` if it has none.
        bg: Option<usize>,
        /// Zones of the PiP, in order.
        zones: Vec<Zone>,
        /// Per-source crop, keyed by input index. Sources without a crop are absent.
        #[cfg_attr(
            feature = "openapi",
            schema(value_type = std::collections::HashMap<String, crate::vision_mixer::SourceCrop>)
        )]
        transforms: PipTransforms,
    },
    /// Vision mixer DSK layer toggled
    VisionMixerDskChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// DSK layer number (1-based)
        dsk: usize,
        enabled: bool,
    },
    /// Vision mixer multiview overlay alpha changed
    VisionMixerOverlayAlphaChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        alpha: f64,
    },
    /// Vision mixer Fade to Black state changed
    VisionMixerFtbChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        active: bool,
    },
    /// Vision mixer video effect changed (shader FX engine)
    VisionMixerEffectChanged {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Where the effect was applied (an input or the PGM master).
        target: crate::effects::EffectTarget,
        /// The effect as applied (after parameter clamping).
        effect: crate::effects::VideoEffect,
    },
    /// A URL download into the media library started, progressed, or ended.
    /// Progress is throttled per job; the final state (done, failed or
    /// cancelled) is always sent.
    MediaDownloadProgress(crate::media_download::MediaDownloadJob),
    /// A stinger clip was cued on a vision mixer, or failed to load.
    StingerCued {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// Playlist index on the stinger source.
        index: usize,
        /// Loaded and parked on its first frame.
        ready: bool,
        /// How long loading took.
        cue_ms: u64,
    },
    /// A stinger take started: its first frame goes on air `take_to_air_ms`
    /// after the request.
    StingerStarted {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// As returned by the take request.
        take_id: u64,
        index: usize,
        file: String,
        variant: crate::stinger::StingerVariant,
        downgraded_from: Option<crate::stinger::StingerVariant>,
        from_input: usize,
        to_input: usize,
        take_to_air_ms: f64,
        duration_ms: u64,
    },
    /// A stinger take finished, with what was measured.
    StingerCompleted {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        report: crate::stinger::StingerTakeReport,
    },
    /// A stinger take could not play its clip.
    StingerFailed {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// The failed take, when it got as far as being given an id.
        take_id: Option<u64>,
        reason: String,
        /// The program still changed, without the clip.
        program_changed: bool,
    },
    /// An MPEG-TS/SRT input with `map_audio_by_pid` assigned its audio outputs
    /// to the audio streams of the feed. Sent each time the demuxer finishes a
    /// stream list, so a caller reconnecting with other PIDs sends a new one.
    MpegTsSrtAudioMap {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        block_id: String,
        /// One entry per audio output, in output order (`audio_out_0` first).
        outputs: Vec<AudioOutputMapping>,
    },
    /// A WHIP Input session was registered and claimed its slot.
    WhipSessionStarted {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        /// Block instance ID of the WHIP Input
        block_id: String,
        /// Configured WHIP endpoint ID
        endpoint_id: String,
        /// WHIP resource ID of the session, as in its `Location` URL
        session_id: String,
        /// Slot the session occupies (0-based)
        slot: usize,
    },
    /// A WHIP Input session was released. Sent once per session, whichever way
    /// it was torn down. A server shutdown releases none and sends nothing.
    WhipSessionEnded {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = Uuid))]
        flow_id: FlowId,
        /// Block instance ID of the WHIP Input
        block_id: String,
        /// Configured WHIP endpoint ID
        endpoint_id: String,
        /// WHIP resource ID of the session, as in its `Location` URL
        session_id: String,
        /// Slot the session occupied (0-based)
        slot: usize,
        /// Why the session ended
        reason: WhipSessionEndReason,
    },
}

/// What one audio output of an MPEG-TS/SRT input carries, as reported by
/// [`StromEvent::MpegTsSrtAudioMap`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct AudioOutputMapping {
    /// PID of the audio stream the output carries, or `None` if the stream-id
    /// did not give one.
    pub pid: Option<u32>,
    /// The feed has no stream for this output, so it carries the first one.
    pub fallback: bool,
}

/// A part of a flow that failed and was contained: it is cut off so the rest of
/// the flow keeps running, and it stays off until the flow restarts. Sent in
/// [`StromEvent::PipelineWarning`]; a warning without it is an ordinary one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ContainedFailure {
    /// The block that failed: the block instance id, as in `source` up to its first colon.
    pub block_id: String,
    /// The part of the block that failed, for example `multiviewer` inside a vision mixer.
    /// Absent when the whole block (or its input) is the part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
}

/// Why a WHIP Input session ended; see [`StromEvent::WhipSessionEnded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WhipSessionEndReason {
    /// The client sent a WHIP DELETE.
    ClientDelete,
    /// The session's ICE connection failed, disconnected or closed.
    IceFailed,
    /// The session produced no usable media for the inactivity timeout.
    IdleReaped,
    /// A new client took the slot of a session without usable media.
    Displaced,
    /// The session's flow stopped.
    FlowStopped,
    /// The session failed for another reason. Nothing sends this yet.
    Error,
}

/// How the write reported by [`StromEvent::TamsWriteFinished`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum TamsWriteResult {
    Complete,
    Failed,
}

impl StromEvent {
    /// Get a human-readable description of the event
    pub fn description(&self) -> String {
        match self {
            StromEvent::FlowCreated { flow_id } => format!("Flow {} created", flow_id),
            StromEvent::FlowUpdated { flow_id } => format!("Flow {} updated", flow_id),
            StromEvent::FlowDeleted { flow_id } => format!("Flow {} deleted", flow_id),
            StromEvent::FlowStarted { flow_id } => format!("Flow {} started", flow_id),
            StromEvent::FlowStopped { flow_id } => format!("Flow {} stopped", flow_id),
            StromEvent::FlowStateChanged { flow_id, state } => {
                format!("Flow {} state changed to {}", flow_id, state)
            }
            StromEvent::PipelineError {
                flow_id,
                error,
                source,
            } => {
                if let Some(src) = source {
                    format!("Pipeline error in flow {} from {}: {}", flow_id, src, error)
                } else {
                    format!("Pipeline error in flow {}: {}", flow_id, error)
                }
            }
            StromEvent::PipelineWarning {
                flow_id,
                warning,
                source,
                ..
            } => {
                if let Some(src) = source {
                    format!(
                        "Pipeline warning in flow {} from {}: {}",
                        flow_id, src, warning
                    )
                } else {
                    format!("Pipeline warning in flow {}: {}", flow_id, warning)
                }
            }
            StromEvent::PipelineInfo {
                flow_id,
                message,
                source,
            } => {
                if let Some(src) = source {
                    format!(
                        "Pipeline info in flow {} from {}: {}",
                        flow_id, src, message
                    )
                } else {
                    format!("Pipeline info in flow {}: {}", flow_id, message)
                }
            }
            StromEvent::PipelineEos { flow_id } => {
                format!("Pipeline {} reached end of stream", flow_id)
            }
            StromEvent::PropertyChanged {
                flow_id,
                element_id,
                property_name,
                value,
            } => {
                format!(
                    "Property {}.{} changed to {:?} in flow {}",
                    element_id, property_name, value, flow_id
                )
            }
            StromEvent::PadPropertyChanged {
                flow_id,
                element_id,
                pad_name,
                property_name,
                value,
            } => {
                format!(
                    "Pad property {}:{}:{} changed to {:?} in flow {}",
                    element_id, pad_name, property_name, value, flow_id
                )
            }
            StromEvent::Ping => "Ping".to_string(),
            StromEvent::MeterData {
                flow_id,
                element_id,
                rms,
                ..
            } => {
                format!(
                    "Meter data from {} in flow {} ({} channels)",
                    element_id,
                    flow_id,
                    rms.len()
                )
            }
            StromEvent::SpectrumData {
                flow_id,
                element_id,
                magnitudes,
                ..
            } => {
                let bands = magnitudes.first().map_or(0, |ch| ch.len());
                format!(
                    "Spectrum data from {} in flow {} ({} ch, {} bands)",
                    element_id,
                    flow_id,
                    magnitudes.len(),
                    bands
                )
            }
            StromEvent::LoudnessData {
                flow_id,
                element_id,
                momentary,
                integrated,
                ..
            } => {
                let i_str = integrated
                    .map(|v| format!("{:.1}", v))
                    .unwrap_or_else(|| "---".to_string());
                format!(
                    "Loudness data from {} in flow {}: M={:.1} LUFS, I={} LUFS",
                    element_id, flow_id, momentary, i_str
                )
            }
            StromEvent::AudioProcessorData {
                flow_id,
                element_id,
                output_short_term,
                agc_gain,
                ..
            } => {
                format!(
                    "Audio processor data from {} in flow {}: S={:.1} LUFS, AGC={:.1} dB",
                    element_id, flow_id, output_short_term, agc_gain
                )
            }
            StromEvent::LatencyData {
                flow_id,
                element_id,
                last_latency_us,
                average_latency_us,
            } => {
                format!(
                    "Latency data from {} in flow {}: last={:.2}ms, avg={:.2}ms",
                    element_id,
                    flow_id,
                    *last_latency_us as f64 / 1000.0,
                    *average_latency_us as f64 / 1000.0
                )
            }
            StromEvent::SystemStats(stats) => {
                format!(
                    "System stats: CPU {:.1}%, Memory {:.1}%, {} GPU(s)",
                    stats.cpu_usage,
                    (stats.used_memory as f64 / stats.total_memory as f64) * 100.0,
                    stats.gpu_stats.len()
                )
            }
            StromEvent::ThreadStats(stats) => {
                format!("Thread stats: {} active threads", stats.threads.len())
            }
            StromEvent::BlockHealthChanged {
                flow_id,
                block_id,
                status,
                detail,
                ..
            } => match status {
                BlockHealthStatus::Failed => format!(
                    "Block {} in flow {} stopped passing data: {}",
                    block_id,
                    flow_id,
                    detail.as_deref().unwrap_or("no detail")
                ),
                BlockHealthStatus::Ok => {
                    format!("Block {} in flow {} resumed", block_id, flow_id)
                }
            },
            StromEvent::QoSStats {
                flow_id,
                block_id,
                element_id,
                internal_element_type,
                event_count,
                avg_proportion,
                is_falling_behind,
                ..
            } => {
                let target = if let Some(block_id) = block_id {
                    if let Some(elem_type) = internal_element_type {
                        format!("block {} ({})", block_id, elem_type)
                    } else {
                        format!("block {}", block_id)
                    }
                } else {
                    format!("element {}", element_id)
                };

                if *is_falling_behind {
                    format!(
                        "QoS: {} in flow {} falling behind ({} events, avg proportion {:.3})",
                        target, flow_id, event_count, avg_proportion
                    )
                } else {
                    format!(
                        "QoS: {} in flow {} OK ({} events, avg proportion {:.3})",
                        target, flow_id, event_count, avg_proportion
                    )
                }
            }
            StromEvent::PtpStats {
                flow_id,
                synced,
                mean_path_delay_ns,
                clock_offset_ns,
                ..
            } => {
                let status = if *synced { "synced" } else { "not synced" };
                let delay = mean_path_delay_ns
                    .map(|ns| format!("{:.1}µs delay", ns as f64 / 1000.0))
                    .unwrap_or_default();
                let offset = clock_offset_ns
                    .map(|ns| format!("{:.1}µs offset", ns as f64 / 1000.0))
                    .unwrap_or_default();
                format!(
                    "PTP stats for flow {}: {} {} {}",
                    flow_id, status, delay, offset
                )
            }
            StromEvent::SourceOutputAvailable {
                source_flow_id,
                output_name,
                channel_name,
            } => {
                format!(
                    "Source output '{}' from flow {} available (channel: {})",
                    output_name, source_flow_id, channel_name
                )
            }
            StromEvent::SourceOutputUnavailable {
                source_flow_id,
                output_name,
            } => {
                format!(
                    "Source output '{}' from flow {} unavailable",
                    output_name, source_flow_id
                )
            }
            StromEvent::SubscriptionStatusChanged {
                consumer_flow_id,
                source_flow_id,
                output_name,
                connected,
            } => {
                let status = if *connected {
                    "connected"
                } else {
                    "disconnected"
                };
                format!(
                    "Subscription to '{}' from flow {} in flow {}: {}",
                    output_name, source_flow_id, consumer_flow_id, status
                )
            }
            StromEvent::StreamDiscovered {
                stream_id,
                name,
                source,
            } => {
                format!(
                    "Discovered AES67 stream '{}' ({}) via {}",
                    name, stream_id, source
                )
            }
            StromEvent::StreamUpdated { stream_id } => {
                format!("Updated AES67 stream {}", stream_id)
            }
            StromEvent::StreamRemoved { stream_id } => {
                format!("Removed AES67 stream {}", stream_id)
            }
            StromEvent::MediaPlayerPosition {
                flow_id,
                block_id,
                position_ns,
                duration_ns,
                current_file_index,
                total_files,
            } => {
                let pos_secs = *position_ns as f64 / 1_000_000_000.0;
                let dur_secs = *duration_ns as f64 / 1_000_000_000.0;
                format!(
                    "Media player {} in flow {}: {:.1}s / {:.1}s (file {}/{})",
                    block_id,
                    flow_id,
                    pos_secs,
                    dur_secs,
                    current_file_index + 1,
                    total_files
                )
            }
            StromEvent::MediaPlayerStateChanged {
                flow_id,
                block_id,
                state,
                current_file,
            } => {
                if let Some(file) = current_file {
                    format!(
                        "Media player {} in flow {} state: {} ({})",
                        block_id, flow_id, state, file
                    )
                } else {
                    format!(
                        "Media player {} in flow {} state: {}",
                        block_id, flow_id, state
                    )
                }
            }
            StromEvent::TransitionTriggered {
                flow_id,
                block_instance_id,
                from_input,
                to_input,
                transition_type,
                duration_ms,
            } => {
                format!(
                    "Transition {} triggered on {} in flow {}: {} -> {} ({}ms)",
                    transition_type, block_instance_id, flow_id, from_input, to_input, duration_ms
                )
            }
            StromEvent::AudioAnalyzerData {
                flow_id,
                element_id,
                waveform_l_min,
                vectorscope_l,
                ..
            } => {
                format!(
                    "Audio analyzer data from {} in flow {} ({} columns, {} vector pairs)",
                    element_id,
                    flow_id,
                    waveform_l_min.len() * 3 / 4,
                    vectorscope_l.len() * 3 / 4
                )
            }
            StromEvent::RecorderFileChanged {
                flow_id,
                block_id,
                filename,
                ..
            } => {
                format!(
                    "Recorder {} in flow {} writing: {}",
                    block_id, flow_id, filename
                )
            }
            StromEvent::RecorderAutoStop { flow_id, block_id } => {
                format!(
                    "Recorder {} in flow {} reached max duration, stopping flow",
                    block_id, flow_id
                )
            }
            StromEvent::TamsSegmentRegistered {
                flow_id,
                block_id,
                tams_flow_id,
                object_id: _,
                timerange,
            } => {
                format!(
                    "TAMS {} in flow {} registered segment {} on tams flow {}",
                    block_id, flow_id, timerange, tams_flow_id
                )
            }
            StromEvent::TamsError {
                flow_id,
                block_id,
                error,
            } => {
                format!("TAMS {} in flow {} error: {}", block_id, flow_id, error)
            }
            StromEvent::TamsWriteFinished {
                flow_id,
                block_id,
                tams_source_id: _,
                tams_flow_id,
                timerange,
                result,
                reason,
            } => {
                format!(
                    "TAMS {} in flow {} write {:?} on tams flow {}, timerange {}{}",
                    block_id,
                    flow_id,
                    result,
                    tams_flow_id,
                    timerange.as_deref().unwrap_or("none"),
                    reason
                        .as_deref()
                        .map(|r| format!(": {}", r))
                        .unwrap_or_default()
                )
            }
            StromEvent::BufferAgeWarning {
                flow_id,
                element_id,
                pad_name,
                age_ms,
                threshold_ms,
            } => {
                format!(
                    "Buffer age warning on {}:{} in flow {}: {}ms (threshold {}ms)",
                    element_id, pad_name, flow_id, age_ms, threshold_ms
                )
            }
            StromEvent::BufferAgeProbe {
                flow_id,
                probe_id,
                element_id,
                pad_name,
                age_ms,
                sample_number,
            } => {
                format!(
                    "Buffer age probe {} on {}:{} in flow {}: {}ms (sample #{})",
                    probe_id, element_id, pad_name, flow_id, age_ms, sample_number
                )
            }
            StromEvent::BufferAgeProbeActivated {
                flow_id,
                probe_id,
                element_id,
                pad_name,
            } => {
                format!(
                    "Buffer age probe {} activated on {}:{} in flow {}",
                    probe_id, element_id, pad_name, flow_id
                )
            }
            StromEvent::BufferAgeProbeDeactivated {
                flow_id,
                probe_id,
                reason,
            } => {
                format!(
                    "Buffer age probe {} deactivated in flow {}: {}",
                    probe_id, flow_id, reason
                )
            }
            StromEvent::VisionMixerStateChanged {
                flow_id,
                block_id,
                preview_input,
                program_input,
                preview_pip,
                program_pip,
            } => {
                let pvw = preview_pip
                    .map(|p| format!("pip:{}", p))
                    .or_else(|| preview_input.map(|i| format!("input:{}", i)))
                    .unwrap_or_else(|| "<none>".to_string());
                let pgm = program_pip
                    .map(|p| format!("pip:{}", p))
                    .or_else(|| program_input.map(|i| format!("input:{}", i)))
                    .unwrap_or_else(|| "<none>".to_string());
                format!(
                    "Vision mixer {} in flow {}: PVW={}, PGM={}",
                    block_id, flow_id, pvw, pgm
                )
            }
            StromEvent::VisionMixerPipChanged {
                flow_id,
                block_id,
                pip_index,
                zones,
                ..
            } => {
                format!(
                    "Vision mixer {} in flow {}: PiP {} changed ({} zones)",
                    block_id,
                    flow_id,
                    pip_index,
                    zones.len()
                )
            }
            StromEvent::VisionMixerDskChanged {
                flow_id,
                block_id,
                dsk,
                enabled,
            } => {
                format!(
                    "Vision mixer {} in flow {}: DSK {} {}",
                    block_id,
                    flow_id,
                    dsk,
                    if *enabled { "ON" } else { "OFF" }
                )
            }
            StromEvent::VisionMixerOverlayAlphaChanged {
                flow_id,
                block_id,
                alpha,
            } => {
                format!(
                    "Vision mixer {} in flow {}: overlay alpha {}",
                    block_id, flow_id, alpha
                )
            }
            StromEvent::VisionMixerFtbChanged {
                flow_id,
                block_id,
                active,
            } => {
                format!(
                    "Vision mixer {} in flow {}: FTB {}",
                    block_id,
                    flow_id,
                    if *active { "ON" } else { "OFF" }
                )
            }
            StromEvent::VisionMixerEffectChanged {
                flow_id,
                block_id,
                target,
                effect,
            } => {
                format!(
                    "Vision mixer {} in flow {}: effect '{}' on {}",
                    block_id,
                    flow_id,
                    effect.kind(),
                    target
                )
            }
            StromEvent::MediaDownloadProgress(job) => match &job.error {
                Some(error) => format!(
                    "Media download {} of {} to {}: {:?} ({})",
                    job.job_id, job.url, job.path, job.state, error
                ),
                None => format!(
                    "Media download {} of {} to {}: {:?}, {} bytes",
                    job.job_id, job.url, job.path, job.state, job.bytes
                ),
            },
            StromEvent::StingerCued {
                flow_id,
                block_id,
                index,
                ready,
                cue_ms,
            } => format!(
                "Vision mixer {} in flow {}: stinger clip {} {} in {} ms",
                block_id,
                flow_id,
                index,
                if *ready { "cued" } else { "failed to cue" },
                cue_ms
            ),
            StromEvent::StingerStarted {
                flow_id,
                block_id,
                file,
                variant,
                from_input,
                to_input,
                take_to_air_ms,
                ..
            } => format!(
                "Vision mixer {} in flow {}: {:?} stinger '{}' from input {} to {}, on air in {:.0} ms",
                block_id, flow_id, variant, file, from_input, to_input, take_to_air_ms
            ),
            StromEvent::StingerCompleted {
                flow_id,
                block_id,
                report,
            } => format!(
                "Vision mixer {} in flow {}: stinger '{}' done, {}/{} clip frames, {} late{}",
                block_id,
                flow_id,
                report.file,
                report.frames_arrived,
                report.frames_expected,
                report.frames_late,
                report
                    .warning
                    .as_ref()
                    .map(|w| format!(": {}", w))
                    .unwrap_or_default()
            ),
            StromEvent::StingerFailed {
                flow_id,
                block_id,
                reason,
                program_changed,
                ..
            } => format!(
                "Vision mixer {} in flow {}: stinger failed ({}){}",
                block_id,
                flow_id,
                reason,
                if *program_changed {
                    ", program changed without it"
                } else {
                    ""
                }
            ),
            StromEvent::MpegTsSrtAudioMap {
                flow_id,
                block_id,
                outputs,
            } => format!(
                "MPEG-TS/SRT input {} in flow {}: {} audio output(s) mapped, {} fallback",
                block_id,
                flow_id,
                outputs.len(),
                outputs.iter().filter(|o| o.fallback).count()
            ),
            StromEvent::WhipSessionStarted {
                flow_id,
                block_id,
                endpoint_id,
                session_id,
                slot,
            } => format!(
                "WHIP session {} started on endpoint {} (block {}, slot {}) in flow {}",
                session_id, endpoint_id, block_id, slot, flow_id
            ),
            StromEvent::WhipSessionEnded {
                flow_id,
                block_id,
                endpoint_id,
                session_id,
                slot,
                reason,
            } => format!(
                "WHIP session {} ended on endpoint {} (block {}, slot {}) in flow {}: {:?}",
                session_id, endpoint_id, block_id, slot, flow_id, reason
            ),
        }
    }

    // Three exhaustive (no-wildcard) accessors below: `event_type()`, `flow_id()`,
    // `is_high_frequency()`. Adding a variant requires updating all three; the compiler
    // enforces this.

    /// The event's stable wire name (the serde `type` tag). Kept in sync with the wire
    /// contract by the `event_type_matches_serde_wire_tag` test.
    pub fn event_type(&self) -> &'static str {
        match self {
            StromEvent::FlowCreated { .. } => "FlowCreated",
            StromEvent::FlowUpdated { .. } => "FlowUpdated",
            StromEvent::FlowDeleted { .. } => "FlowDeleted",
            StromEvent::FlowStarted { .. } => "FlowStarted",
            StromEvent::FlowStopped { .. } => "FlowStopped",
            StromEvent::FlowStateChanged { .. } => "FlowStateChanged",
            StromEvent::PipelineError { .. } => "PipelineError",
            StromEvent::PipelineWarning { .. } => "PipelineWarning",
            StromEvent::PipelineInfo { .. } => "PipelineInfo",
            StromEvent::PipelineEos { .. } => "PipelineEos",
            StromEvent::PropertyChanged { .. } => "PropertyChanged",
            StromEvent::PadPropertyChanged { .. } => "PadPropertyChanged",
            StromEvent::Ping => "Ping",
            StromEvent::MeterData { .. } => "MeterData",
            StromEvent::SpectrumData { .. } => "SpectrumData",
            StromEvent::LoudnessData { .. } => "LoudnessData",
            StromEvent::AudioProcessorData { .. } => "AudioProcessorData",
            StromEvent::LatencyData { .. } => "LatencyData",
            StromEvent::SystemStats(_) => "SystemStats",
            StromEvent::ThreadStats(_) => "ThreadStats",
            StromEvent::PtpStats { .. } => "PtpStats",
            StromEvent::SourceOutputAvailable { .. } => "SourceOutputAvailable",
            StromEvent::SourceOutputUnavailable { .. } => "SourceOutputUnavailable",
            StromEvent::SubscriptionStatusChanged { .. } => "SubscriptionStatusChanged",
            StromEvent::BlockHealthChanged { .. } => "BlockHealthChanged",
            StromEvent::QoSStats { .. } => "QoSStats",
            StromEvent::StreamDiscovered { .. } => "StreamDiscovered",
            StromEvent::StreamUpdated { .. } => "StreamUpdated",
            StromEvent::StreamRemoved { .. } => "StreamRemoved",
            StromEvent::MediaPlayerPosition { .. } => "MediaPlayerPosition",
            StromEvent::MediaPlayerStateChanged { .. } => "MediaPlayerStateChanged",
            StromEvent::TransitionTriggered { .. } => "TransitionTriggered",
            StromEvent::AudioAnalyzerData { .. } => "AudioAnalyzerData",
            StromEvent::RecorderFileChanged { .. } => "RecorderFileChanged",
            StromEvent::RecorderAutoStop { .. } => "RecorderAutoStop",
            StromEvent::TamsSegmentRegistered { .. } => "TamsSegmentRegistered",
            StromEvent::TamsError { .. } => "TamsError",
            StromEvent::TamsWriteFinished { .. } => "TamsWriteFinished",
            StromEvent::BufferAgeWarning { .. } => "BufferAgeWarning",
            StromEvent::BufferAgeProbe { .. } => "BufferAgeProbe",
            StromEvent::BufferAgeProbeActivated { .. } => "BufferAgeProbeActivated",
            StromEvent::BufferAgeProbeDeactivated { .. } => "BufferAgeProbeDeactivated",
            StromEvent::VisionMixerStateChanged { .. } => "VisionMixerStateChanged",
            StromEvent::VisionMixerPipChanged { .. } => "VisionMixerPipChanged",
            StromEvent::VisionMixerDskChanged { .. } => "VisionMixerDskChanged",
            StromEvent::VisionMixerOverlayAlphaChanged { .. } => "VisionMixerOverlayAlphaChanged",
            StromEvent::VisionMixerFtbChanged { .. } => "VisionMixerFtbChanged",
            StromEvent::VisionMixerEffectChanged { .. } => "VisionMixerEffectChanged",
            StromEvent::MediaDownloadProgress(_) => "MediaDownloadProgress",
            StromEvent::StingerCued { .. } => "StingerCued",
            StromEvent::StingerStarted { .. } => "StingerStarted",
            StromEvent::StingerCompleted { .. } => "StingerCompleted",
            StromEvent::StingerFailed { .. } => "StingerFailed",
            StromEvent::MpegTsSrtAudioMap { .. } => "MpegTsSrtAudioMap",
            StromEvent::WhipSessionStarted { .. } => "WhipSessionStarted",
            StromEvent::WhipSessionEnded { .. } => "WhipSessionEnded",
        }
    }

    /// The flow this event pertains to, if any. Roughly a third of variants — system-wide
    /// stats, AES67 stream discovery — are not scoped to a single flow and return `None`.
    ///
    /// Deliberately has no wildcard arm: adding a variant forces a decision here instead of
    /// silently falling through to `None`.
    pub fn flow_id(&self) -> Option<FlowId> {
        match self {
            StromEvent::FlowCreated { flow_id }
            | StromEvent::FlowUpdated { flow_id }
            | StromEvent::FlowDeleted { flow_id }
            | StromEvent::FlowStarted { flow_id }
            | StromEvent::FlowStopped { flow_id }
            | StromEvent::FlowStateChanged { flow_id, .. }
            | StromEvent::PipelineError { flow_id, .. }
            | StromEvent::PipelineWarning { flow_id, .. }
            | StromEvent::PipelineInfo { flow_id, .. }
            | StromEvent::PipelineEos { flow_id }
            | StromEvent::PropertyChanged { flow_id, .. }
            | StromEvent::PadPropertyChanged { flow_id, .. }
            | StromEvent::BlockHealthChanged { flow_id, .. }
            | StromEvent::MeterData { flow_id, .. }
            | StromEvent::SpectrumData { flow_id, .. }
            | StromEvent::LoudnessData { flow_id, .. }
            | StromEvent::AudioProcessorData { flow_id, .. }
            | StromEvent::LatencyData { flow_id, .. }
            | StromEvent::PtpStats { flow_id, .. }
            | StromEvent::QoSStats { flow_id, .. }
            | StromEvent::MediaPlayerPosition { flow_id, .. }
            | StromEvent::MediaPlayerStateChanged { flow_id, .. }
            | StromEvent::TransitionTriggered { flow_id, .. }
            | StromEvent::AudioAnalyzerData { flow_id, .. }
            | StromEvent::RecorderFileChanged { flow_id, .. }
            | StromEvent::RecorderAutoStop { flow_id, .. }
            | StromEvent::TamsSegmentRegistered { flow_id, .. }
            | StromEvent::TamsError { flow_id, .. }
            | StromEvent::TamsWriteFinished { flow_id, .. }
            | StromEvent::BufferAgeWarning { flow_id, .. }
            | StromEvent::BufferAgeProbe { flow_id, .. }
            | StromEvent::BufferAgeProbeActivated { flow_id, .. }
            | StromEvent::BufferAgeProbeDeactivated { flow_id, .. }
            | StromEvent::VisionMixerStateChanged { flow_id, .. }
            | StromEvent::VisionMixerPipChanged { flow_id, .. }
            | StromEvent::VisionMixerDskChanged { flow_id, .. }
            | StromEvent::VisionMixerOverlayAlphaChanged { flow_id, .. }
            | StromEvent::VisionMixerFtbChanged { flow_id, .. }
            | StromEvent::VisionMixerEffectChanged { flow_id, .. }
            | StromEvent::StingerCued { flow_id, .. }
            | StromEvent::StingerStarted { flow_id, .. }
            | StromEvent::StingerCompleted { flow_id, .. }
            | StromEvent::StingerFailed { flow_id, .. }
            | StromEvent::MpegTsSrtAudioMap { flow_id, .. }
            | StromEvent::WhipSessionStarted { flow_id, .. }
            | StromEvent::WhipSessionEnded { flow_id, .. } => Some(*flow_id),

            // These only carry a source-side flow id (the flow publishing the output).
            StromEvent::SourceOutputAvailable { source_flow_id, .. }
            | StromEvent::SourceOutputUnavailable { source_flow_id, .. } => Some(*source_flow_id),

            // Carries both a consumer and a source flow id; the consuming flow is the one
            // this event is "about" from an operator's perspective (its subscription state
            // changed), so it wins as the primary id.
            StromEvent::SubscriptionStatusChanged {
                consumer_flow_id, ..
            } => Some(*consumer_flow_id),

            StromEvent::Ping
            | StromEvent::SystemStats(_)
            | StromEvent::ThreadStats(_)
            | StromEvent::StreamDiscovered { .. }
            | StromEvent::StreamUpdated { .. }
            | StromEvent::StreamRemoved { .. }
            | StromEvent::MediaDownloadProgress(_) => None,
        }
    }

    /// Whether this event is chatty enough that logging or forwarding it by default would
    /// flood output — either because a single instance fires many times per second, or
    /// because it fans out per connection, element, or flow even at a modest tick rate.
    ///
    /// Single source of truth for this classification — do not hand-maintain a second list
    /// elsewhere. Deliberately has no wildcard arm: adding a variant forces a decision here.
    pub fn is_high_frequency(&self) -> bool {
        match self {
            StromEvent::MeterData { .. }
            | StromEvent::SpectrumData { .. }
            | StromEvent::LoudnessData { .. }
            | StromEvent::AudioProcessorData { .. }
            | StromEvent::LatencyData { .. }
            | StromEvent::SystemStats(_)
            | StromEvent::ThreadStats(_)
            | StromEvent::PtpStats { .. }
            | StromEvent::QoSStats { .. }
            | StromEvent::AudioAnalyzerData { .. }
            | StromEvent::MediaPlayerPosition { .. }
            | StromEvent::BufferAgeProbe { .. } => true,

            // Progress ticks repeat several times a second per job; the final
            // state of a download is a lifecycle event.
            StromEvent::MediaDownloadProgress(job) => !job.state.is_finished(),

            StromEvent::FlowCreated { .. }
            | StromEvent::FlowUpdated { .. }
            | StromEvent::FlowDeleted { .. }
            | StromEvent::FlowStarted { .. }
            | StromEvent::FlowStopped { .. }
            | StromEvent::FlowStateChanged { .. }
            | StromEvent::PipelineError { .. }
            | StromEvent::PipelineWarning { .. }
            | StromEvent::PipelineInfo { .. }
            | StromEvent::PipelineEos { .. }
            | StromEvent::PropertyChanged { .. }
            | StromEvent::PadPropertyChanged { .. }
            | StromEvent::Ping
            | StromEvent::SourceOutputAvailable { .. }
            | StromEvent::SourceOutputUnavailable { .. }
            | StromEvent::SubscriptionStatusChanged { .. }
            | StromEvent::BlockHealthChanged { .. }
            | StromEvent::StreamDiscovered { .. }
            | StromEvent::StreamUpdated { .. }
            | StromEvent::StreamRemoved { .. }
            | StromEvent::MediaPlayerStateChanged { .. }
            | StromEvent::TransitionTriggered { .. }
            | StromEvent::RecorderFileChanged { .. }
            | StromEvent::RecorderAutoStop { .. }
            | StromEvent::TamsSegmentRegistered { .. }
            | StromEvent::TamsError { .. }
            | StromEvent::TamsWriteFinished { .. }
            | StromEvent::BufferAgeWarning { .. }
            | StromEvent::BufferAgeProbeActivated { .. }
            | StromEvent::BufferAgeProbeDeactivated { .. }
            | StromEvent::VisionMixerStateChanged { .. }
            | StromEvent::VisionMixerPipChanged { .. }
            | StromEvent::VisionMixerDskChanged { .. }
            | StromEvent::VisionMixerOverlayAlphaChanged { .. }
            | StromEvent::VisionMixerFtbChanged { .. }
            | StromEvent::VisionMixerEffectChanged { .. }
            | StromEvent::StingerCued { .. }
            | StromEvent::StingerStarted { .. }
            | StromEvent::StingerCompleted { .. }
            | StromEvent::StingerFailed { .. }
            | StromEvent::MpegTsSrtAudioMap { .. }
            | StromEvent::WhipSessionStarted { .. }
            | StromEvent::WhipSessionEnded { .. } => false,
        }
    }
}

#[cfg(test)]
mod event_accessor_tests {
    use super::*;

    fn flow_id() -> FlowId {
        FlowId::nil()
    }

    #[test]
    fn event_type_matches_serde_wire_tag() {
        let event = StromEvent::FlowCreated { flow_id: flow_id() };
        assert_eq!(event.event_type(), "FlowCreated");

        let event = StromEvent::PipelineError {
            flow_id: flow_id(),
            error: "boom".to_string(),
            source: None,
        };
        assert_eq!(event.event_type(), "PipelineError");

        let event = StromEvent::Ping;
        assert_eq!(event.event_type(), "Ping");
    }

    #[test]
    fn flow_bearing_variants_return_their_flow_id() {
        let id = flow_id();
        assert_eq!(StromEvent::FlowCreated { flow_id: id }.flow_id(), Some(id));
        assert_eq!(
            StromEvent::PipelineError {
                flow_id: id,
                error: "boom".to_string(),
                source: None,
            }
            .flow_id(),
            Some(id)
        );
        assert_eq!(
            StromEvent::RecorderAutoStop {
                flow_id: id,
                block_id: "rec0".to_string(),
            }
            .flow_id(),
            Some(id)
        );
    }

    #[test]
    fn dual_flow_id_variants_pick_the_documented_side() {
        let source_id = FlowId::from(uuid::Uuid::from_u128(1));
        let consumer_id = FlowId::from(uuid::Uuid::from_u128(2));

        assert_eq!(
            StromEvent::SourceOutputAvailable {
                source_flow_id: source_id,
                output_name: "out".to_string(),
                channel_name: "ch".to_string(),
            }
            .flow_id(),
            Some(source_id)
        );

        assert_eq!(
            StromEvent::SubscriptionStatusChanged {
                consumer_flow_id: consumer_id,
                source_flow_id: source_id,
                output_name: "out".to_string(),
                connected: true,
            }
            .flow_id(),
            Some(consumer_id)
        );
    }

    #[test]
    fn non_flow_variants_return_none() {
        assert_eq!(StromEvent::Ping.flow_id(), None);
        assert_eq!(
            StromEvent::StreamDiscovered {
                stream_id: "s1".to_string(),
                name: "n".to_string(),
                source: "sap".to_string(),
            }
            .flow_id(),
            None
        );
    }

    /// One instance of every `StromEvent` variant, so `event_type()` can be checked against
    /// all of them at once instead of a hand-picked sample — this is the test the maintainer
    /// asked for, kept exhaustive without hand-maintaining a match here: adding a variant
    /// without adding it to this list just makes the list shorter than the enum, which the
    /// count assertion below catches.
    fn one_of_each_variant() -> Vec<StromEvent> {
        use crate::effects::{EffectTarget, VideoEffect};
        use crate::mediaplayer::PlayerState;
        use crate::system_monitor::SystemStats;
        use crate::thread_stats::ThreadStats;

        let id = flow_id();
        vec![
            StromEvent::FlowCreated { flow_id: id },
            StromEvent::FlowUpdated { flow_id: id },
            StromEvent::FlowDeleted { flow_id: id },
            StromEvent::FlowStarted { flow_id: id },
            StromEvent::FlowStopped { flow_id: id },
            StromEvent::FlowStateChanged {
                flow_id: id,
                state: "playing".to_string(),
            },
            StromEvent::PipelineError {
                flow_id: id,
                error: "boom".to_string(),
                source: None,
            },
            StromEvent::PipelineWarning {
                flow_id: id,
                warning: "careful".to_string(),
                source: None,
                contained: None,
            },
            StromEvent::PipelineInfo {
                flow_id: id,
                message: "fyi".to_string(),
                source: None,
            },
            StromEvent::PipelineEos { flow_id: id },
            StromEvent::PropertyChanged {
                flow_id: id,
                element_id: "e0".to_string(),
                property_name: "p".to_string(),
                value: crate::element::PropertyValue::Bool(true),
            },
            StromEvent::PadPropertyChanged {
                flow_id: id,
                element_id: "e0".to_string(),
                pad_name: "sink".to_string(),
                property_name: "p".to_string(),
                value: crate::element::PropertyValue::Bool(true),
            },
            StromEvent::Ping,
            StromEvent::MeterData {
                flow_id: id,
                element_id: "level0".to_string(),
                rms: vec![],
                peak: vec![],
                decay: vec![],
            },
            StromEvent::SpectrumData {
                flow_id: id,
                element_id: "spec0".to_string(),
                magnitudes: vec![],
            },
            StromEvent::LoudnessData {
                flow_id: id,
                element_id: "loud0".to_string(),
                momentary: -20.0,
                shortterm: None,
                integrated: None,
                loudness_range: None,
                true_peak: vec![],
            },
            StromEvent::AudioProcessorData {
                flow_id: id,
                element_id: "proc0".to_string(),
                input_momentary: -23.0,
                input_short_term: -23.0,
                output_momentary: -23.0,
                output_short_term: -23.0,
                output_integrated: -23.0,
                input_true_peak: -2.0,
                output_true_peak: -3.0,
                agc_gain: 0.0,
                band_gain_reduction: vec![0.0; 4],
                limiter_gain_reduction: 0.0,
                spike_events: 0,
                band_expander_gain_reduction: vec![0.0; 4],
                bass_clip_gain_reduction: 0.0,
                clip_depth: -200.0,
                loudness_deficit: 0.0,
                budget_excess: 0.0,
                governor_state: crate::audioprocessor::AudioProcessorGovernorState::Free,
            },
            StromEvent::LatencyData {
                flow_id: id,
                element_id: "lat0".to_string(),
                last_latency_us: 0,
                average_latency_us: 0,
            },
            StromEvent::SystemStats(SystemStats {
                cpu_usage: 0.0,
                num_cores: 1,
                total_memory: 0,
                used_memory: 0,
                gpu_stats: vec![],
                gl_renderer: None,
                timestamp: 0,
            }),
            StromEvent::ThreadStats(ThreadStats {
                threads: vec![],
                timestamp: 0,
            }),
            StromEvent::PtpStats {
                flow_id: id,
                domain: 0,
                synced: false,
                mean_path_delay_ns: None,
                clock_offset_ns: None,
                r_squared: None,
                clock_rate: None,
                grandmaster_id: None,
                master_id: None,
            },
            StromEvent::SourceOutputAvailable {
                source_flow_id: id,
                output_name: "out".to_string(),
                channel_name: "ch".to_string(),
            },
            StromEvent::SourceOutputUnavailable {
                source_flow_id: id,
                output_name: "out".to_string(),
            },
            StromEvent::SubscriptionStatusChanged {
                consumer_flow_id: id,
                source_flow_id: id,
                output_name: "out".to_string(),
                connected: true,
            },
            StromEvent::BlockHealthChanged {
                flow_id: id,
                block_id: "b0".to_string(),
                status: BlockHealthStatus::Failed,
                detail: None,
                causes: Vec::new(),
            },
            StromEvent::QoSStats {
                flow_id: id,
                block_id: None,
                element_id: "e0".to_string(),
                element_name: "e0".to_string(),
                internal_element_type: None,
                event_count: 0,
                avg_proportion: 1.0,
                min_proportion: 1.0,
                max_proportion: 1.0,
                avg_jitter: 0,
                total_processed: 0,
                is_falling_behind: false,
            },
            StromEvent::StreamDiscovered {
                stream_id: "s1".to_string(),
                name: "n".to_string(),
                source: "sap".to_string(),
            },
            StromEvent::StreamUpdated {
                stream_id: "s1".to_string(),
            },
            StromEvent::StreamRemoved {
                stream_id: "s1".to_string(),
            },
            StromEvent::MediaPlayerPosition {
                flow_id: id,
                block_id: "mp0".to_string(),
                position_ns: 0,
                duration_ns: 0,
                current_file_index: 0,
                total_files: 1,
            },
            StromEvent::MediaPlayerStateChanged {
                flow_id: id,
                block_id: "mp0".to_string(),
                state: PlayerState::Playing,
                current_file: None,
            },
            StromEvent::TransitionTriggered {
                flow_id: id,
                block_instance_id: "mix0".to_string(),
                from_input: 0,
                to_input: 1,
                transition_type: "cut".to_string(),
                duration_ms: 0,
            },
            StromEvent::AudioAnalyzerData {
                flow_id: id,
                element_id: "an0".to_string(),
                waveform_l_min: String::new(),
                waveform_l_max: String::new(),
                waveform_r_min: String::new(),
                waveform_r_max: String::new(),
                vectorscope_l: String::new(),
                vectorscope_r: String::new(),
            },
            StromEvent::RecorderFileChanged {
                flow_id: id,
                block_id: "rec0".to_string(),
                filename: "out.mp4".to_string(),
                start_running_time_ns: Some(1_000_000_000),
                start_utc_us: Some(1_790_000_000_000_000),
            },
            StromEvent::RecorderAutoStop {
                flow_id: id,
                block_id: "rec0".to_string(),
            },
            StromEvent::TamsSegmentRegistered {
                flow_id: id,
                block_id: "tams0".to_string(),
                tams_flow_id: "tf0".to_string(),
                object_id: "bucket/key".to_string(),
                timerange: "[0:0_1:0)".to_string(),
            },
            StromEvent::TamsError {
                flow_id: id,
                block_id: "tams0".to_string(),
                error: "boom".to_string(),
            },
            StromEvent::TamsWriteFinished {
                flow_id: id,
                block_id: "tams0".to_string(),
                tams_source_id: "ts0".to_string(),
                tams_flow_id: "tf0".to_string(),
                timerange: None,
                result: TamsWriteResult::Failed,
                reason: Some("boom".to_string()),
            },
            StromEvent::BufferAgeWarning {
                flow_id: id,
                element_id: "e0".to_string(),
                pad_name: "sink".to_string(),
                age_ms: 0,
                threshold_ms: 0,
            },
            StromEvent::BufferAgeProbe {
                flow_id: id,
                probe_id: "p0".to_string(),
                element_id: "e0".to_string(),
                pad_name: "sink".to_string(),
                age_ms: 0,
                sample_number: 0,
            },
            StromEvent::BufferAgeProbeActivated {
                flow_id: id,
                probe_id: "p0".to_string(),
                element_id: "e0".to_string(),
                pad_name: "sink".to_string(),
            },
            StromEvent::BufferAgeProbeDeactivated {
                flow_id: id,
                probe_id: "p0".to_string(),
                reason: "manual".to_string(),
            },
            StromEvent::VisionMixerStateChanged {
                flow_id: id,
                block_id: "mix0".to_string(),
                preview_input: Some(0),
                program_input: Some(1),
                preview_pip: None,
                program_pip: None,
            },
            StromEvent::VisionMixerPipChanged {
                flow_id: id,
                block_id: "mix0".to_string(),
                pip_index: 0,
                bg: Some(1),
                zones: vec![],
                transforms: PipTransforms::new(),
            },
            StromEvent::VisionMixerDskChanged {
                flow_id: id,
                block_id: "mix0".to_string(),
                dsk: 1,
                enabled: true,
            },
            StromEvent::VisionMixerOverlayAlphaChanged {
                flow_id: id,
                block_id: "mix0".to_string(),
                alpha: 0.5,
            },
            StromEvent::VisionMixerFtbChanged {
                flow_id: id,
                block_id: "mix0".to_string(),
                active: false,
            },
            StromEvent::VisionMixerEffectChanged {
                flow_id: id,
                block_id: "mix0".to_string(),
                target: EffectTarget::Master,
                effect: VideoEffect::None,
            },
            StromEvent::StingerCued {
                flow_id: id,
                block_id: "mix0".to_string(),
                index: 0,
                ready: true,
                cue_ms: 12,
            },
            StromEvent::StingerStarted {
                flow_id: id,
                block_id: "mix0".to_string(),
                take_id: 1,
                index: 0,
                file: "sting.mkv".to_string(),
                variant: crate::stinger::StingerVariant::TrackMatte,
                downgraded_from: None,
                from_input: 0,
                to_input: 1,
                take_to_air_ms: 120.0,
                duration_ms: 1500,
            },
            StromEvent::StingerCompleted {
                flow_id: id,
                block_id: "mix0".to_string(),
                report: crate::stinger::StingerTakeReport {
                    take_id: 1,
                    index: 0,
                    file: "sting.mkv".to_string(),
                    variant: crate::stinger::StingerVariant::Classic,
                    downgraded_from: Some(crate::stinger::StingerVariant::TrackMatte),
                    from_input: 0,
                    to_input: 1,
                    take_to_air_ms: 120.0,
                    cue_ms: None,
                    duration_ms: 1500,
                    cut_point_ms: Some(700),
                    frames_expected: 45,
                    frames_arrived: 45,
                    frames_late: 0,
                    worst_margin_ms: Some(40.0),
                    warning: None,
                },
            },
            StromEvent::StingerFailed {
                flow_id: id,
                block_id: "mix0".to_string(),
                take_id: Some(2),
                reason: "clip missing".to_string(),
                program_changed: true,
            },
            StromEvent::MpegTsSrtAudioMap {
                flow_id: id,
                block_id: "tsin".to_string(),
                outputs: vec![
                    AudioOutputMapping {
                        pid: Some(0x41),
                        fallback: false,
                    },
                    AudioOutputMapping {
                        pid: None,
                        fallback: true,
                    },
                ],
            },
            StromEvent::WhipSessionStarted {
                flow_id: id,
                block_id: "whip".to_string(),
                endpoint_id: "whip-0".to_string(),
                session_id: "session".to_string(),
                slot: 0,
            },
            StromEvent::WhipSessionEnded {
                flow_id: id,
                block_id: "whip".to_string(),
                endpoint_id: "whip-0".to_string(),
                session_id: "session".to_string(),
                slot: 0,
                reason: WhipSessionEndReason::ClientDelete,
            },
        ]
    }

    #[test]
    fn an_event_with_a_cause_kind_this_build_does_not_know_still_reads() {
        let event = r#"{"type":"BlockHealthChanged","data":{
            "flow_id":"00000000-0000-0000-0000-000000000000",
            "block_id":"whip","status":"failed","detail":null,
            "causes":[{"kind":"a_later_kind","slot":0}]}}"#;
        match serde_json::from_str::<StromEvent>(event).expect("event should read") {
            StromEvent::BlockHealthChanged { causes, .. } => {
                assert_eq!(causes, vec![BlockHealthCause::Unknown]);
            }
            other => panic!("read as {}", other.event_type()),
        }
    }

    #[test]
    fn every_variant_event_type_matches_its_serde_wire_tag() {
        let events = one_of_each_variant();

        let variant_count = 55;
        assert_eq!(
            events.len(),
            variant_count,
            "one_of_each_variant() is out of sync with StromEvent — update it alongside new variants"
        );

        for event in &events {
            let wire_tag = serde_json::to_value(event)
                .unwrap()
                .get("type")
                .unwrap()
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                event.event_type(),
                wire_tag,
                "event_type() disagrees with the serde wire tag for {event:?}"
            );
        }
    }

    #[test]
    fn whip_session_end_reasons_are_snake_case_on_the_wire() {
        use WhipSessionEndReason::*;
        for (reason, wire) in [
            (ClientDelete, "client_delete"),
            (IceFailed, "ice_failed"),
            (IdleReaped, "idle_reaped"),
            (Displaced, "displaced"),
            (FlowStopped, "flow_stopped"),
            (Error, "error"),
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), wire);
        }
    }

    #[test]
    fn mpegts_srt_audio_map_wire_shape() {
        let event = StromEvent::MpegTsSrtAudioMap {
            flow_id: flow_id(),
            block_id: "tsin".to_string(),
            outputs: vec![
                AudioOutputMapping {
                    pid: Some(65),
                    fallback: false,
                },
                AudioOutputMapping {
                    pid: None,
                    fallback: true,
                },
            ],
        };
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["type"], "MpegTsSrtAudioMap");
        assert_eq!(wire["data"]["block_id"], "tsin");
        assert_eq!(wire["data"]["outputs"][0]["pid"], 65);
        assert_eq!(wire["data"]["outputs"][0]["fallback"], false);
        assert!(wire["data"]["outputs"][1]["pid"].is_null());
        assert_eq!(wire["data"]["outputs"][1]["fallback"], true);
        assert_eq!(event.flow_id(), Some(flow_id()));
        assert!(!event.is_high_frequency());

        let back: StromEvent = serde_json::from_value(wire).unwrap();
        assert_eq!(back.event_type(), "MpegTsSrtAudioMap");
    }

    #[test]
    fn high_frequency_classification_matches_known_variants() {
        assert!(StromEvent::MeterData {
            flow_id: flow_id(),
            element_id: "level0".to_string(),
            rms: vec![],
            peak: vec![],
            decay: vec![],
        }
        .is_high_frequency());

        assert!(!StromEvent::FlowCreated { flow_id: flow_id() }.is_high_frequency());
        assert!(!StromEvent::Ping.is_high_frequency());
    }

    fn media_download_event(state: crate::media_download::MediaDownloadState) -> StromEvent {
        StromEvent::MediaDownloadProgress(crate::media_download::MediaDownloadJob {
            job_id: "job".to_string(),
            url: "https://example.com/clip.mp4".to_string(),
            directory: String::new(),
            filename: "clip.mp4".to_string(),
            path: "clip.mp4".to_string(),
            bytes: 10,
            total: Some(20),
            state,
            error: None,
        })
    }

    #[test]
    fn media_download_progress_is_tagged_and_classified() {
        use crate::media_download::MediaDownloadState;

        let progress = media_download_event(MediaDownloadState::Downloading);
        let wire = serde_json::to_value(&progress).unwrap();
        assert_eq!(wire["type"], "MediaDownloadProgress");
        assert_eq!(wire["data"]["state"], "downloading");
        assert_eq!(progress.event_type(), "MediaDownloadProgress");
        assert_eq!(progress.flow_id(), None);
        // Ticks are chatty; the final state is a lifecycle event.
        assert!(progress.is_high_frequency());
        assert!(!media_download_event(MediaDownloadState::Done).is_high_frequency());
        assert!(!media_download_event(MediaDownloadState::Failed).is_high_frequency());
    }
}

#[cfg(test)]
mod contained_warning_tests {
    use super::*;

    fn warning(contained: Option<ContainedFailure>) -> StromEvent {
        StromEvent::PipelineWarning {
            flow_id: FlowId::nil(),
            warning: "careful".to_string(),
            source: Some("mixer:guard_0".to_string()),
            contained,
        }
    }

    /// A warning from a server or a recording from before the field existed has
    /// no `contained` key and must still decode, with the field `None`.
    #[test]
    fn a_warning_without_the_field_deserialises() {
        let json = r#"{"type":"PipelineWarning","data":{"flow_id":"00000000-0000-0000-0000-000000000000","warning":"careful","source":"queue0"}}"#;
        match serde_json::from_str::<StromEvent>(json).unwrap() {
            StromEvent::PipelineWarning {
                warning,
                source,
                contained,
                ..
            } => {
                assert_eq!(warning, "careful");
                assert_eq!(source.as_deref(), Some("queue0"));
                assert_eq!(contained, None);
            }
            other => panic!("not a PipelineWarning: {other:?}"),
        }
    }

    #[test]
    fn a_warning_with_the_field_round_trips() {
        for part in [None, Some("multiviewer".to_string())] {
            let event = warning(Some(ContainedFailure {
                block_id: "mixer".to_string(),
                part: part.clone(),
            }));
            let json = serde_json::to_string(&event).unwrap();
            match serde_json::from_str::<StromEvent>(&json).unwrap() {
                StromEvent::PipelineWarning {
                    contained: Some(contained),
                    ..
                } => {
                    assert_eq!(contained.block_id, "mixer");
                    assert_eq!(contained.part, part);
                }
                other => panic!("the field did not round-trip: {other:?} from {json}"),
            }
        }
    }

    /// The change is additive: with the field `None` the JSON is what it was
    /// before the field existed, byte for byte.
    #[test]
    fn a_warning_without_the_field_serialises_as_before() {
        let json = serde_json::to_string(&warning(None)).unwrap();
        assert_eq!(
            json,
            r#"{"type":"PipelineWarning","data":{"flow_id":"00000000-0000-0000-0000-000000000000","warning":"careful","source":"mixer:guard_0"}}"#
        );
        assert!(!json.contains("contained"));
    }

    /// The part is optional inside the field too.
    #[test]
    fn the_field_on_the_wire() {
        let value = serde_json::to_value(warning(Some(ContainedFailure {
            block_id: "mixer".to_string(),
            part: Some("multiviewer".to_string()),
        })))
        .unwrap();
        assert_eq!(value["data"]["contained"]["block_id"], "mixer");
        assert_eq!(value["data"]["contained"]["part"], "multiviewer");

        let value = serde_json::to_value(warning(Some(ContainedFailure {
            block_id: "mixer".to_string(),
            part: None,
        })))
        .unwrap();
        assert_eq!(value["data"]["contained"]["block_id"], "mixer");
        assert!(value["data"]["contained"].get("part").is_none());
    }
}
