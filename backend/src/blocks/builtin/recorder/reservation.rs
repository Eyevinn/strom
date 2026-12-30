//! The MP4 header reservation of a recorder that splits by time.
//!
//! With robust muxing on and `max-size-time` set, `splitmuxsink` overwrites the
//! `reserved-max-duration` of the `mp4mux` it was given with `max-size-time`
//! (`update_muxer_properties` in gst-plugins-good, UNVERIFIED: read from source,
//! not run; see `docs/UPSTREAM_NOTES.md`). A reservation of one split is enough
//! while video keeps arriving, because `splitmuxsink` cuts a file on every
//! video GOP past the threshold. It is not enough once the stall watchdog has
//! ended the primary video track: `splitmuxsink` makes every split decision on
//! that track's GOPs, so the audio that goes on arriving lands in one file that
//! outgrows its header ("Not enough free reserved header space") and the
//! recorder's error takes the flow down (strom#932).
//!
//! The recorder therefore keeps the reservation one hour longer than a split.
//! Splitting the audio-only stretch is not attempted (maintainer decision on
//! strom#932): past that hour the behaviour is what it was.

use gstreamer as gst;
use gstreamer::prelude::*;

/// Room for audio that arrives without video, on top of one split.
const AUDIO_ONLY_HEADROOM_NS: u64 = 3600 * 1_000_000_000;

const PROPERTY: &str = "reserved-max-duration";

/// The `reserved-max-duration` a recorder with `max_size_time_secs` keeps on
/// its `mp4mux`, in nanoseconds: one split plus [`AUDIO_ONLY_HEADROOM_NS`].
pub(super) fn reserved_duration_ns(max_size_time_secs: u64) -> u64 {
    max_size_time_secs
        .saturating_mul(1_000_000_000)
        .saturating_add(AUDIO_ONLY_HEADROOM_NS)
}

/// Set the reservation on `mux` and put it back whenever something lowers it.
///
/// `splitmuxsink` lowers it to one split when it takes the muxer over, after the
/// recorder is built, and may do so again for later files, so a value set once
/// does not hold. The notify handler runs wherever the change was made and sees
/// the muxer as its argument: it holds no GStreamer reference, only the number.
pub(super) fn keep_reserved_duration(mux: &gst::Element, max_size_time_secs: u64) {
    if !mux.has_property(PROPERTY) {
        return;
    }
    let wanted = reserved_duration_ns(max_size_time_secs);
    mux.set_property(PROPERTY, wanted);
    mux.connect_notify(Some(PROPERTY), move |mux, _pspec| {
        // Only ever raise it: setting it again from here notifies again, and
        // stops at the next check.
        if mux.property::<u64>(PROPERTY) < wanted {
            mux.set_property(PROPERTY, wanted);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_is_one_split_plus_an_hour() {
        assert_eq!(reserved_duration_ns(2), 3602 * 1_000_000_000);
        assert_eq!(reserved_duration_ns(600), 4200 * 1_000_000_000);
    }

    #[test]
    fn reservation_saturates() {
        assert_eq!(reserved_duration_ns(u64::MAX), u64::MAX);
    }
}
