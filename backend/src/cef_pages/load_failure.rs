//! A page that cannot be loaded is hidden, so its source goes transparent.
//!
//! Chromium shows its own error page instead, which is opaque: on a DSK layer
//! it covers the program (#2124). The error page is hidden where it is rather
//! than navigated away from, so the page's address and history are unchanged
//! and a reload tries the same address again.

use serde_json::{json, Value};
use tracing::warn;

/// Hides Chromium's error page. With no box on the root element, nothing is
/// painted, not even a background.
const HIDE_SCRIPT: &str = r#"document.documentElement && document.documentElement.style.setProperty("display", "none", "important")"#;

/// The only `Network` event read here. A page's others are dropped unparsed.
const LOADING_FAILED: &str = "Network.loadingFailed";

/// Whether `message` is a `Network` event nothing reads. A page that polls or
/// streams sends many, so they are told apart without parsing them.
pub(super) fn is_unused_network_event(message: &str) -> bool {
    message
        .strip_prefix(r#"{"method":""#)
        .is_some_and(|method| method.starts_with("Network.") && !method.starts_with(LOADING_FAILED))
}

/// The command that makes Chromium report why a load failed. No response
/// body is kept for it.
pub(super) fn network_enable() -> (&'static str, Value) {
    (
        "Network.enable",
        json!({ "maxTotalBufferSize": 0, "maxResourceBufferSize": 0 }),
    )
}

/// What one page's guard knows about its failed load.
#[derive(Default)]
pub(super) struct LoadFailure {
    /// Why the last document failed to load, as Chromium words it.
    reason: Option<String>,
    /// Whether the page is on an error page, which is hidden.
    hidden: bool,
}

impl LoadFailure {
    /// Take in an event of the page's own session, and return the commands to
    /// send back.
    pub(super) fn on_event(&mut self, who: &str, event: &Value) -> Vec<(&'static str, Value)> {
        let params = &event["params"];
        match event["method"].as_str() {
            Some(LOADING_FAILED) => {
                if params["type"] == "Document" && params["canceled"] != true {
                    self.reason = params["errorText"].as_str().map(str::to_string);
                }
                Vec::new()
            }
            Some("Page.frameNavigated") if params["frame"].get("parentId").is_none() => {
                // Set on an error page only: the address that did not load.
                match params["frame"]["unreachableUrl"].as_str() {
                    Some(url) => {
                        warn!(
                            "{}: could not load {}: {}. Its output is transparent until the \
                             address is loaded again",
                            who,
                            crate::redact::url(url),
                            self.reason.take().as_deref().unwrap_or("no reason given")
                        );
                        self.hidden = true;
                        vec![
                            (
                                "Emulation.setDefaultBackgroundColorOverride",
                                json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } }),
                            ),
                            hide(),
                        ]
                    }
                    None if self.hidden => {
                        self.hidden = false;
                        // Without a colour, the override is removed.
                        vec![("Emulation.setDefaultBackgroundColorOverride", json!({}))]
                    }
                    None => Vec::new(),
                }
            }
            // The document may not have had its root element when it was
            // committed, so it is hidden again once it has loaded.
            Some("Page.loadEventFired") if self.hidden => vec![hide()],
            _ => Vec::new(),
        }
    }
}

fn hide() -> (&'static str, Value) {
    ("Runtime.evaluate", json!({ "expression": HIDE_SCRIPT }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn navigated(frame: Value) -> Value {
        json!({ "method": "Page.frameNavigated", "params": { "frame": frame } })
    }

    fn failed(kind: &str, reason: &str) -> Value {
        json!({
            "method": LOADING_FAILED,
            "params": { "type": kind, "errorText": reason, "canceled": false },
        })
    }

    #[test]
    fn a_failed_load_is_hidden_and_reported_without_the_secret() {
        let (logs, _guard) = crate::redact::test_logs::capture();
        let mut failure = LoadFailure::default();

        failure.on_event("web", &failed("Document", "net::ERR_NAME_NOT_RESOLVED"));
        failure.on_event("web", &failed("Image", "net::ERR_ABORTED"));
        let sends = failure.on_event(
            "web",
            &navigated(json!({
                "url": "chrome-error://chromewebdata/",
                "unreachableUrl": "https://user:hunter2@no-such-host.invalid/?token=hunter2",
            })),
        );
        assert!(sends
            .iter()
            .any(|(method, _)| *method == "Runtime.evaluate"));

        let logs = logs.text();
        assert!(logs.contains("ERR_NAME_NOT_RESOLVED"), "{logs}");
        crate::redact::test_logs::assert_no_secret(&logs);
    }

    #[test]
    fn a_page_that_loads_afterwards_is_no_longer_hidden() {
        let mut failure = LoadFailure::default();
        failure.on_event(
            "web",
            &navigated(json!({ "unreachableUrl": "https://example.com/" })),
        );
        let load = json!({ "method": "Page.loadEventFired", "params": {} });
        assert_eq!(failure.on_event("web", &load).len(), 1);

        // A frame inside the page says nothing about the page.
        let frame = json!({ "parentId": "1", "url": "https://example.com/" });
        assert!(failure.on_event("web", &navigated(frame)).is_empty());

        let page = json!({ "url": "https://example.com/" });
        assert_eq!(failure.on_event("web", &navigated(page)).len(), 1);
        assert!(failure.on_event("web", &load).is_empty());
    }

    #[test]
    fn only_the_failed_load_is_read_of_the_network_events() {
        assert!(is_unused_network_event(
            r#"{"method":"Network.dataReceived","params":{}}"#
        ));
        assert!(!is_unused_network_event(
            r#"{"method":"Network.loadingFailed","params":{}}"#
        ));
        assert!(!is_unused_network_event(
            r#"{"method":"Page.frameNavigated","params":{}}"#
        ));
        assert!(!is_unused_network_event(r#"{"id":6,"result":{}}"#));
    }
}
