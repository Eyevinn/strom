//! Regression test: a Media Player with only `video_out` wired plays without
//! an error from its unwired `audio_out` (issue #1032).
//!
//! Each output slot ended in an `identity` whose `src` was the block's pad. With
//! nothing linked to it, the slot's queue got `not-linked` from the first
//! audio buffer and the flow posted a `PipelineError`. Leaving an output
//! unwired is a normal choice, so the output now ends in a `tee` with
//! `allow-not-linked=true`, as other blocks' outputs do.

use crate::common;

use std::collections::HashMap;
use std::time::{Duration, Instant};
use strom_types::{Flow, Link, PipelineState, PropertyValue, StromEvent};

use gstreamer as gst;
use gstreamer::prelude::*;

const BLOCK_ID: &str = "player";

/// Writing the clip needs the encoders and `mp4mux`; playing it needs
/// `uridecodebin3`. All are in the CI image.
const REQUIRED: &[&str] = &[
    "videotestsrc",
    "audiotestsrc",
    "x264enc",
    "h264parse",
    "avenc_aac",
    "aacparse",
    "mp4mux",
    "filesink",
    "uridecodebin3",
    "clocksync",
    "fakesink",
];

/// Run the default GLib main context, where the flow's bus watch is
/// dispatched, as Strom does in production. The error only shows with one.
fn run_glib_main_loop() {
    std::thread::spawn(|| {
        let main_loop = gst::glib::MainLoop::new(None, false);
        main_loop.run();
    });
}

/// A 10 s clip in MP4 with H.264 video and AAC audio, long enough that it
/// does not end inside the watch window. Returns its file URI.
fn write_av_clip(dir: &std::path::Path) -> String {
    let path = dir.join("clip.mp4");
    let writer = gst::parse::launch(
        "videotestsrc num-buffers=250 ! video/x-raw,width=160,height=90,framerate=25/1 \
         ! x264enc tune=zerolatency key-int-max=10 ! h264parse ! mux. \
         audiotestsrc num-buffers=470 ! audio/x-raw,rate=48000 ! audioconvert ! avenc_aac \
         ! aacparse ! mux. \
         mp4mux name=mux ! filesink name=out",
    )
    .expect("the clip writer pipeline builds");
    writer
        .downcast_ref::<gst::Bin>()
        .unwrap()
        .by_name("out")
        .unwrap()
        .set_property("location", &path);
    writer.set_state(gst::State::Playing).unwrap();
    let msg = writer
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(30),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("writing the clip finishes");
    assert!(matches!(msg.view(), gst::MessageView::Eos(_)), "{:?}", msg);
    writer.set_state(gst::State::Null).unwrap();
    gst::glib::filename_to_uri(&path, None).unwrap().to_string()
}

/// A decoding Media Player with one video and one audio output, only
/// `video_out` linked (to a fakesink).
fn player_flow(file: &str) -> Flow {
    let mut flow = Flow::new("media_player_unwired_output");
    flow.elements.push(strom_types::Element {
        id: "vsink".to_string(),
        element_type: "fakesink".to_string(),
        properties: HashMap::from([("async".to_string(), PropertyValue::Bool(false))]),
        position: [300.0, 200.0].into(),
        pad_properties: HashMap::new(),
    });
    flow.blocks.push(strom_types::BlockInstance {
        id: BLOCK_ID.to_string(),
        block_definition_id: "builtin.media_player".to_string(),
        name: None,
        properties: HashMap::from([
            (
                "playlist".to_string(),
                PropertyValue::String(serde_json::to_string(&[file]).unwrap()),
            ),
            ("decode".to_string(), PropertyValue::Bool(true)),
        ]),
        position: strom_types::block::Position { x: 100.0, y: 200.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow.links.push(Link {
        from: format!("{}:video_out", BLOCK_ID),
        to: "vsink:sink".to_string(),
    });
    flow
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unwired_audio_output_posts_no_error() {
    if !common::plugins_available(REQUIRED) {
        return;
    }
    run_glib_main_loop();

    let media = tempfile::tempdir().unwrap();
    let uri = write_av_clip(media.path());
    let state = common::state::with_media(media.path());
    let mut events = state.events().subscribe();

    let flow = player_flow(&uri);
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");

    // Watch the first seconds of playback: the audio reaches `audio_out`
    // within the first second.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut errors = Vec::new();
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(StromEvent::PipelineError {
                flow_id: id,
                error,
                source: _,
            })) if id == flow_id => errors.push(error),
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            _ => {}
        }
    }
    let playing = state.get_flow(&flow_id).await.and_then(|f| f.gst_state);
    state.stop_flow(&flow_id).await.expect("stop_flow failed");

    assert!(
        errors.is_empty(),
        "an unwired audio_out posted pipeline errors (issue #1032): {:?}",
        errors
    );
    assert_eq!(
        playing,
        Some(PipelineState::Playing),
        "the flow left Playing because an output was not wired"
    );
}
