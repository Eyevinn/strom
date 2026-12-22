//! A Media Player paused right after loading a file whose audio starts about
//! a second after its video: the audio chain may not run on (issue #1469).

use crate::common;
use crate::media_player_stop_test::{build_player_flow, write_av_clip};

use gstreamer::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{
    MediaPlayerKey, MediaPlayerState, MEDIA_PLAYER_REGISTRY,
};

/// The block id `build_player_flow` gives its player.
const BLOCK_ID: &str = "player";

const AUDIO_DELAY_NS: u64 = 1_000_000_000;

/// Players run side by side, so that 100 runs do not take ten minutes.
const PLAYERS: usize = 5;
const RUNS_PER_PLAYER: usize = 20;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Buffers that reached the two sinks of one flow.
struct Counts {
    video: Arc<AtomicUsize>,
    audio: Arc<AtomicUsize>,
}

/// Running time of the first audio buffer in the file at `uri`.
fn first_audio_running_time(uri: &str) -> gstreamer::ClockTime {
    let (path, _) = gstreamer::glib::filename_from_uri(uri).expect("a file URI");
    let reader = gstreamer::parse::launch(
        "filesrc name=in ! qtdemux name=demux demux.audio_0 ! appsink name=out sync=false",
    )
    .expect("qtdemux is installed in CI");
    let bin = reader.downcast_ref::<gstreamer::Bin>().unwrap();
    bin.by_name("in").unwrap().set_property("location", &path);
    let sink = bin
        .by_name("out")
        .and_downcast::<gstreamer_app::AppSink>()
        .unwrap();
    reader.set_state(gstreamer::State::Playing).unwrap();
    let sample = sink
        .try_pull_sample(gstreamer::ClockTime::from_seconds(20))
        .expect("the clip has audio");
    let pts = sample.buffer().and_then(|b| b.pts()).expect("a PTS");
    let running_time = sample
        .segment()
        .and_then(|s| s.downcast_ref::<gstreamer::ClockTime>())
        .and_then(|s| s.to_running_time(pts))
        .expect("a running time");
    reader.set_state(gstreamer::State::Null).unwrap();
    running_time
}

/// The internal appsinks that are, or are on their way to, PLAYING.
fn playing_appsinks(player: &MediaPlayerState) -> Vec<String> {
    let guard = player.internal_pipeline.read().unwrap();
    let pipeline = guard.as_ref().expect("the internal pipeline");
    pipeline
        .children()
        .into_iter()
        .filter(|e| e.is::<gstreamer_app::AppSink>())
        .filter(|e| {
            e.current_state() == gstreamer::State::Playing
                || e.pending_state() == gstreamer::State::Playing
        })
        .map(|e| {
            format!(
                "{} (current {:?}, pending {:?})",
                e.name(),
                e.current_state(),
                e.pending_state()
            )
        })
        .collect()
}

/// Load, pause, watch, play: `RUNS_PER_PLAYER` times. Returns what went wrong.
fn pause_after_load(player: &MediaPlayerState, counts: &Counts, index: usize) -> Vec<String> {
    let mut failures = Vec::new();
    for run in 0..RUNS_PER_PLAYER {
        let at = format!("player {index} run {run}");
        player.goto(0).expect("goto failed");
        // 0 to 9 ms after the load has returned.
        std::thread::sleep(Duration::from_millis(((run + index) % 10) as u64));
        player.pause().expect("pause failed");

        // What the outputs already held drains in no time; audio that runs
        // on first arrives 1.5 s after the load (file offset plus playout
        // delay).
        std::thread::sleep(Duration::from_millis(100));
        let before = counts.audio.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_secs(2));
        let leaked = counts.audio.load(Ordering::SeqCst) - before;
        if leaked > 0 {
            failures.push(format!("{at}: {leaked} audio buffers while paused"));
        }
        let playing = playing_appsinks(player);
        if !playing.is_empty() {
            failures.push(format!("{at}: playing while paused: {playing:?}"));
        }

        let before = (
            counts.video.load(Ordering::SeqCst),
            counts.audio.load(Ordering::SeqCst),
        );
        player.play().expect("play failed");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let video = counts.video.load(Ordering::SeqCst) - before.0;
            let audio = counts.audio.load(Ordering::SeqCst) - before.1;
            if video >= 10 && audio >= 10 {
                break;
            }
            if Instant::now() > deadline {
                failures.push(format!(
                    "{at}: play delivered {video} video and {audio} audio buffers in 10 s"
                ));
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    failures
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_right_after_a_load_keeps_late_audio_silent() {
    gstreamer::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let clip = write_av_clip(dir.path(), AUDIO_DELAY_NS);
    let audio_start = first_audio_running_time(&clip);
    assert!(
        audio_start >= gstreamer::ClockTime::from_mseconds(900),
        "the clip's audio starts at {audio_start}, not about 1 s in"
    );

    let state = common::state::new();
    let mut flow_ids = Vec::new();
    for index in 0..PLAYERS {
        let flow = build_player_flow(&format!("media_player_pause_late_audio_{index}"));
        let flow_id = flow.id;
        tokio::time::timeout(CALL_TIMEOUT, state.upsert_flow(flow))
            .await
            .expect("upsert_flow timed out")
            .expect("upsert_flow failed");
        tokio::time::timeout(CALL_TIMEOUT, state.start_flow(&flow_id))
            .await
            .expect("start_flow timed out")
            .expect("start_flow failed");
        flow_ids.push(flow_id);
    }
    // Until a flow plays, its player has no clock and only prerolls.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let players: Vec<_> = flow_ids
        .iter()
        .map(|&flow_id| {
            let player = MEDIA_PLAYER_REGISTRY
                .get(&MediaPlayerKey {
                    flow_id,
                    block_id: BLOCK_ID.to_string(),
                })
                .expect("the Media Player registered");
            // Count what reaches each sink. The pipeline is found through the
            // appsrcs.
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
            let counts = Counts {
                video: count("vsink"),
                audio: count("asink"),
            };
            player.set_playlist(vec![clip.clone()]);
            (player, counts)
        })
        .collect();

    let failures: Vec<String> = std::thread::scope(|scope| {
        let runs: Vec<_> = players
            .iter()
            .enumerate()
            .map(|(index, (player, counts))| {
                scope.spawn(move || pause_after_load(player, counts, index))
            })
            .collect();
        runs.into_iter()
            .flat_map(|run| run.join().expect("a player's runs panicked"))
            .collect()
    });

    drop(players);
    for flow_id in flow_ids {
        tokio::time::timeout(CALL_TIMEOUT, state.stop_flow(&flow_id))
            .await
            .expect("stop_flow timed out")
            .expect("stop_flow failed");
    }

    assert!(
        failures.is_empty(),
        "{} failures in {} runs: {failures:#?}",
        failures.len(),
        PLAYERS * RUNS_PER_PLAYER
    );
}
