//! The log lines that say why a transition ended early, and why its pictures
//! were asked for late or again (#2107).

use super::*;

/// Why [`Join::follow`] let a transition go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    /// It ran to its end.
    Over,
    SwitchWaiting,
    NoIncomingPicture,
    Seek,
    Cue,
    Speed,
    ClipRemoved,
    OutMoved,
}

impl End {
    fn reason(self) -> &'static str {
        match self {
            Self::Over => "it ran to its end",
            Self::SwitchWaiting => "a source switch was waiting",
            Self::NoIncomingPicture => "the incoming clip had no picture",
            Self::Seek => "a seek",
            Self::Cue => "another clip or cue",
            Self::Speed => "the speed changed",
            Self::ClipRemoved => "the queued clip was removed or changed",
            Self::OutMoved => "the out moved",
        }
    }

    /// Whether its pictures were late: a warning, and counted.
    fn late(self) -> bool {
        matches!(self, Self::SwitchWaiting | Self::NoIncomingPicture)
    }
}

/// The clip as a log line names it, after its number.
fn client_ref(clip: &QueueItem) -> String {
    clip.client_ref
        .as_ref()
        .map_or_else(String::new, |c| format!(" (client_ref {c:?})"))
}

/// What is queued where the transition has `clip`, on a tick that plays
/// `playing`.
pub(super) fn queued_instead(queued: Option<&QueueItem>, clip: &QueueItem, playing: u64) -> String {
    let what = match queued {
        None => "no clip queued".to_string(),
        Some(q) if q.seq != clip.seq => format!("another clip queued, seq {}", q.seq),
        Some(q) => {
            let changed: Vec<&str> = video_changes(clip, q)
                .iter()
                .filter(|(_, changed)| *changed)
                .map(|(field, _)| *field)
                .collect();
            format!("the same clip with a changed {}", changed.join(" and "))
        }
    };
    format!("{what}; playing seq {playing}")
}

/// Say that `join` ended before its window did, if it did.
pub(super) fn log_end(block_id: &str, stats: &PlayerStats, join: &Join, end: End) {
    let window = &join.window;
    if end == End::Over || join.frame + 1 >= window.end {
        return;
    }
    let detail = join
        .queued_instead
        .as_ref()
        .map_or_else(String::new, |d| format!(" ({d})"));
    let line = format!(
        "Replay {}: transition into queued clip {}{} ended early, {}{}: drawn on {} of {} \
         planned ticks, ended at frame {}",
        block_id,
        join.next.seq,
        client_ref(&join.next),
        end.reason(),
        detail,
        join.drawn,
        window.end - window.start,
        join.frame
    );
    if end.late() {
        stats.transitions_given_up.fetch_add(1, Ordering::Relaxed);
        warn!("{line}");
    } else {
        info!("{line}");
    }
}

/// What the tick before a request looked like.
#[derive(Clone, Copy)]
pub(super) struct Before {
    playing: u64,
    next: Option<u64>,
    switching: bool,
    speed: f64,
}

impl Before {
    pub(super) fn of(t: &VideoTick) -> Self {
        Self {
            playing: t.seq,
            next: t.line.next.as_ref().map(|n| n.seq),
            switching: t.switching,
            speed: t.speed,
        }
    }
}

/// Why the pictures are asked for only now, less than their full lead before
/// the boundary.
fn why_late(before: Option<Before>, t: &VideoTick, need: &Need) -> &'static str {
    match before {
        Some(b) if b.switching => "a source switch was under way",
        Some(b) if (b.speed - t.speed).abs() >= 1e-9 => "the speed changed or play resumed",
        Some(b) if b.playing == t.seq && b.next != Some(need.next.seq) => {
            "the next clip was queued late"
        }
        Some(b) if b.playing == t.seq => "the time left to the out changed",
        _ => "the clip playing started less than the lead before its out",
    }
}

/// Say, in one line, that the pictures of `need` are asked for again in place
/// of those of `old`, or late.
pub(super) fn log_ask(
    block_id: &str,
    old: Option<&Request>,
    before: Option<Before>,
    t: &VideoTick,
    need: &Need,
    out_uri: &str,
) {
    let frames = -need.frame;
    let (on, od) = t.rate;
    let od = od.max(1) as i64;
    let full = need.len + READ_LEAD_S * on as i64 / od;
    // A request that is done with, for another clip, is not replaced: this is
    // the next transition's.
    let old = old.filter(|o| !o.decided || o.need.next.seq == need.next.seq);
    let (how, why) = match old {
        Some(o) => {
            let why = if !same_video(&o.need.next, &need.next) {
                "the queued clip or its transition changed"
            } else if o.out_uri != out_uri {
                "the outgoing source changed"
            } else {
                "the end time changed"
            };
            ("again", why)
        }
        // A fifth of a second of skipped ticks is not late.
        None if frames < full - on as i64 / od / 5 => ("late", why_late(before, t, need)),
        None => return,
    };
    info!(
        "Replay {}: pictures for the transition into queued clip {}{} asked {}, \
         {:.0} ms before the boundary: {}",
        block_id,
        need.next.seq,
        client_ref(&need.next),
        how,
        frames as f64 * t.period_ns() / 1e6,
        why
    );
}
