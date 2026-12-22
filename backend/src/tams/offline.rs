//! Offline mode of TAMS Output: writing one media file into a store faster
//! than real time (#1618, item 1 of #1611).
//!
//! Three things differ from the live mode, which is the default and unchanged:
//!
//! - **Time model.** A segment's TAI is `start_tai + running time`, with no
//!   re-anchoring against host TAI and no capture time from a reference
//!   timestamp. `start_tai` is the one the caller gave, else the host TAI when
//!   the first fragment of the pipeline run opened, taken once and shared by
//!   every TAMS Output of that run (see [`Offline::start_tai`]), so the angles
//!   of one flow stay aligned as they do in the live mapping (#966).
//! - **Back-pressure.** A finished fragment that finds the upload channel full
//!   is not parked on disk. The producer waits for room instead
//!   ([`OfflineGate::wait_for_segment_room`] on the streaming thread before a
//!   sample enters the segmenter, [`OfflineGate::send_waiting`] on the
//!   segmenter's finisher thread), so a file goes as fast as the encoders and the upload
//!   take it. The offline channel is short ([`OFFLINE_CHANNEL_CAPACITY`]), and
//!   the fragments queued on the finisher count against its room, so that this
//!   also bounds the segment files waiting on disk.
//! - **Essence skew.** Nothing paces video against audio, so the segmenter
//!   waits for a lagging essence over several segments
//!   ([`crate::tams::segmenter::Skew::UNPACED`]).
//!
//! The wait on the streaming thread holds no lock and no GStreamer object
//! beyond the appsink the callback was given. It ends on every one of: room
//! in the channel, a closed channel, a flush on the appsink, a stop of the
//! flow (the stop drain sets the gate) and the element or any bin above it
//! being on its way down ([`element_is_up`]; a teardown that runs no stop
//! drain, such as a drop of the pipeline manager). A wait that ends without room lets the
//! sample go on; the fragment then takes the live path (parked on disk when
//! the channel is full or closed), so nothing is lost on the way out.

use crate::tams::segmenter::Segmenter;
use crate::tams::uploader::FragmentReady;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use strom_types::FlowId;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Sender, WeakSender};
use tracing::debug;

/// Fragments the offline upload channel holds. Live mode holds
/// [`crate::tams::uploader::CHANNEL_CAPACITY`], which a file import would fill
/// with segment files on disk before the first wait. A few fragments keep the
/// uploader busy while bounding disk use.
pub const OFFLINE_CHANNEL_CAPACITY: usize = 8;

/// How often a waiting producer looks again.
const POLL: Duration = Duration::from_millis(20);

/// An entry nobody has asked for in this long is dropped when another is added.
const START_IDLE: Duration = Duration::from_secs(3600);

/// The offline settings of one TAMS Output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offline {
    /// The start TAI the caller gave, in ns; `None` takes it at the first buffer.
    pub start_tai_ns: Option<u64>,
}

struct StartEntry {
    base_time_ns: u64,
    start_tai_ns: u64,
    last_used: Instant,
}

/// One start TAI per pipeline run: the Strom flow id, with the base time of
/// the run, so a restarted flow takes a new one. It is per pipeline, not per
/// block, on purpose: the TAMS Outputs of one flow must put a running time at
/// the same TAI. Flows never share an entry, whatever their block ids.
static STARTS: LazyLock<Mutex<HashMap<FlowId, StartEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl Offline {
    /// The start TAI of the pipeline run of `flow_id` (base time `base_time_ns`).
    /// The caller's, when given; else the first one asked for, which `now`
    /// supplies (host TAI) and every later block of the run gets too.
    pub fn start_tai(&self, flow_id: FlowId, base_time_ns: u64, now: impl FnOnce() -> u64) -> u64 {
        if let Some(start) = self.start_tai_ns {
            return start;
        }
        let mut map = STARTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&flow_id) {
            if entry.base_time_ns == base_time_ns {
                entry.last_used = Instant::now();
                return entry.start_tai_ns;
            }
        }
        map.retain(|_, e| e.last_used.elapsed() < START_IDLE);
        let start_tai_ns = now();
        map.insert(
            flow_id,
            StartEntry {
                base_time_ns,
                start_tai_ns,
                last_used: Instant::now(),
            },
        );
        start_tai_ns
    }
}

/// TAI of a buffer with this running time: `start_tai + running time`.
pub fn offline_tai_ns(start_tai_ns: u64, running_time_ns: u64) -> u64 {
    start_tai_ns.saturating_add(running_time_ns)
}

