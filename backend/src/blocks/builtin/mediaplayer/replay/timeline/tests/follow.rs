//! `follow`: a group takes its cursor and speed from another group of the
//! flow.

use super::*;
use strom_types::replay::ReplayErrorCode;

const TICK: i64 = 20 * MS;

fn cue(start: i64, end: i64) -> Command {
    Command::Cue {
        in_point: at_tai(start),
        out: at_tai(end),
        end_action: None,
        source: None,
        block: None,
        audio_tracks: None,
        fade_in_ms: None,
        fade_out_ms: None,
        video_fade_in: None,
        video_fade_out: None,
    }
}

fn follow(group: &str, offset_ms: Option<i64>) -> Command {
    Command::Follow {
        group: group.to_string(),
        offset_ms,
        live_while_held: None,
    }
}

/// Two groups of one flow in the registry: "clip" playing a cue from
/// running time 0, and "cams" with its own motion.
fn groups() -> (
    Arc<ReplayTimeline>,
    Arc<ReplayTimeline>,
    Vec<Arc<PlayerStats>>,
) {
    let flow = FlowId::new_v4();
    let clip = get_or_create(flow, "clip");
    let cams = get_or_create(flow, "cams");
    let keep: Vec<_> = (0..2)
        .map(|i| player(&format!("p{}", i), BASE, BASE + 60 * S, Some((50, 1))))
        .collect();
    clip.register_player(&keep[0]);
    cams.register_player(&keep[1]);
    for tl in [&clip, &cams] {
        tl.apply_at(Command::FollowLive { on: false }, 0).unwrap();
    }
    clip.apply_at(cue(BASE + 10 * S, BASE + 20 * S), 0).unwrap();
    clip.apply_at(
        Command::Play {
            speed: Some(0.5),
            until: None,
            end_action: None,
        },
        0,
    )
    .unwrap();
    (clip, cams, keep)
}

#[test]
fn a_follower_has_the_leaders_cursor_and_speed() {
    let (clip, cams, _keep) = groups();
    cams.apply_at(seek_tai(BASE + 40 * S), 0).unwrap();
    let applied = cams.apply_at(follow("clip", None), 0).unwrap();
    assert_eq!(applied.tai, BASE + 10 * S);
    assert_eq!(applied.speed, 0.5);
    for k in 0..10 {
        let rt = k * TICK;
        assert_eq!(cams.cursor_tai(rt), clip.cursor_tai(rt), "tick {}", k);
    }
    assert_eq!(cams.cursor_tai(TICK).unwrap().0, BASE + 10 * S + TICK / 2);
}

/// The players ask a group for its cursor through `cursor_item`, once per
/// tick. A follower answers with its leader's cursor and no queued clip: it
/// read its own, parked anchor before, and the angles of a following group
/// showed one frozen picture.
#[test]
fn a_follower_answers_the_players_with_its_leaders_cursor() {
    let (clip, cams, _keep) = groups();
    cams.apply_at(seek_tai(BASE + 40 * S), 0).unwrap();
    cams.apply_at(follow("clip", None), 0).unwrap();
    for k in 1..10 {
        let rt = k * TICK;
        let (t, item) = cams.cursor_item(rt).unwrap();
        assert_eq!(t, clip.cursor_tai(rt).unwrap().0, "tick {}", k);
        assert_eq!(item, 0);
    }
}

#[test]
fn the_offset_moves_the_follower_on_the_axis() {
    let (clip, cams, _keep) = groups();
    cams.apply_at(follow("clip", Some(-2000)), 0).unwrap();
    let (c, _) = clip.cursor_tai(5 * TICK).unwrap();
    let (f, speed) = cams.cursor_tai(5 * TICK).unwrap();
    assert_eq!(f, c - 2 * S);
    assert_eq!(speed, 0.5);
    assert_eq!(cams.following().unwrap().offset_ms, -2000);
}

#[test]
fn a_follower_follows_the_leaders_pause_and_seek() {
    let (clip, cams, _keep) = groups();
    cams.apply_at(follow("clip", None), 0).unwrap();
    clip.apply_at(Command::Pause {}, 10 * TICK).unwrap();
    let held = cams.cursor_tai(10 * TICK).unwrap();
    assert_eq!(held.1, 0.0);
    assert_eq!(cams.cursor_tai(50 * TICK).unwrap(), held);
    clip.apply_at(seek_tai(BASE + 30 * S), 60 * TICK).unwrap();
    assert_eq!(cams.cursor_tai(60 * TICK).unwrap().0, BASE + 30 * S);
}

