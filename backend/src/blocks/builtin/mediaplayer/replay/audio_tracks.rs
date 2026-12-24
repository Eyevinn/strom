//! The replay player's track pads (`audio_out_tracks`): besides `audio_out`,
//! which stays the sum of the selected tracks, pad `audio_out_<k>` carries the
//! source's track `k` alone.
//!
//! A track never moves to another pad. A track that is not selected, or that
//! the source does not have, is silence on its pad; tracks from the number of
//! pads up have no pad. Each pad follows the rules of the sum (heard at 1x
//! forward only, the same fades), through an [`AudioOut`] of its own without
//! the limiter: nothing is summed on it.
//!
//! Like the sum, this runs on the player's tick thread.

use super::audio::{AudioClip, AudioOut, AudioStore, Chunk, Want};
use super::player::{audio_buffer, audio_caps};
use crate::blocks::builtin::inputs::explicit_track_count;
use crate::blocks::{live_bridge_appsrc, BlockBuildError, APPSRC_MAX_BYTES_AUDIO};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use strom_types::element::ElementPadRef;
use strom_types::mediaplayer::{
    AUDIO_OUT_TRACKS_PROPERTY, AUDIO_PROPERTY, PACING_OFFLINE, PACING_PROPERTY,
};
use strom_types::PropertyValue;
use tracing::{debug, info};

/// The number of track pads `audio_out_tracks` asks for, 0..=8, default 0.
pub fn pads_wanted(properties: &HashMap<String, PropertyValue>) -> usize {
    explicit_track_count(properties, AUDIO_OUT_TRACKS_PROPERTY).unwrap_or(0)
}

/// The name of track `k`'s pad, and of the element behind it.
pub fn pad_name(k: usize) -> String {
    format!("audio_out_{}", k)
}

/// [`pads_wanted`], or why the player cannot have them.
pub fn checked_pads(
    properties: &HashMap<String, PropertyValue>,
    offline: bool,
) -> Result<usize, String> {
    let pads = pads_wanted(properties);
    if pads > 0 && !super::audio_wanted(properties) {
        return Err(format!(
            "{}={} needs {}=true: the track pads come with audio_out",
            AUDIO_OUT_TRACKS_PROPERTY, pads, AUDIO_PROPERTY
        ));
    }
    if pads > 0 && offline {
        return Err(format!(
            "{}={} is not supported with {}={}: an export has one audio_out, leave {} at 0",
            AUDIO_OUT_TRACKS_PROPERTY,
            pads,
            PACING_PROPERTY,
            PACING_OFFLINE,
            AUDIO_OUT_TRACKS_PROPERTY
        ));
    }
    Ok(pads)
}

/// The elements of the track pads, to add to the block's.
pub struct TrackPadElements {
    /// Pad `k`'s appsrc, in pad order.
    pub appsrcs: Vec<gst_app::AppSrc>,
    pub elements: Vec<(String, gst::Element)>,
    pub links: Vec<(ElementPadRef, ElementPadRef)>,
}

