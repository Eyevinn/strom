//! GStreamer pipeline management.

mod bus;
mod construction;
pub(crate) use construction::drop_upstream_qos_events;
pub(crate) mod effects;
mod health;
mod lifecycle;
pub(crate) use lifecycle::STOP_DRAIN_TIMEOUT;
pub use lifecycle::{set_pipeline_null, StopDrainOutcome, StopDrains};
mod linking;
pub(crate) mod properties;
mod srt;
mod start_errors;
mod state;
mod warning_gate;
mod webrtc;

use crate::events::EventBroadcaster;
use crate::gst::thread_priority::ThreadPriorityState;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_net as gst_net;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use strom_types::{BlockDefinition, BlockInstance, FlowId, Link, PipelineState, PropertyValue};
use thiserror::Error;
use tracing::{debug, error, warn};

/// Result of processing links with automatic tee insertion.
struct ProcessedLinks {
    /// Final list of links (including links to/from tees)
    links: Vec<Link>,
    /// Map of tee element IDs to their source spec (element:pad they're connected to)
    tees: HashMap<String, String>,
}

/// Links after the consumers of a vision mixer's outputs got a guard each.
struct GuardedLinks {
    /// The links, with `mixer_out -> guard` and `guard -> consumer` in place of
    /// `mixer_out -> consumer`
    links: Vec<Link>,
    /// Element ids of the guards to create
    guards: Vec<String>,
    /// The ids in `guards` that also contain `FLUSHING` from their consumer:
    /// the guards at the outputs of the audio mixer (#933)
    contain_flushing: Vec<String>,
}

/// Aggregated QoS statistics for a single element.
#[derive(Debug, Clone)]
struct ElementQoSStats {
    event_count: u64,
    sum_proportion: f64,
    min_proportion: f64,
    max_proportion: f64,
    sum_jitter: i64,
    total_processed: u64,
}

impl ElementQoSStats {
    fn new() -> Self {
        Self {
            event_count: 0,
            sum_proportion: 0.0,
            min_proportion: f64::MAX,
            max_proportion: f64::MIN,
            sum_jitter: 0,
            total_processed: 0,
        }
    }

    fn add_event(&mut self, proportion: f64, jitter: i64, processed: u64) {
        self.event_count = self.event_count.saturating_add(1);
        self.sum_proportion += proportion;
        self.min_proportion = self.min_proportion.min(proportion);
        self.max_proportion = self.max_proportion.max(proportion);
        // Saturating add: QoS jitter values can be huge when the pipeline clock is
        // NTP/TAI (time since 1900/1970 in ns), and the running sum may overflow i64.
        self.sum_jitter = self.sum_jitter.saturating_add(jitter);
        self.total_processed = processed; // Keep the latest value
    }

    fn avg_proportion(&self) -> f64 {
        if self.event_count > 0 {
            self.sum_proportion / self.event_count as f64
        } else {
            0.0
        }
    }

    fn avg_jitter(&self) -> i64 {
        if self.event_count > 0 {
            self.sum_jitter / self.event_count as i64
        } else {
            0
        }
    }
}

/// QoS statistics aggregator (collects QoS events and broadcasts periodically).
#[derive(Debug, Clone)]
struct QoSAggregator {
    stats: Arc<Mutex<HashMap<String, ElementQoSStats>>>,
}

