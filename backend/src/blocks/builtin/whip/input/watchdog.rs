//! WHIP Input inactivity watchdog: reaps a session that stops producing usable media.

use crate::whip_session_manager::{
    SessionActivity, SessionCleanupRequest, StallSide, DECODE_GRACE,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use strom_types::WhipSessionEndReason;
use tokio::sync::mpsc::UnboundedSender;
use tracing::info;

/// How long a session may go without producing usable media before the watchdog
/// tears it down; see `SessionActivity::idle`.
pub(super) const INACTIVITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a session may exist without a single buffer arriving before the
/// watchdog tears it down; see `SessionActivity::no_media_for`.
///
/// Counted from session creation, so it has to cover signalling and ICE, which
/// through a TURN relay can take well over `INACTIVITY_TIMEOUT`: a bound near it
/// would reap a client that is merely slow to connect. 45 s is the middle of the
/// 30-60 s range in #1037.
const NO_MEDIA_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

const _: () = assert!(INACTIVITY_TIMEOUT.as_millis() < NO_MEDIA_TIMEOUT.as_millis());

// A session is not judged until `DECODE_GRACE` has passed, so a timeout inside
// it would never reap a session that decodes nothing.
const _: () = assert!(DECODE_GRACE.as_millis() < INACTIVITY_TIMEOUT.as_millis());

/// How often the watchdog re-checks its stop flag while waiting.
const WATCHDOG_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Sleep until `deadline`, waking every `WATCHDOG_POLL` to re-check `stop`.
///
/// Returns true if `stop` was set (the caller should give up), false if the
/// deadline was reached. The wait is sliced rather than one long sleep so a
/// session's watchdog thread cannot outlive the session: a watchdog that fires
/// after teardown asks the session manager to clean up a port it no longer knows,
/// and the manager then marks that recycled port pending cleanup for nothing.
fn wait_until_deadline_or_stop(stop: &AtomicBool, deadline: Instant) -> bool {
    loop {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(WATCHDOG_POLL.min(deadline - now));
    }
}

/// Block until the session has gone `timeout` without producing usable media, or
/// until `stop` is set.
///
/// Returns `Some((idle_ms, side))` once the idle time crosses `timeout`, or
/// `None` if a teardown path set `stop` first. `side` names which stamp froze,
/// so the reap log can point at the publisher or at the flow's own consumers.
///
/// Idle comes from `SessionActivity::idle`, so this reaps both a publisher that
/// went away and a seat that keeps receiving RTP while nothing comes out of its
/// slot's chain. `None` from it means the session must not be judged yet — still
/// negotiating, or inside the grace a decoder gets before its first frame — and
/// the clock has not started. The one exception is a session that has never
/// received a buffer: it is reaped once `NO_MEDIA_TIMEOUT` has passed since it
/// was created, and reported against the publisher.
///
/// Idle is re-evaluated on every `WATCHDOG_POLL` tick. The poll must stay finer than
/// `timeout`: evaluating once per `timeout` puts detection anywhere between one and
/// two full timeouts, since a drop landing just after a check goes unnoticed until
/// the next one.
fn wait_for_inactivity(
    stop: &AtomicBool,
    activity: &SessionActivity,
    timeout: std::time::Duration,
) -> Option<(u64, StallSide)> {
    loop {
        if wait_until_deadline_or_stop(stop, Instant::now() + WATCHDOG_POLL) {
            return None;
        }
        let Some((idle, side)) = activity.idle() else {
            if let Some(waited) = activity
                .no_media_for()
                .filter(|waited| *waited >= NO_MEDIA_TIMEOUT)
            {
                return Some((waited.as_millis() as u64, StallSide::Ingress));
            }
            continue;
        };
        if idle >= timeout {
            return Some((idle.as_millis() as u64, side));
        }
    }
}

/// The body of a session's watchdog thread: wait until the session on `port`
/// has gone `timeout` without usable media, then ask for its cleanup. Returns
/// without asking when another path finishes with the session first.
pub(super) fn watch_session(
    stop: &AtomicBool,
    activity: &SessionActivity,
    timeout: std::time::Duration,
    port: u16,
    cleanup_tx: &UnboundedSender<SessionCleanupRequest>,
) {
    // None when another path (ICE callback, DELETE, flow stop) finished with
    // this session first.
    let Some((idle_ms, side)) = wait_for_inactivity(stop, activity, timeout) else {
        return;
    };
    if !stop.swap(true, Ordering::SeqCst) {
        info!(
            "WHIP Input: Inactivity timeout ({}ms without usable media: {}) on port {}, triggering cleanup",
            idle_ms, side, port
        );
        let _ = cleanup_tx.send(SessionCleanupRequest {
            port,
            reason: format!("inactivity ({}ms without usable media: {})", idle_ms, side),
            end_reason: WhipSessionEndReason::IdleReaped,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whip_session_manager::{ActivityStamp, SlotOutput};
    use std::sync::Arc;

    /// The inactivity watchdog must stop as soon as a teardown path sets the
    /// session's `cleanup_sent` flag, not when its next timeout would have been.
    /// A watchdog that outlives its session sends a cleanup request for a port the
    /// session manager no longer knows, which marks that recycled port poisoned.
    #[test]
    fn watchdog_wait_returns_as_soon_as_the_stop_flag_is_set() {
        let stop = Arc::new(AtomicBool::new(false));
        let setter = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            setter.store(true, Ordering::SeqCst);
        });

        // A deadline far beyond the flag: a wait that ignores the flag fails here by
        // running the full 30 s, rather than returning in a poll interval.
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let started = Instant::now();
        let stopped = wait_until_deadline_or_stop(&stop, deadline);

        assert!(
            stopped,
            "wait must report that it was stopped, not timed out"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "wait took {:?} — it is not polling the stop flag",
            started.elapsed()
        );
    }

    /// With no stop flag set the wait must still run to its deadline, otherwise the
    /// watchdog would never reach its inactivity check.
    #[test]
    fn watchdog_wait_runs_to_the_deadline_when_not_stopped() {
        let stop = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + std::time::Duration::from_millis(300);
        let stopped = wait_until_deadline_or_stop(&stop, deadline);

        assert!(!stopped, "wait must report a timeout, not a stop");
        assert!(
            Instant::now() >= deadline,
            "wait returned before its deadline"
        );
    }

    /// A dead session must be detected on the first poll after it crosses the
    /// inactivity threshold, not at the next whole-timeout boundary.
    ///
    /// The session starts with its last buffer `timeout - 50 ms` ago, so it crosses
    /// the threshold 50 ms into the wait. Polling sees that on its first tick, one
    /// `WATCHDOG_POLL` in. Evaluating once per `timeout` cannot: its first check runs
    /// a whole `timeout` in, because the sliced sleep never returns before its
    /// deadline. So "detected before one timeout had passed" separates the two with
    /// no dependence on scheduler latency in the failing direction, and the passing
    /// side has `timeout - WATCHDOG_POLL` of headroom for one late wakeup. There is
    /// no helper thread whose own wakeup could land late and move the threshold.
    #[test]
    fn watchdog_detects_inactivity_within_one_poll_of_the_timeout() {
        let timeout = std::time::Duration::from_secs(2);
        let idle_at_start = timeout - std::time::Duration::from_millis(50);
        let stop = Arc::new(AtomicBool::new(false));
        // Running for a minute already, so the decoder's grace is long spent and
        // only the inactivity timeout is under test. Both stamps froze together.
        let stalled =
            || ActivityStamp::backdated(std::time::Duration::from_secs(60), idle_at_start);
        let activity = Arc::new(SessionActivity::from_stamps(
            stalled(),
            Arc::new(SlotOutput::with_audio(stalled())),
        ));

        let started = Instant::now();
        let (idle_ms, side) = wait_for_inactivity(&stop, &activity, timeout)
            .expect("watchdog must report inactivity, not a stop");
        let detection = started.elapsed();

        // Both stamps froze together, which is a publisher that went away.
        assert_eq!(
            side,
            StallSide::Ingress,
            "a session whose arrivals stopped must be reported against the publisher"
        );

        assert!(
            detection < timeout,
            "inactivity took {:?} to detect with a {:?} timeout and a {:?} poll, for a \
             session that crossed the threshold 50 ms in — idle is being evaluated once \
             per timeout, not once per poll",
            detection,
            timeout,
            WATCHDOG_POLL
        );
        assert!(
            idle_ms >= timeout.as_millis() as u64,
            "reported idle time was {} ms, below the {:?} timeout it was reaped for",
            idle_ms,
            timeout
        );
    }

    /// The inactivity wait must abandon a session the moment a teardown path claims
    /// it, even though the session never went idle.
    #[test]
    fn watchdog_inactivity_wait_gives_up_when_stopped() {
        let stop = Arc::new(AtomicBool::new(false));
        // Still negotiating: nothing has arrived, so the idle clock never starts
        // and only the stop flag can end the wait.
        let activity = Arc::new(SessionActivity::new(
            Instant::now(),
            Arc::new(SlotOutput::new(Instant::now())),
        ));

        let setter = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            setter.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let result = wait_for_inactivity(&stop, &activity, std::time::Duration::from_secs(30));

        assert!(
            result.is_none(),
            "a stopped wait must not report inactivity"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "wait took {:?} — it is not polling the stop flag",
            started.elapsed()
        );
    }

    /// The watchdog reads the same signal slot takeover does, so it reaps a seat
    /// that keeps receiving RTP while nothing comes out of its slot's chain.
    /// Measured on arriving bytes alone such a seat never goes idle, and holds
    /// its slot for as long as its publisher keeps sending.
    #[test]
    fn watchdog_reaps_a_session_that_receives_media_it_never_decodes() {
        let stop = Arc::new(AtomicBool::new(false));
        // Receiving for a minute already, so the decoder's grace is long spent.
        let activity = Arc::new(SessionActivity::from_stamps(
            ActivityStamp::backdated(
                std::time::Duration::from_secs(60),
                std::time::Duration::ZERO,
            ),
            Arc::new(SlotOutput::new(Instant::now())),
        ));

        let publisher_stop = Arc::new(AtomicBool::new(false));
        let receiving = activity.clone();
        let stop_receiving = publisher_stop.clone();
        std::thread::spawn(move || {
            while !stop_receiving.load(Ordering::SeqCst) {
                receiving.touch_ingress(true);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });

        // The wait never returns while the seat counts as live, so it runs on its
        // own thread: a regression has to fail this test, not hang it.
        let (tx, rx) = std::sync::mpsc::channel();
        let watched = activity.clone();
        std::thread::spawn(move || {
            let _ = tx.send(wait_for_inactivity(&stop, &watched, INACTIVITY_TIMEOUT));
        });
        let reaped = rx.recv_timeout(std::time::Duration::from_secs(5));
        publisher_stop.store(true, Ordering::SeqCst);

        assert!(
            matches!(reaped, Ok(Some((ms, StallSide::Output))) if ms >= INACTIVITY_TIMEOUT.as_millis() as u64),
            "a seat receiving RTP it never decodes must be reaped against the \
             slot's output, not held alive by its arriving-bytes counter: {:?}",
            reaped
        );
    }

    /// A session the watchdog reaps is reported as `idle_reaped`, through the
    /// real watchdog body and the manager's cleanup task.
    #[tokio::test]
    async fn a_reaped_session_ends_as_idle_reaped() {
        use crate::events::EventBroadcaster;
        use crate::whip_session_manager::WhipSessionManager;
        use strom_types::StromEvent;

        gstreamer::init().unwrap();
        let events = EventBroadcaster::default();
        let mut rx = events.subscribe();
        let manager = Arc::new(WhipSessionManager::with_events(events));
        manager.start_cleanup_task();

        let long_dead = || {
            ActivityStamp::backdated(
                std::time::Duration::from_secs(60),
                std::time::Duration::from_secs(30),
            )
        };
        let activity = Arc::new(SessionActivity::from_stamps(
            long_dead(),
            Arc::new(SlotOutput::with_audio(long_dead())),
        ));
        // The fixture registers on port 0.
        manager.register_stalled_session_for_tests(
            "endpoint",
            activity.clone(),
            gstreamer::Pipeline::new(),
        );

        let cleanup_tx = manager.cleanup_sender();
        tokio::task::spawn_blocking(move || {
            let stop = AtomicBool::new(false);
            watch_session(&stop, &activity, INACTIVITY_TIMEOUT, 0, &cleanup_tx);
        })
        .await
        .unwrap();

        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let StromEvent::WhipSessionEnded {
                    session_id, reason, ..
                } = rx.recv().await.expect("event channel open")
                {
                    return (session_id, reason);
                }
            }
        })
        .await
        .expect("no WhipSessionEnded within 5 s of the reap");
        assert_eq!(
            ended,
            (
                "endpoint-session".to_string(),
                WhipSessionEndReason::IdleReaped,
            )
        );
    }

    /// Run the inactivity wait on its own thread for at most `patience`, then
    /// stop it. `None` if it had not reaped the session by then. The wait never
    /// returns for a session it keeps, so a test cannot call it directly.
    fn reaped_within(
        activity: Arc<SessionActivity>,
        patience: std::time::Duration,
    ) -> Option<(u64, StallSide)> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopper = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(wait_for_inactivity(&stopper, &activity, INACTIVITY_TIMEOUT));
        });
        let reaped = rx.recv_timeout(patience);
        stop.store(true, Ordering::SeqCst);
        reaped.ok().flatten()
    }

    /// A session created `age` ago that has not received a buffer.
    fn silent_session(age: std::time::Duration) -> Arc<SessionActivity> {
        Arc::new(SessionActivity::new(
            Instant::now() - age,
            Arc::new(SlotOutput::new(Instant::now())),
        ))
    }

    /// A session that never sent a buffer has no idle time to judge, so only
    /// the bound counted from its creation can reap it (#1037).
    #[test]
    fn watchdog_reaps_a_session_that_never_sent_media_past_the_bound() {
        let activity = silent_session(NO_MEDIA_TIMEOUT + std::time::Duration::from_secs(5));
        assert!(activity.idle().is_none(), "premise: idle must not judge it");

        let reaped = reaped_within(activity, std::time::Duration::from_secs(5));

        assert!(
            matches!(reaped, Some((ms, StallSide::Ingress)) if ms >= NO_MEDIA_TIMEOUT.as_millis() as u64),
            "a session with no media past the bound must be reaped: {:?}",
            reaped
        );
    }

    /// Inside the bound the session may still be negotiating and is left alone.
    #[test]
    fn watchdog_keeps_a_session_without_media_inside_the_bound() {
        let activity = silent_session(NO_MEDIA_TIMEOUT - std::time::Duration::from_secs(20));

        // Several polls, well inside the 20 s left. A reap would arrive in one.
        let reaped = reaped_within(activity, std::time::Duration::from_millis(1500));

        assert!(
            reaped.is_none(),
            "a session inside the no-media bound was reaped: {:?}",
            reaped
        );
    }

    /// The bound is only for a session that never sent anything. One whose first
    /// media arrived late, older than the bound and not yet judged by `idle`,
    /// keeps the ordinary idle rule.
    #[test]
    fn watchdog_no_media_bound_does_not_apply_once_media_has_arrived() {
        let activity = silent_session(NO_MEDIA_TIMEOUT * 2);
        activity.touch_ingress(false);
        assert!(
            activity.idle().is_none(),
            "premise: inside the decode grace"
        );
        assert!(activity.no_media_for().is_none());

        let reaped = reaped_within(activity, std::time::Duration::from_millis(1500));

        assert!(
            reaped.is_none(),
            "a session that has sent media was reaped by the no-media bound: {:?}",
            reaped
        );
    }
}
