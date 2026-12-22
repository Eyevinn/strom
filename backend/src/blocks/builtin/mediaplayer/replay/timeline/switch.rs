//! Switching an angle's source at runtime (`cue {source}`, `source`): the
//! checks a switch must pass before anything changes, and the events that
//! say how it ended. The player does the switch itself (see
//! `player::ReplayPlayer`): a new index and fetcher behind the same decoders
//! and output, no rebuild of the flow.

use super::super::source::SourceIndex;
use super::stats::SourceIdent;
use super::{
    group_bounds, lock, Anchor, Bounds, CommandError, PlayerStats, ReplayTimeline, TimeDomain,
    TimeSource, START_ANCHOR,
};
use std::sync::Arc;
use std::time::Duration;
use strom_types::replay::{ReplayCause, ReplayEventKind};
use tracing::warn;

/// Longest a `cue {source}` or `cue_next {source}` waits for the store to say
/// what media the source has.
const SOURCE_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// The media a source opened for a switch has, source time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceMedia {
    /// Not read: a command's range is checked against the group's.
    #[default]
    Unread,
    /// The source has none.
    Empty,
    /// From the start of its first segment to the end of its last.
    Range(i64, i64),
}

/// A source opened for a switch, not yet used.
#[derive(Clone)]
pub struct OpenedSource {
    pub index: Arc<dyn SourceIndex>,
    /// The URI as given (may carry credentials: never shown or logged). Tells
    /// a switch to the source already shown.
    pub uri: String,
    pub ident: SourceIdent,
    /// Its media, once read (see [`Switch::read_media`]).
    pub media: SourceMedia,
}

/// What a player offers for a source switch.
pub trait SourceControl: Send + Sync {
    /// Open `uri` for a switch, or say why it cannot be. Changes nothing.
    fn open_source(&self, uri: &str) -> Result<OpenedSource, String>;
    /// Start the switch: the player holds its last picture until the new
    /// source has the frame for the cursor, then shows it
    /// ([`ReplayTimeline::source_changed`]), or gives up and keeps the old
    /// source ([`ReplayTimeline::source_failed`]).
    fn begin_switch(&self, source: OpenedSource, client_ref: Option<String>);
    /// The stats of the lane being prepared beside the one shown (a source
    /// switch, or a queued clip), if any: it resolves its own trim.
    fn pending_stats(&self) -> Option<Arc<PlayerStats>> {
        None
    }
}

/// A switch that passed its checks, to start once the command applied.
pub struct Switch {
    control: Arc<dyn SourceControl>,
    /// The angle that switches.
    block: String,
    source: OpenedSource,
}

impl Switch {
    pub fn begin(self, client_ref: Option<String>) {
        self.control.begin_switch(self.source, client_ref);
    }

    /// The angle and the source, for a switch that waits for its clip in
    /// the queue (the player starts it, see `cue_next`).
    pub fn parts(&self) -> (String, OpenedSource) {
        (self.block.clone(), self.source.clone())
    }

    /// Read from the source's index what media it has. A store that cannot
    /// be read refuses the command.
    pub async fn read_media(&mut self) -> Result<(), CommandError> {
        let index = &self.source.index;
        let read = tokio::time::timeout(SOURCE_READ_TIMEOUT, async {
            tokio::try_join!(index.first(), index.last())
        })
        .await;
        let (first, last) = match read {
            Ok(Ok(ends)) => ends,
            Ok(Err(e)) => {
                warn!(
                    "Replay: reading the media of the source to switch to failed: {:#}",
                    e
                );
                return Err(CommandError::Invalid(
                    "source: cannot read its media".into(),
                ));
            }
            Err(_) => {
                return Err(CommandError::Invalid(
                    "source: no answer from the store about its media".into(),
                ))
            }
        };
        self.source.media = match (first, last) {
            (Some(f), Some(l)) if l.end_ns > f.start_ns => SourceMedia::Range(f.start_ns, l.end_ns),
            _ => SourceMedia::Empty,
        };
        Ok(())
    }
}