#[test]
fn other_commands_are_refused_while_following() {
    let (_clip, cams, _keep) = groups();
    cams.apply_at(follow("clip", None), 0).unwrap();
    for cmd in [
        Command::Pause {},
        seek_tai(BASE + 5 * S),
        Command::Live { margin_ms: None },
    ] {
        let err = cams.apply_at(cmd, TICK).unwrap_err();
        assert_eq!(err.code(), ReplayErrorCode::Conflict);
        assert!(err.message().contains("following"), "{}", err.message());
    }
    assert_eq!(cams.following().unwrap().group, "clip");
}

/// The audio switch is not motion: a follower takes it, and its players read
/// it. It answers with the leader's cursor, and keeps following.
#[test]
fn a_follower_takes_the_audio_switch() {
    let (clip, cams, keep) = groups();
    cams.apply_at(follow("clip", None), 0).unwrap();
    assert!(cams.audio_on());
    let applied = cams
        .apply_at(
            Command::Audio {
                on: false,
                audio_tracks: None,
            },
            TICK,
        )
        .unwrap();
    assert!(!cams.audio_on());
    assert_eq!(Some((applied.tai, applied.speed)), clip.cursor_tai(TICK));
    assert_eq!(cams.following().unwrap().group, "clip");
    cams.apply_at(
        Command::Audio {
            on: true,
            audio_tracks: None,
        },
        2 * TICK,
    )
    .unwrap();
    assert!(cams.audio_on());
    // A player's decoded budget is not motion either (#2205).
    let applied = cams
        .apply_at(
            Command::DecodedBudget {
                block: None,
                mb: Some(10),
            },
            3 * TICK,
        )
        .unwrap();
    assert_eq!(
        Some((applied.tai, applied.speed)),
        clip.cursor_tai(3 * TICK)
    );
    assert_eq!(cams.following().unwrap().group, "clip");
    assert_eq!(keep[1].decoded_budget_mb(), Some(10));
}

/// The leader's timeline is gone (its flow restarted): the group has already
/// been parked where it was, and `unfollow` still succeeds instead of saying
/// the group does not follow.
#[test]
fn unfollow_after_the_leader_has_gone_succeeds() {
    let flow = FlowId::new_v4();
    let cams = get_or_create(flow, "cams");
    let keep = player("p1", BASE, BASE + 60 * S, Some((50, 1)));
    cams.register_player(&keep);
    cams.apply_at(Command::FollowLive { on: false }, 0).unwrap();
    {
        let clip = get_or_create(flow, "clip");
        let p0 = player("p0", BASE, BASE + 60 * S, Some((50, 1)));
        clip.register_player(&p0);
        clip.apply_at(Command::FollowLive { on: false }, 0).unwrap();
        clip.apply_at(cue(BASE + 10 * S, BASE + 20 * S), 0).unwrap();
        cams.apply_at(follow("clip", None), 0).unwrap();
        clip.unregister_player(&p0);
    }
    TIMELINES
        .lock()
        .unwrap()
        .retain(|(f, g), _| !(*f == flow && g == "clip"));
    let applied = cams.apply_at(Command::Unfollow {}, TICK).unwrap();
    assert_eq!(applied.speed, 0.0);
    assert!(cams.following().is_none());
    // A second one has nothing to end.
    let err = cams.apply_at(Command::Unfollow {}, 2 * TICK).unwrap_err();
    assert_eq!(err.code(), ReplayErrorCode::Conflict);
}

