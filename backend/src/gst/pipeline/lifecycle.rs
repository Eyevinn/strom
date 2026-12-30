use super::{start_errors, PipelineError, PipelineManager};
use crate::blocks::StopDrainFn;
use crate::gst::{rtp_hdrext, thread_priority};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use strom_types::PipelineState;
use tracing::{error, info, warn};

/// How long teardown waits for `set_state(Null)` before giving up on it.
pub(super) const NULL_STATE_TIMEOUT: Duration = Duration::from_secs(30);

/// Why [`run_with_deadline`] returned without a result.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DeadlineError {
    /// The closure was still running at the deadline. Its thread is detached.
    TimedOut,
    /// The closure panicked.
    Panicked,
}

impl std::fmt::Display for DeadlineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeadlineError::TimedOut => write!(f, "state change did not complete in time"),
            DeadlineError::Panicked => write!(f, "state change thread panicked"),
        }
    }
}

/// Run `f` on a dedicated OS thread and wait at most `deadline` for it.
///
/// A dedicated thread keeps GStreamer state changes off the tokio runtime.
/// On timeout the thread is detached, not killed: whatever it holds stays
/// alive until `f` returns, which for a wedged element is never.
pub(super) fn run_with_deadline<T, F>(f: F, deadline: Duration) -> Result<T, DeadlineError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        // The receiver is gone once the deadline passed; nothing to report to.
        let _ = tx.send(f());
    });
    match rx.recv_timeout(deadline) {
        Ok(value) => Ok(value),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(DeadlineError::TimedOut),
        // The sender dropped without sending: the closure unwound.
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(DeadlineError::Panicked),
    }
}

/// The elements of `pipeline`, at any depth, that are above NULL, each as
/// `name (factory) current->pending`. Names what a `set_state(Null)` that
/// missed its deadline had not yet brought down (#1647).
///
/// Never waits for a state change: `current_state` and `pending_state` read
/// with a zero timeout.
pub(super) fn elements_above_null(pipeline: &gst::Pipeline) -> String {
    let mut above = Vec::new();
    for item in pipeline.iterate_recurse() {
        let element = match item {
            Ok(element) => element,
            // The walk starts over after this, so drop what it has seen.
            Err(gst::IteratorError::Resync) => {
                above.clear();
                continue;
            }
            Err(gst::IteratorError::Error) => {
                above.push("(walk stopped: iterator error)".to_string());
                break;
            }
        };
        let current = element.current_state();
        if current > gst::State::Null {
            let factory = element.factory().map(|f| f.name());
            above.push(format!(
                "{} ({}) {:?}->{:?}",
                element.name(),
                factory.as_deref().unwrap_or("no factory"),
                current,
                element.pending_state()
            ));
        }
    }
    if above.is_empty() {
        "none".to_string()
    } else {
        above.join(", ")
    }
}

/// The sinks of `pipeline` that are below its state and still in a state
/// change: one that could not start, such as the `splitmuxsink` of a recording
/// whose file cannot be opened.
fn stuck_sinks(pipeline: &gst::Pipeline) -> Vec<gst::Element> {
    let reached = pipeline.current_state();
    pipeline
        .children()
        .into_iter()
        .filter(|element| {
            element.element_flags().contains(gst::ElementFlags::SINK)
                && element.pending_state() != gst::State::VoidPending
                && element.current_state() < reached
        })
        .collect()
}

/// Take `pipeline` to NULL, also when a sink in it could not start (#1353).
///
/// On its way down the pipeline asks such a sink for each state in between.
/// The sink tries to start again, fails, and the pipeline stops there with the
/// other elements still running. So when the first attempt fails, those sinks
/// are locked, set to NULL by themselves, and the pipeline is set to NULL
/// again. A sink that does not reach NULL by itself is unlocked at once, so the
/// second attempt asks it again and reports the failure; so does any other
/// element that fails then. Every sink is unlocked before this returns, so no
/// element stays locked because of this function.
///
/// Blocks the calling thread. Never call it from a streaming thread.
pub fn set_pipeline_null(pipeline: &gst::Pipeline) -> Result<(), gst::StateChangeError> {
    let Err(error) = pipeline.set_state(gst::State::Null) else {
        return Ok(());
    };
    let stuck = stuck_sinks(pipeline);
    if stuck.is_empty() {
        return Err(error);
    }
    for sink in &stuck {
        warn!(
            "Sink {} could not start; setting it to NULL by itself",
            sink.name()
        );
        sink.set_locked_state(true);
        if sink.set_state(gst::State::Null).is_err() {
            // Go on to the other sinks. The retry below reports this one.
            warn!("Sink {} did not reach NULL by itself", sink.name());
            sink.set_locked_state(false);
        }
    }
    let retried = pipeline.set_state(gst::State::Null).map(|_| ());
    for sink in &stuck {
        sink.set_locked_state(false);
    }
    retried
}

