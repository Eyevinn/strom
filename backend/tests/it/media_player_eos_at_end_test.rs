//! The Media Player's `eos_at_end` property (#1651): a playlist that does not
//! loop ends the player's outputs after its last file, and only then.

use crate::common;
use crate::common::bounded::{self, run_bounded};
use crate::common::media_player::{
    build_player_flow, run_glib_main_loop, write_av_clip, write_h264_clip, write_h264_ts_clip,
    BLOCK_ID,
};

use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{
    MediaPlayerKey, MediaPlayerState, MEDIA_PLAYER_REGISTRY,
};
use strom_types::events::TamsWriteResult;
use strom_types::{Flow, FlowId, Link, PropertyValue, StromEvent};
use tokio::sync::broadcast::{error::TryRecvError, Receiver};

/// 2 s at 25 fps.
const CLIP_FRAMES: u32 = 50;
/// A clip has all but played out once this many frames reached the sink.
const NEARLY_ALL: usize = CLIP_FRAMES as usize - 5;
const DEADLINE: Duration = Duration::from_secs(30);

fn runtime() -> tokio::runtime::Runtime {
    gstreamer::init().unwrap();
    common::init_static_plugins();
    run_glib_main_loop();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("tokio runtime")
}

fn set(flow: &mut Flow, name: &str, value: PropertyValue) {
    flow.blocks[0].properties.insert(name.to_string(), value);
}

fn start_flow(
    runtime: &tokio::runtime::Runtime,
    flow: Flow,
) -> (common::state::TestState, Receiver<StromEvent>) {
    let _guard = runtime.enter();
    let state = common::state::new();
    let events = state.events().subscribe();
    let flow_id = flow.id;
    runtime.block_on(async {
        tokio::time::timeout(DEADLINE, state.upsert_flow(flow))
            .await
            .expect("upsert_flow did not answer")
            .expect("upsert_flow failed");
        tokio::time::timeout(DEADLINE, state.start_flow(&flow_id))
            .await
            .expect("start_flow did not answer")
            .expect("start_flow failed");
    });
    (state, events)
}

fn stop_flow(runtime: &tokio::runtime::Runtime, state: &common::state::TestState, id: FlowId) {
    runtime.block_on(async {
        tokio::time::timeout(DEADLINE, state.stop_flow(&id))
            .await
            .expect("stop_flow did not answer")
            .expect("stop_flow failed");
    });
}

/// Count the buffers that reach the sink of the element `name`.
fn count_buffers(pipeline: &gstreamer::Pipeline, name: &str) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    pipeline
        .by_name(name)
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            gstreamer::PadProbeReturn::Ok
        });
    count
}

/// A running player into a fakesink, its playlist still empty.
struct Rig {
    runtime: tokio::runtime::Runtime,
    state: common::state::TestState,
    flow_id: FlowId,
    player: Arc<MediaPlayerState>,
    events: Receiver<StromEvent>,
    frames: Arc<AtomicUsize>,
    /// Buffers at the audio sink, when the rig has an audio output.
    audio_buffers: Option<Arc<AtomicUsize>>,
    /// `PipelineEos` events seen so far.
    eos: usize,
    /// The player reported `Stopped`.
    stopped: bool,
}

impl Rig {
    /// With `audio`, the player has one audio output, into a second fakesink.
    fn start(name: &str, loop_playlist: bool, eos_at_end: Option<bool>, audio: bool) -> Self {
        bounded::stage(format!("{name}: building the runtime and the flow"));
        let runtime = runtime();
        let mut flow = build_player_flow(name, &[]);
        set(
            &mut flow,
            "loop_playlist",
            PropertyValue::Bool(loop_playlist),
        );
        if let Some(on) = eos_at_end {
            set(&mut flow, "eos_at_end", PropertyValue::Bool(on));
        }
        // With nothing to play yet, the sink must not wait for a preroll.
        flow.elements[0]
            .properties
            .insert("async".to_string(), PropertyValue::Bool(false));
        if audio {
            set(&mut flow, "num_audio_tracks", PropertyValue::UInt(1));
            let mut asink = flow.elements[0].clone();
            asink.id = "asink".to_string();
            flow.elements.push(asink);
            flow.links.push(Link {
                from: format!("{}:audio_out", BLOCK_ID),
                to: "asink:sink".to_string(),
            });
        }
        let flow_id = flow.id;
        bounded::stage(format!("{name}: upsert_flow and start_flow"));
        let (state, events) = start_flow(&runtime, flow);
        bounded::stage(format!("{name}: sleeping while the flow starts to play"));
        // Until the flow plays, the player has no clock and only prerolls.
        std::thread::sleep(Duration::from_secs(1));

        bounded::stage(format!(
            "{name}: looking up the player and probing its sinks"
        ));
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
        let frames = count_buffers(&pipeline, "sink");
        let audio_buffers = audio.then(|| count_buffers(&pipeline, "asink"));
        Self {
            runtime,
            state,
            flow_id,
            player,
            events,
            frames,
            audio_buffers,
            eos: 0,
            stopped: false,
        }
    }

