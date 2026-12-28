//! A Media Player with `sync` off into outputs that take the media more slowly
//! than the file is read (#1660): nothing may be lost, and the player must
//! still answer while it waits for them.

use crate::common;
use crate::common::media_player::run_glib_main_loop;
use crate::media_player_stop_test::build_player_flow;

use gstreamer::prelude::*;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{
    MediaPlayerKey, MediaPlayerState, MEDIA_PLAYER_REGISTRY,
};
use strom_types::mediaplayer::PlayerState;
use strom_types::{FlowId, PropertyValue};

/// The block id `build_player_flow` gives its player.
const BLOCK_ID: &str = "player";

/// 20 s at 25 fps: far more than the outputs' queues hold at 640x360.
const CLIP_FRAMES: usize = 500;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// A control call behind a stalled consumer must take its usual time.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// Pauses and plays behind a stalled consumer: a `play` that did not return
/// has been seen once (#1852).
const PAUSE_PLAY_CYCLES: usize = 20;

/// 20 s of H.264 with B-frames and 48 kHz stereo AAC in MP4, as a `file://`
/// URI.
fn write_clip(dir: &std::path::Path) -> String {
    let path = dir.join("offline.mp4");
    let writer = gstreamer::parse::launch(&format!(
        "videotestsrc num-buffers={CLIP_FRAMES} \
         ! video/x-raw,width=640,height=360,framerate=25/1 \
         ! x264enc speed-preset=veryfast bframes=2 b-adapt=false key-int-max=50 \
         ! h264parse ! mux. \
         audiotestsrc num-buffers=938 samplesperbuffer=1024 \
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
    run_to_eos(&writer);
    gstreamer::glib::filename_to_uri(&path, None)
        .unwrap()
        .to_string()
}

fn run_to_eos(pipeline: &gstreamer::Element) {
    pipeline.set_state(gstreamer::State::Playing).unwrap();
    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gstreamer::ClockTime::from_seconds(60),
            &[gstreamer::MessageType::Eos, gstreamer::MessageType::Error],
        )
        .expect("the pipeline finishes");
    assert!(
        matches!(msg.view(), gstreamer::MessageView::Eos(_)),
        "{:?}",
        msg
    );
    pipeline.set_state(gstreamer::State::Null).unwrap();
}

/// What reached one sink.
#[derive(Default)]
struct Received {
    buffers: AtomicUsize,
    bytes: AtomicUsize,
}

impl Received {
    fn buffers(&self) -> usize {
        self.buffers.load(Ordering::SeqCst)
    }

    fn bytes(&self) -> usize {
        self.bytes.load(Ordering::SeqCst)
    }
}

/// Count what enters `sink` of `pipeline`, taking `delay` over each buffer.
fn count(pipeline: &gstreamer::Bin, sink: &str, delay: Duration) -> Arc<Received> {
    let received = Arc::new(Received::default());
    let seen = Arc::clone(&received);
    pipeline
        .by_name(sink)
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
            if let Some(gstreamer::PadProbeData::Buffer(buffer)) = info.data.as_ref() {
                seen.bytes.fetch_add(buffer.size(), Ordering::SeqCst);
                seen.buffers.fetch_add(1, Ordering::SeqCst);
            }
            std::thread::sleep(delay);
            gstreamer::PadProbeReturn::Ok
        });
    received
}

/// The video frames in the file, one per access unit, counted without
/// decoding.
fn written(uri: &str) -> usize {
    let (path, _) = gstreamer::glib::filename_from_uri(uri).unwrap();
    let reader = gstreamer::parse::launch(
        "filesrc name=src ! qtdemux name=d \
         d. ! video/x-h264 ! h264parse ! video/x-h264,alignment=au \
         ! fakesink name=vsink",
    )
    .expect("qtdemux and h264parse are installed in CI");
    let bin = reader.downcast_ref::<gstreamer::Bin>().unwrap();
    bin.by_name("src").unwrap().set_property("location", &path);
    let video = count(bin, "vsink", Duration::ZERO);
    run_to_eos(&reader);
    video.buffers()
}