/// The message for a stop whose `set_state(Null)` missed its deadline.
fn stop_timeout_message(pipeline: &gst::Pipeline) -> String {
    format!(
        "Failed to stop: {}; elements still above NULL: {}",
        DeadlineError::TimedOut,
        elements_above_null(pipeline)
    )
}

/// How long stopping a flow waits for its stop drains, all together. Each
/// drain is meant to bound its own wait well below this. A graceful shutdown
/// waits this long for the drains of every flow together.
pub(crate) const STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// The stop drains of one flow, taken by [`PipelineManager::take_stop_drains`].
pub struct StopDrains {
    flow_name: String,
    drains: Vec<StopDrainFn>,
}

impl StopDrains {
    fn none(flow_name: String) -> Self {
        Self {
            flow_name,
            drains: Vec::new(),
        }
    }

    /// Whether there is nothing to run.
    pub fn is_empty(&self) -> bool {
        self.drains.is_empty()
    }

    /// Run the drains in parallel and wait for them, at most
    /// [`STOP_DRAIN_TIMEOUT`] in all. Blocks the calling thread.
    pub fn run(self) {
        run_stop_drains(vec![self], STOP_DRAIN_TIMEOUT);
    }

    /// Run the drains of several flows in parallel and wait for them, at most
    /// `deadline` in all, however many flows there are. Blocks the calling
    /// thread. Used by graceful shutdown.
    pub fn run_all(flows: Vec<StopDrains>, deadline: Duration) -> StopDrainOutcome {
        run_stop_drains(flows, deadline)
    }
}

/// What became of the stop drains of one or more flows.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StopDrainOutcome {
    pub finished: usize,
    pub panicked: usize,
    /// Still running at the deadline. Their threads are left behind.
    pub abandoned: usize,
}

/// Run every drain of `flows` on its own thread and wait for them until
/// `deadline` has passed in all. A drain that panics or outlives the deadline
/// is logged with its flow name, since its block's final output was likely
/// not written.
fn run_stop_drains(flows: Vec<StopDrains>, deadline: Duration) -> StopDrainOutcome {
    let mut outcome = StopDrainOutcome::default();
    if flows.iter().all(StopDrains::is_empty) {
        return outcome;
    }
    let until = Instant::now() + deadline;
    let (tx, rx) = mpsc::channel::<(usize, bool)>();
    let names: Vec<String> = flows.iter().map(|f| f.flow_name.clone()).collect();
    // Drains still running, per flow (index into `names`).
    let mut running = vec![0usize; flows.len()];
    for (index, flow) in flows.into_iter().enumerate() {
        for drain in flow.drains {
            let tx = tx.clone();
            let spawned = std::thread::Builder::new()
                .name("strom-stop-drain".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(drain));
                    // The receiver is gone once the deadline passed.
                    let _ = tx.send((index, result.is_ok()));
                });
            match spawned {
                Ok(_) => running[index] += 1,
                Err(e) => warn!(
                    "Pipeline '{}': failed to spawn a stop drain thread: {}",
                    names[index], e
                ),
            }
        }
    }
    drop(tx);
    while running.iter().any(|&n| n > 0) {
        let left = until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((index, true)) => {
                outcome.finished += 1;
                running[index] -= 1;
            }
            Ok((index, false)) => {
                outcome.panicked += 1;
                running[index] -= 1;
                error!(
                    "Pipeline '{}': a stop drain panicked, a block's final output may not be written",
                    names[index]
                );
            }
            Err(_) => break,
        }
    }
    for (index, &left) in running.iter().enumerate() {
        if left > 0 {
            outcome.abandoned += left;
            error!(
                "Pipeline '{}': {} stop drain(s) still running after {:.1}s, stopping without them",
                names[index],
                left,
                deadline.as_secs_f64()
            );
        }
    }
    outcome
}

