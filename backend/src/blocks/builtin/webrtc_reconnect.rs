//! Reconnect supervision for a WebRTC session that can be lost while its flow
//! runs (#1356 WHEP Input, #1357 WHIP Output). Shared by every block that
//! rebuilds a session element in place.
//!
//! A session counts as lost when its webrtcbin reports `connection-state` or
//! `ice-connection-state` `failed` (or the connection `closed`), or when it has
//! not connected within [`ATTEMPT_TIMEOUT`] of its start. The second case is
//! how a refused or failed WHEP request shows: the session never connects.
//!
//! A publisher has a third case: a server that restarts can keep ICE up and
//! drop every packet, so `connection-state` stays `connected` and the
//! publisher's own counters keep rising. A [`Session`] that returns a
//! [`Session::report_timeout`] is also lost when no RTCP report from the far
//! end arrives for that long ([`watch_rtpbin`] counts them).
//!
//! [`supervise`] runs on its own thread, never a streaming thread. It asks a
//! [`Session`] to rebuild with an increasing delay and no limit on attempts,
//! until the flow stops. The signal handlers only set flags, so they are safe
//! on any thread. Nothing here holds a strong reference to a GStreamer
//! element across a call.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_webrtc::{WebRTCICEConnectionState, WebRTCPeerConnectionState};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How long a session may take to connect before it counts as lost.
pub(crate) const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);

/// Test override of [`ATTEMPT_TIMEOUT`] and the backoff, in milliseconds; 0 means
/// the real schedule. Set only through [`set_timing_for_test`].
static TEST_ATTEMPT_TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);
static TEST_BACKOFF_MS: AtomicU64 = AtomicU64::new(0);

/// Shorten the reconnect schedule of every WHEP Input in this process: a session
/// that has not connected after `attempt_timeout` counts as lost, and each
/// attempt waits `backoff` (flat). `Duration::ZERO` for both restores the real
/// schedule. For tests that need many attempts in seconds; it is process-wide,
/// so a test that calls it runs in its own test binary.
pub fn set_timing_for_test(attempt_timeout: Duration, backoff: Duration) {
    TEST_ATTEMPT_TIMEOUT_MS.store(attempt_timeout.as_millis() as u64, Ordering::SeqCst);
    TEST_BACKOFF_MS.store(backoff.as_millis() as u64, Ordering::SeqCst);
}

/// Reconnect attempts started in this process (probe or rebuild), for tests.
static ATTEMPTS: AtomicU64 = AtomicU64::new(0);

/// Number of reconnect attempts started so far in this process. For tests that
/// count attempts without relying on a session having been built.
#[doc(hidden)]
pub fn attempts_for_test() -> u64 {
    ATTEMPTS.load(Ordering::SeqCst)
}

/// Sessions judged lost in this process, by the rule that decided it. Which rule
/// started a rebuild is what a test of one rule must see; a rebuild count alone
/// cannot tell the rules apart.
static LOST_BY_RTCP_SILENCE: AtomicU64 = AtomicU64::new(0);
static LOST_BY_FAILURE: AtomicU64 = AtomicU64::new(0);
static LOST_BY_NEVER_CONNECTED: AtomicU64 = AtomicU64::new(0);

/// How many sessions each detection rule has judged lost in this process.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LossCounts {
    /// No RTCP report from the far end for the block's report timeout, while
    /// the connection stayed up.
    pub rtcp_silence: u64,
    /// `connection-state` or `ice-connection-state` failed, or the connection
    /// closed.
    pub failed: u64,
    /// The session did not connect within the attempt timeout.
    pub never_connected: u64,
}

/// The losses judged so far, by rule. For tests that must show which rule
/// started a rebuild.
#[doc(hidden)]
pub fn losses_for_test() -> LossCounts {
    LossCounts {
        rtcp_silence: LOST_BY_RTCP_SILENCE.load(Ordering::SeqCst),
        failed: LOST_BY_FAILURE.load(Ordering::SeqCst),
        never_connected: LOST_BY_NEVER_CONNECTED.load(Ordering::SeqCst),
    }
}

