//! Which audio track is which, for a source whose container says so.
//!
//! TAMS Output writes an MPEG-TS recording as one multi flow whose
//! `flow_collection` has a member per track, each with the track's PID in
//! `container_mapping.mp2ts_container.pid` and its place among the audio
//! tracks in `container_mapping.format_track_index`. Replay numbers the audio
//! tracks of an object by the demuxer's `audio_%u` pad order; with the members
//! at hand it numbers them by member instead, so that a track keeps its number
//! whatever order the demuxer adds its pads in.
//!
//! The rule (maintainers' decision on #1361):
//! - Track `k` is the audio member whose `format_track_index` is `k`; a member
//!   without one is track `j`, its place among the audio members.
//! - Its label is the member's `role`, unless that is `audio-<k>`.
//! - A pad is matched to its member by the PID in its name.
//!
//! Anything that cannot be matched falls back to pad order (see
//! [`free_index`]); MP4 recordings, where every essence is a flow of its own,
//! name no members here.

use super::audio::MAX_TRACKS;
use serde_json::Value;

/// One audio member of a flow's `flow_collection`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioMember {
    pub role: String,
    /// The MPEG-TS PID of the member's essence.
    pub pid: Option<u32>,
    /// The member's place among the audio tracks of the container.
    pub format_track_index: Option<usize>,
}

/// The audio members of `flow`'s `flow_collection`, in collection order. The
/// video member (role `video`, which TAMS Output writes) is not one. Empty
/// without a `flow_collection`.
pub fn audio_members(flow: &Value) -> Vec<AudioMember> {
    let Some(items) = flow["flow_collection"].as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|m| {
            let role = m["role"].as_str().unwrap_or_default();
            if role.eq_ignore_ascii_case("video") {
                return None;
            }
            let mapping = &m["container_mapping"];
            Some(AudioMember {
                role: role.to_string(),
                pid: mapping["mp2ts_container"]["pid"]
                    .as_u64()
                    .and_then(|p| u32::try_from(p).ok()),
                format_track_index: mapping["format_track_index"]
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok()),
            })
        })
        .collect()
}

/// The audio tracks of a source by PID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackIds {
    /// `(pid, track, label)`.
    tracks: Vec<(u32, usize, Option<String>)>,
}

impl TrackIds {
    /// The tracks of `members`; `None` when none of them has a PID that can
    /// be matched (the source then numbers by pad order). A member whose
    /// track number is already taken or beyond [`MAX_TRACKS`], or whose PID
    /// is already taken, is left out.
    pub fn from_members(members: &[AudioMember]) -> Option<Self> {
        let mut tracks: Vec<(u32, usize, Option<String>)> = Vec::new();
        for (j, m) in members.iter().enumerate() {
            let Some(pid) = m.pid else { continue };
            let k = m.format_track_index.unwrap_or(j);
            if k >= MAX_TRACKS || tracks.iter().any(|(p, t, _)| *p == pid || *t == k) {
                continue;
            }
            let role = m.role.trim();
            let label =
                (!role.is_empty() && role != format!("audio-{}", k)).then(|| role.to_string());
            tracks.push((pid, k, label));
        }
        (!tracks.is_empty()).then_some(Self { tracks })
    }

    /// The track that carries `pid`.
    pub fn track_of_pid(&self, pid: u32) -> Option<usize> {
        self.tracks.iter().find(|(p, _, _)| *p == pid).map(|t| t.1)
    }

    /// Whether a member claims track `k`.
    pub fn claims(&self, k: usize) -> bool {
        self.tracks.iter().any(|(_, t, _)| *t == k)
    }

    /// The label of track `k`, if its member has one.
    pub fn label(&self, k: usize) -> Option<&str> {
        self.tracks
            .iter()
            .find(|(_, t, _)| *t == k)
            .and_then(|t| t.2.as_deref())
    }
}

/// The PID in the name of a `tsdemux` pad: `audio_<program>_<pid>` (both in
/// hex), or `audio_<pid>` from a demuxer that names no program. `None` for a
/// name that does not end in a hex number.
pub fn pid_from_pad_name(name: &str) -> Option<u32> {
    let (_, rest) = name.split_once('_')?;
    let last = rest.rsplit('_').next()?;
    u32::from_str_radix(last, 16).ok()
}