/// What the file decodes to, with the decoder the player uses: video frames
/// and bytes of audio.
///
/// Prints the video decoder, the frames it gave and their first and last PTS,
/// next to the frames the file holds: macOS CI once decoded 499 of 500, and
/// the log did not say whether the writer or the decoder was short, or which
/// decoder ran (#1796).
fn decoded(uri: &str) -> (usize, usize) {
    let reader = gstreamer::parse::launch(
        "uridecodebin3 name=d \
         d. ! video/x-raw ! queue ! fakesink name=vsink \
         d. ! audio/x-raw ! queue ! fakesink name=asink",
    )
    .expect("uridecodebin3 is installed in CI");
    let bin = reader.downcast_ref::<gstreamer::Bin>().unwrap();
    bin.by_name("d").unwrap().set_property("uri", uri);
    let video = count(bin, "vsink", Duration::ZERO);
    let audio = count(bin, "asink", Duration::ZERO);
    let decoders = video_decoders(bin);
    let stamps = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&stamps);
    bin.by_name("vsink")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
            if let Some(gstreamer::PadProbeData::Buffer(buffer)) = info.data.as_ref() {
                seen.lock().unwrap().extend(buffer.pts());
            }
            gstreamer::PadProbeReturn::Ok
        });
    run_to_eos(&reader);
    let stamps = stamps.lock().unwrap();
    // Past libtest's capture, so that a passing run shows it too.
    let _ = writeln!(
        std::io::stderr(),
        "offline clip: {} frames in the file, {} decoded by {:?}, PTS {:?} to {:?}",
        written(uri),
        video.buffers(),
        decoders.lock().unwrap(),
        stamps.iter().min(),
        stamps.iter().max()
    );
    (video.buffers(), audio.bytes())
}

/// The factory names of the video decoders that get added to `bin`.
fn video_decoders(bin: &gstreamer::Bin) -> Arc<Mutex<Vec<String>>> {
    let names = Arc::new(Mutex::new(Vec::new()));
    let added = Arc::clone(&names);
    bin.connect("deep-element-added", false, move |values| {
        let factory = values
            .get(2)
            .and_then(|value| value.get::<gstreamer::Element>().ok())
            .and_then(|element| element.factory());
        if let Some(factory) = factory {
            let video_decoder = factory
                .metadata("klass")
                .is_some_and(|klass| klass.contains("Decoder") && klass.contains("Video"));
            if let (true, Ok(mut names)) = (video_decoder, added.lock()) {
                names.push(factory.name().to_string());
            }
        }
        None
    });
    names
}

/// A running flow with a player, `sync` off, that does not loop.
async fn start_player(
    state: &common::state::TestState,
    name: &str,
) -> (FlowId, Arc<MediaPlayerState>, gstreamer::Pipeline) {
    let mut flow = build_player_flow(name);
    let properties = &mut flow.blocks[0].properties;
    properties.insert("sync".to_string(), PropertyValue::Bool(false));
    properties.insert("loop_playlist".to_string(), PropertyValue::Bool(false));
    let flow_id = flow.id;
    tokio::time::timeout(CALL_TIMEOUT, state.upsert_flow(flow))
        .await
        .expect("upsert_flow did not answer")
        .expect("upsert_flow failed");
    tokio::time::timeout(CALL_TIMEOUT, state.start_flow(&flow_id))
        .await
        .expect("start_flow did not answer")
        .expect("start_flow failed");
    // Until the flow plays, the player has no clock and only prerolls.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let player = MEDIA_PLAYER_REGISTRY
        .get(&MediaPlayerKey {
            flow_id,
            block_id: BLOCK_ID.to_string(),
        })
        .expect("the Media Player registered");
    let pipeline = player
        .video_appsrcs
        .first()
        .and_then(|src| src.parent())
        .and_downcast::<gstreamer::Pipeline>()
        .expect("the flow's pipeline");
    (flow_id, player, pipeline)
}

