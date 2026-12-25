//! The bus errors a flow posts while it fails to start.
//!
//! A failed state change reaches `start()` as a bare `GST_STATE_CHANGE_FAILURE`.
//! The element's own error, with its cause ("Could not initialize supporting
//! library" from an NVENC session that did not open), is posted on the bus and
//! used to go no further than the WebSocket event (#1362). A separate
//! `connect_message` handler keeps those errors, so `start()` can put them in
//! the error it returns, which `start_flow` passes on as `ErrorResponse.details`.
//! The main handler's ERROR arm is not touched.
//!
//! Many elements put the cause only in the message's debug string, so its
//! reason is kept too (#1682). Both texts reach API clients and the log, so
//! `describe` passes them through [`crate::redact::text`].

use crate::gpu::is_nvcodec_element;
use crate::redact;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Name of the application message `settle` posts behind the errors it waits for.
const MARKER: &str = "strom-start-failed";

/// Errors kept per start. A failing start posts a handful; the cap keeps a
/// flow that posts errors for its whole life from growing the list.
const MAX_ERRORS: usize = 16;

/// How long `settle` waits for the bus to deliver what was posted before it.
/// The bus is dispatched on the GLib main loop, so `start()` cannot read it
/// directly; this only bites when that loop is not running or the bus is
/// flushing, and the start is failing anyway.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(1);

/// One bus ERROR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StartError {
    /// Name of the element that owns the error: the nearest ancestor (or the
    /// source itself) whose name is `block_id:element`, else the source's name.
    /// `None` for a message without a source.
    pub owner: Option<String>,
    /// The error text, as the element posted it. Not redacted.
    pub text: String,
    /// The debug string, as the message carries it. Not redacted.
    pub debug: Option<String>,
    /// The source is an element of the `nvcodec` plugin
    /// ([`crate::gpu::is_nvcodec_element`], the check #1335 added).
    pub nvcodec: bool,
}

#[derive(Default)]
struct Inner {
    errors: Vec<StartError>,
    marker_seen: bool,
}

/// The errors one pipeline posted since the last `reset`. Cloning shares the list.
#[derive(Clone, Default)]
pub(super) struct StartErrorLog {
    inner: Arc<(Mutex<Inner>, Condvar)>,
}

impl StartErrorLog {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget what was collected. Called at the top of `start()`.
    pub(super) fn reset(&self) {
        let mut inner = self.lock();
        inner.errors.clear();
        inner.marker_seen = false;
    }

    fn record(&self, error: StartError) {
        let mut inner = self.lock();
        if inner.errors.len() < MAX_ERRORS {
            inner.errors.push(error);
        }
    }

    fn note_marker(&self) {
        self.lock().marker_seen = true;
        self.inner.1.notify_all();
    }

    /// Connect the collecting handler to `bus`. It captures only the shared
    /// list, no GStreamer object; the source of a message is read from the
    /// message. The caller disconnects the returned id with the other handlers.
    pub(super) fn connect(&self, bus: &gst::Bus) -> gst::glib::SignalHandlerId {
        let log = self.clone();
        bus.connect_message(None, move |_bus, msg| match msg.view() {
            gst::MessageView::Error(err) => {
                let source = err.src();
                let nvcodec = source
                    .and_then(|s| s.downcast_ref::<gst::Element>())
                    .is_some_and(is_nvcodec_element);
                log.record(StartError {
                    owner: source.map(owner_name),
                    text: err.error().to_string(),
                    debug: err.debug().map(|d| d.to_string()),
                    nvcodec,
                });
            }
            gst::MessageView::Application(app)
                if app.structure().is_some_and(|s| s.name().as_str() == MARKER) =>
            {
                log.note_marker();
            }
            _ => {}
        })
    }

    /// The errors posted so far, once the bus has delivered everything posted
    /// before this call. Messages are handled in order, so a marker posted now
    /// is seen after every earlier error. Called when a start has failed.
    pub(super) fn settle(&self, bus: &gst::Bus) -> Vec<StartError> {
        let marker = gst::message::Application::new(gst::Structure::new_empty(MARKER));
        if bus.post(marker).is_ok() {
            let guard = self.lock();
            let _ = self
                .inner
                .1
                .wait_timeout_while(guard, SETTLE_TIMEOUT, |inner| !inner.marker_seen);
        }
        self.lock().errors.clone()
    }
}

