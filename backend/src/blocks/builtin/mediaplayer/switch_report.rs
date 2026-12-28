//! What the file-switch test says about a run: what reached each output, and
//! for a failure where each stream stopped (#1934).
//!
//! Times are ms or ns of the flow's running time, which the internal pipeline
//! shares.

use super::timing::{self, Push};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

const MS: i64 = 1_000_000;

/// A buffer this long after the one before it, on its way into the
/// clocksync or out of the bridge, is listed.
const GAP_NS: i64 = 100 * MS;

/// The buffers a [`ReachLog`] keeps.
const REACH_LOG_LEN: usize = 1024;

/// One buffer reaching a clocksync.
#[derive(Clone, Copy)]
pub struct Reach {
    pub video: bool,
    /// Its PTS in the internal pipeline, or its DTS, as [`Push::src`].
    pub src: i64,
    /// When it got to the clocksync.
    pub at: i64,
}

#[derive(Default)]
struct ReachSlot {
    video: AtomicBool,
    src: AtomicI64,
    at: AtomicI64,
}

/// Preallocated and atomic, so recording neither locks nor allocates a slot
/// on the streaming thread. Read it once the streaming threads have stopped.
pub struct ReachLog {
    next: AtomicUsize,
    slots: Box<[ReachSlot]>,
}

impl ReachLog {
    /// Record what reaches every clocksync added to `internal` from now on,
    /// those a file switch builds included.
    ///
    /// The buffer probe is why: the bridge sees a buffer only once the
    /// clocksync lets it go, so a late push alone cannot tell a buffer that
    /// was decoded late from one the clocksync held too long.
    pub fn watch(internal: &gst::Pipeline, main: &gst::Pipeline) -> Arc<Self> {
        let log = Arc::new(Self {
            next: AtomicUsize::new(0),
            slots: (0..REACH_LOG_LEN).map(|_| ReachSlot::default()).collect(),
        });
        let added = Arc::clone(&log);
        let main = main.downgrade();
        internal.connect_element_added(move |_, element| {
            if element.factory().is_none_or(|f| f.name() != "clocksync") {
                return;
            }
            let video = element.name().contains("_clocksync_video");
            let Some(pad) = element.static_pad("sink") else {
                return;
            };
            let log = Arc::clone(&added);
            let main = main.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() else {
                    return gst::PadProbeReturn::Ok;
                };
                let now = main.upgrade().and_then(|p| p.current_running_time());
                if let (Some(src), Some(now)) = (buffer.pts().or(buffer.dts()), now) {
                    log.record(Reach {
                        video,
                        src: src.nseconds() as i64,
                        at: now.nseconds() as i64,
                    });
                }
                gst::PadProbeReturn::Ok
            });
        });
        log
    }

    fn record(&self, reach: Reach) {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        if let Some(slot) = self.slots.get(index) {
            slot.video.store(reach.video, Ordering::Relaxed);
            slot.src.store(reach.src, Ordering::Relaxed);
            slot.at.store(reach.at, Ordering::Relaxed);
        }
    }

    pub fn kept(&self) -> Vec<Reach> {
        self.slots
            .iter()
            .take(self.next.load(Ordering::Relaxed))
            .map(|slot| Reach {
                video: slot.video.load(Ordering::Relaxed),
                src: slot.src.load(Ordering::Relaxed),
                at: slot.at.load(Ordering::Relaxed),
            })
            .collect()
    }
}

/// One run of the file-switch test.
pub struct SwitchRun {
    /// When the switch was asked for, and when the call came back.
    pub switched_at: i64,
    pub returned_at: i64,
    pub sync_offset: Option<i64>,
    /// (stream, pts, arrival) at the flow's sinks.
    pub arrivals: Vec<(&'static str, i64, i64)>,
    pub reaches: Vec<Reach>,
    pub pushes: Vec<Push>,
    /// How many pushes there were, including any not kept.
    pub total_pushes: usize,
}

impl SwitchRun {
    /// The push of the buffer that made `reach`. Both plays of a file have
    /// the same PTS, so it is the first one after the buffer got there.
    pub fn push_of(&self, reach: &Reach) -> Option<&Push> {
        self.pushes
            .iter()
            .find(|p| p.video == reach.video && p.src == reach.src && p.at >= reach.at)
    }