/// Read a TAMS timestamp, `<seconds>:<nanoseconds>` (the nanoseconds part
/// optional), as nanoseconds.
pub fn parse_start_tai(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let (secs, nanos) = text.split_once(':').unwrap_or((text, "0"));
    let secs: u64 = secs.parse().map_err(|_| {
        format!(
            "'{}' is not a TAMS timestamp (<seconds>:<nanoseconds>)",
            text
        )
    })?;
    let nanos: u64 = nanos
        .parse()
        .ok()
        .filter(|n| *n < 1_000_000_000)
        .ok_or_else(|| {
            format!(
                "'{}' is not a TAMS timestamp (<seconds>:<nanoseconds>)",
                text
            )
        })?;
    secs.checked_mul(1_000_000_000)
        .and_then(|s| s.checked_add(nanos))
        .ok_or_else(|| format!("'{}' is out of range", text))
}

/// Whether the upload channel has room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    Free,
    Full,
    /// The uploader is gone (or the channel's senders are).
    Closed,
}

/// The room in the channel behind `tx`, which is held weakly so that a wait
/// never keeps the channel open. `queued` is the number of fragments on their
/// way to the channel ([`Segmenter::finishing`]): each takes a slot of the
/// room. Without them the producer runs ahead while the finisher works, and a stop parks what has queued up (#1641).
fn room_in(tx: &WeakSender<FragmentReady>, queued: usize) -> Room {
    match tx.upgrade() {
        None => Room::Closed,
        Some(tx) if tx.is_closed() => Room::Closed,
        Some(tx) if tx.capacity() <= queued => Room::Full,
        Some(_) => Room::Free,
    }
}

/// Whether `element` and every bin above it may still carry data: none is
/// below PAUSED, and none has a pending state below PLAYING.
///
/// A teardown without a stop drain (the pipeline goes to NULL, or its manager
/// is dropped) cannot set the gate. The sink's own state is no help either:
/// `basesink` holds its preroll lock while it renders, so the change from
/// PLAYING to PAUSED waits for the callback that waits for room, and the
/// sink's current state stays PLAYING. The pending state is set before the
/// change starts, on the pipeline and on the sink when the bin reaches it, so
/// the wait sees the teardown and lets the callback return. Reads each state
/// without waiting (timeout zero). Holds a reference only for the call.
pub fn element_is_up(element: &gst::Element) -> bool {
    let mut next = Some(element.clone());
    while let Some(e) = next {
        let (_, current, pending) = e.state(gst::ClockTime::ZERO);
        if current < gst::State::Paused
            || (pending != gst::State::VoidPending && pending < gst::State::Playing)
        {
            return false;
        }
        next = e.parent().and_then(|p| p.downcast::<gst::Element>().ok());
    }
    true
}

/// Why a wait for room ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEnd {
    Room,
    Closed,
    Flushing,
    Stopped,
    NotPlaying,
}

/// What ends a wait besides room. One per TAMS chain, shared by its appsinks,
/// its finisher thread and its stop drain.
#[derive(Debug, Default)]
pub struct OfflineGate {
    stopping: AtomicBool,
    flushing: AtomicBool,
}

impl OfflineGate {
    /// The flow is being stopped: every wait ends and nothing waits again.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// A flush started (true) or ended (false) on one of the appsinks.
    pub fn set_flushing(&self, flushing: bool) {
        self.flushing.store(flushing, Ordering::Release);
    }

    /// The producer's wait: on the streaming thread, until the channel behind
    /// `tx` has room beyond what `segmenter` has queued on its finisher, or one
    /// of the other ends (see the module docs). `up` says whether the appsink
    /// the thread runs in can still carry data ([`element_is_up`]).
    pub fn wait_for_segment_room(
        &self,
        tx: &WeakSender<FragmentReady>,
        segmenter: &Segmenter,
        up: impl Fn() -> bool,
    ) -> WaitEnd {
        self.wait_for_room(|| room_in(tx, segmenter.finishing()), up)
    }

    /// Wait until `room` says there is room, or one of the other ends. Private,
    /// so that the producer cannot wait without counting the finisher (#1641).
    fn wait_for_room(&self, room: impl Fn() -> Room, up: impl Fn() -> bool) -> WaitEnd {
        let mut waited_since: Option<Instant> = None;
        let end = loop {
            if self.stopping.load(Ordering::Acquire) {
                break WaitEnd::Stopped;
            }
            if self.flushing.load(Ordering::Acquire) {
                break WaitEnd::Flushing;
            }
            match room() {
                Room::Free => break WaitEnd::Room,
                Room::Closed => break WaitEnd::Closed,
                Room::Full => {}
            }
            if !up() {
                break WaitEnd::NotPlaying;
            }
            waited_since.get_or_insert_with(Instant::now);
            std::thread::sleep(POLL);
        };
        if let Some(since) = waited_since.filter(|s| s.elapsed() > Duration::from_secs(1)) {
            debug!(
                "TAMS offline: waited {} ms for the uploader ({:?})",
                since.elapsed().as_millis(),
                end
            );
        }
        end
    }

