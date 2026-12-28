//! The video decoder in an MPEG-TS/SRT Input sees what its consumer accepts
//! (#1888).
//!
//! `decodebin` plugs the decoder, which picks its output memory before its pad
//! is added. `vah264dec` asks downstream what it accepts at that point
//! (`gst_va_base_dec_negotiate`); `avdec_h264` never does, and CI has no
//! VA-API. So a stand-in H.264 decoder asks the same way, and the test reads
//! the answer it got. Without the block's forwarding the answer is ANY.
//!
//! The stand-in is ranked above the real decoders for the whole process, which
//! is why this is a test binary of its own. This does not show DMABuf being
//! negotiated on real hardware.

pub mod common;
#[path = "common/srt_decode_flows.rs"]
pub mod srt_decode_flows;

use srt_decode_flows::{run_into_gl, REQUIRED};

mod stand_in {
    use gstreamer as gst;
    use gstreamer::glib;
    use gstreamer::prelude::*;
    use gstreamer::subclass::prelude::*;
    use gstreamer_video as gst_video;
    use gstreamer_video::prelude::{VideoDecoderExt, VideoDecoderExtManual};
    use gstreamer_video::subclass::prelude::*;
    use std::sync::Mutex;

    /// What downstream answered the decoder before its first negotiation.
    pub static ANSWER: Mutex<Option<gst::Caps>> = Mutex::new(None);

    mod imp {
        use super::*;
        use std::sync::LazyLock;

        #[derive(Default)]
        pub struct AskingDecoder;

        #[glib::object_subclass]
        impl ObjectSubclass for AskingDecoder {
            const NAME: &'static str = "StromTestAskingH264Decoder";
            type Type = super::AskingDecoder;
            type ParentType = gst_video::VideoDecoder;
        }

        impl ObjectImpl for AskingDecoder {}
        impl GstObjectImpl for AskingDecoder {}

        impl ElementImpl for AskingDecoder {
            fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
                static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                    gst::subclass::ElementMetadata::new(
                        "Asking H.264 decoder",
                        "Codec/Decoder/Video",
                        "Test stand-in for a decoder that asks downstream before it negotiates",
                        "Strom tests",
                    )
                });
                Some(&META)
            }

            fn pad_templates() -> &'static [gst::PadTemplate] {
                static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                    vec![
                        gst::PadTemplate::new(
                            "sink",
                            gst::PadDirection::Sink,
                            gst::PadPresence::Always,
                            &gst::Caps::builder("video/x-h264").build(),
                        )
                        .unwrap(),
                        gst::PadTemplate::new(
                            "src",
                            gst::PadDirection::Src,
                            gst::PadPresence::Always,
                            &gst::Caps::builder("video/x-raw")
                                .field("format", "I420")
                                .build(),
                        )
                        .unwrap(),
                    ]
                });
                TEMPLATES.as_ref()
            }
        }

        impl VideoDecoderImpl for AskingDecoder {
            /// Ask downstream, then negotiate, as `vah264dec` does; the frames
            /// themselves are not decoded.
            fn handle_frame(
                &self,
                mut frame: gst_video::VideoCodecFrame,
            ) -> Result<gst::FlowSuccess, gst::FlowError> {
                let decoder = self.obj();
                if decoder.output_state().is_none() {
                    let src = decoder.static_pad("src").ok_or(gst::FlowError::Error)?;
                    let answer = src.peer_query_caps(None);
                    *ANSWER.lock().unwrap() = Some(answer);
                    // The sender's picture size.
                    let state =
                        decoder.set_output_state(gst_video::VideoFormat::I420, 320, 240, None)?;
                    decoder.negotiate(state)?;
                }
                decoder.allocate_output_frame(&mut frame, None)?;
                decoder.finish_frame(frame)
            }
        }
    }

    glib::wrapper! {
        pub struct AskingDecoder(ObjectSubclass<imp::AskingDecoder>)
            @extends gst_video::VideoDecoder, gst::Element, gst::Object;
    }

    pub const FACTORY: &str = "stromtestaskingh264dec";

    /// Register the stand-in above every primary decoder, so `decodebin`
    /// picks it for H.264.
    pub fn register() {
        gst::init().unwrap();
        gst::Element::register(
            None,
            FACTORY,
            gst::Rank::PRIMARY + 100,
            AskingDecoder::static_type(),
        )
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
#[serial_test::serial(srt)]
async fn the_decoder_sees_what_the_consumer_accepts_before_its_pad_is_added() {
    if !common::gl_available(&["glupload"]) || !common::plugins_available(REQUIRED) {
        return;
    }
    stand_in::register();

    let delivery = run_into_gl().await;

    let answer = stand_in::ANSWER.lock().unwrap().clone();
    let answer = answer.unwrap_or_else(|| {
        panic!(
            "{} never got a frame (sender error: {:?}, receiver error: {:?})",
            stand_in::FACTORY,
            delivery.sender_error,
            delivery.receiver_error
        )
    });
    // ANY is what `decodebin` answers on its own, with nothing linked yet.
    assert!(
        !answer.is_any()
            && answer
                .iter_with_features()
                .any(|(_, features)| features.contains("memory:GLMemory")),
        "the decoder must be answered with what glupload accepts, got {answer}"
    );
    assert!(
        delivery.frames >= 10,
        "the GL consumer must get frames, got {} (sender error: {:?}, receiver error: {:?})",
        delivery.frames,
        delivery.sender_error,
        delivery.receiver_error
    );
}
