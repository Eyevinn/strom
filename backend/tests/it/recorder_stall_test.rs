//! The recorder's track stall watchdog, built through the real
//! `RecorderBuilder` and fed from live test sources.
//!
//! A binary of its own because it shortens the recorder's stall timeout for
//! the whole process (`set_track_stall_timeout_for_tests`), which the other
//! recorder tests should not run with.

use crate::recorder;

use std::path::Path;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use recorder::*;

/// `splitmuxsink` releases a GOP only once every one of its sink pads has
/// advanced past it, so one track that stops delivering freezes the whole
/// recording — and, through the tee that feeds the recorder, every other branch
/// of that source with it. A participant whose microphone dies mid-session
/// takes their video and their recording down with it, and the program output
/// too if they were the only live source.
///
/// EOS is what takes a pad out of that wait; a GAP event does not, splitmuxsink
/// ignores it on a non-reference stream. So the recorder ends the track rather
/// than trying to keep it idling.
///
/// The first test asserts that a stopped track does not freeze the rest; the
/// other two, that tracks which are still running are left alone — both when
/// the recording is healthy and when the muxer itself stops for a while. Ending
/// every track on a timer would satisfy the first and destroy every recording.
/// The first also pins down *which* track is ended: if the recorder ended the
/// video track — the one still delivering — no video would reach the muxer
/// either.
///
/// The sleeps are fixed because the recorder's stall timeout is: tracks have to
/// be watched for longer than it to show that nothing was ended. They are
/// counted in multiples of `STALL_TIMEOUT`, which this binary shortens the
/// recorder's five seconds to.
mod stalled_track {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    /// The recorder's track stall timeout in these tests.
    const STALL_TIMEOUT: Duration = Duration::from_secs(1);

    /// Fewest buffers a running track hands the muxer per second of a
    /// measuring window: under a third of either source's rate (30 video
    /// frames, ~43 AAC frames), so only a track that stopped falls short.
    const MIN_PER_SECOND: u64 = 9;

    /// The window the tests measure a running track over.
    const WINDOW: Duration = Duration::from_secs(2);
    const MIN_IN_WINDOW: u64 = MIN_PER_SECOND * WINDOW.as_secs();

    /// How long a test waits for a running track to hand the muxer
    /// `MIN_IN_WINDOW` buffers. A slow runner (a debug `x264enc` on Windows CI)
    /// can fall behind real time and miss them in `WINDOW`; a track that was
    /// ended delivers none however long the test waits.
    const PROGRESS_DEADLINE: Duration = Duration::from_secs(30);

    /// Wait until every counter has moved `MIN_IN_WINDOW` past where it stood,
    /// or `PROGRESS_DEADLINE` has passed.
    fn wait_for_progress(counters: &[(&AtomicU64, u64)]) {
        let deadline = Instant::now() + PROGRESS_DEADLINE;
        while Instant::now() < deadline
            && counters
                .iter()
                .any(|(counter, from)| counter.load(Ordering::Relaxed) - from < MIN_IN_WINDOW)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Swallow EOS on `element`'s src pad, so a source that runs out of buffers
    /// looks like a track that simply stopped arriving. This is what the
    /// recorder actually sees: EOS does not cross a WebRTC hop, so a publisher
    /// whose microphone dies just stops sending RTP.
    fn drop_eos(element: &gst::Element) {
        element.static_pad("src").expect("src pad").add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM,
            |_pad, info| match info.data.as_ref() {
                Some(gst::PadProbeData::Event(e)) if e.type_() == gst::EventType::Eos => {
                    gst::PadProbeReturn::Drop
                }
                _ => gst::PadProbeReturn::Ok,
            },
        );
    }

    /// Link `source` into `target` through an `identity` that swallows EOS.
    fn link_without_eos(pipeline: &gst::Pipeline, source: &gst::Element, target: &gst::Element) {
        let gate = gst::ElementFactory::make("identity")
            .build()
            .expect("identity");
        drop_eos(&gate);
        pipeline.add(&gate).unwrap();
        source.link(&gate).unwrap();
        gate.link(target).expect("link source into recorder");
    }