    /// Hand `ready` to the uploader, waiting while the channel is full. Runs on
    /// the segmenter's finisher thread, which holds no pipeline thread. `None`
    /// when it was sent; otherwise the fragment comes back (the channel is
    /// closed, the flow is stopping or `up` says the pipeline is on its way
    /// down) for the caller to park. Without the `up` end, a teardown that runs
    /// no stop drain would leave this thread waiting on a hung gateway.
    pub fn send_waiting(
        &self,
        tx: &Sender<FragmentReady>,
        mut ready: FragmentReady,
        up: impl Fn() -> bool,
    ) -> Option<FragmentReady> {
        loop {
            match tx.try_send(ready) {
                Ok(()) => return None,
                Err(TrySendError::Closed(r)) => return Some(r),
                Err(TrySendError::Full(r)) => {
                    if self.stopping.load(Ordering::Acquire) || !up() {
                        return Some(r);
                    }
                    ready = r;
                    std::thread::sleep(POLL);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tams::segmenter::{MuxStream, OpenDecision, OpenRequest};
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn fragment(n: u64) -> FragmentReady {
        FragmentReady {
            path: PathBuf::from(format!("seg_{n}.ts")),
            start_ns: n,
            end_ns: n + 1,
            ts_offset_ns: None,
        }
    }

    #[test]
    fn running_time_is_added_to_the_start() {
        assert_eq!(offline_tai_ns(1_000, 250), 1_250);
        assert_eq!(offline_tai_ns(u64::MAX, 1), u64::MAX);
    }

    #[test]
    fn start_tai_is_read_as_a_tams_timestamp() {
        assert_eq!(
            parse_start_tai("1700000000:500"),
            Ok(1_700_000_000_000_000_500)
        );
        assert_eq!(parse_start_tai(" 12 "), Ok(12_000_000_000));
        assert!(parse_start_tai("abc").is_err());
        assert!(parse_start_tai("1:1000000000").is_err());
        assert!(parse_start_tai("-1:0").is_err());
    }

    #[test]
    fn one_start_per_pipeline_run_shared_by_its_blocks() {
        let offline = Offline { start_tai_ns: None };
        let flow = FlowId::new_v4();
        let other_flow = FlowId::new_v4();
        let first = offline.start_tai(flow, 7, || 1_000);
        // A second block of the same run, asking later, gets the same start.
        assert_eq!(offline.start_tai(flow, 7, || 9_000), first);
        // Another flow with the same base time does not.
        assert_eq!(offline.start_tai(other_flow, 7, || 5_000), 5_000);
        // A restart of the flow (new base time) takes a new one.
        assert_eq!(offline.start_tai(flow, 8, || 3_000), 3_000);
    }

    #[test]
    fn a_given_start_wins_and_is_not_shared() {
        let given = Offline {
            start_tai_ns: Some(42),
        };
        let flow = FlowId::new_v4();
        assert_eq!(given.start_tai(flow, 1, || 1), 42);
        let sampled = Offline { start_tai_ns: None };
        assert_eq!(sampled.start_tai(flow, 1, || 77), 77);
    }

    fn waits(gate: &OfflineGate, room: Room, playing: bool) -> WaitEnd {
        gate.wait_for_room(|| room, || playing)
    }

    #[test]
    fn a_wait_ends_on_each_of_its_ends() {
        let gate = OfflineGate::default();
        assert_eq!(waits(&gate, Room::Free, true), WaitEnd::Room);
        assert_eq!(waits(&gate, Room::Closed, true), WaitEnd::Closed);
        assert_eq!(waits(&gate, Room::Full, false), WaitEnd::NotPlaying);
        gate.set_flushing(true);
        assert_eq!(waits(&gate, Room::Full, true), WaitEnd::Flushing);
        gate.set_flushing(false);
        gate.stop();
        assert_eq!(waits(&gate, Room::Full, true), WaitEnd::Stopped);
    }

    #[test]
    fn a_wait_goes_on_while_the_channel_is_full_and_ends_with_room() {
        let gate = OfflineGate::default();
        let looks = Cell::new(0u32);
        let end = gate.wait_for_room(
            || {
                looks.set(looks.get() + 1);
                if looks.get() < 3 {
                    Room::Full
                } else {
                    Room::Free
                }
            },
            || true,
        );
        assert_eq!(end, WaitEnd::Room);
        assert_eq!(looks.get(), 3);
    }

    #[test]
    fn a_stop_ends_a_wait_that_is_in_progress() {
        let gate = Arc::new(OfflineGate::default());
        let stopper = gate.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            stopper.stop();
        });
        let started = Instant::now();
        let end = gate.wait_for_room(|| Room::Full, || true);
        handle.join().unwrap();
        assert_eq!(end, WaitEnd::Stopped);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_waiting_sender_gives_the_fragment_back_when_the_pipeline_goes_down() {
        let gate = OfflineGate::default();
        let (tx, _rx) = tokio::sync::mpsc::channel::<FragmentReady>(1);
        tx.try_send(fragment(0)).unwrap();
        let looks = Cell::new(0u32);
        let back = gate.send_waiting(&tx, fragment(1), || {
            looks.set(looks.get() + 1);
            looks.get() < 3
        });
        assert_eq!(back.map(|r| r.start_ns), Some(1));
        assert_eq!(looks.get(), 3);
    }

    #[test]
    fn room_follows_the_channel() {
        let (tx, rx) = tokio::sync::mpsc::channel::<FragmentReady>(1);
        let weak = tx.downgrade();
        assert_eq!(room_in(&weak, 0), Room::Free);
        tx.try_send(fragment(0)).unwrap();
        assert_eq!(room_in(&weak, 0), Room::Full);
        drop(rx);
        assert_eq!(room_in(&weak, 0), Room::Closed);
        drop(tx);
        assert_eq!(room_in(&weak, 0), Room::Closed);
    }

    #[test]
    fn fragments_queued_on_the_finisher_take_room() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<FragmentReady>(2);
        let weak = tx.downgrade();
        assert_eq!(room_in(&weak, 1), Room::Free);
        // The channel is empty, but what is queued will fill it.
        assert_eq!(room_in(&weak, 2), Room::Full);
        assert_eq!(room_in(&weak, 3), Room::Full);
        tx.try_send(fragment(0)).unwrap();
        assert_eq!(room_in(&weak, 0), Room::Free);
        assert_eq!(room_in(&weak, 1), Room::Full);
        rx.try_recv().unwrap();
        assert_eq!(room_in(&weak, 1), Room::Free);
    }

    /// A segmenter that is never fed: only its finisher count is used.
    fn idle_segmenter() -> Arc<Segmenter> {
        Segmenter::new(
            "test".into(),
            "mpegtsmux",
            true,
            vec![MuxStream::default()],
            0,
            vec![Arc::default()],
            Box::new(|_: OpenRequest<'_>| OpenDecision {
                location: PathBuf::new(),
                prev_ready: None,
                next_split_ns: None,
                rebase_to_ns: None,
            }),
            Box::new(|_| {}),
        )
    }

    #[test]
    fn the_producer_waits_while_the_finisher_holds_the_room() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<FragmentReady>(2);
        let weak = tx.downgrade();
        let segmenter = idle_segmenter();
        // `up` is asked once per turn of the wait; on the third, `then` runs.
        let wait = |gate: &OfflineGate, then: &dyn Fn()| {
            let turns = Cell::new(0u32);
            let end = gate.wait_for_segment_room(&weak, &segmenter, || {
                turns.set(turns.get() + 1);
                if turns.get() == 3 {
                    then();
                }
                true
            });
            (end, turns.get())
        };
        // The channel is empty, but what is queued will fill it.
        let gate = OfflineGate::default();
        segmenter.set_finishing(2);
        assert_eq!(wait(&gate, &|| gate.stop()), (WaitEnd::Stopped, 3));
        // The count is read on every turn: the wait ends when it drops.
        let gate = OfflineGate::default();
        assert_eq!(
            wait(&gate, &|| segmenter.set_finishing(1)),
            (WaitEnd::Room, 3)
        );
    }

