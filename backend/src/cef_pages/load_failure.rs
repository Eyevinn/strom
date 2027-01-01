//! A page that cannot be loaded is hidden, so its source goes transparent.
//!
//! Chromium shows its own error page instead, which is opaque: on a DSK layer
//! it covers the program (#2124). The error page is hidden where it is rather
//! than navigated away from, so the page's address and history are unchanged
//! and a reload tries the same address again.
//!
//! Why the load failed is read on a second DevTools session. With the
//! `Network` domain on, Chromium puts what the page sends and receives on the
//! session, and one message over the WebSocket library's size limit ends it.
//! The guard must not end that way, so `Network` is never enabled on it: a
//! page can cost itself the reason, and nothing else.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Error, Message};
use tracing::warn;

/// How long a failed load's warning waits for its reason, which comes on
/// another session than the error page and so can come after it.
pub(super) const REASON_TIMEOUT: Duration = Duration::from_secs(2);

/// Hides Chromium's error page. With no box on the root element, nothing is
/// painted, not even a background.
const HIDE_SCRIPT: &str = r#"document.documentElement && document.documentElement.style.setProperty("display", "none", "important")"#;

/// The only `Network` event read here. A page's others are dropped unparsed.
const LOADING_FAILED: &str = "Network.loadingFailed";

/// Whether `message` is a `Network` event nothing reads. A page that polls or
/// streams sends many, so they are told apart without parsing them.
fn is_unused_network_event(message: &str) -> bool {
    message
        .strip_prefix(r#"{"method":""#)
        .is_some_and(|method| method.starts_with("Network.") && !method.starts_with(LOADING_FAILED))
}

/// Why a document failed to load, as Chromium words it, if `message` says so.
fn failed_reason(message: &str) -> Option<String> {
    if is_unused_network_event(message) {
        return None;
    }
    let event: Value = serde_json::from_str(message).ok()?;
    let params = &event["params"];
    if event["method"] != LOADING_FAILED
        || params["type"] != "Document"
        || params["canceled"] == true
    {
        return None;
    }
    params["errorText"].as_str().map(str::to_string)
}

/// Open the session that reports why the page's loads fail, and return the
/// reasons as they come. The channel closes when the session is lost, or was
/// never set up. No response body is kept for it.
pub(super) async fn watch_reasons(endpoint: &str, who: &str) -> mpsc::Receiver<String> {
    let (reasons, received) = mpsc::channel(8);
    let mut socket = match tokio_tungstenite::connect_async(endpoint).await {
        Ok((socket, _)) => socket,
        Err(e) => {
            warn!(
                "{}: load failures of its page are reported without a reason: {}",
                who, e
            );
            return received;
        }
    };
    let enable = json!({
        "id": 1,
        "method": "Network.enable",
        "params": { "maxTotalBufferSize": 0, "maxResourceBufferSize": 0 },
    });
    // In force before the page is sent on its way, so its first load is seen.
    let enabled = tokio::time::timeout(Duration::from_secs(2), async {
        let command = Message::Text(enable.to_string().into());
        if socket.send(command).await.is_err() {
            return false;
        }
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let Ok(answer) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if answer["id"] == 1 {
                return answer.get("error").is_none();
            }
        }
        false
    })
    .await;
    if !matches!(enabled, Ok(true)) {
        warn!(
            "{}: load failures of its page may be reported without a reason",
            who
        );
    }

    let who = who.to_string();
    tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                message = socket.next() => message,
                // The guard has ended.
                _ = reasons.closed() => break,
            };
            match message {
                Some(Ok(Message::Text(text))) => {
                    if let Some(reason) = failed_reason(&text) {
                        if reasons.send(reason).await.is_err() {
                            break;
                        }
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(Error::Capacity(e))) => {
                    warn!(
                        "{}: a DevTools message was too large, so later load failures of its \
                         page are reported without a reason: {}",
                        who, e
                    );
                    break;
                }
                Some(Err(_)) | None => break,
            }
        }
    });
    received
}

/// What one page's guard knows about its failed load.
#[derive(Default)]
pub(super) struct LoadFailure {
    /// Why the last document failed to load, as Chromium words it.
    reason: Option<String>,
    /// The address, redacted, of a failed load that is not yet reported.
    unreported: Option<String>,
    /// Whether the page is on an error page, which is hidden.
    hidden: bool,
}

impl LoadFailure {
    /// Take in an event of the page's own session, and return the commands to
    /// send back.
    pub(super) fn on_event(&mut self, who: &str, event: &Value) -> Vec<(&'static str, Value)> {
        let params = &event["params"];
        match event["method"].as_str() {
            Some("Page.frameNavigated") if params["frame"].get("parentId").is_none() => {
                // Set on an error page only: the address that did not load.
                match params["frame"]["unreachableUrl"].as_str() {
                    Some(url) => {
                        // One still waiting for its reason is not dropped.
                        self.report(who);
                        self.unreported = Some(crate::redact::url(url));
                        if self.reason.is_some() {
                            self.report(who);
                        }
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

    /// Take in why a document failed to load.
    pub(super) fn on_reason(&mut self, who: &str, reason: String) {
        self.reason = Some(reason);
        if self.unreported.is_some() {
            self.report(who);
        }
    }

    /// Whether a failed load is still waiting for its reason.
    pub(super) fn is_unreported(&self) -> bool {
        self.unreported.is_some()
    }

    /// Report the failed load that is waiting, if any, with the reason there is.
    pub(super) fn report(&mut self, who: &str) {
        if let Some(address) = self.unreported.take() {
            warn!(
                "{}: could not load {}: {}. Its output is transparent until the address is \
                 loaded again",
                who,
                address,
                self.reason.take().as_deref().unwrap_or("no reason given")
            );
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

    fn failed(kind: &str, reason: &str) -> String {
        json!({
            "method": LOADING_FAILED,
            "params": { "type": kind, "errorText": reason, "canceled": false },
        })
        .to_string()
    }

    #[test]
    fn a_failed_load_is_hidden_and_reported_without_the_secret() {
        let (logs, _guard) = crate::redact::test_logs::capture();
        let mut failure = LoadFailure::default();

        let reason = failed_reason(&failed("Document", "net::ERR_NAME_NOT_RESOLVED"));
        failure.on_reason("web", reason.expect("a document's failure"));
        assert_eq!(failed_reason(&failed("Image", "net::ERR_ABORTED")), None);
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
    fn a_reason_that_comes_after_the_error_page_is_reported() {
        let (logs, _guard) = crate::redact::test_logs::capture();
        let mut failure = LoadFailure::default();

        let page = json!({ "unreachableUrl": "https://example.com/" });
        failure.on_event("web", &navigated(page));
        assert!(failure.is_unreported());
        failure.on_reason("web", "net::ERR_CONNECTION_REFUSED".to_string());
        assert!(!failure.is_unreported());

        let logs = logs.text();
        assert!(logs.contains("ERR_CONNECTION_REFUSED"), "{logs}");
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