impl QoSAggregator {
    fn new() -> Self {
        Self {
            stats: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn add_event(&self, element_name: String, proportion: f64, jitter: i64, processed: u64) {
        let mut stats = self.stats.lock().unwrap();
        stats
            .entry(element_name)
            .or_insert_with(ElementQoSStats::new)
            .add_event(proportion, jitter, processed);
    }

    fn extract_and_reset(&self) -> HashMap<String, ElementQoSStats> {
        let mut stats = self.stats.lock().unwrap();
        std::mem::take(&mut *stats)
    }
}

#[derive(Error, Debug)]
pub enum PipelineError {
    #[error("GStreamer error: {0}")]
    GStreamer(#[from] gst::glib::Error),

    #[error("GStreamer boolean error: {0}")]
    BoolError(#[from] gst::glib::BoolError),

    #[error("Element not found: {0}")]
    ElementNotFound(String),

    #[error("Failed to create element: {0}")]
    ElementCreation(String),

    #[error("Failed to link elements: {0} -> {1}")]
    LinkError(String, String),

    #[error("Invalid property value for {element}.{property}: {reason}")]
    InvalidProperty {
        element: String,
        property: String,
        reason: String,
    },

    #[error("Pipeline state change failed: {0}")]
    StateChange(String),

    #[error("Invalid flow: {0}")]
    InvalidFlow(String),

    #[error("Flow not found: {0}")]
    FlowNotFound(String),

    /// The flow exists, or might, but has no running pipeline.
    #[error("Flow not running: {0}")]
    FlowNotRunning(String),

    #[error("Property {property} on element {element} cannot be changed in {state:?} state")]
    PropertyNotMutable {
        element: String,
        property: String,
        state: PipelineState,
    },

    #[error("Pad not found: {element}:{pad}")]
    PadNotFound { element: String, pad: String },

    #[error("Transition error: {0}")]
    TransitionError(String),

    #[error("Thumbnail capture error: {0}")]
    ThumbnailCapture(String),

    #[error("Endpoint conflict: {0}")]
    EndpointConflict(String),

    /// The request was made against state that has changed since the client
    /// read it (a stinger library edited by someone else).
    #[error("{0}")]
    Conflict(String),
}

/// Manages a single GStreamer pipeline for a flow.
pub struct PipelineManager {
    flow_id: FlowId,
    flow_name: String,
    pipeline: gst::Pipeline,
    elements: HashMap<String, gst::Element>,
    events: EventBroadcaster,
    /// Pending links that couldn't be made because source pads don't exist yet (dynamic pads)
    pending_links: Vec<Link>,
    /// Links the linker has given up on, read by the block health scan
    unformed_links: health::UnformedLinks,
    /// Flow properties (clock configuration, etc.)
    properties: strom_types::flow::FlowProperties,
    /// Pad properties to apply after pads are created (element_id -> (pad_name -> properties))
    pad_properties: HashMap<String, HashMap<String, HashMap<String, PropertyValue>>>,
    /// Block-specific bus message handler IDs (allows blocks to register their own bus message handlers)
    block_message_handlers: Vec<gst::glib::SignalHandlerId>,
    /// Bus errors posted since `start()` began, put in the error of a failed
    /// start (#1362). Collected by its own handler, disconnected with the others.
    start_errors: start_errors::StartErrorLog,
    /// Number of `add_signal_watch()` calls made on the flow bus, counted at
    /// the call site. `remove_signal_watch()` is ref-counted and one call past
    /// the matching add is a GStreamer CRITICAL, so the removes are driven by
    /// this rather than by the handler count — a block may register a message
    /// handler without taking a watch of its own.
    bus_signal_watches: usize,
    /// Bus message handler connection functions from blocks (called when pipeline starts)
    block_message_connect_fns: Vec<crate::blocks::BusMessageConnectFn>,
    /// Element signal setup functions from blocks (called when pipeline starts)
    element_setup_fns: Vec<crate::blocks::ElementSetupFn>,
    /// Stop drain functions from blocks (run when the pipeline is stopped)
    stop_drain_fns: Vec<crate::blocks::StopDrainFn>,
    /// The absolute-timestamp clock warning `configure_clock` logged at the last
    /// start, kept so a test can see the flow-start check ran.
    absolute_pts_warning: Option<String>,
    /// Set when a stop begins. The bus handler then does not report an EOS
    /// as the flow ending on its own: a stop drain may cause one.
    stopping: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set by the bus handler on an EOS of the whole pipeline. Stop drains
    /// are skipped for a flow that already ended: there is no data left to
    /// drain. An error alone does not set it, since a flow can keep running
    /// after one.
    flow_ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Thread priority state tracker (tracks whether priority was successfully set)
    thread_priority_state: Option<ThreadPriorityState>,
    /// Thread registry for tracking streaming threads (optional, for CPU monitoring)
    thread_registry: Option<crate::thread_registry::ThreadRegistry>,
    /// Files this pipeline's GL context threads in the registry, while started.
    gl_watch: Option<crate::gst::gl_context_threads::GlWatch>,
    /// CPU set assigned by AffinityManager for SingleCore affinity (None for Off).
    /// Contains all logical CPUs (hyperthreads) of the allocated physical core.
    assigned_cpus: Option<Vec<usize>>,
    /// Shared thread config for dynamic session pipelines (WHEP/WebRTC).
    /// Populated in start() so consumer-added callbacks can install sync handlers.
    session_thread_config: crate::gst::SessionThreadConfig,
    /// Cached pipeline state to avoid querying async sinks during initialization
    cached_state: std::sync::Arc<std::sync::RwLock<PipelineState>>,
    /// QoS statistics aggregator (collects and periodically broadcasts QoS events)
    qos_aggregator: QoSAggregator,
    /// Handle for the periodic QoS stats broadcast task
    qos_broadcast_task: Option<tokio::task::JoinHandle<()>>,
    /// Latest per-block health snapshot from the stalled-pad-task scan
    block_health: std::sync::Arc<std::sync::RwLock<Vec<strom_types::flow::BlockHealth>>>,
    /// Handle for the periodic block health scan task
    block_health_task: Option<tokio::task::JoinHandle<()>>,
    /// PTP clock reference (stored for querying grandmaster/master info)
    ptp_clock: Option<gst_net::PtpClock>,
    /// PTP statistics (updated by statistics callback)
    ptp_stats: std::sync::Arc<std::sync::RwLock<Option<strom_types::flow::PtpStats>>>,
    /// PTP statistics callback handle (must be kept alive)
    #[allow(dead_code)]
    ptp_stats_callback: Option<gst_net::PtpStatisticsCallback>,
    /// NTP clock reference (stored for querying calibration and sync status)
    ntp_clock: Option<gst_net::NtpClock>,
    /// Dynamic pads that were auto-linked to tees because no link was defined
    /// Maps element_id -> {pad_name -> tee_element_name}
    /// These tees have allow-not-linked=true so unlinked streams don't block the pipeline
    dynamic_pad_tees: std::sync::Arc<std::sync::RwLock<HashMap<String, HashMap<String, String>>>>,
    /// WHEP endpoints registered by blocks
    whep_endpoints: Vec<crate::blocks::WhepEndpointInfo>,
    /// WHIP endpoints registered by blocks
    whip_endpoints: Vec<crate::blocks::WhipEndpointInfo>,
    /// The instance's WHIP sessions, for the health task's slot stall check.
    /// Set before `start()`; `None` in a pipeline built outside the app state.
    whip_session_manager: Option<std::sync::Arc<crate::whip_session_manager::WhipSessionManager>>,
    /// WHIP endpoint configs for session manager (collected from block expansion)
    whip_endpoint_configs: Vec<(String, crate::whip_session_manager::WhipEndpointConfig)>,
    /// `(block_id, watch)` of the blocks that reconnect a WebRTC session, for
    /// the health task. A block id is unique within this flow.
    session_watches: Vec<(
        String,
        std::sync::Arc<crate::blocks::builtin::webrtc_reconnect::SessionWatch>,
    )>,
    /// Dynamically created webrtcbins (from webrtcsink/whepserversink consumer-added callbacks).
    /// Maps block_id to list of (consumer_id, webrtcbin) pairs.
    dynamic_webrtcbins: crate::blocks::DynamicWebrtcbinStore,
    /// Thumbnail taps for compositor inputs (block_id → per-input taps)
    thumbnail_taps: crate::gst::ThumbnailTapStore,
    /// Handle for the periodic thumbnail deactivation task
    thumbnail_deactivation_task: Option<tokio::task::JoinHandle<()>>,
    /// Buffer age probe manager for on-demand pad probing
    probe_manager: crate::gst::buffer_age_probe::ProbeManager,
    /// Block instances from the flow (needed for automatic probe attachment at start)
    blocks: Vec<BlockInstance>,
    /// Block definitions for blocks used in this flow (resolved at construction time)
    block_definitions: HashMap<String, BlockDefinition>,
    /// Per-element control sources for smooth volume/mute transitions on
    /// audio `volume` elements. Eliminates zipper noise on fader drags and
    /// click artifacts on mute toggles.
    volume_ramps: crate::gst::volume_ramp::VolumeRampManager,
    /// Audio mixer return taps, which follow several routing gates each.
    return_taps: crate::blocks::builtin::mixer::ReturnTaps,
    /// Set when `stop()` gave up on `set_state(Null)`. The abandoned thread
    /// still holds the pipeline's state lock, so `Drop` must not try again.
    null_state_wedged: bool,
}

impl Drop for PipelineManager {
    fn drop(&mut self) {
        debug!("Dropping pipeline for flow: {}", self.flow_name);
        // Stop thumbnail deactivation task
        if let Some(task) = self.thumbnail_deactivation_task.take() {
            task.abort();
        }
        // Stop broadcast task and deactivate probes before pipeline goes to Null
        self.probe_manager.stop_broadcast_task();
        self.probe_manager.deactivate_all();
        self.stop_qos_broadcast_task();
        self.stop_block_health_task();

        // Graceful shutdown and teardown_flow take the drains first. Any left
        // here belong to a pipeline dropped some other way, and the block's
        // final output (an open recording fragment) is lost.
        if !self.stop_drain_fns.is_empty()
            && self.pipeline.current_state() == gst::State::Playing
            && !self.flow_ended.load(std::sync::atomic::Ordering::SeqCst)
        {
            warn!(
                "Pipeline '{}': dropped while playing without running {} stop drain(s)",
                self.flow_name,
                self.stop_drain_fns.len()
            );
        }

        // Ensure pipeline is in Null state before releasing references.
        // If stop() was already called this is a no-op. If stop() gave up on
        // it, trying again would only block on the same wedged transition.
        if self.null_state_wedged {
            return;
        }
        crate::gst::underlay::quiesce_underlay_restarts(self.pipeline.upcast_ref());
        let pipeline = self.pipeline.clone();
        if let Err(lifecycle::DeadlineError::TimedOut) = lifecycle::run_with_deadline(
            move || lifecycle::set_pipeline_null(&pipeline),
            lifecycle::NULL_STATE_TIMEOUT,
        ) {
            error!(
                "Pipeline '{}': set_state(NULL) on drop did not complete within {}s — abandoning it, its resources will leak. Elements still above NULL: {}",
                self.flow_name,
                lifecycle::NULL_STATE_TIMEOUT.as_secs(),
                lifecycle::elements_above_null(&self.pipeline)
            );
        }
    }
}

#[cfg(test)]
impl PipelineManager {
    /// Queue a stop drain, as a block does at build time.
    pub(crate) fn push_stop_drain_for_test(&mut self, drain: crate::blocks::StopDrainFn) {
        self.stop_drain_fns.push(drain);
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use std::time::{Duration, Instant};

    /// Poll `condition` every `interval` until it returns `true` or `timeout` expires.
    /// Panics with `msg` on timeout. Tests that pass complete as fast as the
    /// condition is met instead of sleeping a fixed duration.
    pub fn poll_until(
        condition: impl Fn() -> bool,
        interval: Duration,
        timeout: Duration,
        msg: &str,
    ) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if condition() {
                return;
            }
            std::thread::sleep(interval);
        }
        panic!("timed out after {:?}: {}", timeout, msg);
    }
}

#[cfg(test)]
mod contained_bus_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::BlockRegistry;
    use strom_types::{Element, Flow, StromEvent};

    fn create_test_flow() -> Flow {
        let mut flow = Flow::new("Test Pipeline");
        flow.elements = vec![
            Element {
                id: "src".to_string(),
                element_type: "videotestsrc".to_string(),
                properties: HashMap::from([("is-live".to_string(), PropertyValue::Bool(true))]),
                pad_properties: HashMap::new(),
                position: (0.0, 0.0),
            },
            Element {
                id: "sink".to_string(),
                element_type: "fakesink".to_string(),
                properties: HashMap::new(),
                pad_properties: HashMap::new(),
                position: (100.0, 0.0),
            },
        ];
        flow.links = vec![Link {
            from: "src".to_string(),
            to: "sink".to_string(),
        }];
        flow
    }

    fn default_test_ice_servers() -> Vec<String> {
        vec!["stun:stun.l.google.com:19302".to_string()]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_start_stop_pipeline() {
        gst::init().unwrap();
        let flow = create_test_flow();
        let events = EventBroadcaster::default();
        let registry = BlockRegistry::new("test_blocks.json");
        let mut manager = PipelineManager::new(
            &flow,
            events,
            &registry,
            default_test_ice_servers(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .unwrap();

        // Start pipeline
        let state = manager.start();
        assert!(state.is_ok());
        assert!(
            state.unwrap().is_active(),
            "expected active state after start()"
        );

        // Verify ongoing state
        assert!(manager.get_state().is_active());

        // Stop pipeline
        let state = manager.stop();
        assert!(state.is_ok());
        assert_eq!(state.unwrap(), PipelineState::Null);
    }

    fn build_test_manager(events: EventBroadcaster) -> PipelineManager {
        gst::init().unwrap();
        let registry = BlockRegistry::new("test_blocks.json");
        PipelineManager::new(
            &create_test_flow(),
            events,
            &registry,
            default_test_ice_servers(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .unwrap()
    }

    /// Bus handlers only fire with a GLib main loop running, as in main().
    fn ensure_glib_main_loop() {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(crate::gst::start_glib_main_loop);
    }

    fn start_playing(manager: &mut PipelineManager) {
        manager.start().unwrap();
        let (result, state, _) = manager.pipeline.state(gst::ClockTime::from_seconds(10));
        assert!(result.is_ok() && state == gst::State::Playing, "{state:?}");
    }

    fn flag_drain(
        ran: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> crate::blocks::StopDrainFn {
        let ran = ran.clone();
        Box::new(move || ran.store(true, std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_drains_run_for_a_playing_pipeline() {
        let mut manager = build_test_manager(EventBroadcaster::default());
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        manager.stop_drain_fns.push(flag_drain(&ran));
        start_playing(&mut manager);
        manager.stop().unwrap();
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A stop whose `set_state(Null)` misses its deadline names what is still
    /// up in the error it returns (#1647).
    ///
    /// The wedge is the stream lock of the sink's pad: deactivating a pad takes
    /// it, so the sink cannot leave PAUSED for as long as it is held.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_that_times_out_names_the_wedged_element() {
        use std::sync::mpsc;
        use std::time::Duration;

        let mut manager = build_test_manager(EventBroadcaster::default());
        start_playing(&mut manager);
        let sink = manager.pipeline.by_name("sink").unwrap();
        let pad = sink.static_pad("sink").unwrap().downgrade();

        // The lock is held on its own thread, which lets go when `release` is
        // dropped (so also if this test panics) and after a minute at the
        // latest, so that a stop that ignored its deadline cannot hang the run.
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let pad = pad.upgrade().expect("the sink pad");
            let _stream_lock = pad.stream_lock();
            locked_tx.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(60));
        });
        locked_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the stream lock was not taken");

        let result = manager.stop_with_deadline(Duration::from_secs(1));

        drop(release);
        holder.join().unwrap();
        // The abandoned state change finishes once the lock is free.
        test_utils::poll_until(
            || manager.pipeline.current_state() == gst::State::Null,
            Duration::from_millis(10),
            Duration::from_secs(10),
            "the pipeline did not reach NULL after the stream lock was released",
        );

        let Err(PipelineError::StateChange(message)) = result else {
            panic!("expected the stop to time out, got {result:?}");
        };
        assert!(message.contains("sink (fakesink) "), "{message}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_drains_are_skipped_for_a_pipeline_that_never_played() {
        let mut manager = build_test_manager(EventBroadcaster::default());
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        manager.stop_drain_fns.push(flag_drain(&ran));
        manager.stop().unwrap();
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_drains_are_skipped_after_the_flow_ended() {
        ensure_glib_main_loop();
        let events = EventBroadcaster::default();
        let mut rx = events.subscribe();
        let mut manager = build_test_manager(events);
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        manager.stop_drain_fns.push(flag_drain(&ran));
        start_playing(&mut manager);
        manager
            .pipeline
            .bus()
            .unwrap()
            .post(gst::message::Eos::builder().src(&manager.pipeline).build())
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !matches!(rx.recv().await, Ok(StromEvent::PipelineEos { .. })) {}
        })
        .await
        .expect("EOS was not reported");
        manager.stop().unwrap();
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// An error the flow keeps running after does not end it: a later stop
    /// still runs the drains, or a recorder loses its open fragment.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_drains_run_after_an_error_the_flow_survived() {
        ensure_glib_main_loop();
        let events = EventBroadcaster::default();
        let mut rx = events.subscribe();
        let mut manager = build_test_manager(events);
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        manager.stop_drain_fns.push(flag_drain(&ran));
        start_playing(&mut manager);
        manager
            .pipeline
            .bus()
            .unwrap()
            .post(
                gst::message::Error::builder(gst::CoreError::Failed, "one branch failed")
                    .src(&manager.pipeline)
                    .build(),
            )
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !matches!(rx.recv().await, Ok(StromEvent::PipelineError { .. })) {}
        })
        .await
        .expect("the error was not reported");
        manager.stop().unwrap();
        assert!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            "the stop drain was skipped after an error the flow kept running through"
        );
    }

    /// A drain runs with the bus watch connected: an error it causes is
    /// reported, and an EOS it causes is not reported as the flow ending.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_drains_run_with_the_bus_watch_connected() {
        ensure_glib_main_loop();
        let events = EventBroadcaster::default();
        let mut rx = events.subscribe();
        let mut manager = build_test_manager(events);
        let seen = std::sync::Arc::new(std::sync::Mutex::new((false, false)));
        let seen_in_drain = seen.clone();
        let pipeline_weak = manager.pipeline.downgrade();
        manager.stop_drain_fns.push(Box::new(move || {
            let pipeline = pipeline_weak.upgrade().unwrap();
            let bus = pipeline.bus().unwrap();
            bus.post(gst::message::Eos::builder().src(&pipeline).build())
                .unwrap();
            bus.post(
                gst::message::Error::builder(gst::CoreError::Failed, "drain failed")
                    .src(&pipeline)
                    .build(),
            )
            .unwrap();
            // Messages are handled in order: once the error is reported, an
            // EOS report would have come before it.
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < until {
                match rx.try_recv() {
                    Ok(StromEvent::PipelineEos { .. }) => seen_in_drain.lock().unwrap().1 = true,
                    Ok(StromEvent::PipelineError { .. }) => {
                        seen_in_drain.lock().unwrap().0 = true;
                        return;
                    }
                    Ok(_) => {}
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            }
        }));
        start_playing(&mut manager);
        manager.stop().unwrap();
        let (error_reported, eos_reported) = *seen.lock().unwrap();
        assert!(error_reported, "an error during a drain was not reported");
        assert!(
            !eos_reported,
            "an EOS during a drain was reported as the flow ending"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_invalid_element() {
        gst::init().unwrap();
        let mut flow = create_test_flow();
        flow.elements[0].element_type = "nonexistentelement".to_string();

        let events = EventBroadcaster::default();
        let registry = BlockRegistry::new("test_blocks.json");
        let result = PipelineManager::new(
            &flow,
            events,
            &registry,
            default_test_ice_servers(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        );
        match result {
            Err(PipelineError::ElementCreation(msg)) => assert!(
                msg.contains("src") && msg.contains("nonexistentelement"),
                "error must name the element and its type: {}",
                msg
            ),
            Err(other) => panic!("expected ElementCreation, got {:?}", other),
            Ok(_) => panic!("a flow with an unknown element type was accepted"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_auto_tee_insertion() {
        gst::init().unwrap();

        // Create a flow with one source and two sinks (should auto-insert a tee)
        let mut flow = Flow::new("Auto-Tee Test");
        flow.elements = vec![
            Element {
                id: "src".to_string(),
                element_type: "videotestsrc".to_string(),
                properties: HashMap::new(),
                pad_properties: HashMap::new(),
                position: (0.0, 0.0),
            },
            Element {
                id: "sink1".to_string(),
                element_type: "fakesink".to_string(),
                properties: HashMap::new(),
                pad_properties: HashMap::new(),
                position: (100.0, 0.0),
            },
            Element {
                id: "sink2".to_string(),
                element_type: "fakesink".to_string(),
                properties: HashMap::new(),
                pad_properties: HashMap::new(),
                position: (100.0, 100.0),
            },
        ];
        flow.links = vec![
            Link {
                from: "src".to_string(),
                to: "sink1".to_string(),
            },
            Link {
                from: "src".to_string(),
                to: "sink2".to_string(),
            },
        ];

        let events = EventBroadcaster::default();
        let registry = BlockRegistry::new("test_blocks.json");
        let manager = PipelineManager::new(
            &flow,
            events,
            &registry,
            default_test_ice_servers(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        );
        assert!(manager.is_ok());

        let manager = manager.unwrap();
        // Should have 3 original elements + 1 auto-inserted tee
        assert_eq!(manager.elements.len(), 4);
        // Check that tee element was created
        assert!(manager.elements.contains_key("auto_tee_src"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_no_tee_insertion_when_not_needed() {
        gst::init().unwrap();

        let flow = create_test_flow(); // Simple 1-to-1 connection

        let events = EventBroadcaster::default();
        let registry = BlockRegistry::new("test_blocks.json");
        let manager = PipelineManager::new(
            &flow,
            events,
            &registry,
            default_test_ice_servers(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .unwrap();

        // Should have only 2 original elements, no tee
        assert_eq!(manager.elements.len(), 2);
        assert!(!manager.elements.contains_key("auto_tee_src"));
    }

    /// A flow with one Reference Timestamp block (id `ts1`) and one plain
    /// element, on `clock_type`, with `direct_media_timing` as given.
    fn absolute_pts_flow(
        clock_type: strom_types::flow::GStreamerClockType,
        direct_media_timing: Option<bool>,
    ) -> Flow {
        let mut flow = Flow::new("abs-pts");
        flow.properties.clock_type = clock_type;
        flow.properties.direct_media_timing = direct_media_timing;
        flow.blocks.push(BlockInstance {
            id: "ts1".to_string(),
            block_definition_id: "builtin.reference_timestamp".to_string(),
            name: None,
            properties: HashMap::new(),
            position: strom_types::block::Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        });
        flow
    }

    /// Build the flow and run `configure_clock`, as `start()` does, and return
    /// the warning it recorded.
    fn warning_after_configure_clock(flow: &Flow) -> Option<String> {
        gst::init().unwrap();
        let registry = BlockRegistry::new("test_blocks.json");
        let mut manager = PipelineManager::new(
            flow,
            EventBroadcaster::default(),
            &registry,
            default_test_ice_servers(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .unwrap();
        assert!(manager.absolute_pts_warning.is_none(), "set only at start");
        manager.configure_clock().unwrap();
        manager.absolute_pts_warning.clone()
    }

    /// Guards the call in `configure_clock`: removing it, or moving it into the
    /// direct-media-timing branch, fails these tests. The Reference Timestamp
    /// stamper is Strom's own element, so no plugin is needed.
    #[tokio::test(flavor = "multi_thread")]
    async fn configure_clock_warns_for_absolute_pts_on_monotonic_clock() {
        use strom_types::flow::GStreamerClockType;
        for direct in [None, Some(false), Some(true)] {
            let flow = absolute_pts_flow(GStreamerClockType::Monotonic, direct);
            let msg = warning_after_configure_clock(&flow)
                .unwrap_or_else(|| panic!("no warning with direct_media_timing={direct:?}"));
            assert!(msg.contains("ts1"), "{msg}");
            assert!(msg.contains("Monotonic"), "{msg}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn configure_clock_does_not_warn_on_a_wall_clock() {
        use strom_types::flow::GStreamerClockType;
        let flow = absolute_pts_flow(GStreamerClockType::Realtime, None);
        assert!(warning_after_configure_clock(&flow).is_none());
    }
}