/// How long the probe waits for a connection to the endpoint.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether something accepts connections at the host and port of `endpoint`.
///
/// Building a `whepsrc` against a server that is down costs a thread and file
/// descriptors that upstream never gives back (`docs/UPSTREAM_NOTES.md`), so a
/// retry first asks whether the server is there. A TCP connect is enough for
/// that: a server that accepts but then refuses the request is a case for the
/// session itself. Blocks the calling thread for at most [`PROBE_TIMEOUT`] per
/// resolved address, so call it from the supervisor thread only. The URL is
/// never logged here.
pub(crate) fn endpoint_answers(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint) else {
        // Not a URL we can probe: let the session fail on its own terms.
        return true;
    };
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return true;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match (host, port).to_socket_addrs() {
        Ok(addrs) => addrs
            .into_iter()
            .any(|a| TcpStream::connect_timeout(&a, PROBE_TIMEOUT).is_ok()),
        Err(_) => false,
    }
}

fn attempt_timeout() -> Duration {
    match TEST_ATTEMPT_TIMEOUT_MS.load(Ordering::SeqCst) {
        0 => ATTEMPT_TIMEOUT,
        ms => Duration::from_millis(ms),
    }
}

/// Longest wait between two attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// How often the supervisor looks at the flags and the flow.
const POLL: Duration = Duration::from_millis(100);

/// What the supervisor needs to know about the flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlowState {
    /// The flow has not reached PLAYING yet (or is paused): do not time sessions.
    NotStarted,
    Running,
    /// The flow is stopped or dropped: end the supervisor.
    Gone,
}

/// One WebRTC session that can be rebuilt.
pub(crate) trait Session: Send + 'static {
    fn flow_state(&mut self) -> FlowState;
    /// Whether the server answers. Asked before each rebuild; when it does not,
    /// nothing is built and the next attempt waits its backoff. Runs on the
    /// supervisor thread, so it may block briefly.
    fn endpoint_answers(&mut self) -> bool {
        true
    }
    /// Tear the old session down and build a new one that reports to
    /// `generation`. `Err` counts as a failed attempt.
    fn rebuild(&mut self, generation: u64) -> Result<(), String>;
    /// How long the far end may send no RTCP report before the session counts
    /// as lost. `None` (the default) turns this check off. Read on each pass,
    /// so it may be fixed for the life of the block.
    fn report_timeout(&self) -> Option<Duration> {
        None
    }
    /// Called once when the supervisor has decided the session is lost, before
    /// the first rebuild attempt. A publisher drops its input here so upstream
    /// does not stall while there is no session. Runs on the supervisor thread.
    fn on_lost(&mut self) {}
    /// Called once when a rebuilt session has connected. A publisher opens its
    /// input again and asks upstream for a key frame here. Runs on the
    /// supervisor thread.
    fn on_reconnected(&mut self) {}
}

/// Flags set by the webrtcbin signal handlers, read by the supervisor.
#[derive(Default)]
pub(crate) struct SessionWatch {
    /// Session number. A handler of an older session is ignored.
    generation: AtomicU64,
    connected: AtomicBool,
    lost: AtomicBool,
    stop: AtomicBool,
    /// RTCP reports from the far end seen in this session.
    reports: AtomicU64,
    /// The supervisor judged a session lost and no rebuilt one has connected
    /// yet. Unlike the flags above it outlives the sessions. Block health
    /// reads it.
    reconnecting: AtomicBool,
}

impl SessionWatch {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Ask the supervisor to end. Called when the flow stops.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Whether a lost session is still waiting for its replacement to connect.
    pub(crate) fn is_reconnecting(&self) -> bool {
        self.reconnecting.load(Ordering::SeqCst)
    }