impl ReplayTimeline {
    /// The switch a command asks for, checked and with its source opened,
    /// or `None` when it asks for none. An error refuses the whole command.
    ///
    /// A group with no common time (`unanchored`) is refused: there each
    /// angle's times are on a base of their own, and a new source would
    /// move the group's axis. On real TAI the new source lines up by itself.
    pub fn prepare_switch(
        &self,
        source: Option<&str>,
        block: Option<&str>,
    ) -> Result<Option<Switch>, CommandError> {
        let Some(uri) = source else {
            if block.is_some() {
                return Err(CommandError::Invalid(
                    "block: names the angle that switches, needs source".into(),
                ));
            }
            return Ok(None);
        };
        if uri.trim().is_empty() {
            return Err(CommandError::Invalid("source: empty".into()));
        }
        if self.time_source() != TimeSource::Clock {
            return Err(CommandError::Conflict(
                "source: an export (pacing offline) cannot switch source".into(),
            ));
        }
        match self.time_domain() {
            TimeDomain::Tai => {}
            TimeDomain::Unanchored => {
                return Err(CommandError::Conflict(
                    "source: the group has no common time (time_domain unanchored); a new \
                     source would move its time axis"
                        .into(),
                ))
            }
            TimeDomain::Unknown => {
                return Err(CommandError::Conflict(
                    "source: the group's time domain is not known yet".into(),
                ))
            }
        }
        let player = self.angle(block)?;
        let control = player.control().ok_or_else(|| {
            CommandError::Conflict(format!(
                "source: angle '{}' cannot switch source",
                player.block_id
            ))
        })?;
        let source = control
            .open_source(uri.trim())
            .map_err(|e| CommandError::Invalid(format!("source: {}", e)))?;
        Ok(Some(Switch {
            control,
            block: player.block_id.clone(),
            source,
        }))
    }

    /// The range a `cue` or `cue_next` of `[start, end)` applies in, or
    /// `None` when it is wholly outside the media. With a source whose media
    /// was read, the range must reach into that media, and the group's range
    /// is the one with the angle's extent replaced by it. Else the group's
    /// range now, `b`.
    pub(super) fn range_bounds(
        &self,
        switch: Option<&Switch>,
        start: i64,
        end: i64,
        b: Bounds,
    ) -> Option<Bounds> {
        let within = |s: i64, e: i64| start < e && end > s;
        let target = switch.and_then(|s| match s.source.media {
            SourceMedia::Unread => None,
            media => Some((s, media)),
        });
        let Some((s, media)) = target else {
            return within(b.start, b.end).then_some(b);
        };
        let SourceMedia::Range(from, to) = media else {
            return None;
        };
        let mut extents = Vec::new();
        for p in self.players() {
            if p.block_id == s.block {
                let (from, to) = p.group_extent_of(&s.source.ident, (from, to));
                if !within(from, to) {
                    return None;
                }
                extents.push((from, to));
            } else {
                extents.extend(p.shown_extent());
            }
        }
        group_bounds(&extents)
    }

    /// Angle `block` is about to move to `source`: count its media in the
    /// group's range from now on, so the cursor can be put there before the
    /// player shows it. `clip`: a queued clip brings it, so it counts no
    /// longer than that clip plays.
    pub(super) fn expect_source(&self, block: &str, source: &OpenedSource, clip: bool) {
        let SourceMedia::Range(from, to) = source.media else {
            return;
        };
        if let Some(p) = self.players().into_iter().find(|p| p.block_id == block) {
            if clip {
                p.set_clip_incoming(source.ident.clone(), (from, to));
            } else {
                p.set_incoming(Some((source.ident.clone(), (from, to))));
            }
        }
    }

    /// Switch `switch` passed its command, which is being applied.
    pub(super) fn expect_switch(&self, switch: &Switch) {
        self.expect_source(&switch.block, &switch.source, false);
    }

