//! AAC encoder delay, and the pad offset that cancels it (#1701, #1759).
//!
//! An AAC encoder puts priming samples in front of the audio and timestamps them
//! as the input, so decoded sound is late by the encoder delay. A block shifts
//! the encoder's output earlier by that much, where it builds the encoder and
//! before any data flows.

use gstreamer as gst;
use gstreamer::prelude::*;

/// The highest rate AAC encodes; a faster source is resampled down to it.
const MAX_AAC_RATE: i32 = 96_000;

/// Priming samples `encoder_name` puts in front of the audio while timestamping
/// them as the input. Zero for the codecs and encoders not listed. `avenc_aac`
/// can also mark its priming with an `AudioClippingMeta`, which some consumers
/// act on: the Audio Encoder block leaves it uncompensated for that reason, and
/// the outputs, which mux what they encode themselves, cancel it.
fn encoder_delay_samples(encoder_name: &str) -> i64 {
    match encoder_name {
        "voaacenc" => 1600,
        "fdkaacenc" => 2048,
        "avenc_aac" => 1024,
        // Measured through the Audio Encoder block at 44.1 and 48 kHz, 64 and
        // 192 kbps: PR #1777, `Build (macOS)` job 160252738728, GStreamer
        // 1.28.10, faac 3.0.1.
        "faac" => 1024,
        _ => 0,
    }
}

/// The running-time shift that cancels the encoder delay at `sample_rate`.
pub(crate) fn encoder_delay_offset_ns(encoder_name: &str, sample_rate: i32) -> i64 {
    if sample_rate <= 0 {
        return 0;
    }
    -(encoder_delay_samples(encoder_name) * 1_000_000_000 / i64::from(sample_rate))
}

/// Cancel the delay of an `avenc_aac` that is fed raw audio with `source_caps`,
/// by offsetting `pad`, a src pad downstream of it that has carried no data yet.
pub(crate) fn compensate_avenc_aac(pad: &gst::Pad, source_caps: &gst::CapsRef) {
    let rate = source_caps
        .structure(0)
        .and_then(|s| s.get::<i32>("rate").ok())
        .unwrap_or(0);
    let offset_ns = encoder_delay_offset_ns("avenc_aac", rate.min(MAX_AAC_RATE));
    if offset_ns != 0 {
        pad.set_offset(offset_ns);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offset_follows_the_sample_rate() {
        assert_eq!(encoder_delay_offset_ns("avenc_aac", 48_000), -21_333_333);
        assert_eq!(encoder_delay_offset_ns("avenc_aac", 44_100), -23_219_954);
        assert_eq!(encoder_delay_offset_ns("voaacenc", 48_000), -33_333_333);
        assert_eq!(encoder_delay_offset_ns("fdkaacenc", 48_000), -42_666_666);
        assert_eq!(encoder_delay_offset_ns("faac", 48_000), -21_333_333);
        assert_eq!(encoder_delay_offset_ns("faac", 44_100), -23_219_954);
        assert_eq!(encoder_delay_offset_ns("avenc_aac", 0), 0);
        assert_eq!(encoder_delay_offset_ns("avenc_aac", -1), 0);
        assert_eq!(encoder_delay_offset_ns("opusenc", 48_000), 0);
    }
}
