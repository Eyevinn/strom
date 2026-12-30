//! The text of a GStreamer error as clients get it: the message, then the
//! reason from its debug string. Flow start errors (#1682) and the
//! `PipelineError` event (#1766) use it.

use crate::redact;

/// `message`, then `: reason` when `debug` has one. Both are redacted here.
pub(crate) fn with_reason(message: &str, debug: Option<&str>) -> String {
    let text = redact::text(message);
    match debug.and_then(reason) {
        Some(reason) => format!("{text}: {}", redact::text(reason)),
        None => text.into_owned(),
    }
}

/// Whether `line` is what GStreamer puts in front of an element's debug text:
/// `file(line): function (): /GstPipeline:...:`.
fn is_source_location(line: &str) -> bool {
    let Some((location, rest)) = line.split_once("): ") else {
        return false;
    };
    let numbered = location.rsplit_once('(').is_some_and(|(file, number)| {
        !file.is_empty() && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
    });
    numbered && rest.contains(" (): /")
}

/// The part of a debug string that says why: what follows the source location
/// and element path, or all of it when it has no such first line. `None` when
/// nothing is left.
fn reason(debug: &str) -> Option<&str> {
    let (first, rest) = debug.split_once('\n').unwrap_or((debug, ""));
    let kept = if is_source_location(first) {
        rest
    } else {
        debug
    };
    let kept = kept.trim();
    (!kept.is_empty()).then_some(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCATION: &str =
        "../ext/srt/gstsrtobject.c(1707): gst_srt_object_open (): /GstPipeline:flow/GstSRTSrc:src";

    #[test]
    fn a_message_with_no_reason_is_unchanged() {
        let message = "GStreamer encountered a general stream error.";
        let location_only = format!("{LOCATION}:\n");
        for debug in [None, Some(""), Some(location_only.as_str())] {
            assert_eq!(with_reason(message, debug), message, "{debug:?}");
        }
    }

    #[test]
    fn the_reason_follows_the_message_with_the_passphrase_masked() {
        let debug = format!("{LOCATION}:\nopen srt://192.0.2.1:9000?passphrase=hunter2: refused");
        assert_eq!(
            with_reason("boom", Some(&debug)),
            "boom: open srt://192.0.2.1:9000?passphrase=***: refused"
        );
    }
}
