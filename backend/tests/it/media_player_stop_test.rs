//! Regression test for the Media Player's Stop right after a load: the clip
//! may not play on after the Stop, nor burst out while it loads.

use crate::common;

use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use strom::blocks::builtin::mediaplayer::{MediaPlayerKey, MEDIA_PLAYER_REGISTRY};
use strom_types::{Flow, Link, PropertyValue};

const BLOCK_ID: &str = "player";

/// A 30 s clip with H.264 video and AAC audio in MP4, the audio starting
/// `audio_delay_ns` after the video.
pub(crate) fn write_av_clip(dir: &std::path::Path, audio_delay_ns: u64) -> String {
    let path = dir.join("av.mp4");
    let writer = gstreamer::parse::launch(&format!(
        "videotestsrc num-buffers=750 ! video/x-raw,width=160,height=90,framerate=25/1 \
         ! x264enc key-int-max=25 ! h264parse ! mux. \
         audiotestsrc num-buffers=1406 samplesperbuffer=1024 timestamp-offset={audio_delay_ns} \
         ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! mux. \
         mp4mux name=mux ! filesink name=out",
    ))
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
            gstreamer::ClockTime::from_seconds(30),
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

/// A Media Player with an empty playlist, both outputs into fakesinks.
pub(crate) fn build_player_flow(name: &str) -> Flow {
    let mut flow = Flow::new(name);
    for (id, y) in [("vsink", 100.0), ("asink", 300.0)] {
        flow.elements.push(strom_types::Element {
            id: id.to_string(),
            element_type: "fakesink".to_string(),
            properties: HashMap::from([("async".to_string(), PropertyValue::Bool(false))]),
            position: [300.0, y].into(),
            pad_properties: HashMap::new(),
        });
    }
    flow.blocks.push(strom_types::BlockInstance {
        id: BLOCK_ID.to_string(),
        block_definition_id: "builtin.media_player".to_string(),
        name: None,
        properties: HashMap::from([("decode".to_string(), PropertyValue::Bool(true))]),
        position: strom_types::block::Position { x: 100.0, y: 200.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    for (from, to) in [("video_out", "vsink:sink"), ("audio_out", "asink:sink")] {
        flow.links.push(Link {
            from: format!("{}:{}", BLOCK_ID, from),
            to: to.to_string(),
        });
    }
    flow
}

/// A controller cues a clip as playlist, goto, stop, each call as soon as the
/// previous returns. The player then reports paused: at most the first buffer
/// or two of each stream may have gone out, and nothing after that. A stream
/// left running plays on for as long as the source's read-ahead lasts, about
/// 10 s, with the player still reporting paused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_right_after_a_load_stops_both_streams() {
    gstreamer::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let clip = write_av_clip(dir.path(), 0);

    let state = common::state::new();
    let flow = build_player_flow("media_player_stop_after_load");
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");
    // Until the flow plays, the player has no clock and only prerolls.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let player = MEDIA_PLAYER_REGISTRY
        .get(&MediaPlayerKey {
            flow_id,
            block_id: BLOCK_ID.to_string(),
        })
        .expect("the Media Player registered");

    // Count what reaches each sink. The pipeline is found through the appsrcs.
    let pipeline = player
        .video_appsrcs
        .first()
        .and_then(|src| src.parent())
        .and_downcast::<gstreamer::Pipeline>()
        .expect("the flow's pipeline");
    let count = |sink: &str| {
        let counter = Arc::new(AtomicUsize::new(0));
        let probe_counter = Arc::clone(&counter);
        pipeline
            .by_name(sink)
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
                probe_counter.fetch_add(1, Ordering::SeqCst);
                gstreamer::PadProbeReturn::Ok
            });
        counter
    };
    let video = count("vsink");
    let audio = count("asink");

    player.set_playlist(vec![clip]);
    let mut leaks = Vec::new();
    // How long after the load Stop arrives, in ms: the range of a control
    // request's round trip.
    for (cue, gap) in [20, 2, 20, 100, 20, 100].into_iter().enumerate() {
        let cued_from = (video.load(Ordering::SeqCst), audio.load(Ordering::SeqCst));
        // A player that has never loaded is loaded twice by a cue: once by
        // the playlist call and once by the goto.
        if cue == 0 {
            player.goto(0).expect("goto failed");
        }
        player.goto(0).expect("goto failed");
        tokio::time::sleep(Duration::from_millis(gap)).await;
        player.stop().expect("stop failed");
        // Let what was already on its way arrive.
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let before = (video.load(Ordering::SeqCst), audio.load(Ordering::SeqCst));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let video_after = video.load(Ordering::SeqCst) - before.0;
        let audio_after = audio.load(Ordering::SeqCst) - before.1;
        // A caller learns that the clip loaded from its duration.
        assert!(player.duration().is_some(), "cue {}: no duration", cue);
        // Playback starts a playout delay (500 ms) after the load, and Stop
        // comes sooner. A stream's first buffer can still get out before the
        // pipeline has a clock, so 2 are allowed.
        let cue_total = (
            video.load(Ordering::SeqCst) - cued_from.0,
            audio.load(Ordering::SeqCst) - cued_from.1,
        );
        if cue_total.0 > 2 || cue_total.1 > 2 {
            leaks.push(format!(
                "cue {}: {} video and {} audio buffers in all",
                cue, cue_total.0, cue_total.1
            ));
        }
        if video_after + audio_after > 0 {
            leaks.push(format!(
                "cue {}: {} video and {} audio buffers",
                cue, video_after, audio_after
            ));
        }
    }

    // A stopped player must still play both streams.
    let before = (video.load(Ordering::SeqCst), audio.load(Ordering::SeqCst));
    player.play().expect("play failed");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let played = (
        video.load(Ordering::SeqCst) - before.0,
        audio.load(Ordering::SeqCst) - before.1,
    );

    drop(player);
    state.stop_flow(&flow_id).await.expect("stop_flow failed");

    assert!(leaks.is_empty(), "a cue reached the outputs: {:#?}", leaks);
    assert!(
        played.0 > 20 && played.1 > 40,
        "play after stop delivered {} video and {} audio buffers in 2 s",
        played.0,
        played.1
    );
}