    pub(crate) fn set_reconnecting(&self, reconnecting: bool) {
        self.reconnecting.store(reconnecting, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Start a new session: handlers of the old ones no longer count.
    fn begin_session(&self) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.connected.store(false, Ordering::SeqCst);
        self.lost.store(false, Ordering::SeqCst);
        self.reports.store(0, Ordering::SeqCst);
        generation
    }

    /// Count an RTCP report from the far end of session `generation`.
    pub(crate) fn report(&self, generation: u64) {
        if generation == self.generation.load(Ordering::SeqCst) {
            self.reports.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn mark(&self, generation: u64, connected: bool, lost: bool) {
        if generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        if connected {
            self.connected.store(true, Ordering::SeqCst);
        }
        if lost {
            self.lost.store(true, Ordering::SeqCst);
        }
    }
}

/// Delay before reconnect attempt `attempt` (1-based): 1, 2, 4, 8, 16 s, then
/// 30 s for every later attempt.
pub(crate) fn backoff(attempt: u32) -> Duration {
    let secs = 1u64 << attempt.saturating_sub(1).min(5);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

/// Report the state of `webrtcbin` to `watch` as session `generation`. The
/// handlers keep no reference to the element.
pub(crate) fn watch_webrtcbin(
    webrtcbin: &gst::Element,
    watch: &Arc<SessionWatch>,
    generation: u64,
) {
    if webrtcbin.has_property("connection-state") {
        let watch = Arc::clone(watch);
        webrtcbin.connect_notify(Some("connection-state"), move |obj, _| {
            let state = obj.property::<WebRTCPeerConnectionState>("connection-state");
            watch.mark(
                generation,
                state == WebRTCPeerConnectionState::Connected,
                matches!(
                    state,
                    WebRTCPeerConnectionState::Failed | WebRTCPeerConnectionState::Closed
                ),
            );
        });
    }
    if webrtcbin.has_property("ice-connection-state") {
        let watch = Arc::clone(watch);
        webrtcbin.connect_notify(Some("ice-connection-state"), move |obj, _| {
            let state = obj.property::<WebRTCICEConnectionState>("ice-connection-state");
            watch.mark(generation, false, state == WebRTCICEConnectionState::Failed);
        });
    }
}

/// Count the RTCP reports the far end sends to `rtpbin`, as session
/// `generation` of `watch`. Returns whether the count is wired up: an rtpbin
/// without the `on-ssrc-active` signal leaves it off, and a caller then must
/// not use a report timeout, or every session would look silent.
///
/// rtpbin emits `on-ssrc-active` when it processes an RTCP report from a
/// source, which for a publisher is the receiver's report. The handler only
/// bumps a counter and keeps no reference to the element, so it is safe on the
/// RTCP thread.
pub(crate) fn watch_rtpbin(
    rtpbin: &gst::Element,
    watch: &Arc<SessionWatch>,
    generation: u64,
) -> bool {
    if gst::glib::subclass::signal::SignalId::lookup("on-ssrc-active", rtpbin.type_()).is_none() {
        return false;
    }
    let watch = Arc::clone(watch);
    rtpbin.connect("on-ssrc-active", false, move |_| {
        watch.report(generation);
        None
    });
    true
}

/// Report what `element` can tell about its session to `watch`: the connection
/// state of a webrtcbin and the RTCP reports on an rtpbin. `reports_counted` is
/// set once an rtpbin whose reports are counted has been seen.
///
/// Matches on the factory, not the instance name: whipsink names its webrtcbin
/// "whip-webrtcbin", which a name prefix test misses, so the session never
/// looked connected and was rebuilt after the attempt timeout (#1357).
pub(crate) fn watch_session_element(
    element: &gst::Element,
    watch: &Arc<SessionWatch>,
    reports_counted: &AtomicBool,
    generation: u64,
) {
    let factory = element.factory().map(|f| f.name().to_string());
    let factory = factory.as_deref();
    if factory == Some("webrtcbin") {
        watch_webrtcbin(element, watch, generation);
    } else if factory == Some("rtpbin") {
        if watch_rtpbin(element, watch, generation) {
            reports_counted.store(true, Ordering::SeqCst);
        } else {
            warn!(
                "this rtpbin has no on-ssrc-active signal (GStreamer {}), so a session that \
                 loses its receiver is not detected; ICE failure still is",
                gst::version_string()
            );
        }
    }
}

/// [`watch_session_element`] for everything in `root`, now and as it grows. An
/// element added later may be a bin that already holds its children (a
/// webrtcbin holds its rtpbin), and a deep-element-added signal announces only
/// the bin, so the children are looked at as well. The handler keeps no
/// reference to any element.
pub(crate) fn watch_tree(
    root: &gst::Bin,
    watch: &Arc<SessionWatch>,
    reports_counted: &Arc<AtomicBool>,
    generation: u64,
) {
    for element in root.iterate_recurse().into_iter().flatten() {
        watch_session_element(&element, watch, reports_counted, generation);
    }
    let watch = Arc::clone(watch);
    let reports_counted = Arc::clone(reports_counted);
    root.connect("deep-element-added", false, move |values| {
        // A malformed emission must not panic inside a GObject callback.
        let element = values.get(2).and_then(|v| v.get::<gst::Element>().ok())?;
        watch_session_element(&element, &watch, &reports_counted, generation);
        if let Some(bin) = element.downcast_ref::<gst::Bin>() {
            for child in bin.iterate_recurse().into_iter().flatten() {
                watch_session_element(&child, &watch, &reports_counted, generation);
            }
        }
        None
    });
}

/// The flow a block's element is in, as the supervisor sees it. Finds the
/// pipeline once and keeps only a weak reference to it.
pub(crate) struct FlowTracker {
    element: gst::glib::WeakRef<gst::Element>,
    pipeline: Option<gst::glib::WeakRef<gst::Pipeline>>,
    /// The flow has been PLAYING (or starting) at least once.
    started: bool,
}

impl FlowTracker {
    /// Track the flow of `element`, which need not be in a pipeline yet.
    pub(crate) fn new(element: &gst::Element) -> Self {
        Self {
            element: element.downgrade(),
            pipeline: None,
            started: false,
        }
    }

    /// The flow's pipeline, once the element is in one.
    pub(crate) fn pipeline(&mut self) -> Option<gst::Pipeline> {
        if self.pipeline.is_none() {
            let mut parent = self.element.upgrade()?.parent();
            while let Some(p) = parent {
                if let Ok(pipeline) = p.clone().downcast::<gst::Pipeline>() {
                    self.pipeline = Some(pipeline.downgrade());
                    break;
                }
                parent = p.parent();
            }
        }
        self.pipeline.as_ref().and_then(|p| p.upgrade())
    }

    pub(crate) fn state(&mut self) -> FlowState {
        let Some(pipeline) = self.pipeline() else {
            // Not in a pipeline yet is not started; a pipeline that has gone, or
            // an element that has, means the flow is gone.
            let not_yet = self.pipeline.is_none() && self.element.upgrade().is_some();
            return if not_yet {
                FlowState::NotStarted
            } else {
                FlowState::Gone
            };
        };
        let state = pipeline.current_state();
        if state == gst::State::Playing {
            self.started = true;
            return FlowState::Running;
        }
        // A pipeline whose sinks wait for data can sit in a state change toward
        // PLAYING until media arrives; the pending state says it was started.
        let (_, _, pending) = pipeline.state(gst::ClockTime::ZERO);
        let starting = pending >= gst::State::Paused && pending > state;
        if starting {
            self.started = true;
            FlowState::Running
        } else if self.started && state < gst::State::Paused {
            FlowState::Gone
        } else {
            FlowState::NotStarted
        }
    }
}

/// Sleep for `total` in short steps. Returns false when the supervisor must end.
fn pause(watch: &SessionWatch, session: &mut impl Session, total: Duration) -> bool {
    let end = Instant::now() + total;
    loop {
        if watch.stopped() || session.flow_state() == FlowState::Gone {
            return false;
        }
        let now = Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep(POLL.min(end - now));
    }
}

/// Watch `session` until the flow ends, rebuilding it whenever it is lost.
/// `label` names the block in the log; it must not carry a URL.
pub(crate) fn supervise(watch: Arc<SessionWatch>, label: String, mut session: impl Session) {
    let mut attempt: u32 = 0;
    let mut up_since = Instant::now();
    let mut connected_at: Option<Instant> = None;
    // For the report timeout: the count seen last, and when it last changed
    // (or the session connected, whichever is later).
    let mut reports_seen: u64 = 0;
    let mut last_report_at = Instant::now();

    loop {
        if !pause(&watch, &mut session, POLL) {
            return;
        }
        if session.flow_state() == FlowState::NotStarted {
            up_since = Instant::now();
            continue;
        }

        if watch.connected.load(Ordering::SeqCst) {
            if connected_at.is_none() {
                connected_at = Some(Instant::now());
                last_report_at = Instant::now();
                reports_seen = watch.reports.load(Ordering::SeqCst);
                watch.set_reconnecting(false);
                if attempt > 0 {
                    info!("{}: reconnected after {} attempt(s)", label, attempt);
                    session.on_reconnected();
                }
            }
            attempt = 0;
        }
        let reports = watch.reports.load(Ordering::SeqCst);
        if reports != reports_seen {
            reports_seen = reports;
            last_report_at = Instant::now();
        }
        // Only a connected session can go silent; one that never connected is
        // the timed-out case below.
        let silent_for = match (session.report_timeout(), connected_at) {
            (Some(limit), Some(_)) if last_report_at.elapsed() > limit => {
                Some(last_report_at.elapsed())
            }
            _ => None,
        };
        let never_connected = !watch.connected.load(Ordering::SeqCst);
        let timed_out = never_connected && up_since.elapsed() > attempt_timeout();
        if !watch.lost.load(Ordering::SeqCst) && !timed_out && silent_for.is_none() {
            continue;
        }

        // One rule gets the credit, in this order: a state the webrtcbin
        // reported, the attempt timeout, and last the report silence.
        let connected = connected_at.take();
        if watch.lost.load(Ordering::SeqCst) {
            LOST_BY_FAILURE.fetch_add(1, Ordering::SeqCst);
        } else if timed_out {
            LOST_BY_NEVER_CONNECTED.fetch_add(1, Ordering::SeqCst);
        } else {
            LOST_BY_RTCP_SILENCE.fetch_add(1, Ordering::SeqCst);
        }
        match (connected, silent_for) {
            (Some(_), Some(silent)) if !watch.lost.load(Ordering::SeqCst) => warn!(
                "{}: no RTCP report from the far end for {:.1}s while the connection stayed up, \
                 reconnecting with backoff",
                label,
                silent.as_secs_f32()
            ),
            (Some(at), _) => warn!(
                "{}: session lost {:.1}s after it connected, reconnecting with backoff",
                label,
                at.elapsed().as_secs_f32()
            ),
            (None, _) => warn!("{}: session did not connect, reconnecting", label),
        }
        watch.set_reconnecting(true);
        session.on_lost();

        // Retry until a rebuilt session is in place; the next pass of the
        // outer loop then judges it.
        loop {
            attempt += 1;
            let delay = match TEST_BACKOFF_MS.load(Ordering::SeqCst) {
                0 => backoff(attempt),
                ms => Duration::from_millis(ms),
            };
            info!(
                "{}: reconnect attempt {} in {:.1}s",
                label,
                attempt,
                delay.as_secs_f32()
            );
            if !pause(&watch, &mut session, delay) {
                return;
            }
            ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            if !session.endpoint_answers() {
                warn!(
                    "{}: reconnect attempt {}: the server does not answer, not building a session",
                    label, attempt
                );
                continue;
            }
            let generation = watch.begin_session();
            match session.rebuild(generation) {
                Ok(()) => {
                    up_since = Instant::now();
                    reports_seen = 0;
                    break;
                }
                Err(e) => warn!("{}: reconnect attempt {} failed: {}", label, attempt, e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_the_cap() {
        let secs: Vec<u64> = (1..=8).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(backoff(1000).as_secs(), 30);
    }

    #[test]
    fn old_generation_is_ignored() {
        let watch = SessionWatch::new();
        let old = watch.generation.load(Ordering::SeqCst);
        let new = watch.begin_session();
        watch.mark(old, true, true);
        assert!(!watch.connected.load(Ordering::SeqCst));
        assert!(!watch.lost.load(Ordering::SeqCst));
        watch.mark(new, false, true);
        assert!(watch.lost.load(Ordering::SeqCst));
    }

    #[test]
    fn probe_tells_a_listening_port_from_a_closed_one() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(endpoint_answers(&format!(
            "http://127.0.0.1:{port}/whep?t=x"
        )));
        drop(listener);
        assert!(!endpoint_answers(&format!("http://127.0.0.1:{port}/whep")));
    }

    struct Fake {
        rebuilds: Arc<AtomicU64>,
        watch: Arc<SessionWatch>,
    }

    impl Session for Fake {
        fn flow_state(&mut self) -> FlowState {
            if self.rebuilds.load(Ordering::SeqCst) >= 1 {
                FlowState::Gone
            } else {
                FlowState::Running
            }
        }
        fn rebuild(&mut self, generation: u64) -> Result<(), String> {
            self.rebuilds.fetch_add(1, Ordering::SeqCst);
            self.watch.mark(generation, true, false);
            Ok(())
        }
    }

    #[test]
    fn lost_session_is_rebuilt_and_gone_flow_ends_supervisor() {
        let watch = SessionWatch::new();
        let rebuilds = Arc::new(AtomicU64::new(0));
        watch.mark(0, false, true);
        let session = Fake {
            rebuilds: Arc::clone(&rebuilds),
            watch: Arc::clone(&watch),
        };
        // Attempt 1 waits one backoff step; the fake ends the flow after one rebuild.
        supervise(Arc::clone(&watch), "test".to_string(), session);
        assert_eq!(rebuilds.load(Ordering::SeqCst), 1);
    }

    /// A session that stays connected but whose far end sends no reports.
    struct Quiet {
        rebuilds: Arc<AtomicU64>,
        lost_calls: Arc<AtomicU64>,
        reconnected_calls: Arc<AtomicU64>,
        watch: Arc<SessionWatch>,
        /// The flow ends at this time.
        end: Instant,
    }

    impl Session for Quiet {
        fn flow_state(&mut self) -> FlowState {
            if Instant::now() >= self.end || self.rebuilds.load(Ordering::SeqCst) >= 1 {
                FlowState::Gone
            } else {
                FlowState::Running
            }
        }
        fn report_timeout(&self) -> Option<Duration> {
            Some(Duration::from_millis(300))
        }
        fn on_lost(&mut self) {
            self.lost_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn on_reconnected(&mut self) {
            self.reconnected_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn rebuild(&mut self, generation: u64) -> Result<(), String> {
            self.rebuilds.fetch_add(1, Ordering::SeqCst);
            self.watch.mark(generation, true, false);
            Ok(())
        }
    }

    fn quiet(
        watch: &Arc<SessionWatch>,
        run_for: Duration,
    ) -> (Quiet, Arc<AtomicU64>, Arc<AtomicU64>) {
        let rebuilds = Arc::new(AtomicU64::new(0));
        let lost_calls = Arc::new(AtomicU64::new(0));
        let session = Quiet {
            rebuilds: Arc::clone(&rebuilds),
            lost_calls: Arc::clone(&lost_calls),
            reconnected_calls: Arc::new(AtomicU64::new(0)),
            watch: Arc::clone(watch),
            end: Instant::now() + run_for,
        };
        (session, rebuilds, lost_calls)
    }

    /// The case the connection state cannot show: connected, nothing coming
    /// back. The session is dropped for the input to be closed, then rebuilt.
    #[test]
    fn connected_session_without_reports_is_rebuilt() {
        let watch = SessionWatch::new();
        watch.mark(0, true, false);
        let (session, rebuilds, lost_calls) = quiet(&watch, Duration::from_secs(30));
        supervise(Arc::clone(&watch), "test".to_string(), session);
        assert_eq!(rebuilds.load(Ordering::SeqCst), 1);
        assert_eq!(lost_calls.load(Ordering::SeqCst), 1);
    }

    /// A far end that keeps reporting keeps its session.
    #[test]
    fn connected_session_with_reports_is_kept() {
        let watch = SessionWatch::new();
        watch.mark(0, true, false);
        let (session, rebuilds, lost_calls) = quiet(&watch, Duration::from_millis(1500));
        let reporter = Arc::clone(&watch);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_reporter = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stop_reporter.load(Ordering::SeqCst) {
                reporter.report(0);
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        supervise(Arc::clone(&watch), "test".to_string(), session);
        stop.store(true, Ordering::SeqCst);
        thread.join().unwrap();
        assert_eq!(rebuilds.load(Ordering::SeqCst), 0);
        assert_eq!(lost_calls.load(Ordering::SeqCst), 0);
    }

    /// Records whether the watch says "reconnecting" at each step.
    struct Reporting {
        seen: Arc<std::sync::Mutex<Vec<(&'static str, bool)>>>,
        watch: Arc<SessionWatch>,
        reconnected: bool,
    }

    impl Reporting {
        fn note(&self, step: &'static str) {
            let reconnecting = self.watch.is_reconnecting();
            self.seen.lock().unwrap().push((step, reconnecting));
        }
    }

    impl Session for Reporting {
        fn flow_state(&mut self) -> FlowState {
            if self.reconnected {
                FlowState::Gone
            } else {
                FlowState::Running
            }
        }
        fn on_lost(&mut self) {
            self.note("lost");
        }
        fn rebuild(&mut self, generation: u64) -> Result<(), String> {
            self.note("rebuild");
            self.watch.mark(generation, true, false);
            Ok(())
        }
        fn on_reconnected(&mut self) {
            self.note("reconnected");
            self.reconnected = true;
        }
    }

    /// Every block reads the same flag, so this is what all of them report.
    #[test]
    fn a_lost_session_is_reconnecting_until_the_rebuilt_one_connects() {
        let watch = SessionWatch::new();
        assert!(!watch.is_reconnecting());
        watch.mark(0, false, true);
        let seen = Arc::default();
        let session = Reporting {
            seen: Arc::clone(&seen),
            watch: Arc::clone(&watch),
            reconnected: false,
        };
        supervise(Arc::clone(&watch), "test".to_string(), session);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("lost", true), ("rebuild", true), ("reconnected", false)]
        );
        assert!(!watch.is_reconnecting());
    }

    #[test]
    fn report_of_an_old_session_is_ignored() {
        let watch = SessionWatch::new();
        let old = watch.begin_session();
        let new = watch.begin_session();
        watch.report(old);
        assert_eq!(watch.reports.load(Ordering::SeqCst), 0);
        watch.report(new);
        assert_eq!(watch.reports.load(Ordering::SeqCst), 1);
        watch.begin_session();
        assert_eq!(watch.reports.load(Ordering::SeqCst), 0);
    }
}