    /// A one-video, one-audio recorder with live sources on both inputs that
    /// never send EOS. `audio_buffers` of -1 keeps the audio running.
    fn start_recorder(
        pipeline: &gst::Pipeline,
        instance_id: &str,
        media_root: &Path,
        audio_buffers: i32,
    ) {
        strom::blocks::builtin::recorder::set_track_stall_timeout_for_tests(STALL_TIMEOUT);
        let rec = add_mp4_recorder(pipeline, instance_id, media_root, 1, 1);
        let video = video_source(pipeline, -1, true);
        link_without_eos(pipeline, &video, &rec.input("video_input_0"));
        let audio = audio_source(pipeline, audio_buffers, true);
        link_without_eos(pipeline, &audio, &rec.input("audio_input_0"));
        rec.run_setups();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let _ = pipeline.state(gst::ClockTime::from_seconds(15));
    }

    /// Buffers reaching splitmuxsink's `pad`: what the muxer is actually
    /// consuming, which is what stops when it is waiting on another pad.
    fn count_into_muxer(pipeline: &gst::Pipeline, instance_id: &str, pad: &str) -> Arc<AtomicU64> {
        let counter = Arc::new(AtomicU64::new(0));
        let sink = pipeline
            .by_name(&format!("{}:splitmuxsink", instance_id))
            .expect("splitmuxsink in pipeline");
        let sink_pad = sink
            .static_pad(pad)
            .unwrap_or_else(|| panic!("splitmuxsink has a {} pad", pad));
        let c = Arc::clone(&counter);
        sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
            c.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        counter
    }

    /// Video keeps arriving, audio stops after a second. The recording must
    /// go on without the audio rather than freeze on it.
    ///
    /// Reverting the fix pins the counted video at zero: with no watchdog to
    /// end the audio track, splitmuxsink never releases another GOP.
    #[test]
    fn a_track_that_stops_does_not_freeze_the_recording() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();
        let pipeline = gst::Pipeline::new();
        start_recorder(&pipeline, "rec_stall", media_root, 43); // ~1 s at 1024 samples / 44.1 kHz
        let video_into_muxer = count_into_muxer(&pipeline, "rec_stall", "video");