    /// The angle of `stats` will not move to the source it was expected to
    /// (only `only`, when given): the group's range is the shown media again.
    /// A cue that lay in that source's media alone is dropped, the queue with
    /// it, and the cursor holds, paused, inside the media.
    pub fn drop_incoming(&self, stats: &PlayerStats, only: Option<&SourceIdent>) {
        self.at_now(|now| {
            let mut a = lock(&self.anchor);
            let Some((from, to)) = stats.take_incoming(only) else {
                return;
            };
            let (Some(r), Some(b)) = (a.region, self.extent_bounds()) else {
                return;
            };
            let in_media = r.start < b.end && r.end > b.start;
            if in_media || !(r.start < to && r.end > from) {
                return;
            }
            let tai = a.tai.unwrap_or(b.start).clamp(b.start, b.end - 1);
            *a = Anchor {
                rt: now,
                tai: Some(tai),
                ..START_ANCHOR
            };
            *lock(&self.cue_ref) = None;
            lock(&self.queue).clear();
        });
    }

    /// The queued clip that brought another source's media is over, or
    /// another takes its place: forget that media where the angle never came
    /// to show it (its lane failed, or was not prepared in time). `true` when
    /// the group's range got narrower for it.
    pub(super) fn drop_unshown_clips(&self) -> bool {
        self.players()
            .iter()
            .fold(false, |any, p| p.drop_unshown_clip() | any)
    }

    /// The range got narrower under the line of `a`: a cue wholly outside it
    /// is dropped, the queue with it, and the cursor holds, paused. Else only
    /// the cursor is held inside.
    pub(super) fn hold_in_media(&self, a: &mut Anchor, now: i64) {
        let Some(b) = self.extent_bounds() else {
            return;
        };
        let tai = a.tai.unwrap_or(b.start).clamp(b.start, b.end - 1);
        if a.region
            .is_some_and(|r| r.start >= b.end || r.end <= b.start)
        {
            *a = Anchor {
                rt: now,
                tai: Some(tai),
                ..START_ANCHOR
            };
            *lock(&self.cue_ref) = None;
            lock(&self.queue).clear();
        } else {
            a.tai = Some(tai);
        }
    }

    /// The angle `block`, or the group's only angle.
    fn angle(&self, block: Option<&str>) -> Result<Arc<PlayerStats>, CommandError> {
        let players = self.players();
        match block {
            Some(b) => players
                .into_iter()
                .find(|p| p.block_id == b)
                .ok_or_else(|| CommandError::Invalid(format!("block: no angle '{}'", b))),
            None if players.len() == 1 => Ok(players.into_iter().next().expect("one")),
            None => Err(CommandError::Invalid(format!(
                "block: the group has {} angles, name the one that switches",
                players.len()
            ))),
        }
    }

    /// Angle `block` shows its new source now.
    pub fn source_changed(&self, block: &str, source: Option<String>, client_ref: Option<String>) {
        self.emit(
            ReplayCause::Source,
            client_ref,
            ReplayEventKind::SourceChanged {
                block: block.to_string(),
                source,
            },
        );
    }

    /// Angle `block` gave up switching to `source` and stays on its old one.
    pub fn source_failed(
        &self,
        block: &str,
        source: Option<String>,
        error: String,
        client_ref: Option<String>,
    ) {
        self.emit(
            ReplayCause::Source,
            client_ref,
            ReplayEventKind::SourceFailed {
                block: block.to_string(),
                source,
                error,
            },
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::super::source::{Location, Segment, SourceInfo};
    use super::super::{get_or_create, parse_command, PlayerConfig};
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use strom_types::replay::ReplayEventKind;

    const BASE: i64 = 1_800_000_000_000_000_000;
    const S: i64 = 1_000_000_000;

    /// An index that is never read.
    struct NoIndex;

    #[async_trait::async_trait]
    impl SourceIndex for NoIndex {
        fn describe(&self) -> String {
            "none".into()
        }
        fn may_grow(&self) -> bool {
            false
        }
        async fn info(&self) -> anyhow::Result<SourceInfo> {
            anyhow::bail!("not read")
        }
        async fn list(&self, _: i64, _: i64) -> anyhow::Result<Vec<Segment>> {
            anyhow::bail!("not read")
        }
        async fn first(&self) -> anyhow::Result<Option<Segment>> {
            anyhow::bail!("not read")
        }
        async fn last(&self) -> anyhow::Result<Option<Segment>> {
            anyhow::bail!("not read")
        }
        async fn fetch(&self, _: &Segment) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("not read")
        }
    }

    /// An index that has media from `.0` to `.1` (source time), or none.
    pub(crate) struct Media(pub Option<(i64, i64)>);

    impl Media {
        fn segment(start_ns: i64, end_ns: i64) -> Segment {
            Segment {
                start_ns,
                end_ns,
                ts_offset_ns: 0,
                object_start_ns: None,
                object_id: "o".into(),
                location: Location::Urls(vec![]),
            }
        }
    }

    #[async_trait::async_trait]
    impl SourceIndex for Media {
        fn describe(&self) -> String {
            "media".into()
        }
        fn may_grow(&self) -> bool {
            false
        }
        async fn info(&self) -> anyhow::Result<SourceInfo> {
            anyhow::bail!("not read")
        }
        async fn list(&self, _: i64, _: i64) -> anyhow::Result<Vec<Segment>> {
            anyhow::bail!("not read")
        }
        async fn first(&self) -> anyhow::Result<Option<Segment>> {
            Ok(self.0.map(|(s, _)| Self::segment(s, s + S)))
        }
        async fn last(&self) -> anyhow::Result<Option<Segment>> {
            Ok(self.0.map(|(_, e)| Self::segment(e - S, e)))
        }
        async fn fetch(&self, _: &Segment) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("not read")
        }
    }

