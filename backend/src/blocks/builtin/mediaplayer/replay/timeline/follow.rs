//! `follow`: a group takes its cursor and speed from another group of the
//! same flow.
//!
//! The cursor is a function of the flow's running time, so a follower needs
//! no copy of the leader's motion: at running time `rt` it answers with the
//! leader's cursor at `rt`, plus an offset. Its own anchor is left as it
//! was and is not used until `unfollow` re-anchors it where the follower
//! was, so the motion goes on from there.

use super::command::CommandError;
use super::{lock, Anchor, Applied, Bounds, ReplayTimeline, TIMELINES};
use std::sync::{Arc, Mutex, Weak};
use strom_types::replay::{ReplayFollowing, MAX_SOURCE_OFFSET_MS};
use strom_types::FlowId;

/// Held from the cycle check of a `follow` until its link is set. Two groups
/// that are told to follow each other at the same moment would otherwise both
/// pass the check, and the cycle they make would send `cursor_tai` round it
/// without end. A process-wide lock: following is rare, and nothing else is
/// taken while it is held except the timelines' own locks.
static LINKING: Mutex<()> = Mutex::new(());

/// Longest chain of followers checked for a cycle.
const MAX_CHAIN: usize = 16;

/// The leader a group follows.
pub(super) struct FollowLink {
    leader: Weak<ReplayTimeline>,
    group: String,
    offset_ns: i64,
    /// Show the live picture while the leader is held on the first frame of
    /// its cue.
    live_while_held: bool,
    /// The cursor of the last look, for holding where it was if the leader
    /// goes away.
    last: Option<i64>,
}

fn conflict(m: impl Into<String>) -> CommandError {
    CommandError::Conflict(m.into())
}

impl ReplayTimeline {
    /// The flow this timeline belongs to, found in the registry.
    fn flow_id(&self) -> Option<FlowId> {
        lock(&TIMELINES)
            .iter()
            .find(|(_, tl)| std::ptr::eq(Arc::as_ptr(tl), self))
            .map(|((f, _), _)| *f)
    }

    /// The group this one follows and the offset, for the state.
    pub(super) fn following(&self) -> Option<ReplayFollowing> {
        lock(&self.follow).as_ref().map(|f| ReplayFollowing {
            group: f.group.clone(),
            offset_ms: f.offset_ns / super::MS,
        })
    }

    /// The leader and the offset (ns) while following. A leader that is
    /// gone ends the follow: the group holds where it last was.
    pub(super) fn leader(&self, rt: i64) -> Option<(Arc<ReplayTimeline>, i64)> {
        let (weak, offset, last) = {
            let f = lock(&self.follow);
            let l = f.as_ref()?;
            (l.leader.clone(), l.offset_ns, l.last)
        };
        if let Some(leader) = weak.upgrade() {
            return Some((leader, offset));
        }
        // The leader is gone. End this link, and only this one: a `follow`
        // applied since the look above has its own leader and stays.
        if !self.clear_follow_of(weak.as_ptr()) {
            return None;
        }
        *lock(&self.anchor) = Anchor {
            rt,
            tai: last,
            speed: 0.0,
            ..super::START_ANCHOR
        };
        None
    }

    /// End the follow whose leader is at `leader`, and no other: false when the
    /// group follows nothing or another leader by now (a `follow` came in
    /// between the caller's look and this).
    pub(super) fn clear_follow_of(&self, leader: *const ReplayTimeline) -> bool {
        let mut f = lock(&self.follow);
        if f.as_ref()
            .is_some_and(|l| std::ptr::eq(l.leader.as_ptr(), leader))
        {
            *f = None;
            true
        } else {
            false
        }
    }

    /// Whether this group shows the live picture while the leader is held on
    /// the first frame of its cue.
    pub(super) fn live_while_held(&self) -> bool {
        lock(&self.follow)
            .as_ref()
            .is_some_and(|f| f.live_while_held)
    }

    /// Whether the group is cued and held on the first frame of its cue, at
    /// `rt`: the cursor stands on the cue's start and does not move.
    pub(super) fn held_on_cue_start(&self, rt: i64) -> bool {
        let Some((t, speed)) = self.cursor_tai(rt) else {
            return false;
        };
        speed == 0.0 && self.cue().is_some_and(|r| t <= r.start)
    }