        // Audio stops at ~1 s and the watchdog ends that track a stall timeout
        // later. Measure the window after that, so this is about recovery, not
        // the stall.
        std::thread::sleep(Duration::from_secs(1) + STALL_TIMEOUT * 3);
        let (buffers_before, bytes_before) = (
            video_into_muxer.load(Ordering::Relaxed),
            total_bytes(&recordings(media_root, "")),
        );
        wait_for_progress(&[(&video_into_muxer, buffers_before)]);
        let (buffers_after, bytes_after) = (
            video_into_muxer.load(Ordering::Relaxed),
            total_bytes(&recordings(media_root, "")),
        );
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        // Anything near the frame rate means the muxer is running rather than
        // waiting on the dead track.
        assert!(
            buffers_after - buffers_before >= MIN_IN_WINDOW,
            "the recording froze on the track that stopped: {} video buffers reached the muxer within {:?} ({} bytes written)",
            buffers_after - buffers_before,
            PROGRESS_DEADLINE,
            bytes_after - bytes_before
        );
    }

    /// Every track still delivering: none of them may be ended.
    ///
    /// Counterpart to the test above — ending tracks on a timer regardless of
    /// whether they are live would satisfy that one and lose the audio of every
    /// recording.
    #[test]
    fn tracks_that_keep_running_are_left_alone() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();
        let pipeline = gst::Pipeline::new();
        start_recorder(&pipeline, "rec_live", media_root, -1);
        let audio_into_muxer = count_into_muxer(&pipeline, "rec_live", "audio_0");
        let video_into_muxer = count_into_muxer(&pipeline, "rec_live", "video");

        // Well past the stall timeout, so a watchdog that ignored liveness has fired.
        std::thread::sleep(STALL_TIMEOUT * 3);
        let (audio_before, video_before) = (
            audio_into_muxer.load(Ordering::Relaxed),
            video_into_muxer.load(Ordering::Relaxed),
        );
        wait_for_progress(&[
            (&audio_into_muxer, audio_before),
            (&video_into_muxer, video_before),
        ]);
        let (audio_after, video_after) = (
            audio_into_muxer.load(Ordering::Relaxed),
            video_into_muxer.load(Ordering::Relaxed),
        );
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        assert!(
            audio_after - audio_before >= MIN_IN_WINDOW,
            "the audio track was ended while it was still delivering: {} buffers reached the muxer within {:?}",
            audio_after - audio_before,
            PROGRESS_DEADLINE
        );
        assert!(
            video_after - video_before >= MIN_IN_WINDOW,
            "the video track was ended while it was still delivering: {} buffers reached the muxer within {:?}",
            video_after - video_before,
            PROGRESS_DEADLINE
        );
    }

    /// The muxer stops writing for longer than the stall timeout — a disk or
    /// network share that stalls — while both sources keep delivering. Every
    /// track goes quiet at the muxer, exactly as when one of them dies, but none
    /// of them is at fault, and once the write goes through both have to keep
    /// recording.
    ///
    /// A watchdog that trusts a frozen recording alone ends one track here, and
    /// that track never comes back: it fails the assertion on the track it
    /// picked.
    #[test]
    fn a_muxer_that_stalls_for_every_track_ends_none() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();
        let pipeline = gst::Pipeline::new();
        start_recorder(&pipeline, "rec_disk", media_root, -1);
        let audio_into_muxer = count_into_muxer(&pipeline, "rec_disk", "audio_0");
        let video_into_muxer = count_into_muxer(&pipeline, "rec_disk", "video");
        std::thread::sleep(Duration::from_secs(1));

        // Park the muxer's output where its file write would block.
        let splitmuxsink = pipeline
            .by_name("rec_disk:splitmuxsink")
            .expect("splitmuxsink in pipeline")
            .downcast::<gst::Bin>()
            .expect("splitmuxsink is a bin");
        let file_sink_pad = splitmuxsink
            .iterate_sinks()
            .into_iter()
            .filter_map(Result::ok)
            .find_map(|sink| sink.static_pad("sink"))
            .expect("splitmuxsink has created its file sink");
        let block = file_sink_pad
            .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_pad, _info| {
                gst::PadProbeReturn::Ok
            })
            .expect("block the file sink");

        // Long enough for the stall to reach every input, and then the timeout.
        std::thread::sleep(Duration::from_secs(3));
        let stalled_from = (
            audio_into_muxer.load(Ordering::Relaxed),
            video_into_muxer.load(Ordering::Relaxed),
        );
        std::thread::sleep(STALL_TIMEOUT * 3);
        let stalled_to = (
            audio_into_muxer.load(Ordering::Relaxed),
            video_into_muxer.load(Ordering::Relaxed),
        );
        file_sink_pad.remove_probe(block);

        // Give the backlog time to drain, then measure.
        std::thread::sleep(Duration::from_secs(2));
        let (audio_before, video_before) = (
            audio_into_muxer.load(Ordering::Relaxed),
            video_into_muxer.load(Ordering::Relaxed),
        );
        wait_for_progress(&[
            (&audio_into_muxer, audio_before),
            (&video_into_muxer, video_before),
        ]);
        let (audio_after, video_after) = (
            audio_into_muxer.load(Ordering::Relaxed),
            video_into_muxer.load(Ordering::Relaxed),
        );
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        // Without a real stall at the muxer pads this test proves nothing.
        assert_eq!(
            stalled_to, stalled_from,
            "blocking the file sink did not stop the muxer taking buffers (audio, video)"
        );
        assert!(
            audio_after - audio_before >= MIN_IN_WINDOW,
            "the audio track was ended during a stall that was not its fault: {} buffers reached the muxer within {:?} after it cleared",
            audio_after - audio_before,
            PROGRESS_DEADLINE
        );
        assert!(
            video_after - video_before >= MIN_IN_WINDOW,
            "the video track was ended during a stall that was not its fault: {} buffers reached the muxer within {:?} after it cleared",
            video_after - video_before,
            PROGRESS_DEADLINE
        );
    }
}