    #[test]
    fn a_full_channel_makes_the_sender_wait_not_park() {
        let gate = Arc::new(OfflineGate::default());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<FragmentReady>(1);
        tx.try_send(fragment(0)).unwrap();
        let sender = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.send_waiting(&tx, fragment(1), || true))
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!sender.is_finished(), "it must be waiting for room");
        // Room: the first fragment is taken, the waiting one goes in.
        assert_eq!(rx.try_recv().unwrap().start_ns, 0);
        assert!(sender.join().unwrap().is_none());
        assert_eq!(rx.try_recv().unwrap().start_ns, 1);
    }

    #[test]
    fn a_waiting_sender_gives_the_fragment_back_on_stop_and_on_a_closed_channel() {
        let gate = Arc::new(OfflineGate::default());
        let (tx, rx) = tokio::sync::mpsc::channel::<FragmentReady>(1);
        tx.try_send(fragment(0)).unwrap();
        let stopper = gate.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            stopper.stop();
        });
        let back = gate.send_waiting(&tx, fragment(1), || true);
        handle.join().unwrap();
        assert_eq!(back.map(|r| r.start_ns), Some(1));
        drop(rx);
        let open = OfflineGate::default();
        assert_eq!(
            open.send_waiting(&tx, fragment(2), || true)
                .map(|r| r.start_ns),
            Some(2)
        );
    }
}