    fn frames(&self) -> usize {
        self.frames.load(Ordering::SeqCst)
    }

    /// Load and play the first of `files`.
    fn play(&self, files: Vec<String>) {
        bounded::stage("set_playlist");
        self.player.set_playlist(files);
        bounded::stage("goto");
        let player = Arc::clone(&self.player);
        let (done, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(player.goto(0)));
        answer
            .recv_timeout(DEADLINE)
            // If dropping the rig then hangs, the panic message never shows.
            .inspect_err(|_| bounded::stage("goto did not return, unwinding"))
            .expect("goto did not return")
            .expect("goto failed");
    }

    /// Make a control call on the player, which must return.
    fn call(
        &self,
        what: &str,
        control: impl FnOnce(&MediaPlayerState) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let player = Arc::clone(&self.player);
        let (done, answer) = std::sync::mpsc::channel();
        bounded::stage(what);
        std::thread::spawn(move || done.send(control(&player)));
        answer.recv_timeout(DEADLINE).unwrap_or_else(|e| {
            bounded::stage(format!("{what} did not return, unwinding"));
            panic!("{what} did not return: {e}")
        })
    }

    fn drain_events(&mut self) {
        loop {
            match self.events.try_recv() {
                Ok(StromEvent::PipelineEos { flow_id }) if flow_id == self.flow_id => {
                    self.eos += 1;
                }
                Ok(StromEvent::MediaPlayerStateChanged { flow_id, state, .. })
                    if flow_id == self.flow_id =>
                {
                    self.stopped |= state == strom_types::mediaplayer::PlayerState::Stopped;
                }
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty | TryRecvError::Closed) => return,
            }
        }
    }

    fn wait_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + DEADLINE;
        bounded::stage(format!("waiting for {what}"));
        loop {
            self.drain_events();
            if done(self) {
                return;
            }
            if Instant::now() >= deadline {
                bounded::stage(format!("timed out waiting for {what}, unwinding"));
                panic!("{}: timed out after {} frames", what, self.frames());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(self) {
        bounded::stage("stop_flow");
        stop_flow(&self.runtime, &self.state, self.flow_id);
        // One at a time, in the order of the fields, so that a drop that
        // hangs is named.
        let Rig {
            runtime,
            state,
            player,
            events,
            ..
        } = self;
        bounded::stage("dropping the tokio runtime");
        drop(runtime);
        bounded::stage("dropping the app state");
        drop(state);
        bounded::stage("dropping the player and the event receiver");
        drop(player);
        drop(events);
    }
}

fn ends_after(files: u32, name: &str, audio: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = Rig::start(name, false, Some(true), audio);
    let write = if audio {
        write_av_clip
    } else {
        write_h264_clip
    };
    let clips: Vec<String> = (0..files)
        .map(|i| write(dir.path(), &format!("{}.mp4", i), CLIP_FRAMES))
        .collect();
    rig.play(clips);
    rig.wait_until("PipelineEos", |r| r.eos > 0);
    assert_eq!(
        rig.frames(),
        files as usize * CLIP_FRAMES as usize,
        "frames at EOS of {} files",
        files
    );
    if let Some(audio_buffers) = &rig.audio_buffers {
        assert!(
            audio_buffers.load(Ordering::SeqCst) > 0,
            "no audio reached its sink"
        );
    }
    rig.stop();
}

#[test]
fn one_file_ends_the_flow_after_its_last_frame() {
    ends_after(1, "eos_at_end_one", false);
}

#[test]
fn two_files_end_the_flow_after_the_second() {
    ends_after(2, "eos_at_end_two", false);
}

/// The flow's EOS needs both sinks to have theirs.
#[test]
fn eos_ends_the_audio_output_too() {
    ends_after(1, "eos_at_end_audio", true);
}

/// Guards today's behaviour: passes with the change reverted too.
#[test]
fn without_the_property_no_eos_and_a_later_clip_plays() {
    for (eos_at_end, name) in [(None, "eos_unset"), (Some(false), "eos_off")] {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = Rig::start(name, false, eos_at_end, false);
        let clip = write_h264_clip(dir.path(), "clip.mp4", CLIP_FRAMES);
        rig.play(vec![clip.clone()]);
        rig.wait_until("Stopped", |r| r.stopped && r.frames() >= NEARLY_ALL);
        std::thread::sleep(Duration::from_secs(2));
        rig.drain_events();
        assert_eq!(rig.eos, 0, "{}", name);
        let before = rig.frames();
        rig.play(vec![clip]);
        rig.wait_until("the later clip", |r| r.frames() >= before + NEARLY_ALL);
        rig.stop();
    }
}

/// Guards against EOS at a wrap: passes with the change reverted too.
#[test]
fn a_looping_playlist_sends_no_eos() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = Rig::start("eos_at_end_loop", true, Some(true), false);
    let clip = write_h264_clip(dir.path(), "loop.mp4", CLIP_FRAMES);
    rig.play(vec![clip]);
    rig.wait_until("the wrap", |r| r.frames() >= CLIP_FRAMES as usize * 3 / 2);
    assert_eq!(rig.eos, 0);
    rig.stop();
}

