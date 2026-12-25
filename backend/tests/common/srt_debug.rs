//! Keeps GStreamer's SRT debug output for a failure message.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gstreamer as gst;
use gstreamer::prelude::*;

/// The libsrt-facing GStreamer debug categories, whose output says why an SRT
/// element did not open or did not reconnect (#1598, #1756).
const CAPTURED_CATEGORIES: &[&str] = &["srtobject", "srtsink", "srtsrc"];

/// The most captured debug lines the report carries (the last ones).
const CAPTURED_LINES: usize = 150;

/// Collects the SRT debug output from [`DebugCapture::start`] on, so that a
/// failure says what GStreamer and libsrt did (#1598, #1756). The log function
/// and the raised thresholds are process-wide; both are undone in `Drop`, which
/// also runs when the test panics. The thresholds are raised only for the SRT
/// categories, and only a test serialised on `srt` may use this.
///
/// GStreamer's default log function stays in place, so the raised lines are
/// also printed to stderr while the capture lives: keep that stretch short.
pub struct DebugCapture {
    start: Instant,
    lines: Arc<Mutex<VecDeque<(u128, String)>>>,
    notes: Vec<(u128, String)>,
    log_function: Option<gst::log::DebugLogFunction>,
    thresholds: Vec<(&'static str, gst::DebugLevel)>,
}

impl DebugCapture {
    /// GStreamer must be initialised.
    pub fn start() -> Self {
        // The categories exist only once the SRT plugin is loaded, which may
        // not have happened yet in a test that has built no SRT element.
        let _ = gst::ElementFactory::find("srtsrc")
            .and_then(|factory| factory.load().ok());

        let start = Instant::now();
        let lines: Arc<Mutex<VecDeque<(u128, String)>>> = Arc::default();
        let sink = lines.clone();
        let log_function = gst::log::add_log_function(
            move |category, level, _file, _function, _line, _object, message| {
                if !CAPTURED_CATEGORIES.contains(&category.name()) {
                    return;
                }
                let text = message.get().map(|m| m.to_string()).unwrap_or_default();
                if let Ok(mut lines) = sink.lock() {
                    if lines.len() >= CAPTURED_LINES {
                        lines.pop_front();
                    }
                    lines.push_back((
                        start.elapsed().as_millis(),
                        format!("{:?} {}: {}", level, category.name(), text),
                    ));
                }
            },
        );
        let mut thresholds = Vec::new();
        for name in CAPTURED_CATEGORIES {
            if let Some(category) = gst::DebugCategory::get(name) {
                thresholds.push((*name, category.threshold()));
                gst::log::set_threshold_for_name(name, gst::DebugLevel::Debug);
            }
        }
        Self {
            start,
            lines,
            notes: Vec::new(),
            log_function: Some(log_function),
            thresholds,
        }
    }

    /// Record what the test itself did, on the same time line as the debug output.
    pub fn note(&mut self, text: impl Into<String>) {
        let ms = self.start.elapsed().as_millis();
        self.notes.push((ms, format!("test: {}", text.into())));
    }

    /// The notes and the last captured lines in time order, one per line.
    pub fn report(&self) -> String {
        let mut all: Vec<(u128, String)> = self.notes.clone();
        if let Ok(lines) = self.lines.lock() {
            all.extend(lines.iter().cloned());
        }
        all.sort_by_key(|(ms, _)| *ms);
        let mut out = format!(
            "SRT debug output and test steps (last {CAPTURED_LINES} debug lines, \
             ms since the capture started):"
        );
        for (ms, line) in all {
            out.push_str(&format!("\n  +{ms:>6} ms {line}"));
        }
        out
    }
}

impl Drop for DebugCapture {
    fn drop(&mut self) {
        if let Some(log_function) = self.log_function.take() {
            gst::log::remove_log_function(log_function);
        }
        for (name, level) in &self.thresholds {
            gst::log::set_threshold_for_name(name, *level);
        }
    }
}
