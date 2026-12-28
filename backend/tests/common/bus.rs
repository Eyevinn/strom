//! Reading a pipeline's bus until a deadline.

use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

/// An error message from the bus, with the name of the element that posted it.
#[derive(Debug, Clone)]
pub struct BusError {
    pub source: String,
    pub message: String,
    pub debug: Option<String>,
}

impl std::fmt::Display for BusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} ({:?})", self.source, self.message, self.debug)
    }
}

fn bus_error(msg: &gst::Message) -> Option<BusError> {
    let gst::MessageView::Error(err) = msg.view() else {
        return None;
    };
    Some(BusError {
        source: msg
            .src()
            .map(|s| s.name().to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        message: err.error().to_string(),
        debug: err.debug().map(|d| d.to_string()),
    })
}

/// The first error posted within `wait`, or `None` if the bus stayed clean.
pub fn first_error(bus: &gst::Bus, wait: Duration) -> Option<BusError> {
    first_error_until(bus, wait, || false)
}

/// As [`first_error`], but stops watching as soon as `done` holds.
pub fn first_error_until(
    bus: &gst::Bus,
    wait: Duration,
    done: impl Fn() -> bool,
) -> Option<BusError> {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline && !done() {
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Error],
        ) {
            return bus_error(&msg);
        }
    }
    None
}

/// Every error posted during `window`. Always waits the whole window.
pub fn collect_errors(bus: &gst::Bus, window: Duration) -> Vec<BusError> {
    let deadline = Instant::now() + window;
    let mut errors = Vec::new();
    while Instant::now() < deadline {
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Error],
        ) {
            errors.extend(bus_error(&msg));
        }
    }
    errors
}

/// Every error the bus carries from now on, in the order they are posted.
///
/// [`first_error`] pops the bus, so it only sees an error nobody else took. A
/// manager that has started owns a signal watch on the default main context,
/// and while any test of the binary runs a loop there, that watch pops each
/// message first (#1254). `sync-message` is emitted in the posting thread
/// before the message is queued, so the watch cannot take these. Call this
/// before the pipeline starts, or an early error is missed. The handler holds
/// only the sender, never the pipeline.
pub fn watch_errors(bus: &gst::Bus) -> mpsc::Receiver<BusError> {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    bus.enable_sync_message_emission();
    bus.connect_sync_message(Some("error"), move |_bus, msg| {
        if let Some(error) = bus_error(msg) {
            // The receiver is gone once the test has stopped listening.
            let _ = tx.lock().unwrap().send(error);
        }
    });
    rx
}

/// The first error from `errors` within `wait`, then every one that follows
/// within `window` of it.
pub fn recv_errors(
    errors: &mpsc::Receiver<BusError>,
    wait: Duration,
    window: Duration,
) -> Vec<BusError> {
    let Ok(first) = errors.recv_timeout(wait) else {
        return Vec::new();
    };
    let mut all = vec![first];
    let deadline = Instant::now() + window;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match errors.recv_timeout(left) {
            Ok(error) => all.push(error),
            Err(_) => break,
        }
    }
    all
}