/// The name that says where in the flow an error came from. A block's elements
/// are named `block_id:element`, but an error is often posted by an element
/// inside one of them (an encoder inside a bin), which carries no prefix, so
/// the parents are searched.
fn owner_name(source: &gst::Object) -> String {
    let mut current = Some(source.clone());
    while let Some(object) = current {
        let name = object.name();
        if name.contains(':') {
            return name.to_string();
        }
        current = object.parent();
    }
    source.name().to_string()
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

/// The text `start()` appends to its error, or `None` when no error was posted.
/// One entry per distinct error, as `block 'id': text`, `element 'id': text`,
/// or, for an nvcodec element, `block 'id': could not open a GPU session: text`.
/// When the debug string has a reason, `: reason` follows the text. Both are
/// redacted here.
pub(super) fn describe(errors: &[StartError]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for error in errors {
        let who = match error.owner.as_deref() {
            Some(name) => match name.split_once(':') {
                Some((block, _)) => format!("block '{block}'"),
                None => format!("element '{name}'"),
            },
            None => "pipeline".to_string(),
        };
        let mut text = redact::text(&error.text).into_owned();
        if let Some(reason) = error.debug.as_deref().and_then(reason) {
            text = format!("{text}: {}", redact::text(reason));
        }
        let part = if error.nvcodec {
            format!("{who}: could not open a GPU session: {text}")
        } else {
            format!("{who}: {text}")
        };
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(owner: Option<&str>, text: &str, nvcodec: bool) -> StartError {
        StartError {
            owner: owner.map(str::to_string),
            text: text.to_string(),
            debug: None,
            nvcodec,
        }
    }

    /// The text for one element error `boom` with the debug string `debug`.
    fn described(debug: &str) -> String {
        let mut e = error(Some("sink1"), "boom", false);
        e.debug = Some(debug.to_string());
        describe(&[e]).unwrap()
    }

    const LOCATION: &str =
        "../ext/srt/gstsrtobject.c(1707): gst_srt_object_open (): /GstPipeline:flow/GstSRTSrc:src";

    #[test]
    fn the_source_location_is_cut_from_the_debug_string() {
        assert_eq!(
            described(&format!("{LOCATION}:\nfailed to bind")),
            "element 'sink1': boom: failed to bind"
        );
    }

    #[test]
    fn a_debug_string_without_a_source_location_is_kept_whole() {
        assert_eq!(
            described("failed to bind (-5):\naddress in use"),
            "element 'sink1': boom: failed to bind (-5):\naddress in use"
        );
    }

    #[test]
    fn a_debug_string_without_a_reason_adds_nothing() {
        for debug in [
            LOCATION.to_string(),
            format!("{LOCATION}:\n"),
            String::new(),
        ] {
            assert_eq!(described(&debug), "element 'sink1': boom", "{debug:?}");
        }
    }

    #[test]
    fn no_error_adds_no_text() {
        assert_eq!(describe(&[]), None);
    }

    #[test]
    fn a_block_element_names_the_block() {
        let text = describe(&[error(Some("enc_pgm:enc"), "boom", false)]).unwrap();
        assert_eq!(text, "block 'enc_pgm': boom");
    }

    #[test]
    fn an_element_outside_a_block_names_the_element() {
        let text = describe(&[error(Some("sink1"), "boom", false)]).unwrap();
        assert_eq!(text, "element 'sink1': boom");
    }

    #[test]
    fn an_nvcodec_error_says_the_gpu_session_failed() {
        let text = describe(&[error(
            Some("enc_pgm:enc"),
            "Could not initialize supporting library",
            true,
        )])
        .unwrap();
        assert_eq!(
            text,
            "block 'enc_pgm': could not open a GPU session: Could not initialize supporting library"
        );
    }

    #[test]
    fn repeated_errors_are_listed_once() {
        let e = error(Some("a:b"), "boom", false);
        let text = describe(&[e.clone(), e, error(None, "other", false)]).unwrap();
        assert_eq!(text, "block 'a': boom; pipeline: other");
    }
}