impl PipelineManager {
    /// The error for a start that failed in a state change: `summary`, then the
    /// bus errors the pipeline posted meanwhile, which name the block and the
    /// cause (#1362). With no bus error it is `summary` alone.
    fn start_failure(&self, summary: String) -> PipelineError {
        let errors = match self.pipeline.bus() {
            Some(bus) => self.start_errors.settle(&bus),
            None => Vec::new(),
        };
        match start_errors::describe(&errors) {
            Some(text) => PipelineError::StateChange(format!("{}. {}", summary, text)),
            None => PipelineError::StateChange(summary),
        }
    }

    /// Start the pipeline (set to PLAYING state).
    pub fn start(&mut self) -> Result<PipelineState, PipelineError> {
        info!("Starting pipeline: {}", self.flow_name);
        self.start_errors.reset();
        info!("Pipeline has {} elements", self.elements.len());

        // Disable RTP header extension aggregation before any state changes, so
        // the handler is in place before decodebin can autoplug a depayloader.
        // Works around gstreamer#5057, which aborts the whole process.
        rtp_hdrext::install(&self.pipeline);

        // Set up thread priority handler FIRST (before any state changes)
        // This must be done before the pipeline starts so we catch all thread enter events
        info!(
            "Setting up thread priority handler (requested: {:?}, registry: {})...",
            self.properties.thread_priority,
            self.thread_registry.is_some()
        );
        let priority_state = thread_priority::setup_thread_priority_handler(
            &self.pipeline,
            self.properties.thread_priority,
            self.assigned_cpus.clone(),
            self.flow_id,
            self.thread_registry.clone(),
        );
        info!("Thread priority handler installed");

        // Populate the config the blocks' own pipelines read (internal
        // pipelines and WebRTC sessions), so their threads get the same.
        self.session_thread_config.populate(
            &priority_state,
            self.assigned_cpus.clone(),
            self.flow_id,
            self.thread_registry.clone(),
        );
        self.thread_priority_state = Some(priority_state);

        // GL context threads post no StreamStatus, so they are looked for.
        self.gl_watch = self.thread_registry.clone().and_then(|registry| {
            crate::gst::gl_context_threads::GlWatch::start(
                &self.pipeline,
                self.flow_id,
                None,
                registry,
            )
        });

        // Set up bus watch before starting
        info!("Setting up bus watch...");
        self.setup_bus_watch();
        info!("Bus watch set up");

        // Start QoS aggregation and periodic broadcast task
        info!("Starting QoS stats aggregation task...");
        self.start_qos_broadcast_task();
        info!("QoS stats task started");

        // Start the scan for stalled pad tasks
        self.start_block_health_task();

        // Configure clock before starting
        info!(
            "Configuring clock (type: {:?})...",
            self.properties.clock_type
        );
        self.configure_clock()?;
        info!("Clock configured");

        // Set to READY state first to ensure aggregator request pads are fully initialized
        info!("Setting pipeline '{}' to READY state...", self.flow_name);
        if let Err(e) = self.pipeline.set_state(gst::State::Ready) {
            return Err(self.start_failure(format!("Failed to reach READY: {}", e)));
        }
        info!("Pipeline in READY state");

        // Now apply pad properties (aggregator request pads are now accessible)
        info!("Applying pad properties after READY state...");
        self.apply_pad_properties();
        info!("Pad properties applied");

        info!(
            "Setting pipeline '{}' to PLAYING state (this may block)...",
            self.flow_name
        );
        let state_change_result = self.pipeline.set_state(gst::State::Playing);
        info!("set_state(Playing) call returned");

        match &state_change_result {
            Ok(gst::StateChangeSuccess::Success) => {
                info!("Pipeline '{}' set to PLAYING: Success", self.flow_name);
            }
            Ok(gst::StateChangeSuccess::Async) => {
                info!(
                    "Pipeline '{}' set to PLAYING: Async (state change in progress)",
                    self.flow_name
                );
            }
            Ok(gst::StateChangeSuccess::NoPreroll) => {
                info!(
                    "Pipeline '{}' set to PLAYING: NoPreroll (live source)",
                    self.flow_name
                );
            }
            Err(e) => {
                error!("Pipeline '{}' failed to start: {}", self.flow_name, e);
            }
        }

        let state_change_success = match state_change_result {
            Ok(success) => success,
            Err(e) => return Err(self.start_failure(format!("Failed to start: {}", e))),
        };

        if state_change_success == gst::StateChangeSuccess::NoPreroll {
            info!("Pipeline '{}' is live (NoPreroll)", self.flow_name);
        }

        // Query the actual state GStreamer has reached so far.
        // For Async pipelines this returns the current state (e.g. Paused)
        // without blocking. For NoPreroll/Success it returns the final state.
        let (result, current_state, pending_state) =
            self.pipeline.state(gst::ClockTime::from_mseconds(500));
        info!(
            "Pipeline '{}' state after start: result={:?}, current={:?}, pending={:?}",
            self.flow_name, result, current_state, pending_state
        );

        // `gst_element_get_state()` reports a still-running transition as
        // `Ok(Async)`. `Err` is only ever GST_STATE_CHANGE_FAILURE, whatever
        // the pending state says: a failure with `pending == Playing` is a
        // pipeline that aborted the PAUSED -> PLAYING transition (an element
        // posted a fatal error on the bus) and will never leave PAUSED on its
        // own. Reporting that as "async in progress" starts a dead flow —
        // every element that only serves traffic in PLAYING stays down, and
        // whepserversink's signaller never opens its HTTP port, so all WHEP
        // offers for the flow's whole lifetime fail with 502.
        if let Err(e) = result {
            error!(
                "Pipeline '{}' failed to reach PLAYING state: {:?} (current: {:?}, pending: {:?})",
                self.flow_name, e, current_state, pending_state
            );
            return Err(self.start_failure(format!(
                "State change failed: {:?} - current: {:?}, pending: {:?}",
                e, current_state, pending_state
            )));
        }

        let actual_state = match current_state {
            gst::State::Null => PipelineState::Null,
            gst::State::Ready => PipelineState::Ready,
            gst::State::Paused => PipelineState::Paused,
            gst::State::Playing => PipelineState::Playing,
            _ => PipelineState::Null,
        };
        *self.cached_state.write().unwrap() = actual_state;

        // Attach automatic buffer age monitoring probes and start the
        // periodic broadcast task that reads probe slots off the hot path.
        self.attach_automatic_probes();
        self.probe_manager.start_broadcast_task();

        // Start periodic thumbnail deactivation task
        self.start_thumbnail_deactivation_task();

        Ok(actual_state)
    }