#[test]
fn unfollow_goes_on_from_where_the_group_was() {
    let (clip, cams, _keep) = groups();
    cams.apply_at(follow("clip", None), 0).unwrap();
    let at = cams.cursor_tai(10 * TICK).unwrap();
    let applied = cams.apply_at(Command::Unfollow {}, 10 * TICK).unwrap();
    assert_eq!((applied.tai, applied.speed), at);
    assert!(cams.following().is_none());
    // On its own: the leader's changes no longer reach it.
    clip.apply_at(Command::Pause {}, 11 * TICK).unwrap();
    let (t, speed) = cams.cursor_tai(20 * TICK).unwrap();
    assert_eq!(speed, 0.5);
    assert_eq!(t, at.0 + 10 * TICK / 2);
    // And it takes commands again.
    cams.apply_at(Command::Pause {}, 20 * TICK).unwrap();
    // Not following: unfollow is refused.
    let err = cams.apply_at(Command::Unfollow {}, 21 * TICK).unwrap_err();
    assert_eq!(err.code(), ReplayErrorCode::Conflict);
}

#[test]
fn follow_is_refused_for_a_missing_group_itself_and_a_cycle() {
    let (clip, cams, _keep) = groups();
    for (tl, group) in [(&cams, "nope"), (&cams, "cams"), (&clip, "clip")] {
        let err = tl.apply_at(follow(group, None), 0).unwrap_err();
        assert_eq!(err.code(), ReplayErrorCode::Conflict, "{}", group);
    }
    cams.apply_at(follow("clip", None), 0).unwrap();
    let err = clip.apply_at(follow("cams", None), TICK).unwrap_err();
    assert_eq!(err.code(), ReplayErrorCode::Conflict);
    assert!(err.message().contains("follows"), "{}", err.message());
    let err = cams
        .apply_at(follow("clip", Some(i64::MAX / MS)), TICK)
        .unwrap_err();
    assert_eq!(err.code(), ReplayErrorCode::Invalid);
}

/// Two groups told to follow each other at the same moment: one of them wins
/// and the other is refused, never both, and the cursor still answers. Without
/// the lock round the check and the link both can pass the check.
#[test]
fn two_groups_that_follow_each_other_at_once_make_no_cycle() {
    let (clip, cams, _keep) = groups();
    for round in 0..200 {
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(|| cams.apply_at(follow("clip", None), TICK));
            let b = s.spawn(|| clip.apply_at(follow("cams", None), TICK));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(
            a.is_ok() != b.is_ok(),
            "round {}: exactly one follow must win (a: {:?}, b: {:?})",
            round,
            a.is_ok(),
            b.is_ok()
        );
        // A cycle would overflow the stack here.
        assert!(clip.cursor_tai(2 * TICK).is_some());
        assert!(cams.cursor_tai(2 * TICK).is_some());
        let winner = if a.is_ok() { &cams } else { &clip };
        winner.apply_at(Command::Unfollow {}, 3 * TICK).unwrap();
    }
}

#[test]
fn the_state_says_who_is_followed_and_has_no_cue_of_its_own() {
    let (_clip, cams, _keep) = groups();
    assert!(cams.state().following.is_none());
    cams.apply_at(follow("clip", Some(500)), 0).unwrap();
    let s = cams.state();
    assert_eq!(s.following.as_ref().unwrap().group, "clip");
    assert_eq!(s.following.as_ref().unwrap().offset_ms, 500);
    let m = s.motion.unwrap();
    assert!(!m.live);
    assert!(m.cue.is_none());
    assert_eq!(m.speed, 0.5);
}

#[test]
fn a_follower_holds_where_it_was_when_the_leader_goes_away() {
    let flow = FlowId::new_v4();
    let cams = get_or_create(flow, "cams");
    let keep = player("p1", BASE, BASE + 60 * S, Some((50, 1)));
    cams.register_player(&keep);
    cams.apply_at(Command::FollowLive { on: false }, 0).unwrap();
    let held = {
        let clip = get_or_create(flow, "clip");
        let p0 = player("p0", BASE, BASE + 60 * S, Some((50, 1)));
        clip.register_player(&p0);
        clip.apply_at(Command::FollowLive { on: false }, 0).unwrap();
        clip.apply_at(cue(BASE + 10 * S, BASE + 20 * S), 0).unwrap();
        clip.apply_at(
            Command::Play {
                speed: None,
                until: None,
                end_action: None,
            },
            0,
        )
        .unwrap();
        cams.apply_at(follow("clip", None), 0).unwrap();
        let at = cams.cursor_tai(5 * TICK).unwrap().0;
        // Drop the leader's players and the registry's entry.
        clip.unregister_player(&p0);
        at
    };
    TIMELINES
        .lock()
        .unwrap()
        .retain(|(f, g), _| !(*f == flow && g == "clip"));
    let (t, speed) = cams.cursor_tai(6 * TICK).unwrap();
    assert_eq!(speed, 0.0);
    assert_eq!(t, held);
    assert!(cams.following().is_none());
}