/// Make a control call on a thread of its own, so that one that hangs fails
/// the test instead of hanging it.
async fn control(
    player: &Arc<MediaPlayerState>,
    what: &str,
    call: impl FnOnce(&MediaPlayerState) -> Result<(), String> + Send + 'static,
) {
    let for_call = Arc::clone(player);
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = done.send(call(&for_call));
    });
    tokio::time::timeout(CONTROL_TIMEOUT, result)
        .await
        .unwrap_or_else(|_| {
            dump_within_bound(what, player);
            panic!("{} did not return", what)
        })
        .unwrap_or_else(|_| panic!("{} panicked", what))
        .unwrap_or_else(|e| panic!("{} failed: {}", what, e));
}

/// [`dump_hang`] on a thread of its own: should a read in it block on what
/// hangs, the test still fails.
fn dump_within_bound(what: &str, player: &Arc<MediaPlayerState>) {
    let player = Arc::clone(player);
    let what = what.to_string();
    let (done, dumped) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        dump_hang(&what, &player);
        let _ = done.send(());
    });
    let _ = dumped.recv_timeout(Duration::from_secs(5));
}

/// Where a control call that did not return may be: waiting for the control
/// lock, in `settle()` (`source_ready` false) or in a state change (a pending
/// state). Takes no lock that it would have to wait for behind that call.
fn dump_hang(what: &str, player: &MediaPlayerState) {
    let mut out = std::io::stderr();
    let control_held = matches!(
        player.control.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    );
    let source_ready = player.source_ready.try_lock().ok().map(|ready| *ready);
    let starting = player.starting.try_lock().ok().map(|t| t.is_some());
    let _ = writeln!(
        out,
        "{what} did not return: control lock held {control_held}, \
         source_ready {source_ready:?}, going up from READY {starting:?}, \
         is_paused {}",
        player.is_paused.load(Ordering::SeqCst)
    );

    match player.internal_pipeline.try_read() {
        Ok(guard) => match guard.as_ref() {
            Some(pipeline) => dump_states(pipeline),
            None => {
                let _ = writeln!(out, "no internal pipeline");
            }
        },
        Err(e) => {
            let _ = writeln!(out, "internal pipeline not readable: {e}");
        }
    }

    for appsrc in player.video_appsrcs.iter().chain(&player.audio_appsrcs) {
        let _ = writeln!(
            out,
            "{}: {} of {} bytes, {} of {} ns queued",
            appsrc.name(),
            appsrc.current_level_bytes(),
            appsrc.max_bytes(),
            appsrc.property::<u64>("current-level-time"),
            appsrc.property::<u64>("max-time")
        );
    }
}