    /// What each output got on either side of the switch, and the longest
    /// wait between two buffers once the switch call had returned.
    pub fn summary(&self) -> String {
        let mut text = format!(
            "switch from {} to {} ms",
            self.switched_at / MS,
            self.returned_at / MS,
        );
        for kind in ["video", "audio"] {
            let of_kind = || self.arrivals.iter().filter(|(k, _, _)| *k == kind);
            let after: Vec<i64> = of_kind()
                .map(|(_, _, now)| *now)
                .filter(|now| *now > self.returned_at)
                .collect();
            let longest = after.windows(2).map(|w| w[1] - w[0]).max();
            text += &format!(
                "\n{}: {} buffers before the switch, {} after, longest gap after it {:?} ms",
                kind,
                of_kind()
                    .filter(|(_, _, now)| *now <= self.switched_at)
                    .count(),
                of_kind()
                    .filter(|(_, _, now)| *now > self.switched_at)
                    .count(),
                longest.map(|g| g / MS),
            );
        }
        text
    }

    /// What a failure needs to say.
    pub fn report(&self) -> String {
        let mut text = self.summary();
        text += &format!(
            "\noffset after it {:?} ms",
            self.sync_offset.map(|o| o / MS)
        );
        for kind in ["video", "audio"] {
            let first = self.arrivals.iter().find(|(k, _, _)| *k == kind);
            text += &format!(
                "\n{}: first (pts, arrival) {:?} ms",
                kind,
                first.map(|(_, pts, now)| (pts / MS, now / MS)),
            );
        }
        // Every late arrival, with when the bridge pushed it, which shows
        // whether it was held before or after that.
        for (kind, pts, now) in &self.arrivals {
            if now - pts <= timing::LATE_RESYNC_NS {
                continue;
            }
            text += &format!("\nlate: {} pts {} arrived {}", kind, pts / MS, now / MS);
            let video = *kind == "video";
            match self
                .pushes
                .iter()
                .find(|p| p.video == video && p.pts == *pts)
            {
                Some(p) => {
                    text += &format!(
                        ", bridge pushed it at {} ({} ms after its pts, {} ms before arrival)",
                        p.at / MS,
                        (p.at - p.pts) / MS,
                        (now - p.at) / MS,
                    );
                }
                None => text += ", no bridge push recorded",
            }
        }
        // A buffer the bridge got very late is re-stamped, so it does not
        // show as late above; and one the appsrc refused never arrives.
        for p in &self.pushes {
            if p.resynced_after.is_some() || !p.accepted {
                text += &format!(
                    "\nbridge: {} pts {} pushed {}, re-synced after {:?} ms, accepted {}",
                    if p.video { "video" } else { "audio" },
                    p.pts / MS,
                    p.at / MS,
                    p.resynced_after.map(|l| l / MS),
                    p.accepted,
                );
            }
        }
        for video in [true, false] {
            self.list_gaps(video, &mut text);
        }
        // Every push: its pts and the time the bridge pushed it at.
        text += &format!("\n{} pushes", self.total_pushes);
        for video in [true, false] {
            let of_kind: Vec<_> = self
                .pushes
                .iter()
                .filter(|p| p.video == video)
                .map(|p| (p.pts / MS, p.at / MS))
                .collect();
            text += &format!(
                "\n{} (pts, pushed) ms: {:?}",
                if video { "video" } else { "audio" },
                of_kind,
            );
        }
        text
    }

