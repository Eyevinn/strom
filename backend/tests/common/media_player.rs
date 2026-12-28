//! A Media Player in a real flow, for the tests that switch its files.

use std::collections::HashMap;
use strom_types::{Flow, Link, PropertyValue};

/// The block id of the player in [`build_player_flow`].
pub const BLOCK_ID: &str = "player";

/// Run the default GLib main context, where the player's internal bus watch
/// (EOS → next file) is dispatched, as Strom does in production.
pub fn run_glib_main_loop() {
    std::thread::spawn(|| {
        let main_loop = gstreamer::glib::MainLoop::new(None, false);
        main_loop.run();
    });
}

/// A short H.264 clip in MP4 under `dir`, returned as a `file://` URI.
/// `x264enc` is in gstreamer1.0-plugins-ugly, `mp4mux` in -good, both
/// installed in CI.
pub fn write_h264_clip(dir: &std::path::Path, name: &str, frames: u32) -> String {
    write_clip(
        dir,
        name,
        &format!(
            "videotestsrc num-buffers={} ! video/x-raw,width=160,height=90,framerate=25/1 \
             ! x264enc tune=zerolatency key-int-max=10 ! h264parse ! mp4mux ! filesink name=out",
            frames
        ),
    )
}

/// [`write_h264_clip`] in MPEG-TS, its PCR on the video PID. `mpegtsmux` is in
/// gstreamer1.0-plugins-bad, installed in CI.
pub fn write_h264_ts_clip(dir: &std::path::Path, name: &str, frames: u32) -> String {
    write_clip(
        dir,
        name,
        &format!(
            "videotestsrc num-buffers={} ! video/x-raw,width=160,height=90,framerate=25/1 \
             ! x264enc tune=zerolatency key-int-max=10 ! h264parse ! mpegtsmux ! filesink name=out",
            frames
        ),
    )
}

/// [`write_h264_clip`] with an AAC audio track of the same length.
/// `avenc_aac` is in gstreamer1.0-libav, installed in CI.
pub fn write_av_clip(dir: &std::path::Path, name: &str, frames: u32) -> String {
    write_clip(
        dir,
        name,
        &format!(
            "videotestsrc num-buffers={frames} \
             ! video/x-raw,width=160,height=90,framerate=25/1 \
             ! x264enc tune=zerolatency key-int-max=10 ! h264parse ! mux. \
             audiotestsrc num-buffers={frames} samplesperbuffer=1920 \
             ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! avenc_aac ! aacparse ! mux. \
             mp4mux name=mux ! filesink name=out"
        ),
    )
}

/// Run `description`, which writes to a `filesink name=out`, to its end.
fn write_clip(dir: &std::path::Path, name: &str, description: &str) -> String {
    use gstreamer::prelude::*;
    let path = dir.join(name);
    let writer = gstreamer::parse::launch(description)
        .expect("x264enc, avenc_aac and mp4mux are installed in CI");
    writer
        .downcast_ref::<gstreamer::Bin>()
        .unwrap()
        .by_name("out")
        .unwrap()
        .set_property("location", &path);
    writer.set_state(gstreamer::State::Playing).unwrap();
    let msg = writer
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gstreamer::ClockTime::from_seconds(20),
            &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
        )
        .expect("writing the clip finishes");
    assert!(
        matches!(msg.view(), gstreamer::MessageView::Eos(_)),
        "{:?}",
        msg
    );
    writer.set_state(gstreamer::State::Null).unwrap();
    gstreamer::glib::filename_to_uri(&path, None)
        .unwrap()
        .to_string()
}

/// A Media Player with default properties (decoder = decodebin3) and
/// `playlist`, its `video_out` into a fakesink.
pub fn build_player_flow(name: &str, playlist: &[String]) -> Flow {
    let mut flow = Flow::new(name);
    flow.elements.push(strom_types::Element {
        id: "sink".to_string(),
        element_type: "fakesink".to_string(),
        properties: HashMap::new(),
        position: [300.0, 200.0].into(),
        pad_properties: HashMap::new(),
    });
    flow.blocks.push(strom_types::BlockInstance {
        id: BLOCK_ID.to_string(),
        block_definition_id: "builtin.media_player".to_string(),
        name: None,
        properties: {
            let mut p = HashMap::new();
            p.insert(
                "playlist".to_string(),
                PropertyValue::String(serde_json::to_string(playlist).unwrap()),
            );
            p.insert("decode".to_string(), PropertyValue::Bool(true));
            p.insert("num_audio_tracks".to_string(), PropertyValue::UInt(0));
            p
        },
        position: strom_types::block::Position { x: 100.0, y: 200.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow.links.push(Link {
        from: format!("{}:video_out", BLOCK_ID),
        to: "sink:sink".to_string(),
    });
    flow
}