/// The state of `pipeline`, and of each element in it that is not at the state
/// the pipeline is in or on its way to.
fn dump_states(pipeline: &gstreamer::Pipeline) {
    let mut out = std::io::stderr();
    let (_, current, pending) = pipeline.state(gstreamer::ClockTime::ZERO);
    let _ = writeln!(
        out,
        "internal pipeline: current {current:?}, pending {pending:?}"
    );
    let target = if pending == gstreamer::State::VoidPending {
        current
    } else {
        pending
    };
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        let (_, current, pending) = element.state(gstreamer::ClockTime::ZERO);
        if current != target || pending != gstreamer::State::VoidPending {
            let _ = writeln!(
                out,
                "  not at {target:?}: {} current {current:?}, pending {pending:?}",
                element.name()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_off_into_a_slow_consumer_loses_nothing() {
    gstreamer::init().unwrap();
    run_glib_main_loop();
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());
    let (frames, audio_bytes) = decoded(&clip);
    assert_eq!(frames, CLIP_FRAMES, "the clip itself");
    // About 20 s of 48 kHz stereo, at least 16 bits a sample.
    assert!(audio_bytes >= 19 * 48_000 * 2 * 2, "{}", audio_bytes);

    let state = common::state::new();
    let (flow_id, player, pipeline) = start_player(&state, "media_player_offline").await;
    // About 10 s for each stream; the file is read in a fraction of that.
    let video = count(pipeline.upcast_ref(), "vsink", Duration::from_millis(20));
    let audio = count(pipeline.upcast_ref(), "asink", Duration::from_millis(10));

    player.set_playlist(vec![clip]);
    control(&player, "goto", |p| p.goto(0)).await;

    // The end of the write: the playlist has played to its end.
    let deadline = Instant::now() + Duration::from_secs(90);
    while player.state() != PlayerState::Stopped {
        assert!(
            Instant::now() < deadline,
            "never stopped: {} frames, {} audio bytes",
            video.buffers(),
            audio.bytes()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // What is still queued for the outputs arrives.
    let mut last = (0, 0);
    let mut unchanged_since = Instant::now();
    while (video.buffers() < frames || audio.bytes() < audio_bytes)
        && unchanged_since.elapsed() < Duration::from_secs(3)
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = (video.buffers(), audio.bytes());
        if now != last {
            last = now;
            unchanged_since = Instant::now();
        }
        assert!(Instant::now() < deadline, "the outputs never drained");
    }
    let got = (video.buffers(), audio.bytes());

    drop((player, pipeline));
    tokio::time::timeout(CALL_TIMEOUT, state.stop_flow(&flow_id))
        .await
        .expect("stop_flow did not answer")
        .expect("stop_flow failed");

    assert_eq!(
        got,
        (frames, audio_bytes),
        "(video frames, audio bytes) that reached the outputs"
    );
}

/// Wait until the video output's queue is full, where the bridge waits.
async fn fills_up(player: &MediaPlayerState, what: &str) {
    let appsrc = &player.video_appsrcs[0];
    let deadline = Instant::now() + Duration::from_secs(20);
    while appsrc.current_level_bytes() < appsrc.max_bytes() {
        assert!(
            Instant::now() < deadline,
            "{}: the queue holds only {} bytes",
            what,
            appsrc.current_level_bytes()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The next buffer is at the bridge by now.
    tokio::time::sleep(Duration::from_millis(500)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_calls_return_while_the_consumer_is_stalled() {
    gstreamer::init().unwrap();
    run_glib_main_loop();
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());

    let state = common::state::new();
    let (flow_id, player, pipeline) = start_player(&state, "media_player_stalled").await;
    // Neither output takes anything until the flow is stopped.
    for sink in ["vsink", "asink"] {
        pipeline
            .by_name(sink)
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gstreamer::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                gstreamer::PadProbeReturn::Ok
            });
    }

    player.set_playlist(vec![clip]);
    control(&player, "goto", |p| p.goto(0)).await;
    fills_up(&player, "after the load").await;
    // It waits there: the appsrc does not leak, so a bridge that pushed on
    // would leave most of the clip's 170 MB in it.
    let appsrc = &player.video_appsrcs[0];
    assert!(
        appsrc.current_level_bytes() < appsrc.max_bytes() + 2 * 1024 * 1024,
        "the bridge did not wait: {} bytes queued",
        appsrc.current_level_bytes()
    );

    for cycle in 1..=PAUSE_PLAY_CYCLES {
        control(&player, &format!("pause, cycle {cycle}"), |p| p.pause()).await;
        assert_eq!(player.state(), PlayerState::Paused, "cycle {cycle}");
        control(&player, &format!("play, cycle {cycle}"), |p| p.play()).await;
        fills_up(&player, &format!("after play, cycle {cycle}")).await;
    }

    control(&player, "seek", |p| p.seek(0)).await;
    fills_up(&player, "after the seek").await;

    control(&player, "stop", |p| p.stop()).await;
    control(&player, "play after stop", |p| p.play()).await;
    fills_up(&player, "after stop and play").await;

    control(&player, "a second load", |p| p.goto(0)).await;
    fills_up(&player, "after the second load").await;

    drop((player, pipeline));
    tokio::time::timeout(CONTROL_TIMEOUT, state.stop_flow(&flow_id))
        .await
        .expect("stop_flow did not answer")
        .expect("stop_flow failed");
    let deleted = tokio::time::timeout(CONTROL_TIMEOUT, state.delete_flow(&flow_id))
        .await
        .expect("delete_flow did not answer")
        .expect("delete_flow failed");
    assert!(deleted);
}

/// A seek while the bridge waits behind a stalled consumer: the buffer that
/// waits is from before the seek, and must not set the timing after it. The
/// clip has B-frames.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_behind_a_stalled_consumer_keeps_video_time_going_forward() {
    gstreamer::init().unwrap();
    run_glib_main_loop();
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());

    let state = common::state::new();
    let (flow_id, player, pipeline) = start_player(&state, "media_player_stalled_seek").await;
    // Stall both outputs just ahead of the sinks, so that a probe on a sink
    // sees every buffer once they are let go.
    let blocks: Vec<_> = ["vsink", "asink"]
        .into_iter()
        .map(|sink| {
            let pad = pipeline
                .by_name(sink)
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .peer()
                .expect("the sink is linked");
            let probe = pad
                .add_probe(gstreamer::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                    gstreamer::PadProbeReturn::Ok
                })
                .unwrap();
            (pad, probe)
        })
        .collect();
    let stamps = Arc::new(Mutex::new(Vec::<u64>::new()));
    let seen = Arc::clone(&stamps);
    pipeline
        .by_name("vsink")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
            if let Some(gstreamer::PadProbeData::Buffer(buffer)) = info.data.as_ref() {
                let pts = buffer.pts().expect("a PTS");
                seen.lock().unwrap().push(pts.nseconds());
            }
            gstreamer::PadProbeReturn::Ok
        });

    player.set_playlist(vec![clip]);
    control(&player, "goto", |p| p.goto(0)).await;
    fills_up(&player, "before the seek").await;
    // Longer than what the queues hold, so that the clock passes every
    // timestamp queued before the seek.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let seek_at = pipeline
        .current_running_time()
        .expect("the flow plays")
        .nseconds();
    control(&player, "seek", |p| p.seek(11_000_000_000)).await;
    for (pad, probe) in blocks {
        pad.remove_probe(probe);
    }

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = 0;
    let mut unchanged_since = Instant::now();
    while player.state() != PlayerState::Stopped || unchanged_since.elapsed().as_secs() < 3 {
        assert!(Instant::now() < deadline, "never played to the end");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = stamps.lock().unwrap().len();
        if now != last {
            last = now;
            unchanged_since = Instant::now();
        }
    }
    let stamps = stamps.lock().unwrap().clone();

    drop((player, pipeline));
    tokio::time::timeout(CALL_TIMEOUT, state.stop_flow(&flow_id))
        .await
        .expect("stop_flow did not answer")
        .expect("stop_flow failed");

    for (i, pair) in stamps.windows(2).enumerate() {
        assert!(
            pair[1] >= pair[0],
            "video PTS stepped back after frame {}: {} ns, then {} ns (seek at {} ns)",
            i,
            pair[0],
            pair[1],
            seek_at
        );
    }
    // What was stamped from the seek on is the file from the seek position on:
    // the keyframe at or before 11 s, 2 s apart at most.
    let after = stamps
        .iter()
        .filter(|&&pts| pts + 200_000_000 >= seek_at)
        .count();
    assert!(
        (CLIP_FRAMES - 11 * 25..=CLIP_FRAMES - 9 * 25).contains(&after),
        "{} of {} frames are stamped from the seek at {} ns on",
        after,
        stamps.len(),
        seek_at
    );
}