    /// After the switch: the first buffer of a stream, and each one that
    /// reached the clocksync or left the bridge after a gap, or never left
    /// it. Reached late means it was held up before the clocksync; reached
    /// in time and pushed late means the clocksync or what follows held it.
    fn list_gaps(&self, video: bool, text: &mut String) {
        let name = if video { "video" } else { "audio" };
        let mut last_reach = None;
        let mut last_push = None;
        for reach in &self.reaches {
            if reach.video != video || reach.at <= self.switched_at {
                continue;
            }
            let push = self.push_of(reach);
            let gap = |last: Option<i64>, at: i64| last.is_none_or(|l| at - l > GAP_NS);
            let listed = gap(last_reach, reach.at) || push.is_none_or(|p| gap(last_push, p.at));
            last_reach = Some(reach.at);
            last_push = push.map(|p| p.at).or(last_push);
            if !listed {
                continue;
            }
            *text += &format!(
                "\n{} after the switch: source pts {} reached the clocksync at {}",
                name,
                reach.src / MS,
                reach.at / MS,
            );
            match push {
                Some(p) => *text += &format!(", pushed at {} (pts {})", p.at / MS, p.pts / MS),
                None => *text += ", not pushed",
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report runs only when the file-switch test fails, so it is checked
    /// here on a made-up run whose video stalls after the switch, once ahead
    /// of the clocksync and once inside it.
    #[test]
    fn the_report_shows_where_the_video_stopped() {
        let push = |video: bool, src: i64, pts: i64, at: i64| Push {
            video,
            src: src * MS,
            pts: pts * MS,
            at: at * MS,
            resynced_after: None,
            accepted: true,
        };
        let reach = |video: bool, src: i64, at: i64| Reach {
            video,
            src: src * MS,
            at: at * MS,
        };
        let pushes = vec![
            // The first play of the file, with the same source PTS.
            push(true, 0, 500, 500),
            push(true, 0, 1336, 1505),
            push(true, 40, 1376, 1505),
            push(true, 80, 1416, 1506),
            push(true, 120, 1456, 1920),
            push(true, 160, 1496, 2300),
            push(false, 0, 1336, 1505),
        ];
        let run = SwitchRun {
            switched_at: 1134 * MS,
            returned_at: 1135 * MS,
            sync_offset: Some(1336 * MS),
            arrivals: pushes
                .iter()
                .map(|p| (if p.video { "video" } else { "audio" }, p.pts, p.at))
                .collect(),
            reaches: vec![
                reach(true, 0, 400),
                reach(true, 0, 1300),
                reach(true, 40, 1505),
                reach(true, 80, 1506),
                // Held up before the clocksync.
                reach(true, 120, 1919),
                // Reached in time, held in the clocksync.
                reach(true, 160, 1921),
                reach(true, 200, 2301),
                reach(false, 0, 1300),
            ],
            total_pushes: pushes.len(),
            pushes,
        };

        let report = run.report();
        for line in [
            "video: 1 buffers before the switch, 5 after, longest gap after it Some(414) ms",
            "audio: 0 buffers before the switch, 1 after, longest gap after it None ms",
            "video after the switch: source pts 0 reached the clocksync at 1300, pushed at 1505 (pts 1336)",
            "video after the switch: source pts 40 reached the clocksync at 1505, pushed at 1505 (pts 1376)",
            "video after the switch: source pts 120 reached the clocksync at 1919, pushed at 1920 (pts 1456)",
            "video after the switch: source pts 160 reached the clocksync at 1921, pushed at 2300 (pts 1496)",
            "video after the switch: source pts 200 reached the clocksync at 2301, not pushed",
            "audio after the switch: source pts 0 reached the clocksync at 1300, pushed at 1505 (pts 1336)",
            "video (pts, pushed) ms: [(500, 500), (1336, 1505), (1376, 1505), (1416, 1506), (1456, 1920), (1496, 2300)]",
            "audio (pts, pushed) ms: [(1336, 1505)]",
        ] {
            assert!(
                report.lines().any(|l| l == line),
                "missing {:?} in\n{}",
                line,
                report
            );
        }
        // No gap before it on either side of the clocksync.
        assert!(!report.contains("source pts 80 "), "{}", report);
    }
}