/// An MP4 recorder with a split length keeps the header reservation of its
/// `mp4mux` an hour longer than one split (strom#932).
///
/// With robust muxing, `splitmuxsink` lowers the muxer's `reserved-max-duration`
/// to `max-size-time` when it takes the muxer over. That is enough while video
/// delivers, because every file is cut on a video GOP. Once the stall watchdog
/// has ended the video, `splitmuxsink` has no GOP to cut on: the audio that goes
/// on arriving lands in one file whose header outgrows its reservation, and the
/// recorder fails the flow with "Not enough free reserved header space".
///
/// Reverting the fix (`reservation::keep_reserved_duration` in the recorder)
/// leaves the reservation at one split: the first two tests read 2 s back and
/// then see the error on the bus.
mod reserved_header {
    use super::*;
    use std::collections::BTreeMap;
    use strom_types::PropertyValue;

    const STALL_TIMEOUT: Duration = Duration::from_secs(1);
    const SPLIT_SECS: u64 = 2;
    /// `max-size-time` plus the hour of headroom, in nanoseconds.
    const MIN_RESERVED_NS: u64 = (SPLIT_SECS + 3600) * 1_000_000_000;
    const RESERVED: &str = "reserved-max-duration";

    fn split_recorder(
        pipeline: &gst::Pipeline,
        instance_id: &str,
        media_root: &Path,
        split_secs: Option<u64>,
    ) -> Recorder {
        let mut props = vec![
            ("container", PropertyValue::String("mp4".into())),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(1)),
        ];
        if let Some(secs) = split_secs {
            props.push(("max_size_time_secs", PropertyValue::UInt(secs)));
        }
        add_recorder(pipeline, instance_id, media_root, &props)
    }

    /// Run `pipeline` until EOS, calling `on_tick` about every 100 ms. Err on
    /// the first error message or when `timeout` passes.
    fn run_to_eos(
        pipeline: &gst::Pipeline,
        timeout: Duration,
        mut on_tick: impl FnMut(),
    ) -> Result<(), String> {
        let bus = pipeline.bus().expect("pipeline has a bus");
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            on_tick();
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                continue;
            };
            match msg.view() {
                gst::MessageView::Eos(_) => return Ok(()),
                gst::MessageView::Error(err) => {
                    return Err(format!(
                        "{} ({:?})",
                        err.error(),
                        err.debug().map(|d| d.to_string())
                    ))
                }
                _ => {}
            }
        }
        Err(format!("no EOS within {:?}", timeout))
    }

    fn reserved_ns(pipeline: &gst::Pipeline, instance_id: &str) -> Option<u64> {
        // The sink's `muxer` property rather than a lookup by name: the muxer
        // joins the sink's bin only once the sink leaves NULL.
        pipeline
            .by_name(&format!("{}:splitmuxsink", instance_id))
            .and_then(|sink| sink.property::<Option<gst::Element>>("muxer"))
            .map(|mux| mux.property::<u64>(RESERVED))
    }

    /// Top-level box walk: `ftyp`, `moov` and `mdat` present and every box
    /// inside the file, which is what a finalised file looks like.
    fn assert_readable_mp4(path: &Path) {
        let data = std::fs::read(path).expect("read recording");
        let mut types: Vec<[u8; 4]> = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            assert!(pos + 8 <= data.len(), "{:?}: truncated box header", path);
            let mut size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as u64;
            let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
            if size == 1 {
                assert!(pos + 16 <= data.len(), "{:?}: truncated large size", path);
                size = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap());
            } else if size == 0 {
                size = (data.len() - pos) as u64;
            }
            assert!(
                size >= 8 && pos as u64 + size <= data.len() as u64,
                "{:?}: box {:?} of {} bytes runs past the end of the file ({} bytes)",
                path,
                String::from_utf8_lossy(&kind),
                size,
                data.len()
            );
            types.push(kind);
            pos += size as usize;
        }
        for needed in [b"ftyp", b"moov", b"mdat"] {
            assert!(
                types.contains(needed),
                "{:?} has no {} box: {:?}",
                path,
                String::from_utf8_lossy(needed),
                types
                    .iter()
                    .map(|t| String::from_utf8_lossy(t).to_string())
                    .collect::<Vec<_>>()
            );
        }
    }

    /// 2 s split, live audio and video, video stopped after about 3 s with no
    /// EOS (so the stall watchdog ends it) and audio running about 18 s.
    ///
    /// Reads the muxer's reservation while PLAYING, once per file, and expects
    /// the hour on top of one split in every file. Then expects no error, EOS,
    /// and every file readable.
    #[test]
    fn a_long_video_stall_does_not_overflow_the_header() {
        if !plugins_available() {
            return;
        }
        strom::blocks::builtin::recorder::set_track_stall_timeout_for_tests(STALL_TIMEOUT);

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();
        let pipeline = gst::Pipeline::new();
        let rec = split_recorder(&pipeline, "rec_hdr", media_root, Some(SPLIT_SECS));
        let video = video_source(&pipeline, 90, true);
        link_video_without_eos(&pipeline, &video, &rec.input("video_input_0"));
        let audio = audio_source(&pipeline, 43 * 18, true);
        audio.link(&rec.input("audio_input_0")).unwrap();
        rec.run_setups();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");

        // Reservation read back per number of files on disk at the time.
        let mut seen: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
        let result = run_to_eos(&pipeline, Duration::from_secs(90), || {
            let files = recordings(media_root, "rec_hdr").len();
            if let Some(ns) = reserved_ns(&pipeline, "rec_hdr") {
                seen.entry(files).or_default().push(ns);
            }
        });
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        let files = recordings(media_root, "rec_hdr");
        for (n, values) in &seen {
            assert!(
                values.iter().all(|v| *v >= MIN_RESERVED_NS),
                "with {} file(s) on disk the muxer reserved {:?} ns, under one split plus an hour ({} ns)",
                n,
                values,
                MIN_RESERVED_NS
            );
        }
        assert!(
            seen.len() >= 2,
            "the reservation was read with only {:?} file(s) on disk; need it across at least two",
            seen.keys().collect::<Vec<_>>()
        );
        result.expect("recording through a video stall ran to EOS without an error");
        assert!(files.len() >= 2, "expected several files, got {:?}", files);
        for f in &files {
            assert_readable_mp4(f);
        }
    }

    /// One hour of audio running time, after the video has ended, through the
    /// recorder's `splitmuxsink` and `mp4mux`. Audio is not live, so it is
    /// pushed as fast as it can be encoded. 16 kHz mono keeps that cheap.
    ///
    /// The video ends with a normal EOS after 3 s, which puts `splitmuxsink` in
    /// the same state as the watchdog's EOS does: no more GOPs, no more splits.
    /// With a 2 s reservation the file overflows after a couple of seconds of
    /// audio.
    #[test]
    fn an_hour_of_audio_after_the_video_ends_fits_the_header() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();
        let pipeline = gst::Pipeline::new();
        let rec = split_recorder(&pipeline, "rec_hour", media_root, Some(SPLIT_SECS));
        let video = video_source(&pipeline, 90, false);
        video.link(&rec.input("video_input_0")).unwrap();

        let src = gst::ElementFactory::make("audiotestsrc")
            .property("num-buffers", 3600i32)
            .property("samplesperbuffer", 16000i32)
            .property("is-live", false)
            .build()
            .expect("audiotestsrc");
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("rate", 16000i32)
                    .field("channels", 1i32)
                    .build(),
            )
            .build()
            .expect("capsfilter");
        let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
        let enc = gst::ElementFactory::make("avenc_aac")
            .build()
            .expect("avenc_aac");
        pipeline.add_many([&src, &caps, &conv, &enc]).unwrap();
        gst::Element::link_many([&src, &caps, &conv, &enc]).unwrap();
        enc.link(&rec.input("audio_input_0")).unwrap();
        rec.run_setups();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let mut reserved = Vec::new();
        let result = run_to_eos(&pipeline, Duration::from_secs(400), || {
            reserved.extend(reserved_ns(&pipeline, "rec_hour"));
        });
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        assert!(
            reserved.iter().all(|v| *v >= MIN_RESERVED_NS) && !reserved.is_empty(),
            "reservation while PLAYING: {:?}, want at least {} ns",
            reserved,
            MIN_RESERVED_NS
        );
        result.expect("an hour of audio after the video ended ran to EOS without an error");
        let files = recordings(media_root, "rec_hour");
        assert!(!files.is_empty(), "no recording written");
        for f in &files {
            assert_readable_mp4(f);
        }
    }

    /// No split length: the recorder leaves the muxer's reservation as built, 12
    /// hours. Read before PLAYING, where `splitmuxsink` has not touched it.
    #[test]
    fn without_a_split_length_the_reservation_is_unchanged() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let pipeline = gst::Pipeline::new();
        let _rec = split_recorder(&pipeline, "rec_nosplit", tmp.path(), None);
        assert_eq!(
            reserved_ns(&pipeline, "rec_nosplit"),
            Some(12 * 3600 * 1_000_000_000)
        );
    }

    /// About 2 s of video and audio through a plain `mp4mux` with robust
    /// muxing settings like the recorder's, written by `filesink`. Returns the
    /// file size in bytes.
    fn two_second_file_size(reserved_max_duration_ns: u64) -> u64 {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cost.mp4");
        let pipeline = gst::Pipeline::new();
        let mux = gst::ElementFactory::make("mp4mux")
            .property(RESERVED, reserved_max_duration_ns)
            .property("reserved-moov-update-period", 1_000_000_000u64)
            .build()
            .expect("mp4mux");
        let sink = gst::ElementFactory::make("filesink")
            .property("location", path.to_str().expect("utf-8 path"))
            .build()
            .expect("filesink");
        pipeline.add_many([&mux, &sink]).unwrap();
        mux.link(&sink).unwrap();

        // 60 frames at 30 fps and 87 AAC buffers of 1024 samples at 44.1 kHz.
        let video = video_source(&pipeline, 60, false);
        video.link(&mux).unwrap();
        let audio = audio_source(&pipeline, 87, false);
        audio.link(&mux).unwrap();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let result = run_to_eos(&pipeline, Duration::from_secs(60), || {});
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        result.expect("2 s recording ran to EOS without an error");
        std::fs::metadata(&path).expect("stat recording").len()
    }

    /// Criterion 6 of #932: what the larger reservation costs on one 2 s file.
    /// The same media is muxed with a 2 s reservation (what `splitmuxsink` sets
    /// by itself) and with 3602 s (`max-size-time` plus the hour). The sizes go
    /// to stderr as a `RESERVATION_SIZE_COST:` line, written straight to the
    /// handle so that libtest's capture does not swallow it and the CI log has
    /// the numbers even when the test passes. The assertions are loose on
    /// purpose: the figure is for reading, not a limit.
    #[test]
    fn reservation_size_cost_on_a_two_second_file() {
        use std::io::Write;

        gst::init().expect("gst init");
        if !plugins_available() {
            return;
        }
        let small = two_second_file_size(SPLIT_SECS * 1_000_000_000);
        let large = two_second_file_size(MIN_RESERVED_NS);

        let _ = writeln!(
            std::io::stderr().lock(),
            "RESERVATION_SIZE_COST: reserved 2 s = {} bytes, reserved 3602 s = {} bytes, difference = {} bytes",
            small,
            large,
            large as i64 - small as i64
        );
        assert!(small > 0 && large > 0, "empty file: {} / {}", small, large);
        assert!(
            large >= small,
            "the larger reservation gave a smaller file: {} < {}",
            large,
            small
        );
    }

    /// `link_without_eos` of `stalled_track`, for the video input only.
    fn link_video_without_eos(
        pipeline: &gst::Pipeline,
        source: &gst::Element,
        target: &gst::Element,
    ) {
        let gate = gst::ElementFactory::make("identity")
            .build()
            .expect("identity");
        gate.static_pad("src").expect("src pad").add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM,
            |_pad, info| match info.data.as_ref() {
                Some(gst::PadProbeData::Event(e)) if e.type_() == gst::EventType::Eos => {
                    gst::PadProbeReturn::Drop
                }
                _ => gst::PadProbeReturn::Ok,
            },
        );
        pipeline.add(&gate).unwrap();
        source.link(&gate).unwrap();
        gate.link(target).expect("link source into recorder");
    }
}
