//! Reconnect supervision for a WebRTC session that can be lost while its flow
//! runs (#1356).
//!
//! A session counts as lost when its webrtcbin reports `connection-state` or
//! `ice-connection-state` `failed` (or the connection `closed`), or when it has
//! not connected within [`ATTEMPT_TIMEOUT`] of its start. The second case is
//! how a refused or failed WHEP request shows: the session never connects.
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
pub(super) const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);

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
pub(super) fn endpoint_answers(endpoint: &str) -> bool {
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
pub(super) enum FlowState {
    /// The flow has not reached PLAYING yet (or is paused): do not time sessions.
    NotStarted,
    Running,
    /// The flow is stopped or dropped: end the supervisor.
    Gone,
}

/// One WebRTC session that can be rebuilt.
pub(super) trait Session: Send + 'static {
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
}

/// Flags set by the webrtcbin signal handlers, read by the supervisor.
#[derive(Default)]
pub(super) struct SessionWatch {
    /// Session number. A handler of an older session is ignored.
    generation: AtomicU64,
    connected: AtomicBool,
    lost: AtomicBool,
    stop: AtomicBool,
}

impl SessionWatch {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Ask the supervisor to end. Called when the flow stops.
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Start a new session: handlers of the old ones no longer count.
    fn begin_session(&self) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.connected.store(false, Ordering::SeqCst);
        self.lost.store(false, Ordering::SeqCst);
        generation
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
pub(super) fn backoff(attempt: u32) -> Duration {
    let secs = 1u64 << attempt.saturating_sub(1).min(5);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

/// Report the state of `webrtcbin` to `watch` as session `generation`. The
/// handlers keep no reference to the element.
pub(super) fn watch_webrtcbin(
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
pub(super) fn supervise(watch: Arc<SessionWatch>, label: String, mut session: impl Session) {
    let mut attempt: u32 = 0;
    let mut up_since = Instant::now();
    let mut connected_at: Option<Instant> = None;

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
                if attempt > 0 {
                    info!("{}: reconnected after {} attempt(s)", label, attempt);
                }
            }
            attempt = 0;
        }
        let never_connected = !watch.connected.load(Ordering::SeqCst);
        let timed_out = never_connected && up_since.elapsed() > attempt_timeout();
        if !watch.lost.load(Ordering::SeqCst) && !timed_out {
            continue;
        }

        match connected_at.take() {
            Some(at) => warn!(
                "{}: session lost {:.1}s after it connected, reconnecting with backoff",
                label,
                at.elapsed().as_secs_f32()
            ),
            None => warn!("{}: session did not connect, reconnecting", label),
        }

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
}