const SECOND_NS: u64 = 1_000_000_000;

/// Guards today's behaviour: passes with the change reverted too.
///
/// Each pass runs under [`run_bounded`]: it has hung on the macOS runner, and
/// several of its steps have no deadline of their own.
#[test]
fn a_playlist_that_can_play_again_still_seeks() {
    for (loop_playlist, eos_at_end, name) in [
        (false, None, "seek_unset"),
        (false, Some(false), "seek_off"),
        (true, Some(true), "seek_loop"),
    ] {
        run_bounded(move |progress| {
            let dir = tempfile::tempdir().unwrap();
            let mut rig = Rig::start(name, loop_playlist, eos_at_end, false);
            progress.at(format!("{name}: writing the clip"));
            // 10 s: long enough to seek into the middle of.
            let clip = write_h264_ts_clip(dir.path(), "seek.ts", 250);
            rig.play(vec![clip]);
            rig.wait_until("frames and a duration", |r| {
                if r.frames() < 10 {
                    return false;
                }
                bounded::stage("player.duration()");
                let known = r.player.duration().is_some();
                bounded::stage("waiting for frames and a duration");
                known
            });
            progress.at(format!("{name}: player.duration()"));
            let duration = rig.player.duration().unwrap();
            assert!(
                (8 * SECOND_NS..12 * SECOND_NS).contains(&duration),
                "{name}: duration {duration} ns of a 10 s clip"
            );
            rig.call("seek", |p| p.seek(5 * SECOND_NS))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            rig.stop();
            progress.at(format!("{name}: removing the temp dir"));
        });
    }
}

/// A playlist that plays once reads its MPEG-TS with the PCRs cleared (#1727),
/// so it refuses to seek; what goes to a file's start still works.
#[test]
fn a_playlist_that_plays_once_refuses_a_seek_but_stops_and_switches() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = Rig::start("seek_once", false, Some(true), false);
    let clips = vec![
        write_h264_ts_clip(dir.path(), "a.ts", 100),
        write_h264_ts_clip(dir.path(), "b.ts", 100),
    ];
    rig.play(clips);
    rig.wait_until("frames", |r| r.frames() >= 10);
    let seek = rig.call("seek", |p| p.seek(2 * SECOND_NS));
    assert!(seek.is_err(), "a seek into the file was taken");

    rig.call("stop", |p| p.stop()).expect("stop failed");
    let before = rig.frames();
    rig.call("play", |p| p.play()).expect("play failed");
    rig.wait_until("frames after stop and play", |r| r.frames() >= before + 25);

    let before = rig.frames();
    rig.call("goto", |p| p.goto(1)).expect("goto failed");
    rig.wait_until("PipelineEos", |r| r.eos > 0);
    assert!(
        rig.frames() >= before + 95,
        "{} frames of the second file",
        rig.frames() - before
    );
    rig.stop();
}

#[test]
fn an_offline_tams_write_from_the_player_completes_once() {
    let runtime = runtime();
    let (gateway, registered, _segments, _recorded) =
        crate::tams_output_offline_test::start_gateway(&runtime, Duration::ZERO);
    let dir = tempfile::tempdir().unwrap();
    let clip = write_h264_clip(dir.path(), "import.mp4", CLIP_FRAMES);

    let mut flow = build_player_flow("eos_at_end_tams", &[clip]);
    set(&mut flow, "loop_playlist", PropertyValue::Bool(false));
    set(&mut flow, "eos_at_end", PropertyValue::Bool(true));
    // TAMS Output takes encoded video.
    set(&mut flow, "decode", PropertyValue::Bool(false));
    flow.elements.clear();
    let mut tams = flow.blocks[0].clone();
    tams.id = "tams".to_string();
    tams.block_definition_id = "builtin.tams_output".to_string();
    tams.properties = HashMap::from([
        ("gateway_url".to_string(), PropertyValue::String(gateway)),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(0)),
        ("offline".to_string(), PropertyValue::Bool(true)),
        ("segment_duration_ms".to_string(), PropertyValue::UInt(500)),
    ]);
    flow.blocks.push(tams);
    flow.links[0].to = "tams:video_in_0".to_string();
    let flow_id = flow.id;
    let (state, mut events) = start_flow(&runtime, flow);

    let mut results = Vec::new();
    let deadline = Instant::now() + DEADLINE;
    // Until 2 s after the first report, so a second one would show.
    let mut until = deadline;
    while Instant::now() < until {
        match events.try_recv() {
            Ok(StromEvent::TamsWriteFinished {
                flow_id: id,
                result,
                reason,
                ..
            }) if id == flow_id => {
                results.push((result, reason));
                until = until.min(Instant::now() + Duration::from_secs(2));
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    assert_eq!(results.len(), 1, "{:?}", results);
    assert!(
        matches!(results[0].0, TamsWriteResult::Complete),
        "{:?}",
        results
    );
    assert!(!registered.lock().unwrap().is_empty());
    stop_flow(&runtime, &state, flow_id);
}