/// An end of a follow names the leader it looked at: a follow of another
/// group that came in since is not ended by it (the `leader()` and `unfollow`
/// paths use this).
#[test]
fn ending_a_follow_ends_only_the_follow_that_was_looked_at() {
    let (clip, cams, _keep) = groups();
    cams.apply_at(follow("clip", None), 0).unwrap();
    // Another leader than the one followed: nothing ends.
    assert!(!cams.clear_follow_of(Arc::as_ptr(&cams)));
    assert!(cams.following().is_some());
    // The one followed: it ends, once.
    assert!(cams.clear_follow_of(Arc::as_ptr(&clip)));
    assert!(cams.following().is_none());
    assert!(!cams.clear_follow_of(Arc::as_ptr(&clip)));
}

/// A client's offset is any i64: the extremes are refused, not overflowed.
#[test]
fn an_offset_outside_the_limit_is_refused_including_i64_min() {
    let (_clip, cams, _keep) = groups();
    for bad in [i64::MIN, i64::MIN + 1, i64::MAX, 90_000_000, -90_000_000] {
        assert!(
            matches!(
                cams.apply_at(follow("clip", Some(bad)), 0),
                Err(CommandError::Invalid(_))
            ),
            "offset_ms {} must be refused",
            bad
        );
        assert!(cams.following().is_none());
    }
    cams.apply_at(follow("clip", Some(1000)), 0).unwrap();
    assert!(cams.following().is_some());
}

/// A flow restart (its players go and new ones register) starts the group
/// afresh: it does not come back still following a leader, refusing every
/// command until an `unfollow`.
#[test]
fn a_follow_does_not_survive_a_restart_of_the_flow() {
    let (_clip, cams, keep) = groups();
    cams.apply_at(follow("clip", None), 0).unwrap();
    assert!(cams.following().is_some());
    // The flow stops: its player goes. Then it starts again.
    cams.unregister_player(&keep[1]);
    let fresh = player("p-restart", BASE, BASE + 60 * S, Some((50, 1)));
    cams.register_player(&fresh);
    assert!(
        cams.following().is_none(),
        "still following after a restart"
    );
    assert!(cams.state().following.is_none());
    cams.apply_at(Command::FollowLive { on: false }, 0).unwrap();
}

#[test]
fn a_leader_held_on_its_cue_shows_live_when_asked_and_is_followed_once_it_plays() {
    let (clip, cams, _keep) = groups();
    // Cued again: held on the first frame, not rolled.
    clip.apply_at(cue(BASE + 30 * S, BASE + 40 * S), 10 * TICK)
        .unwrap();
    assert_eq!(clip.cursor_tai(11 * TICK).unwrap(), (BASE + 30 * S, 0.0));
    cams.apply_at(
        Command::Follow {
            group: "clip".to_string(),
            offset_ms: None,
            live_while_held: Some(true),
        },
        11 * TICK,
    )
    .unwrap();
    let (t, speed) = cams.cursor_tai(12 * TICK).unwrap();
    assert_eq!(speed, 1.0);
    assert!(t > BASE + 50 * S, "live, not the cue's first frame: {}", t);
    // Rolled: the cameras are at the clip's moment, in step with it.
    clip.apply_at(
        Command::Play {
            speed: Some(1.0),
            until: None,
            end_action: None,
        },
        20 * TICK,
    )
    .unwrap();
    for k in 21..25 {
        assert_eq!(
            cams.cursor_tai(k * TICK),
            clip.cursor_tai(k * TICK),
            "tick {}",
            k
        );
    }
    assert!(cams.cursor_tai(24 * TICK).unwrap().0 < BASE + 31 * S);
    // Held mid-clip (paused): they stay on its moment.
    clip.apply_at(Command::Pause {}, 30 * TICK).unwrap();
    assert_eq!(cams.cursor_tai(40 * TICK), clip.cursor_tai(40 * TICK));
    assert_eq!(cams.cursor_tai(40 * TICK).unwrap().1, 0.0);
}