/// Per pad `appsrc ! queue ! tee`, as `audio_out` has in real time.
pub fn build_pads(instance_id: &str, pads: usize) -> Result<TrackPadElements, BlockBuildError> {
    let mut built = TrackPadElements {
        appsrcs: Vec::new(),
        elements: Vec::new(),
        links: Vec::new(),
    };
    for k in 0..pads {
        let appsrc_id = format!("{}:appsrc_audio_{}", instance_id, k);
        let queue_id = format!("{}:queue_audio_{}", instance_id, k);
        let out_id = format!("{}:{}", instance_id, pad_name(k));
        let appsrc = live_bridge_appsrc(APPSRC_MAX_BYTES_AUDIO)
            .name(&appsrc_id)
            .leaky_type(gst_app::AppLeakyType::Upstream)
            .build();
        let queue = gst::ElementFactory::make("queue")
            .name(&queue_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", queue_id, e)))?;
        let out = gst::ElementFactory::make("tee")
            .name(&out_id)
            .property("allow-not-linked", true)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", out_id, e)))?;
        built.links.push((
            ElementPadRef::pad(&appsrc_id, "src"),
            ElementPadRef::pad(&queue_id, "sink"),
        ));
        built.links.push((
            ElementPadRef::pad(&queue_id, "src"),
            ElementPadRef::pad(&out_id, "sink"),
        ));
        built.appsrcs.push(appsrc.clone());
        built.elements.push((appsrc_id, appsrc.upcast()));
        built.elements.push((queue_id, queue));
        built.elements.push((out_id, out));
    }
    Ok(built)
}

/// Which audio goes to which pad: track `k` to pad `k`.
pub struct TrackRouter {
    pads: Vec<AudioOut>,
}

impl TrackRouter {
    pub fn new(pads: usize) -> Self {
        Self {
            pads: (0..pads).map(|_| AudioOut::unlimited()).collect(),
        }
    }

    /// One tick's audio of every pad, in pad order; `want` is what the sum is
    /// asked for. See [`AudioOut::chunk`].
    pub fn chunks(
        &mut self,
        store: &AudioStore,
        rt_ns: i64,
        period_ns: i64,
        want: Want,
    ) -> Vec<Option<Chunk>> {
        self.chunks_shaped(store, rt_ns, period_ns, want, |_, _, _| false)
    }

    /// [`Self::chunks`] with `shape` run on each pad's samples: the pad's
    /// number, the first sample's number and the samples (see
    /// [`AudioOut::chunk_shaped`]).
    pub fn chunks_shaped(
        &mut self,
        store: &AudioStore,
        rt_ns: i64,
        period_ns: i64,
        want: Want,
        mut shape: impl FnMut(usize, i64, &mut [f32]) -> bool,
    ) -> Vec<Option<Chunk>> {
        self.pads
            .iter_mut()
            .enumerate()
            .map(|(k, out)| {
                let want = Want {
                    tracks: want.tracks.just(k),
                    ..want
                };
                out.chunk_shaped(store, rt_ns, period_ns, want, |first, buf| {
                    shape(k, first, buf)
                })
            })
            .collect()
    }
}

/// The track pads of a running player.
pub struct TrackOutputs {
    appsrcs: Vec<gst::glib::WeakRef<gst_app::AppSrc>>,
    pub router: TrackRouter,
}

impl TrackOutputs {
    /// Sets the caps of every pad, which then never change.
    pub fn new(appsrcs: &[gst::glib::WeakRef<gst_app::AppSrc>]) -> Self {
        for appsrc in appsrcs.iter().filter_map(|w| w.upgrade()) {
            appsrc.set_caps(Some(&audio_caps()));
        }
        Self {
            appsrcs: appsrcs.to_vec(),
            router: TrackRouter::new(appsrcs.len()),
        }
    }

    /// Push one tick's chunks, pad by pad. A refusal never stops the player.
    pub fn push(&self, block_id: &str, chunks: Vec<Option<Chunk>>) {
        for (k, (appsrc, chunk)) in self.appsrcs.iter().zip(chunks).enumerate() {
            let (Some(appsrc), Some(chunk)) = (appsrc.upgrade(), chunk) else {
                continue;
            };
            if let Err(e) = appsrc.push_buffer(audio_buffer(&chunk)) {
                debug!("Replay {}: {} push: {:?}", block_id, pad_name(k), e);
            }
        }
    }
}

/// Log, once per source (`logged`), that a segment has tracks no pad carries.
pub fn note_extra_tracks(block_id: &str, logged: &AtomicBool, pads: usize, clips: &[AudioClip]) {
    let found = clips.iter().map(|c| c.track + 1).max().unwrap_or(0);
    if pads > 0 && found > pads && !logged.swap(true, Ordering::Relaxed) {
        info!(
            "Replay {}: the source has {} audio tracks and {} {}; the tracks from {} on have no \
             pad of their own (they are in audio_out when selected)",
            block_id, found, AUDIO_OUT_TRACKS_PROPERTY, pads, pads
        );
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::audio::{ns_of, TrackMask, CHANNELS};
    use super::super::decode::tests::av_tracks_on;
    use super::super::timeline;
    use super::*;
    use crate::gst::SessionThreadConfig;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use strom_types::mediaplayer::{GROUP_PROPERTY, SOURCE_PROPERTY};
    use uuid::Uuid;

    const PERIOD_NS: i64 = 20_000_000;
    /// A sample well past the 5 ms fade at either end of a chunk.
    const MID: usize = 600;

    /// A store of one second per track, track `k` constant at `values[k]`.
    fn store(values: &[f32]) -> AudioStore {
        let mut s = AudioStore::default();
        for (track, v) in values.iter().enumerate() {
            s.insert(AudioClip {
                track,
                seg: 1,
                start: 0,
                data: Arc::new(vec![*v; 48_000 * CHANNELS]),
            });
        }
        s
    }

    fn want(src_sample: i64, tracks: Option<&[u32]>) -> Want {
        Want {
            source_ns: Some(ns_of(src_sample)),
            active: true,
            tracks: TrackMask::of(tracks),
        }
    }

    fn tick(router: &mut TrackRouter, s: &AudioStore, k: i64, want: Want) -> Vec<Chunk> {
        router
            .chunks(s, k * PERIOD_NS, PERIOD_NS, want)
            .into_iter()
            .map(|c| c.expect("a chunk per pad per tick"))
            .collect()
    }

    fn at(chunks: &[Chunk], sample: usize) -> Vec<f32> {
        chunks
            .iter()
            .map(|c| c.samples[sample * CHANNELS])
            .collect()
    }

    const FOUR: [f32; 4] = [0.03125, 0.0625, 0.09375, 0.125];

    #[test]
    fn track_k_is_on_pad_k_and_the_sum_is_their_sum() {
        let s = store(&FOUR);
        let chunks = tick(&mut TrackRouter::new(4), &s, 0, want(5_000, None));
        assert_eq!(at(&chunks, MID), FOUR);
        let sum = AudioOut::new()
            .chunk(&s, 0, PERIOD_NS, want(5_000, None))
            .unwrap();
        for i in 0..sum.samples.len() {
            let parts: f32 = chunks.iter().map(|c| c.samples[i]).sum();
            assert!((sum.samples[i] - parts).abs() < 1e-6, "sample {}", i);
        }
    }

    #[test]
    fn a_missing_track_is_silence_and_an_extra_one_has_no_pad() {
        let three = store(&FOUR[..3]);
        let chunks = tick(&mut TrackRouter::new(4), &three, 0, want(5_000, None));
        assert_eq!(at(&chunks, MID), [FOUR[0], FOUR[1], FOUR[2], 0.0]);
        assert_eq!(chunks[3].samples, vec![0.0; 960 * CHANNELS]);
        assert!(!chunks[3].audible);

        let six = store(&[0.03125, 0.0625, 0.09375, 0.125, 0.15625, 0.1875]);
        let chunks = tick(&mut TrackRouter::new(4), &six, 0, want(5_000, None));
        assert_eq!(at(&chunks, MID), FOUR);
    }

    #[test]
    fn a_muted_track_is_silence_on_its_pad_and_nothing_moves() {
        let s = store(&FOUR);
        let mut router = TrackRouter::new(4);
        let muted: &[u32] = &[0, 2, 3];
        let chunks = tick(&mut router, &s, 0, want(5_000, Some(muted)));
        assert_eq!(at(&chunks, MID), [FOUR[0], 0.0, FOUR[2], FOUR[3]]);
        assert_eq!(chunks[1].samples, vec![0.0; 960 * CHANNELS]);
    }

    #[test]
    fn a_track_that_leaves_or_joins_fades_on_its_own_pad() {
        let s = store(&FOUR);
        let mut router = TrackRouter::new(4);
        tick(&mut router, &s, 0, want(5_000, None));
        let off = tick(&mut router, &s, 1, want(5_960, Some(&[0, 2, 3])));
        assert!(off[1].samples[0] > FOUR[1] * 0.9, "fades out, not cut");
        assert_eq!(off[1].samples[MID * CHANNELS], 0.0);
        assert_eq!(at(&off, 0)[0], FOUR[0], "the others go on");
        let on = tick(&mut router, &s, 2, want(6_920, None));
        assert!(on[1].samples[0] < FOUR[1] * 0.1, "fades in");
        assert_eq!(on[1].samples[MID * CHANNELS], FOUR[1]);
    }

    #[test]
    fn a_jump_crossfades_on_the_pad() {
        let mut s = AudioStore::default();
        for (seg, start, frames, v) in [(1, 0, 24_000, 0.25f32), (2, 24_000, 72_000, 0.5)] {
            s.insert(AudioClip {
                track: 0,
                seg,
                start,
                data: Arc::new(vec![v; frames * CHANNELS]),
            });
        }
        let mut router = TrackRouter::new(1);
        tick(&mut router, &s, 0, want(5_000, None));
        let jumped = tick(&mut router, &s, 1, want(50_000, None));
        assert!((jumped[0].samples[0] - 0.25).abs() < 0.01, "no click");
        assert_eq!(jumped[0].samples[MID * CHANNELS], 0.5);
    }

    #[test]
    fn a_source_with_fewer_tracks_leaves_the_others_on_their_pads() {
        let four = store(&FOUR);
        let two = store(&[0.25, 0.5]);
        let mut router = TrackRouter::new(4);
        let before = tick(&mut router, &four, 0, want(5_000, None));
        let after = tick(&mut router, &two, 1, want(5_960, None));
        assert_eq!(at(&after, MID), [0.25, 0.5, 0.0, 0.0]);
        for (b, a) in before.iter().zip(&after) {
            assert_eq!(b.samples.len(), a.samples.len());
        }
    }

    #[test]
    fn the_pads_are_silent_unless_heard_and_skip_the_limiter() {
        let s = store(&[1.5]);
        let mut router = TrackRouter::new(2);
        let silent = Want {
            active: false,
            ..want(5_000, None)
        };
        let chunks = tick(&mut router, &s, 0, silent);
        for c in &chunks {
            assert_eq!(c.samples, vec![0.0; 960 * CHANNELS]);
        }
        let chunks = tick(&mut router, &s, 1, want(5_960, None));
        assert_eq!(chunks[0].samples[MID * CHANNELS], 1.5);
    }

    #[test]
    fn tracks_without_a_pad_are_noted_once() {
        let clip = |track| AudioClip {
            track,
            seg: 1,
            start: 0,
            data: Arc::new(vec![0.0; CHANNELS]),
        };
        let logged = AtomicBool::new(false);
        note_extra_tracks("p", &logged, 4, &[clip(0), clip(3)]);
        note_extra_tracks("p", &logged, 0, &[clip(7)]);
        assert!(!logged.load(Ordering::Relaxed));
        note_extra_tracks("p", &logged, 4, &[clip(4)]);
        assert!(logged.load(Ordering::Relaxed));
    }

    fn st(s: &str) -> PropertyValue {
        PropertyValue::String(s.to_string())
    }

    fn props(kv: &[(&str, PropertyValue)]) -> HashMap<String, PropertyValue> {
        kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    #[test]
    fn track_pads_need_audio_and_real_time() {
        let flow_id = Uuid::new_v4().to_string();
        let refused = |extra: &[(&str, PropertyValue)]| -> String {
            let mut list = vec![
                ("_flow_id", st(&flow_id)),
                (SOURCE_PROPERTY, st("segments")),
                (AUDIO_OUT_TRACKS_PROPERTY, PropertyValue::UInt(3)),
            ];
            list.extend(extra.iter().cloned());
            gst::init().unwrap();
            super::super::build("p", &props(&list), SessionThreadConfig::new())
                .err()
                .expect("refused")
                .to_string()
        };
        let e = refused(&[]);
        assert!(e.contains("audio_out_tracks=3 needs audio=true"), "{}", e);
        let e = refused(&[
            (AUDIO_PROPERTY, PropertyValue::Bool(true)),
            (PACING_PROPERTY, st("offline")),
            ("clip_in", st("1:0")),
            ("clip_out", st("2:0")),
        ]);
        assert!(e.contains("not supported with pacing=offline"), "{}", e);
    }

    pub(crate) const BASE: i64 = 1_800_000_000_000_000_000;
    const SEGMENTS: i64 = 60;

    /// `root/dir`: [`SEGMENTS`] seconds, each the same TS object with one AAC
    /// track per `(channels, Hz)`. `None` without the elements.
    pub(crate) fn write_source(
        root: &std::path::Path,
        dir: &str,
        tracks: &[(i32, u32)],
    ) -> Option<()> {
        let spec: Vec<(i32, u32, f32)> = tracks.iter().map(|(c, hz)| (*c, *hz, 0.2)).collect();
        let object = av_tracks_on("mpegtsmux", &spec, true)?;
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut segments = Vec::new();
        for i in 0..SEGMENTS {
            let name = format!("seg_{}.ts", i);
            std::fs::write(dir.join(&name), &object).unwrap();
            segments.push(serde_json::json!({
                "object": name,
                "start_ns": BASE + i * 1_000_000_000,
                "end_ns": BASE + (i + 1) * 1_000_000_000,
            }));
        }
        let index = serde_json::json!({
            "container": "video/mp2t",
            "codec": "video/h264",
            "frame_rate": {"numerator": 25, "denominator": 1},
            "absolute_time": true,
            "segments": segments,
        });
        std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
        Some(())
    }

    /// What one output gave: each buffer's PTS and interleaved samples.
    pub(crate) type Heard = Vec<(u64, Vec<f32>)>;

    pub(crate) fn drain(sink: &gst_app::AppSink) -> Heard {
        let mut got = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::ZERO) {
            // The caps of an audio pad never change.
            let caps = s.caps().expect("caps");
            let st = caps.structure(0).expect("a structure");
            assert_eq!(st.get::<i32>("rate").ok(), Some(48_000));
            assert_eq!(st.get::<i32>("channels").ok(), Some(2));
            let b = s.buffer().unwrap();
            let map = b.map_readable().unwrap();
            let samples = map
                .as_slice()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            got.push((b.pts().unwrap().nseconds(), samples));
        }
        got
    }

    /// The amplitude of `hz` in one channel, the mean over blocks of 100 ms
    /// (a jump in the phase then only costs its own block).
    fn amplitude(heard: &Heard, channel: usize, hz: u32) -> f64 {
        let x: Vec<f32> = heard
            .iter()
            .flat_map(|(_, s)| s.iter().skip(channel).step_by(CHANNELS).copied())
            .collect();
        let (whole, _) = x.as_chunks::<4_800>();
        let blocks: Vec<f64> = whole
            .iter()
            .map(|block| {
                let (mut re, mut im) = (0.0f64, 0.0f64);
                for (n, v) in block.iter().enumerate() {
                    let w = std::f64::consts::TAU * hz as f64 * n as f64 / 48_000.0;
                    re += *v as f64 * w.cos();
                    im += *v as f64 * w.sin();
                }
                2.0 * re.hypot(im) / block.len() as f64
            })
            .collect();
        blocks.iter().sum::<f64>() / blocks.len().max(1) as f64
    }

    /// The pad carries the tone `hz` on both channels and none of `others`.
    fn carries(heard: &Heard, hz: u32, others: &[u32]) -> bool {
        (0..CHANNELS).all(|c| {
            (0.15..0.25).contains(&amplitude(heard, c, hz))
                && others
                    .iter()
                    .filter(|o| **o != hz)
                    .all(|o| amplitude(heard, c, *o) < 0.03)
        })
    }

    fn silent(heard: &Heard) -> bool {
        !heard.is_empty() && heard.iter().all(|(_, s)| s.iter().all(|v| *v == 0.0))
    }

    /// The fewest buffers on all five outputs that [`assert_sum`] compares.
    const MIN_COMMON: usize = 5;

    /// The buffers of `audio_out` (first) whose PTS every pad has too.
    fn common_pts(heard: &[Heard]) -> usize {
        heard[0]
            .iter()
            .filter(|(pts, _)| heard[1..].iter().all(|h| h.iter().any(|(p, _)| p == pts)))
            .count()
    }

    /// `audio_out` (first) is sample for sample the sum of the pads, over the
    /// buffers all of them have.
    fn assert_sum(heard: &[Heard]) {
        let pads: Vec<HashMap<u64, &Vec<f32>>> = heard[1..]
            .iter()
            .map(|h| h.iter().map(|(pts, s)| (*pts, s)).collect())
            .collect();
        for (pts, sum) in &heard[0] {
            let Some(parts) = pads.iter().map(|p| p.get(pts)).collect::<Option<Vec<_>>>() else {
                continue;
            };
            for (i, v) in sum.iter().enumerate() {
                let want: f32 = parts.iter().map(|p| p[i]).sum();
                assert!((v - want).abs() < 1e-5, "at {} sample {}", pts, i);
            }
        }
        let compared = common_pts(heard);
        assert!(
            compared >= MIN_COMMON,
            "only {} buffers to compare",
            compared
        );
    }

    /// Windows of the five audio outputs until one is as `ok` says and has
    /// enough buffers on all of them for [`assert_sum`] (#1696).
    fn wait_for(
        sinks: &[gst_app::AppSink],
        what: &str,
        ok: impl Fn(&[Heard]) -> bool,
    ) -> Vec<Heard> {
        let started = Instant::now();
        loop {
            for s in sinks {
                drain(s);
            }
            std::thread::sleep(Duration::from_millis(600));
            let heard: Vec<Heard> = sinks.iter().map(drain).collect();
            let common = common_pts(&heard);
            if common >= MIN_COMMON && ok(&heard) {
                return heard;
            }
            let sizes: Vec<usize> = heard.iter().map(Vec::len).collect();
            assert!(
                started.elapsed() < Duration::from_secs(25),
                "{}: not heard, buffers per output {:?}, {} on all of them (at least {} needed)",
                what,
                sizes,
                common,
                MIN_COMMON
            );
        }
    }

    /// The real player on a source with four AAC tracks (one of them mono):
    /// each on its own pad, `audio_out` their sum; a track taken out of the
    /// selection is silence in its place; after a switch to a source with two
    /// tracks, pads 2 and 3 are silent and the caps are as before.
    #[test]
    fn a_player_puts_each_track_of_a_source_on_its_pad() {
        gst::init().unwrap();
        const HZ: [u32; 4] = [500, 900, 1300, 1700];
        const OTHER: [u32; 2] = [2100, 2500];
        let root = tempfile::tempdir().unwrap();
        let four = [(2, HZ[0]), (1, HZ[1]), (2, HZ[2]), (2, HZ[3])];
        let two = [(2, OTHER[0]), (2, OTHER[1])];
        if !super::super::decode::audio_available()
            || write_source(root.path(), "four", &four).is_none()
            || write_source(root.path(), "two", &two).is_none()
        {
            super::super::skip_for_missing_elements("the AAC, x264 and TS elements");
            return;
        }
        let flow_id = Uuid::new_v4();
        let built = super::super::build(
            "tracks",
            &props(&[
                ("_media_path", st(root.path().to_str().unwrap())),
                ("_flow_id", st(&flow_id.to_string())),
                (SOURCE_PROPERTY, st("four")),
                (GROUP_PROPERTY, st("g")),
                (AUDIO_PROPERTY, PropertyValue::Bool(true)),
                (AUDIO_OUT_TRACKS_PROPERTY, PropertyValue::UInt(4)),
            ]),
            SessionThreadConfig::new(),
        )
        .unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &built.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        for (a, b) in &built.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        let vsink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(2)
            .drop(true)
            .build();
        pipeline.add(&vsink).unwrap();
        elements["tracks:video_out"].link(&vsink).unwrap();
        // `audio_out`, then the track pads.
        let sinks: Vec<gst_app::AppSink> = std::iter::once("audio_out".to_string())
            .chain((0..4).map(pad_name))
            .map(|pad| {
                let sink = gst_app::AppSink::builder().sync(false).build();
                pipeline.add(&sink).unwrap();
                elements[&format!("tracks:{}", pad)].link(&sink).unwrap();
                sink
            })
            .collect();
        let bus = pipeline.bus().unwrap();
        let handler = (built.bus_message_handler.unwrap())(
            &bus,
            flow_id,
            crate::events::EventBroadcaster::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let tl = timeline::get(flow_id, "g").unwrap();
        let cmd = |v: serde_json::Value| {
            tl.apply(timeline::parse_command(v).unwrap()).unwrap();
        };
        let t0 = Instant::now();
        while vsink
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .is_none()
        {
            assert!(t0.elapsed().as_secs() < 20, "no picture");
        }
        let start = (BASE + 500_000_000).to_string();
        cmd(serde_json::json!({"cmd": "seek", "to": {"t": start}, "speed": 1.0}));

        let all = wait_for(&sinks, "four tracks", |h| {
            (0..4).all(|k| carries(&h[1 + k], HZ[k], &HZ))
        });
        assert_sum(&all);

        cmd(serde_json::json!({"cmd": "audio", "on": true, "audio_tracks": [0, 2, 3]}));
        let muted = wait_for(&sinks, "track 1 taken out", |h| {
            silent(&h[2])
                && [0usize, 2, 3]
                    .iter()
                    .all(|k| carries(&h[1 + k], HZ[*k], &HZ))
        });
        assert_sum(&muted);

        // A cued clip's own tracks, then the queued clip's: the player hears
        // them, not the group's choice ([0, 2, 3]).
        let at = |s: i64| serde_json::json!({"t": (BASE + s * 1_000_000_000).to_string()});
        cmd(serde_json::json!({
            "cmd": "cue", "in": at(1), "out": at(9), "audio_tracks": [1]
        }));
        cmd(serde_json::json!({"cmd": "play"}));
        cmd(serde_json::json!({
            "cmd": "cue_next", "in": at(20), "out": at(55), "audio_tracks": [2, 3]
        }));
        let first = wait_for(&sinks, "the cued clip's track", |h| {
            silent(&h[1]) && silent(&h[3]) && silent(&h[4]) && carries(&h[2], HZ[1], &HZ)
        });
        assert_sum(&first);
        let queued = wait_for(&sinks, "the queued clip's tracks", |h| {
            silent(&h[1])
                && silent(&h[2])
                && [2usize, 3].iter().all(|k| carries(&h[1 + k], HZ[*k], &HZ))
        });
        assert_sum(&queued);
        // Out of the clip: its cue and its tracks are dropped.
        cmd(serde_json::json!({"cmd": "seek", "to": {"t": start}, "speed": 1.0}));

        cmd(serde_json::json!({"cmd": "audio", "on": true}));
        cmd(serde_json::json!({"cmd": "source", "source": "two"}));
        let switched = wait_for(&sinks, "two tracks", |h| {
            let unused_pads_silent = silent(&h[3]) && silent(&h[4]);
            unused_pads_silent && (0..2).all(|k| carries(&h[1 + k], OTHER[k], &OTHER))
        });
        assert_sum(&switched);

        pipeline.set_state(gst::State::Null).unwrap();
        bus.disconnect(handler);
    }
}