/// The smallest track number that no member claims and no pad has taken: the
/// number a pad that could not be matched gets.
pub fn free_index(ids: &TrackIds, taken: &[usize]) -> usize {
    (0..)
        .find(|i| !ids.claims(*i) && !taken.contains(i))
        .unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A multi flow as TAMS Output writes it: video on 0x41, audio `k` on
    /// `0x42 + k`, listed in `members` order.
    fn flow(members: &[(&str, Option<u64>, Option<u64>)]) -> Value {
        let items: Vec<Value> = members
            .iter()
            .map(|(role, pid, fti)| {
                let mut mapping = json!({});
                if let Some(p) = pid {
                    mapping["mp2ts_container"] = json!({ "pid": p });
                }
                if let Some(i) = fti {
                    mapping["format_track_index"] = json!(i);
                }
                json!({ "id": format!("id-{}", role), "role": role, "container_mapping": mapping })
            })
            .collect();
        json!({ "format": "urn:x-nmos:format:multi", "flow_collection": items })
    }

    #[test]
    fn the_video_member_is_not_an_audio_member() {
        let f = flow(&[
            ("video", Some(0x41), Some(0)),
            ("audio-0", Some(0x42), Some(0)),
        ]);
        let m = audio_members(&f);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].pid, Some(0x42));
        assert!(audio_members(&json!({ "format": "urn:x-nmos:format:video" })).is_empty());
    }

    /// The members are listed in an order other than the track order, and the
    /// demuxer adds its pads in another: each PID is its member's track.
    #[test]
    fn a_pid_is_the_track_of_its_member_whatever_the_order() {
        let f = flow(&[
            ("video", Some(0x41), Some(0)),
            ("audio-2", Some(0x44), Some(2)),
            ("audio-0", Some(0x42), Some(0)),
            ("audio-1", Some(0x43), Some(1)),
        ]);
        let ids = TrackIds::from_members(&audio_members(&f)).unwrap();
        assert_eq!(ids.track_of_pid(0x42), Some(0));
        assert_eq!(ids.track_of_pid(0x43), Some(1));
        assert_eq!(ids.track_of_pid(0x44), Some(2));
        assert_eq!(ids.track_of_pid(0x99), None);
        // `audio-<k>` is the default role, not a label.
        assert_eq!(ids.label(0), None);
        assert_eq!(ids.label(2), None);
    }

    #[test]
    fn a_label_is_the_role_unless_it_is_audio_k() {
        let f = flow(&[
            ("Commentary", Some(0x42), Some(0)),
            ("audio-1", Some(0x43), Some(1)),
            // `audio-0` on track 2 is a label: it is not `audio-2`.
            ("audio-0", Some(0x44), Some(2)),
        ]);
        let ids = TrackIds::from_members(&audio_members(&f)).unwrap();
        assert_eq!(ids.label(0), Some("Commentary"));
        assert_eq!(ids.label(1), None);
        assert_eq!(ids.label(2), Some("audio-0"));
    }

    /// Without `format_track_index` a member is the track of its place among
    /// the audio members (the video member is not counted).
    #[test]
    fn without_a_track_index_the_collection_order_gives_the_track() {
        let f = flow(&[
            ("video", Some(0x41), None),
            ("English", Some(0x50), None),
            ("Swedish", Some(0x4f), None),
        ]);
        let ids = TrackIds::from_members(&audio_members(&f)).unwrap();
        assert_eq!(ids.track_of_pid(0x50), Some(0));
        assert_eq!(ids.track_of_pid(0x4f), Some(1));
        assert_eq!(ids.label(0), Some("English"));
        assert_eq!(ids.label(1), Some("Swedish"));
    }

    #[test]
    fn no_collection_or_no_pid_gives_no_ids() {
        assert!(TrackIds::from_members(&audio_members(&json!({}))).is_none());
        let f = flow(&[("audio-0", None, Some(0)), ("audio-1", None, Some(1))]);
        assert!(TrackIds::from_members(&audio_members(&f)).is_none());
    }

    #[test]
    fn a_clash_or_a_track_beyond_the_limit_leaves_the_member_out() {
        let f = flow(&[
            ("a", Some(0x42), Some(0)),
            ("b", Some(0x43), Some(0)),
            ("c", Some(0x42), Some(1)),
            ("d", Some(0x44), Some(MAX_TRACKS as u64)),
        ]);
        let ids = TrackIds::from_members(&audio_members(&f)).unwrap();
        assert_eq!(ids.track_of_pid(0x42), Some(0));
        assert_eq!(ids.track_of_pid(0x43), None);
        assert_eq!(ids.track_of_pid(0x44), None);
        assert!(!ids.claims(1));
    }

    #[test]
    fn the_pid_is_read_from_the_pad_name() {
        assert_eq!(pid_from_pad_name("audio_0_0043"), Some(0x43));
        assert_eq!(pid_from_pad_name("audio_1_1100"), Some(0x1100));
        assert_eq!(pid_from_pad_name("audio_0043"), Some(0x43));
        assert_eq!(pid_from_pad_name("audio"), None);
        assert_eq!(pid_from_pad_name("audio_xyz"), None);
    }

    #[test]
    fn an_unmatched_pad_takes_a_number_no_member_claims() {
        let f = flow(&[("a", Some(0x42), Some(0)), ("b", Some(0x43), Some(2))]);
        let ids = TrackIds::from_members(&audio_members(&f)).unwrap();
        assert_eq!(free_index(&ids, &[]), 1);
        assert_eq!(free_index(&ids, &[1]), 3);
    }
}