    /// Start periodic task that deactivates idle thumbnail branches.
    fn start_thumbnail_deactivation_task(&mut self) {
        if self.thumbnail_deactivation_task.is_some() {
            return;
        }

        let taps = self.thumbnail_taps.clone();
        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(5));
            loop {
                interval.tick().await;
                let store = taps.lock().unwrap();
                for block_taps in store.values() {
                    for tap in block_taps {
                        tap.maybe_deactivate();
                    }
                }
            }
        });

        self.thumbnail_deactivation_task = Some(task);
    }

    /// Attach automatic buffer age monitoring probes to key measurement points.
    fn attach_automatic_probes(&self) {
        let pipeline = self.pipeline.clone();
        self.probe_manager.attach_automatic(
            &pipeline,
            &self.elements,
            &self.blocks,
            &self.block_definitions,
        );
    }

    /// Begin stopping the flow and take its stop drains for running.
    ///
    /// From here on an EOS on the bus is not reported as the flow ending on
    /// its own. The drains are returned only if the pipeline is PLAYING and
    /// has not posted EOS: otherwise no data flows to carry a
    /// drain's EOS through, and each drain would wait out its timeout for
    /// nothing. Taking them a second time returns none, so `teardown_flow` can
    /// run them before it removes the flow's sources and `stop()` still runs
    /// them when called on its own.
    pub fn take_stop_drains(&mut self) -> StopDrains {
        self.stopping.store(true, Ordering::SeqCst);
        let drains = std::mem::take(&mut self.stop_drain_fns);
        let flow_name = self.flow_name.clone();
        if drains.is_empty() {
            return StopDrains::none(flow_name);
        }
        let state = self.pipeline.current_state();
        let ended = self.flow_ended.load(Ordering::SeqCst);
        if state != gst::State::Playing || ended {
            info!(
                "Pipeline '{}': skipping {} stop drain(s), the pipeline is {:?}{}",
                self.flow_name,
                drains.len(),
                state,
                if ended { " and has ended" } else { "" }
            );
            return StopDrains::none(flow_name);
        }
        StopDrains { flow_name, drains }
    }

    /// Stop the pipeline (set to NULL state).
    pub fn stop(&mut self) -> Result<PipelineState, PipelineError> {
        self.stop_with_deadline(NULL_STATE_TIMEOUT)
    }

    /// [`Self::stop`], with the time it gives `set_state(Null)`, so that a test
    /// can reach the timeout without waiting [`NULL_STATE_TIMEOUT`].
    pub(super) fn stop_with_deadline(
        &mut self,
        null_deadline: Duration,
    ) -> Result<PipelineState, PipelineError> {
        info!("Stopping pipeline: {}", self.flow_name);

        // Let blocks finish their output (EOS through a muxer) first, while
        // the bus watch is still connected: a block that registers segments
        // from bus messages, and the flow's error reporting, must see what
        // the drains cause. None are left if teardown_flow ran them already.
        self.take_stop_drains().run();

        // Stop buffer age broadcast task and deactivate probes BEFORE
        // set_state(Null) — same order as Drop. This removes probe closures
        // (and their weak pipeline refs) before GStreamer tries to deactivate
        // pads, avoiding contention during state transition.
        self.probe_manager.stop_broadcast_task();
        self.probe_manager.deactivate_all();

        // Remove bus watch when stopped to free resources
        self.remove_bus_watch();

        // Stop QoS broadcast task
        self.stop_qos_broadcast_task();
        self.stop_block_health_task();

        // Stop thumbnail deactivation task
        if let Some(task) = self.thumbnail_deactivation_task.take() {
            task.abort();
        }

        // Drop cached volume control sources. The bindings themselves are
        // owned by the elements and released when the pipeline goes to NULL.
        self.volume_ramps.clear();

        // Before set_state(Null): from here the watch holds nothing of the
        // pipeline. It never waits for the GL thread.
        self.gl_watch = None;

        // Run set_state on a dedicated OS thread to avoid "Cannot start a runtime
        // from within a runtime" panics. Some GStreamer elements (e.g. whipserversrc)
        // internally call block_on() during state transitions, which is incompatible
        // with being called from within a tokio runtime context.
        //
        // Bounded: an element can park the transition for good (splitmuxsink
        // waiting on a track that never arrives, holding a pad's stream lock).
        // Past the deadline the thread is left behind with its pipeline, which
        // leaks — but a wedged pipeline leaks either way, and the caller gets an
        // answer instead of an HTTP handler that never returns.
        // No underlay restart may be holding a source's state lock while the
        // sinks go to PAUSED (see quiesce_underlay_restarts).
        crate::gst::underlay::quiesce_underlay_restarts(self.pipeline.upcast_ref());
        let pipeline = self.pipeline.clone();
        match run_with_deadline(move || set_pipeline_null(&pipeline), null_deadline) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(PipelineError::StateChange(format!("Failed to stop: {}", e)));
            }
            Err(e) => {
                if matches!(e, DeadlineError::TimedOut) {
                    self.null_state_wedged = true;
                    let message = stop_timeout_message(&self.pipeline);
                    error!(
                        "Pipeline '{}': set_state(NULL) did not complete within {}s — abandoning it, its resources will leak. {}",
                        self.flow_name,
                        null_deadline.as_secs(),
                        message
                    );
                    return Err(PipelineError::StateChange(message));
                }
                return Err(PipelineError::StateChange(format!("Failed to stop: {}", e)));
            }
        }

        // Remove thread priority handler
        thread_priority::remove_thread_priority_handler(&self.pipeline);
        self.thread_priority_state = None;

        // Unregister all threads belonging to this flow from the registry
        if let Some(ref registry) = self.thread_registry {
            registry.unregister_flow(&self.flow_id);
        }

        // Update cached state
        *self.cached_state.write().unwrap() = PipelineState::Null;

        Ok(PipelineState::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn test_drains(flow_name: &str, drains: Vec<StopDrainFn>) -> StopDrains {
        StopDrains {
            flow_name: flow_name.to_string(),
            drains,
        }
    }

    #[test]
    fn run_with_deadline_returns_the_result() {
        assert_eq!(run_with_deadline(|| 42, Duration::from_secs(5)), Ok(42));
    }

    #[test]
    fn run_with_deadline_gives_up_on_a_closure_that_outlives_it() {
        let started = Instant::now();
        let result = run_with_deadline(
            || std::thread::sleep(Duration::from_secs(10)),
            Duration::from_millis(100),
        );
        assert_eq!(result, Err(DeadlineError::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "returned after {:?}, should not wait for the closure",
            started.elapsed()
        );
    }

    #[test]
    fn stop_timeout_message_names_the_elements_above_null() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let bin = gst::Bin::with_name("block");
        let up = gst::ElementFactory::make("identity")
            .name("still-up")
            .build()
            .unwrap();
        let down = gst::ElementFactory::make("identity")
            .name("already-down")
            .build()
            .unwrap();
        bin.add(&up).unwrap();
        pipeline.add(&bin).unwrap();
        pipeline.add(&down).unwrap();
        // Only the nested element leaves NULL; its bin and pipeline stay there.
        up.set_state(gst::State::Ready).unwrap();

        let message = stop_timeout_message(&pipeline);
        up.set_state(gst::State::Null).unwrap();

        assert_eq!(
            message,
            "Failed to stop: state change did not complete in time; \
             elements still above NULL: still-up (identity) Ready->VoidPending"
        );
    }

    #[test]
    fn run_with_deadline_reports_a_panic() {
        // Generous on purpose: the channel only disconnects once the panic
        // hook has run, and with RUST_BACKTRACE set (as in CI) that hook
        // symbolicates a debug binary first, which took over 5 s under a
        // loaded parallel test run. The call returns as soon as it unwinds.
        let result = run_with_deadline(|| -> u32 { panic!("boom") }, Duration::from_secs(120));
        assert_eq!(result, Err(DeadlineError::Panicked));
    }

    #[test]
    fn stop_drains_give_up_at_the_deadline() {
        let started = Instant::now();
        let drains: Vec<StopDrainFn> = vec![
            Box::new(|| {}),
            Box::new(|| std::thread::sleep(Duration::from_secs(30))),
        ];
        let outcome = run_stop_drains(
            vec![test_drains("test", drains)],
            Duration::from_millis(200),
        );
        assert_eq!(
            outcome,
            StopDrainOutcome {
                finished: 1,
                panicked: 0,
                abandoned: 1
            }
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "returned after {:?}, should not wait for a drain past the deadline",
            started.elapsed()
        );
    }

    #[test]
    fn stop_drains_report_a_panic() {
        let drains: Vec<StopDrainFn> = vec![Box::new(|| panic!("boom")), Box::new(|| {})];
        // Generous: see run_with_deadline_reports_a_panic.
        let outcome = run_stop_drains(vec![test_drains("test", drains)], Duration::from_secs(120));
        assert_eq!(
            outcome,
            StopDrainOutcome {
                finished: 1,
                panicked: 1,
                abandoned: 0
            }
        );
    }

    /// Several flows share one deadline: a hung drain in one flow does not
    /// add to the wait, and the other flows' drains still finish.
    #[test]
    fn stop_drains_of_several_flows_share_one_deadline() {
        let started = Instant::now();
        let flows = vec![
            test_drains("a", vec![Box::new(|| {}), Box::new(|| {})]),
            test_drains(
                "b",
                vec![Box::new(|| std::thread::sleep(Duration::from_secs(30)))],
            ),
            test_drains("c", vec![Box::new(|| {})]),
        ];
        let outcome = StopDrains::run_all(flows, Duration::from_millis(200));
        assert_eq!(
            outcome,
            StopDrainOutcome {
                finished: 3,
                panicked: 0,
                abandoned: 1
            }
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "returned after {:?}, should not wait for a drain past the deadline",
            started.elapsed()
        );
    }
}