    /// A player's switch control that records what it was asked.
    #[derive(Default)]
    pub(crate) struct Recorder {
        pub begun: Mutex<Vec<(String, Option<String>)>>,
        /// The media of the sources that have an index to read, by URI; any
        /// other source opens with an index that cannot be read.
        pub media: Mutex<HashMap<String, Option<(i64, i64)>>>,
    }

    impl SourceControl for Recorder {
        fn open_source(&self, uri: &str) -> Result<OpenedSource, String> {
            if uri.starts_with("bad") {
                return Err(format!("cannot open {}", uri));
            }
            let index: Arc<dyn SourceIndex> = match self.media.lock().unwrap().get(uri) {
                Some(media) => Arc::new(Media(*media)),
                None => Arc::new(NoIndex),
            };
            Ok(OpenedSource {
                index,
                uri: uri.to_string(),
                ident: SourceIdent {
                    source: Some(uri.to_string()),
                    ..Default::default()
                },
                media: SourceMedia::Unread,
            })
        }

        fn begin_switch(&self, source: OpenedSource, client_ref: Option<String>) {
            self.begun.lock().unwrap().push((source.uri, client_ref));
        }
    }

    /// A player of 60 s of media from `BASE` in `domain`, with a recorder
    /// as its control (kept alive by the caller).
    pub(crate) fn angle(
        tl: &ReplayTimeline,
        block: &str,
        domain: TimeDomain,
    ) -> (Arc<PlayerStats>, Arc<Recorder>) {
        let p = Arc::new(PlayerStats::with_config(block, PlayerConfig::default()));
        p.start_tai.store(BASE, Ordering::Relaxed);
        p.end_tai.store(BASE + 60 * S, Ordering::Relaxed);
        p.init_grid(50, 1, BASE);
        p.set_time_domain(domain);
        let rec = Arc::new(Recorder::default());
        let control: std::sync::Weak<dyn SourceControl> =
            Arc::downgrade(&rec) as std::sync::Weak<Recorder>;
        p.set_control(control);
        tl.register_player(&p);
        (p, rec)
    }

    fn apply(tl: &ReplayTimeline, cmd: serde_json::Value) -> Result<i64, CommandError> {
        tl.apply(parse_command(cmd).unwrap()).map(|a| a.tai)
    }

    fn begun(rec: &Recorder) -> Vec<(String, Option<String>)> {
        rec.begun.lock().unwrap().clone()
    }