    /// Remember where the follower was, for `leader`'s hold.
    pub(super) fn note_followed(&self, tai: i64) {
        if let Some(f) = lock(&self.follow).as_mut() {
            f.last = Some(tai);
        }
    }

    /// Whether `target` is this group or a group this one follows, through
    /// any number of links.
    fn leads_to(&self, target: &ReplayTimeline, depth: usize) -> bool {
        if std::ptr::eq(self, target) {
            return true;
        }
        if depth == 0 {
            return true;
        }
        let next = lock(&self.follow).as_ref().and_then(|f| f.leader.upgrade());
        next.is_some_and(|l| l.leads_to(target, depth - 1))
    }

    /// `follow`: take the cursor and the speed of group `group` of this
    /// flow, `offset_ms` later.
    pub(super) fn apply_follow(
        &self,
        group: &str,
        offset_ms: i64,
        live_while_held: bool,
        client_ref: Option<String>,
        now: i64,
    ) -> Result<Applied, CommandError> {
        if !(-MAX_SOURCE_OFFSET_MS..=MAX_SOURCE_OFFSET_MS).contains(&offset_ms) {
            return Err(CommandError::Invalid(format!(
                "follow: offset_ms is outside -{} .. {}",
                MAX_SOURCE_OFFSET_MS, MAX_SOURCE_OFFSET_MS
            )));
        }
        let flow = self
            .flow_id()
            .ok_or_else(|| conflict("follow: the group is not in a running flow"))?;
        let leader = super::get(flow, group)
            .ok_or_else(|| conflict(format!("follow: the flow has no group '{}'", group)))?;
        let _linking = lock(&LINKING);
        if leader.leads_to(self, MAX_CHAIN) {
            return Err(conflict(format!(
                "follow: '{}' is this group or already follows it",
                group
            )));
        }
        let offset_ns = offset_ms.saturating_mul(super::MS);
        let (tai, speed) = leader
            .cursor_tai(now)
            .ok_or_else(|| conflict(format!("follow: group '{}' has no media yet", group)))?;
        let tai = tai.saturating_add(offset_ns);
        // The motion this group had is replaced; so is its clip queue.
        lock(&self.queue).clear();
        self.drop_unshown_clips();
        *lock(&self.follow) = Some(FollowLink {
            leader: Arc::downgrade(&leader),
            group: group.to_string(),
            offset_ns,
            live_while_held,
            last: Some(tai),
        });
        self.commanded
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(Applied {
            tai,
            speed,
            region: None,
            live: false,
            ramp: None,
            mark: None,
            client_ref,
        })
    }

    /// `unfollow`: the cursor and the speed go on from where the group is.
    pub(super) fn apply_unfollow(
        &self,
        client_ref: Option<String>,
        now: i64,
        b: Option<&Bounds>,
    ) -> Result<Applied, CommandError> {
        let was_following = self.following().is_some();
        let Some((leader, offset)) = self.leader(now) else {
            if !was_following {
                return Err(conflict("unfollow: the group does not follow"));
            }
            // The leader is gone: `leader` has ended the link and parked the
            // group where it last was. That is what an unfollow asks for.
            let (tai, speed) = self
                .cursor_tai(now)
                .ok_or_else(|| conflict("unfollow: the group has no media"))?;
            return Ok(Applied {
                tai,
                speed,
                region: None,
                live: false,
                ramp: None,
                mark: None,
                client_ref,
            });
        };
        let (tai, speed) = leader
            .cursor_tai(now)
            .ok_or_else(|| conflict("unfollow: the leader has no media"))?;
        let tai = tai.saturating_add(offset);
        let tai = match b {
            Some(b) => tai.clamp(b.start, b.end - 1),
            None => tai,
        };
        // Only the follow looked at above: a `follow` of another group that came
        // in meanwhile is not ended, and the caller is told.
        if !self.clear_follow_of(Arc::as_ptr(&leader)) {
            return Err(conflict("unfollow: the group's follow changed meanwhile"));
        }
        *lock(&self.anchor) = Anchor {
            rt: now,
            tai: Some(tai),
            speed,
            ..super::START_ANCHOR
        };
        Ok(Applied {
            tai,
            speed,
            region: None,
            live: false,
            ramp: None,
            mark: None,
            client_ref,
        })
    }
}
