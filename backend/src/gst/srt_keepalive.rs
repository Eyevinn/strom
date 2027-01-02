//! Keeps libsrt started for the life of the process.
//!
//! GStreamer's SRT elements count themselves: the first one created starts
//! libsrt and the last one finalized runs `srt_cleanup()`. Nothing keeps a
//! cleanup and the next start apart, so an SRT element created while the
//! cleanup runs can fail to open with "Invalid socket ID" (#2204). Holding one
//! element that is never used keeps the count above zero.

use gstreamer as gst;
use std::sync::OnceLock;

/// Never added to a pipeline, never above NULL, never dropped.
static KEEPALIVE: OnceLock<Option<gst::Element>> = OnceLock::new();

/// Call before creating an `srtsrc` or `srtsink`, after `gst::init()`. Only the
/// first call does anything. Without the SRT plugin it does nothing: the SRT
/// blocks report the missing element when they are built.
pub fn ensure() {
    KEEPALIVE.get_or_init(|| gst::ElementFactory::make("srtsrc").build().ok());
}