    #[test]
    fn a_cue_with_a_source_switches_once_the_cue_applied() {
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let (_p, rec) = angle(&tl, "p1", TimeDomain::Tai);
        let cue = |out: i64, r: &str| {
            serde_json::json!({"cmd": "cue", "in": {"t": (BASE + 10 * S).to_string()},
                "out": {"t": out.to_string()}, "source": "cam2", "client_ref": r})
        };
        // A cue refused for its range starts no switch.
        assert!(matches!(
            apply(&tl, cue(BASE + 5 * S, "x")),
            Err(CommandError::Invalid(_))
        ));
        assert!(begun(&rec).is_empty());
        assert_eq!(apply(&tl, cue(BASE + 12 * S, "c1")), Ok(BASE + 10 * S));
        assert_eq!(begun(&rec), vec![("cam2".into(), Some("c1".into()))]);
        // `source` leaves the motion as it is.
        let before = tl.cursor_now().unwrap();
        let t = apply(
            &tl,
            serde_json::json!({"cmd": "source", "source": "cam3", "block": "p1"}),
        )
        .unwrap();
        assert_eq!(t, before.0);
        assert!(tl.cue().is_some());
        assert_eq!(begun(&rec)[1], ("cam3".into(), None));
    }

    #[test]
    fn a_switch_is_refused_without_a_common_time() {
        for (domain, what) in [
            (TimeDomain::Unanchored, "unanchored"),
            (TimeDomain::Unknown, "not known"),
        ] {
            let tl = get_or_create(uuid::Uuid::new_v4(), "g");
            let (_p, rec) = angle(&tl, "p1", domain);
            let before = tl.cursor_now().unwrap();
            let r = apply(
                &tl,
                serde_json::json!({"cmd": "cue", "in": {"t": (BASE + 10 * S).to_string()},
                    "out": {"t": (BASE + 12 * S).to_string()}, "source": "cam2"}),
            );
            match r {
                Err(CommandError::Conflict(m)) => assert!(m.contains(what), "{}", m),
                other => panic!("{:?}", other),
            }
            // Refused whole: the cue did not apply either.
            assert_eq!(tl.cursor_now().unwrap(), before);
            assert!(tl.cue().is_none());
            assert!(begun(&rec).is_empty());
        }
    }

    #[test]
    fn a_switch_names_its_angle_and_a_source_that_opens() {
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let (_a, ra) = angle(&tl, "a", TimeDomain::Tai);
        let (_b, rb) = angle(&tl, "b", TimeDomain::Tai);
        let src = |v: serde_json::Value| apply(&tl, v);
        let invalid = |r: Result<i64, CommandError>, has: &str| match r {
            Err(CommandError::Invalid(m)) => assert!(m.contains(has), "{}", m),
            other => panic!("{:?}", other),
        };
        // Two angles: the command names one.
        invalid(
            src(serde_json::json!({"cmd": "source", "source": "x"})),
            "2 angles",
        );
        invalid(
            src(serde_json::json!({"cmd": "source", "source": "x", "block": "c"})),
            "no angle 'c'",
        );
        invalid(
            src(serde_json::json!({"cmd": "source", "source": "bad", "block": "a"})),
            "cannot open bad",
        );
        invalid(
            src(serde_json::json!({"cmd": "source", "source": " ", "block": "a"})),
            "empty",
        );
        // A block without a source says nothing to switch.
        invalid(
            src(
                serde_json::json!({"cmd": "cue", "in": {"t": BASE.to_string()},
                "out": {"t": (BASE + S).to_string()}, "block": "a"}),
            ),
            "needs source",
        );
        src(serde_json::json!({"cmd": "source", "source": "x", "block": "b"})).unwrap();
        assert!(begun(&ra).is_empty());
        assert_eq!(begun(&rb), vec![("x".into(), None)]);
        // An angle that cannot switch (its player is gone).
        drop(rb);
        assert!(matches!(
            src(serde_json::json!({"cmd": "source", "source": "x", "block": "b"})),
            Err(CommandError::Conflict(_))
        ));
    }

    #[test]
    fn an_export_does_not_switch() {
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let (_p, rec) = angle(&tl, "p1", TimeDomain::Tai);
        tl.use_counter();
        assert!(matches!(
            apply(&tl, serde_json::json!({"cmd": "source", "source": "x"})),
            Err(CommandError::Conflict(_))
        ));
        assert!(begun(&rec).is_empty());
    }

