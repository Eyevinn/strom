//! Software decoding in an MPEG-TS/SRT Input still delivers frames to a GL
//! consumer with the decoder's caps query forwarding attached (#1888).
//!
//! This does not guard the forwarding: `avdec_h264` sends no caps query
//! downstream before it negotiates. `mpegtssrt_decoder_caps_test` does that,
//! with a decoder that asks.

use crate::common;
use crate::srt_decode_flows::{run_into_gl, REQUIRED};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
#[serial_test::serial(srt)]
async fn software_decoding_delivers_frames_to_a_gl_consumer() {
    if !common::gl_available(&["glupload"])
        || !common::plugins_available(REQUIRED)
        || !common::plugins_available(&["avdec_h264"])
    {
        return;
    }
    let delivery = run_into_gl().await;
    assert!(
        delivery.frames >= 10,
        "the GL consumer must get frames, got {} (sender error: {:?}, receiver error: {:?})",
        delivery.frames,
        delivery.sender_error,
        delivery.receiver_error
    );
}