    /// The player's stats take over the new source's extent, grid (also
    /// when one was set), time domain and identity; its counters stay.
    #[test]
    fn a_player_adopts_the_new_sources_knowledge() {
        let p = PlayerStats::with_config(
            "p1",
            PlayerConfig {
                source: Some("cam1".into()),
                ..Default::default()
            },
        );
        p.init_grid(50, 1, 0);
        p.misses.store(3, Ordering::Relaxed);
        p.set_pending_source(Some("cam2".into()));
        let new = PlayerStats::new("p1");
        new.start_tai.store(5 * S, Ordering::Relaxed);
        new.end_tai.store(9 * S, Ordering::Relaxed);
        new.init_grid(25, 1, 5 * S);
        new.set_time_domain(TimeDomain::Tai);
        p.adopt_source(
            &new,
            SourceIdent {
                source: Some("cam2".into()),
                ..Default::default()
            },
        );
        assert_eq!(p.source_extent(), Some((5 * S, 9 * S)));
        assert_eq!(p.grid().map(|g| g.fps_n), Some(25));
        assert_eq!(p.time_domain(), TimeDomain::Tai);
        assert_eq!(p.source_ident().source.as_deref(), Some("cam2"));
        assert_eq!(p.pending_source(), None);
        assert_eq!(p.misses.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn switch_events_carry_the_ref() {
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let mut events = tl.subscribe();
        tl.source_changed("p1", Some("cam2".into()), Some("r".into()));
        let ev = events.try_recv().unwrap();
        assert_eq!(ev.cause, strom_types::replay::ReplayCause::Source);
        assert_eq!(ev.client_ref.as_deref(), Some("r"));
        assert!(matches!(ev.kind, ReplayEventKind::SourceChanged { .. }));
        tl.source_failed("p1", None, "no".into(), None);
        assert!(matches!(
            events.try_recv().unwrap().kind,
            ReplayEventKind::SourceFailed { .. }
        ));
    }

    /// Media of another source, far later and far earlier than the 60 s the
    /// player shows.
    const LATER: i64 = BASE + 3600 * S;
    const EARLIER: i64 = BASE - 3600 * S;

    async fn send(tl: &ReplayTimeline, cmd: serde_json::Value) -> Result<i64, CommandError> {
        tl.apply_reading(parse_command(cmd).unwrap())
            .await
            .map(|a| a.tai)
    }

    fn command(cmd: &str, from: i64, to: i64, source: &str) -> serde_json::Value {
        serde_json::json!({"cmd": cmd, "in": {"t": from.to_string()},
            "out": {"t": to.to_string()}, "source": source})
    }

    fn has_media(rec: &Recorder, uri: &str, from: i64) {
        rec.media
            .lock()
            .unwrap()
            .insert(uri.to_string(), Some((from, from + 10 * S)));
    }

    /// The player shows the source it was switched to.
    fn shows(p: &PlayerStats, uri: &str, from: i64, to: i64) {
        let new = PlayerStats::new(&p.block_id);
        new.start_tai.store(from, Ordering::Relaxed);
        new.end_tai.store(to, Ordering::Relaxed);
        new.init_grid(50, 1, from);
        new.set_time_domain(TimeDomain::Tai);
        p.adopt_source(
            &new,
            SourceIdent {
                source: Some(uri.to_string()),
                ..Default::default()
            },
        );
    }

    fn range(tl: &ReplayTimeline) -> (i64, i64) {
        let b = tl.bounds().unwrap();
        (b.start, b.end)
    }

    /// `cue {source}` to media that does not overlap the source shown is
    /// accepted, and the cursor and cue stay on it while the player has not
    /// shown the source yet (#1692).
    #[tokio::test]
    async fn a_cue_reaches_a_source_that_does_not_overlap_the_one_shown() {
        for from in [LATER, EARLIER] {
            let tl = get_or_create(uuid::Uuid::new_v4(), "g");
            let (p, rec) = angle(&tl, "p1", TimeDomain::Tai);
            has_media(&rec, "clip", from);
            let cue = command("cue", from + 2 * S, from + 6 * S, "clip");
            assert_eq!(send(&tl, cue).await, Ok(from + 2 * S));
            assert_eq!(begun(&rec), vec![("clip".into(), None)]);
            // Looked at again and again while the switch is pending.
            assert_eq!(tl.cursor_now(), Some((from + 2 * S, 0.0)));
            let held = tl.cue().unwrap();
            assert_eq!((held.start, held.end), (from + 2 * S, from + 6 * S));
            shows(&p, "clip", from, from + 10 * S);
            assert_eq!(range(&tl), (from, from + 10 * S));
            assert_eq!(tl.cursor_now(), Some((from + 2 * S, 0.0)));
        }
    }

    /// A range outside the media of the source named is refused and changes
    /// nothing, also when the source shown (or another angle) has media
    /// there; so is a source with no media, or whose index cannot be read.
    #[tokio::test]
    async fn a_range_outside_the_named_sources_media_changes_nothing() {
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let (_a, ra) = angle(&tl, "a", TimeDomain::Tai);
        let (_b, _rb) = angle(&tl, "b", TimeDomain::Tai);
        has_media(&ra, "clip", LATER);
        ra.media.lock().unwrap().insert("empty".into(), None);
        tl.apply(
            parse_command(serde_json::json!({"cmd": "cue",
                "in": {"t": (BASE + 10 * S).to_string()},
                "out": {"t": (BASE + 12 * S).to_string()}}))
            .unwrap(),
        )
        .unwrap();
        let before = (tl.cursor_now(), tl.cue(), range(&tl));
        for cmd in ["cue", "cue_next"] {
            for (from, to, source) in [
                // Where both angles have media now.
                (BASE + 20 * S, BASE + 22 * S, "clip"),
                (LATER + 20 * S, LATER + 22 * S, "clip"),
                (BASE + 20 * S, BASE + 22 * S, "empty"),
            ] {
                let mut c = command(cmd, from, to, source);
                c["block"] = "a".into();
                assert!(
                    matches!(send(&tl, c).await, Err(CommandError::OutOfRange(_))),
                    "{} {}",
                    cmd,
                    source
                );
            }
            let mut c = command(cmd, BASE + 20 * S, BASE + 22 * S, "unreadable");
            c["block"] = "a".into();
            assert!(matches!(send(&tl, c).await, Err(CommandError::Invalid(_))));
        }
        assert_eq!((tl.cursor_now(), tl.cue(), range(&tl)), before);
        assert_eq!(tl.queued(), 0);
        assert!(begun(&ra).is_empty());
    }

    /// The playlist of #1692: an imported clip, a camera clip and another
    /// imported clip, the last two queued while the first is shown. Each
    /// starts at its in point when the one before reaches its out.
    #[tokio::test]
    async fn queued_clips_move_between_sources_that_do_not_overlap() {
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let (p, rec) = angle(&tl, "p1", TimeDomain::Tai);
        has_media(&rec, "a", LATER);
        has_media(&rec, "cam", BASE);
        has_media(&rec, "b", EARLIER);
        send(&tl, command("cue", LATER + 2 * S, LATER + 6 * S, "a"))
            .await
            .unwrap();
        shows(&p, "a", LATER, LATER + 10 * S);
        send(&tl, command("cue_next", BASE + 2 * S, BASE + 4 * S, "cam"))
            .await
            .unwrap();
        send(&tl, command("cue_next", EARLIER + S, EARLIER + 3 * S, "b"))
            .await
            .unwrap();
        // Queuing does not widen the range of the clip playing.
        assert_eq!(range(&tl), (LATER, LATER + 10 * S));
        let play = parse_command(serde_json::json!({"cmd": "play"})).unwrap();
        tl.apply_req_at(play, 10 * S).unwrap();
        let at = |rt: i64| tl.cursor_item(rt).unwrap();
        assert_eq!(at(13 * S), (LATER + 5 * S, 0));
        assert_eq!(at(14 * S), (BASE + 2 * S, 1));
        assert_eq!(at(15 * S), (BASE + 3 * S, 1));
        shows(&p, "cam", BASE, BASE + 10 * S);
        assert_eq!(at(16 * S), (EARLIER + S, 2));
        assert_eq!(at(17 * S), (EARLIER + 2 * S, 2));
    }

    /// A queued clip on a source the angle never comes to show widens the
    /// range only while it plays: a command that leaves it, its end going
    /// live, or the next clip takes the media out again.
    #[tokio::test]
    async fn an_unshown_clips_media_leaves_the_range_with_the_clip() {
        for leave in ["cue", "end", "live_at_out", "next_clip"] {
            let tl = get_or_create(uuid::Uuid::new_v4(), "g");
            let (_p, rec) = angle(&tl, "p1", TimeDomain::Tai);
            has_media(&rec, "clip", LATER);
            apply(
                &tl,
                serde_json::json!({"cmd": "cue", "in": {"t": (BASE + 10 * S).to_string()},
                    "out": {"t": (BASE + 11 * S).to_string()}}),
            )
            .unwrap();
            let mut queued = command("cue_next", LATER + 2 * S, LATER + 4 * S, "clip");
            if leave == "live_at_out" {
                queued["end_action"] = "live".into();
            }
            send(&tl, queued).await.unwrap();
            if leave == "next_clip" {
                send(
                    &tl,
                    serde_json::json!({"cmd": "cue_next",
                        "in": {"t": (BASE + 20 * S).to_string()},
                        "out": {"t": (BASE + 22 * S).to_string()}}),
                )
                .await
                .unwrap();
            }
            let at = |cmd: serde_json::Value, rt: i64| {
                tl.apply_req_at(parse_command(cmd).unwrap(), rt)
                    .map(|a| a.tai)
            };
            at(serde_json::json!({"cmd": "play"}), 10 * S).unwrap();
            assert_eq!(tl.cursor_item(12 * S), Some((LATER + 3 * S, 1)));
            assert_eq!(range(&tl), (BASE, LATER + 10 * S), "{}", leave);
            let into_clip = serde_json::json!({"cmd": "cue",
                "in": {"t": (LATER + 5 * S).to_string()},
                "out": {"t": (LATER + 6 * S).to_string()}});
            match leave {
                "cue" => {
                    // Refused, and the clip goes on.
                    assert!(matches!(
                        at(into_clip.clone(), 12 * S),
                        Err(CommandError::OutOfRange(_))
                    ));
                    assert_eq!(range(&tl), (BASE, LATER + 10 * S));
                    at(
                        serde_json::json!({"cmd": "cue",
                            "in": {"t": (BASE + 30 * S).to_string()},
                            "out": {"t": (BASE + 31 * S).to_string()}}),
                        12 * S,
                    )
                    .unwrap();
                }
                "end" => assert_eq!(
                    at(serde_json::json!({"cmd": "end"}), 12 * S),
                    Ok(BASE + 60 * S - 1)
                ),
                "live_at_out" => {
                    let t = tl.cursor_item(14 * S).unwrap().0;
                    assert!(t < BASE + 60 * S, "live at {}", t);
                    assert!(tl.cue().is_none());
                }
                _ => assert_eq!(tl.cursor_item(14 * S), Some((BASE + 21 * S, 2))),
            }
            assert_eq!(range(&tl), (BASE, BASE + 60 * S), "{}", leave);
            assert!(
                matches!(at(into_clip, 20 * S), Err(CommandError::OutOfRange(_))),
                "{}",
                leave
            );
        }
    }

    /// A switch given up takes the cue that lay in that source's media with
    /// it; the cursor holds inside the media shown.
    #[tokio::test]
    async fn a_switch_given_up_drops_the_cue_outside_the_media_shown() {
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let (p, rec) = angle(&tl, "p1", TimeDomain::Tai);
        has_media(&rec, "clip", LATER);
        send(&tl, command("cue", LATER + 2 * S, LATER + 6 * S, "clip"))
            .await
            .unwrap();
        let ident = SourceIdent {
            source: Some("clip".into()),
            ..Default::default()
        };
        tl.drop_incoming(&p, Some(&ident));
        assert_eq!(range(&tl), (BASE, BASE + 60 * S));
        assert!(tl.cue().is_none());
        assert_eq!(tl.cursor_now(), Some((BASE + 60 * S - 1, 0.0)));
    }
}
