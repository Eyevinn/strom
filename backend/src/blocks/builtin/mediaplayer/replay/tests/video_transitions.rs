//! Video transitions through the offline export (#1767).
//!
//! Sources of one colour each, so the share of each clip in a picture can be
//! read from its levels, and moving ones where which frame shows matters.
//! B-frame H.264, as `write_segments_with` makes it.

use super::*;
use strom_types::replay::ReplayEventKind;

const A: &str = r#""in": "1800000001:0", "out": "1800000002:0""#;
const B: &str = r#""in": "1800000002:0", "out": "1800000003:0", "source": "b""#;
/// Video black and white.
const BLACK: f64 = 16.0;
const WHITE: f64 = 235.0;

/// Sources "a" (red), "b" (blue) and "c" (green).
fn sources() -> tempfile::TempDir {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    for (dir, pattern) in [("a", "red"), ("b", "blue"), ("c", "green")] {
        write_segments_with(root.path(), dir, pattern, true, 2);
    }
    root
}

/// One output picture: its PTS, source TAI, the luma of a pixel near the left
/// edge, in the middle and near the right edge, and the chroma at the left
/// one.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Picture {
    pts: u64,
    tai: u64,
    left: f64,
    mid: f64,
    right: f64,
    u: f64,
    v: f64,
}

/// One output buffer: its PTS, source TAI and bytes.
pub(super) struct Frame {
    pts: u64,
    pub(super) tai: u64,
    pub(super) data: Vec<u8>,
}

/// What an export put out: the pictures, and the `item_started` and `ended`
/// events of the player's group.
pub(super) struct Run {
    pub(super) frames: Vec<Frame>,
    events: Vec<ReplayEventKind>,
}

/// The pictures of an export of 320x240 sources.
fn run(root: &std::path::Path, clips: &str, rate: Option<&str>) -> Vec<Picture> {
    pictures(&play(root, clips, rate, false))
}

fn pictures(run: &Run) -> Vec<Picture> {
    run.frames
        .iter()
        .map(|f| {
            // 320x240 NV12: the middle row of the Y plane, and of the chroma
            // plane behind it.
            assert_eq!(f.data.len(), 320 * 240 * 3 / 2);
            let luma = |x: usize| f.data[120 * 320 + x] as f64;
            let chroma = 320 * 240 + 60 * 320 + 20;
            Picture {
                pts: f.pts,
                tai: f.tai,
                left: luma(20),
                mid: luma(160),
                right: luma(300),
                u: f.data[chroma] as f64,
                v: f.data[chroma + 1] as f64,
            }
        })
        .collect()
}

/// Export `clips` from the player's source "a" to end of stream.
pub(super) fn play(
    root: &std::path::Path,
    clips: &str,
    rate: Option<&str>,
    layout_changes: bool,
) -> Run {
    let flow_id = Uuid::new_v4().to_string();
    let mut list = vec![
        ("_flow_id", st(&flow_id)),
        ("_media_path", st(root.to_str().unwrap())),
        (SOURCE_PROPERTY, st("a")),
        (PACING_PROPERTY, st("offline")),
        (CLIPS_PROPERTY, st(clips)),
        (LAYOUT_CHANGES_PROPERTY, PropertyValue::Bool(layout_changes)),
    ];
    if let Some(rate) = rate {
        list.push((OUTPUT_FRAMERATE_PROPERTY, st(rate)));
    }
    let built = build("video", &props(&list), SessionThreadConfig::new()).unwrap();
    let pipeline = gst::Pipeline::new();
    crate::gst::thread_priority::reset_streaming_threads(&pipeline);
    let elements = install_block(&pipeline, &built);
    let sink = gst_app::AppSink::builder().sync(false).build();
    pipeline.add(&sink).unwrap();
    elements["video:video_out"].link(&sink).unwrap();
    let bus = pipeline.bus().unwrap();
    let handler = (built.bus_message_handler.unwrap())(
        &bus,
        Uuid::nil(),
        crate::events::EventBroadcaster::default(),
    );
    // An offline player has a group of its own.
    let flow_uuid = Uuid::parse_str(&flow_id).unwrap();
    let timeline = timeline::get(flow_uuid, "@video").expect("the player's group");
    let mut receiver = timeline.subscribe();
    pipeline.set_state(gst::State::Playing).unwrap();
    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    let mut frames = Vec::new();
    while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
        let b = s.buffer().unwrap();
        let tai = b
            .iter_meta::<gst::ReferenceTimestampMeta>()
            .find(|m| m.reference().can_intersect(&tai_caps))
            .map(|m| m.timestamp().nseconds())
            .unwrap();
        frames.push(Frame {
            pts: b.pts().unwrap().nseconds(),
            tai,
            data: b.map_readable().unwrap().to_vec(),
        });
    }
    assert!(
        sink.is_eos(),
        "the export ended without end of stream: {:?}",
        bus.pop_filtered(&[gst::MessageType::Error])
    );
    pipeline.set_state(gst::State::Null).unwrap();
    bus.disconnect(handler);
    let mut events = Vec::new();
    loop {
        match receiver.try_recv() {
            Ok(e) => {
                if matches!(
                    e.kind,
                    ReplayEventKind::ItemStarted { .. } | ReplayEventKind::Ended { .. }
                ) {
                    events.push(e.kind);
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(e) => panic!("events: {e:?}"),
        }
    }
    Run { frames, events }
}

/// Two 1 s clips, "a" then "b", with `extra` on the second.
fn pair(root: &std::path::Path, extra: &str) -> Vec<Picture> {
    run(root, &format!("[{{{A}}}, {{{B}, {extra}}}]"), None)
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn assert_luma(got: f64, want: f64, what: &str) {
    assert!((got - want).abs() <= 3.0, "{what}: luma {got}, want {want}");
}

fn assert_timing(got: &[Picture], plain: &[Picture]) {
    let timing = |p: &[Picture]| p.iter().map(|p| (p.pts, p.tai)).collect::<Vec<_>>();
    assert_eq!(timing(got), timing(plain), "the timing changed");
}

/// The luma of the two sources, from an export without transitions.
fn levels(plain: &[Picture]) -> (f64, f64) {
    let (a, b) = (plain[10].left, plain[40].left);
    assert!((a - b).abs() > 20.0, "the sources look alike: {a} and {b}");
    (a, b)
}

/// Each type over 400 ms (10 frames), centred on frame 25: every frame of the
/// export, so before, start, middle, end and after. Fails without the blend.
#[test]
fn each_type_of_video_transition_has_its_pictures() {
    let root = sources();
    let root = root.path();
    let plain = pair(root, r#""speed": 1.0"#);
    assert_eq!(plain.len(), 50);
    let (a, b) = levels(&plain);
    for kind in ["mix", "fade_in", "fade_out", "v_fade"] {
        let out = pair(
            root,
            &format!(r#""video_transition": {{"type": "{kind}", "duration_ms": 400}}"#),
        );
        assert_timing(&out, &plain);
        for (k, p) in out.iter().enumerate() {
            let i = k as f64 - 20.0;
            let want = if k < 20 {
                a
            } else if k >= 30 {
                b
            } else {
                match kind {
                    // The same step in every frame.
                    "mix" => lerp(a, b, (i + 1.0) / 11.0),
                    "fade_in" => lerp(b, BLACK, 1.0 - i / 10.0),
                    "fade_out" => lerp(a, BLACK, (i + 1.0) / 10.0),
                    _ if k < 25 => lerp(a, BLACK, (i + 1.0) / 5.0),
                    _ => lerp(b, BLACK, 1.0 - (i - 5.0) / 5.0),
                }
            };
            assert_luma(p.left, want, &format!("{kind}, frame {k}"));
        }
    }
    let cut = pair(
        root,
        r#""video_transition": {"type": "cut", "duration_ms": 400, "alignment": "start"}"#,
    );
    assert_eq!(cut, plain, "a cut with a duration is not a cut");
}

#[test]
fn both_wipe_directions_move_their_edge() {
    let root = sources();
    let root = root.path();
    let plain = pair(root, r#""speed": 1.0"#);
    let (a, b) = levels(&plain);
    for (direction, from_left) in [("left_to_right", true), ("right_to_left", false)] {
        let out = pair(
            root,
            &format!(
                r#""video_transition": {{"type": "wipe", "duration_ms": 400,
                    "direction": "{direction}"}}"#
            ),
        );
        assert_timing(&out, &plain);
        // The pixel on the side the edge starts from, then the far one.
        let sides = |p: Picture| {
            if from_left {
                (p.left, p.right)
            } else {
                (p.right, p.left)
            }
        };
        // Columns 20 and 300 of 320: the edge is at column 30 on frame 20
        // and at 290 on frame 29, so it has passed the first one only.
        for k in [20, 21, 24, 25, 28, 29] {
            let (passed, waiting) = sides(out[k]);
            assert_luma(passed, b, direction);
            assert_luma(waiting, a, direction);
        }
        // Column 160: the edge is at 146 on frame 24 and at 174 on 25.
        assert_luma(out[24].mid, a, direction);
        assert_luma(out[25].mid, b, direction);
        assert_luma(out[19].left, a, direction);
        assert_luma(out[19].right, a, direction);
        assert_luma(out[30].left, b, direction);
        assert_luma(out[30].right, b, direction);
    }
}

#[test]
fn the_alignments_and_the_colour_are_followed() {
    let root = sources();
    let root = root.path();
    let plain = pair(root, r#""speed": 1.0"#);
    let (a, b) = levels(&plain);
    for (alignment, first) in [("start", 25), ("end", 15)] {
        let out = pair(
            root,
            &format!(
                r#""video_transition": {{"type": "mix", "duration_ms": 400,
                    "alignment": "{alignment}"}}"#
            ),
        );
        assert_timing(&out, &plain);
        assert_luma(out[first - 1].left, a, alignment);
        assert_luma(out[first].left, lerp(a, b, 1.0 / 11.0), alignment);
        assert_luma(out[first + 9].left, lerp(a, b, 10.0 / 11.0), alignment);
        assert_luma(out[first + 10].left, b, alignment);
    }
    let white = pair(
        root,
        r##""video_transition": {"type": "fade_out", "duration_ms": 400, "color": "#ffffff"}"##,
    );
    assert_luma(white[29].left, WHITE, "white");
}

/// 400 ms is 10 frames at 25 fps and 20 at 50 fps, also into a 0.5x clip.
#[test]
fn a_mix_lasts_its_duration_in_output_frames() {
    let root = sources();
    let root = root.path();
    let slow = r#""speed": 0.5"#;
    let mix = r#""video_transition": {"type": "mix", "duration_ms": 400}"#;
    for (rate, boundary, half) in [(None, 25usize, 5usize), (Some("50/1"), 50, 10)] {
        // Red into green: far enough apart for the smallest step to show.
        let clips = |extra: &str| {
            format!(
                r#"[{{{A}}}, {{"in": "1800000002:0", "out": "1800000003:0",
                    "source": "c", {extra}}}]"#
            )
        };
        let plain = run(root, &clips(slow), rate);
        let out = run(root, &clips(&format!("{slow}, {mix}")), rate);
        assert_timing(&out, &plain);
        let changed: Vec<usize> = (0..out.len())
            .filter(|&k| (out[k].left - plain[k].left).abs() > 1.5)
            .collect();
        assert_eq!(
            changed,
            (boundary - half..boundary + half).collect::<Vec<_>>(),
            "at {rate:?}"
        );
    }
}

/// The recording of "a" ends 80 ms (2 frames) past this Out: the mix ends
/// there. With no media on either side it is a cut.
#[test]
fn a_mix_is_shortened_to_the_media_and_is_a_cut_without_any() {
    let root = sources();
    let root = root.path();
    let mix = r#""video_transition": {"type": "mix", "duration_ms": 400}"#;
    let clips = |out: &str, next_in: &str, extra: &str| {
        format!(
            r#"[{{"in": "1800000003:0", "out": "{out}"}},
                {{"in": "{next_in}", "out": "1800000002:0", "source": "b"{extra}}}]"#
        )
    };
    let with = format!(", {mix}");
    let end = "1800000003:920000000";
    let plain = run(root, &clips(end, "1800000001:0", ""), None);
    let short = run(root, &clips(end, "1800000001:0", &with), None);
    assert_timing(&short, &plain);
    let (a, b) = (plain[5].left, plain[35].left);
    // The boundary is frame 23; [18, 25) instead of [18, 28).
    assert_eq!(short[17], plain[17]);
    let (first, last) = (lerp(a, b, 1.0 / 8.0), lerp(a, b, 7.0 / 8.0));
    assert_luma(short[18].left, first, "shortened, first");
    assert_luma(short[24].left, last, "shortened, last");
    assert_eq!(short[25], plain[25]);

    let none = clips("1800000004:0", "1800000000:0", "");
    let none_mixed = clips("1800000004:0", "1800000000:0", &with);
    assert_eq!(run(root, &none_mixed, None), run(root, &none, None));
}

/// A 200 ms clip between two 1 s mixes: the second waits for the first.
#[test]
fn a_short_clip_gives_no_overlapping_video_transitions() {
    let root = sources();
    let root = root.path();
    let clips = |mix: &str| {
        format!(
            r#"[{{{A}}},
                {{"in": "1800000001:0", "out": "1800000001:200000000", "source": "b"{mix}}},
                {{"in": "1800000002:0", "out": "1800000003:0", "source": "c"{mix}}}]"#
        )
    };
    let plain = run(root, &clips(""), None);
    let out = run(
        root,
        &clips(r#", "video_transition": {"type": "mix", "duration_ms": 1000}"#),
        None,
    );
    assert_timing(&out, &plain);
    let (a, b, c) = (plain[5].left, plain[27].left, plain[50].left);
    // The first mix is [13, 30), to the end of the short clip; the second
    // waits for it: [30, 43).
    assert_luma(out[29].left, lerp(a, b, 17.0 / 18.0), "first mix");
    assert_luma(out[30].left, lerp(b, c, 1.0 / 14.0), "second mix");
    assert_luma(out[50].left, c, "after both");
}

#[test]
fn the_list_fades_in_and_out_on_its_colour() {
    let root = sources();
    let root = root.path();
    let plain = pair(root, r#""speed": 1.0"#);
    let (a, b) = levels(&plain);
    let fade = r#"{"duration_ms": 500}"#;
    // 500 ms is 13 frames at 25 fps (12.5, rounded up).
    let out = run(
        root,
        &format!(
            r#"[{{{A}, "video_fade_in": {fade}, "video_fade_out": {fade}}},
                {{{B}, "video_fade_out": {fade}}}]"#
        ),
        None,
    );
    assert_timing(&out, &plain);
    assert_luma(out[0].left, BLACK, "starts on the colour");
    assert_luma(out[13].left, a, "after the fade-in");
    assert_luma(out[24].left, a, "no fade-out before another clip");
    assert_luma(out[36].left, b, "before the fade-out");
    assert_luma(out[49].left, BLACK, "ends on the colour");
    let white_then_black = pair(
        root,
        &format!(
            r##""video_transition": {{"type": "fade_in", "duration_ms": 400,
                "color": "#ffffff"}}, "video_fade_out": {fade}"##
        ),
    );
    assert_luma(white_then_black[20].left, WHITE, "white transition");
    assert_luma(white_then_black[49].left, BLACK, "ends on black");
}

/// A 600 ms clip (15 frames) with two 500 ms (13 frames) fades: the fade-out
/// waits for the fade-in. Without the wait, frame 2 jumps from nearly the
/// colour to nearly the picture.
#[test]
fn a_short_clip_with_both_fades_does_not_jump() {
    let root = sources();
    let root = root.path();
    let clip = |extra: &str| {
        format!(r#"[{{"in": "1800000001:0", "out": "1800000001:600000000"{extra}}}]"#)
    };
    let plain = run(root, &clip(""), None);
    let out = run(
        root,
        &clip(
            r#", "video_fade_in": {"duration_ms": 500},
                "video_fade_out": {"duration_ms": 500}"#,
        ),
        None,
    );
    assert_eq!(out.len(), 15);
    assert_timing(&out, &plain);
    let a = plain[5].left;
    for (k, p) in out.iter().enumerate() {
        let want = match k {
            0..13 => lerp(a, BLACK, 1.0 - k as f64 / 13.0),
            13 => lerp(a, BLACK, 0.5),
            _ => BLACK,
        };
        assert_luma(p.left, want, &format!("frame {k}"));
    }
}

/// How far `got` is, at most in any byte, from the mix of `a` and `b` with
/// the share `t` of `b`.
pub(super) fn off_the_mix(got: &[u8], a: &[u8], b: &[u8], t: f32) -> u8 {
    assert_eq!((got.len(), b.len()), (a.len(), a.len()));
    got.iter()
        .zip(a.iter().zip(b))
        .map(|(g, (a, b))| {
            let want = *a as f32 + (*b as f32 - *a as f32) * t;
            g.abs_diff(want.round() as u8)
        })
        .max()
        .unwrap()
}

/// A mix of 320 ms (8 frames, [21, 29) around frame 25) from a 1x clip into a
/// 1x and a 0.5x one, with pictures that change every frame. Each mixed
/// picture is the mix of the one the outgoing clip shows when exported with a
/// later out point and the one the incoming clip shows when exported with an
/// earlier in point: its own frame at its own speed, none black or held.
#[test]
fn each_side_of_a_mix_shows_its_own_frames_at_its_own_speed() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write_segments_with(root, "a", "ball", true, 2);
    let flipped = "ball ! videoflip method=rotate-180";
    write_segments_with(root, "b", flipped, true, 2);
    let frames = |clips: String| play(root, &clips, None, false).frames;
    let longer = frames(r#"[{"in": "1800000001:0", "out": "1800000002:200000000"}]"#.into());
    for k in 21..29 {
        assert!(longer[k].data != longer[k - 1].data, "a holds at {k}");
    }
    // The in point 4 output frames earlier, and how many output frames the
    // incoming clip shows one source frame for.
    for (speed, out, early, held) in [
        (1.0, "1800000003:0", "1800000001:840000000", 1),
        (0.5, "1800000002:500000000", "1800000001:920000000", 2),
    ] {
        let item = |start: &str, extra: &str| {
            format!(
                r#"{{"in": "{start}", "out": "{out}", "source": "b",
                    "speed": {speed}{extra}}}"#
            )
        };
        let earlier = frames(format!("[{}]", item(early, "")));
        assert_eq!(earlier.len(), 29);
        for j in held..8 {
            assert!(
                earlier[j].data != earlier[j - held].data,
                "b at {speed}x holds at {j}"
            );
        }
        let mixed = frames(format!(
            r#"[{{{A}}}, {}]"#,
            item(
                "1800000002:0",
                r#", "video_transition": {"type": "mix", "duration_ms": 320}"#
            )
        ));
        assert_eq!(mixed.len(), 50);
        for (k, got) in mixed.iter().enumerate() {
            let what = format!("frame {k} into {speed}x");
            if k < 21 {
                assert!(got.data == longer[k].data, "{what}: not a alone");
            } else if k >= 29 {
                assert!(got.data == earlier[k - 21].data, "{what}: not b alone");
            } else {
                let t = (k - 20) as f32 / 9.0;
                let (a, b) = (&longer[k].data, &earlier[k - 21].data);
                let off = off_the_mix(&got.data, a, b, t);
                assert!(off <= 1, "{what}: off by {off}");
            }
        }
    }
}

/// A 400 ms mix (10 frames) with only 2 frames of media on one side is
/// shortened to 7: after the Out of the outgoing clip, then before the In of
/// the incoming one. Every frame of the window is the mix of the frames the
/// two clips show there, none black, and none with the short side held.
#[test]
fn a_shortened_mix_holds_and_blacks_no_frame() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write_segments_with(root, "a", "ball", true, 2);
    let flipped = "ball ! videoflip method=rotate-180";
    write_segments_with(root, "b", flipped, true, 2);
    // The recording ends 2 frames after the Out of "a": [18, 25).
    check_shortened_mix(
        root,
        [
            ("1800000003:0", "1800000003:920000000"),
            ("1800000001:0", "1800000002:0"),
        ],
        [
            ("1800000003:0", "1800000004:0"),
            ("1800000000:800000000", "1800000002:0"),
        ],
        18,
        false,
    );
    // The recording starts 2 frames before the In of "b": [23, 30).
    check_shortened_mix(
        root,
        [
            ("1800000001:0", "1800000002:0"),
            ("1800000000:80000000", "1800000001:80000000"),
        ],
        [
            ("1800000001:0", "1800000002:200000000"),
            ("1800000000:0", "1800000001:80000000"),
        ],
        23,
        true,
    );
}

/// Export the mix of the two `clips` ("a", then "b") and compare it with the
/// exports of `plain`: "a" from the same In to the end of the window or
/// later, and "b" from the frame the window starts on. The window is the 7
/// frames from `start`.
fn check_shortened_mix(
    root: &std::path::Path,
    clips: [(&str, &str); 2],
    plain: [(&str, &str); 2],
    start: usize,
    incoming_is_short: bool,
) {
    let item = |source: &str, (from, to): (&str, &str), extra: &str| {
        format!(r#"{{"in": "{from}", "out": "{to}", "source": "{source}"{extra}}}"#)
    };
    let frames = |clips: String| play(root, &clips, None, false).frames;
    let a = frames(format!("[{}]", item("a", plain[0], "")));
    let b = frames(format!("[{}]", item("b", plain[1], "")));
    let mix = r#", "video_transition": {"type": "mix", "duration_ms": 400}"#;
    let first = item("a", clips[0], "");
    let second = item("b", clips[1], mix);
    let mixed = frames(format!("[{first}, {second}]"));
    assert_eq!(mixed.len(), start + b.len());
    let end = start + 7;
    for (k, got) in mixed.iter().enumerate() {
        let what = format!("frame {k}, window from {start}");
        if k < start {
            assert!(got.data == a[k].data, "{what}: not a alone");
            continue;
        }
        let j = k - start;
        if k >= end {
            assert!(got.data == b[j].data, "{what}: not b alone");
            continue;
        }
        let t = (j + 1) as f32 / 8.0;
        let off = off_the_mix(&got.data, &a[k].data, &b[j].data, t);
        assert!(off <= 1, "{what}: off by {off}");
        // Black with a white ball: the ball of a side is in the picture.
        let brightest = got.data[..320 * 240].iter().max();
        assert!(brightest > Some(&100), "{what}: black");
        assert!(got.data != mixed[k - 1].data, "{what}: repeated");
        // It is not the mix with the short side one frame early or late.
        let (i, len) = if incoming_is_short {
            (j, b.len())
        } else {
            (k, a.len())
        };
        let neighbours = [i.checked_sub(1), Some(i + 1)];
        for n in neighbours.into_iter().flatten().filter(|&n| n < len) {
            let (a_n, b_n) = if incoming_is_short {
                (&a[k], &b[n])
            } else {
                (&a[n], &b[j])
            };
            let off = off_the_mix(&got.data, &a_n.data, &b_n.data, t);
            assert!(off > 1, "{what}: could be the short side's frame {n}");
        }
    }
}

/// Offline, a clip ends with `ended` (there is no queue, so no
/// `item_started`): the same events at the same times with every type. A
/// guard that the pictures stay apart from the timeline; it passes without
/// the blend.
#[test]
fn video_transitions_leave_the_events_alone() {
    let root = sources();
    let root = root.path();
    let clips = |extra: &str| format!("[{{{A}}}, {{{B}{extra}}}]");
    let plain = play(root, &clips(""), None, false).events;
    let ended = plain
        .iter()
        .filter(|e| matches!(e, ReplayEventKind::Ended { .. }))
        .count();
    assert_eq!(ended, 2, "{plain:?}");
    for kind in ["mix", "wipe", "fade_in", "fade_out", "v_fade"] {
        let extra = format!(r#", "video_transition": {{"type": "{kind}", "duration_ms": 400}}"#);
        let events = play(root, &clips(&extra), None, false).events;
        assert_eq!(events, plain, "{kind}");
    }
}

/// The mix and a colour fade, on the chroma planes: from red to blue, and to
/// a saturated green (BT.601, video range).
#[test]
fn the_chroma_is_blended_and_faded() {
    let root = sources();
    let root = root.path();
    let plain = pair(root, r#""speed": 1.0"#);
    let (a, b) = (plain[10], plain[40]);
    assert!((a.u - b.u).abs() > 100.0 && (a.v - b.v).abs() > 100.0);
    let near = |got: f64, want: f64, what: &str| {
        assert!((got - want).abs() <= 3.0, "{what}: {got}, want {want}");
    };
    let mixed = pair(
        root,
        r#""video_transition": {"type": "mix", "duration_ms": 400}"#,
    );
    // Frame 24 is the fifth of [20, 30).
    near(mixed[24].u, lerp(a.u, b.u, 5.0 / 11.0), "mixed U");
    near(mixed[24].v, lerp(a.v, b.v, 5.0 / 11.0), "mixed V");
    let green = pair(
        root,
        r##""video_transition": {"type": "fade_out", "duration_ms": 400, "color": "#00ff00"}"##,
    );
    near(green[29].left, 145.0, "green Y");
    near(green[29].u, 54.0, "green U");
    near(green[29].v, 34.0, "green V");
}

/// The size of an output picture, told by its length.
fn picture_size(f: &Frame) -> (usize, usize) {
    [(320, 240), (640, 480), (640, 360)]
        .into_iter()
        .find(|(w, h)| f.data.len() == w * h * 3 / 2)
        .unwrap_or_else(|| panic!("a picture of {} bytes", f.data.len()))
}

/// The Y, U and V of the middle column of `f` on row `y`.
fn sample(f: &Frame, y: usize) -> [f64; 3] {
    let (w, h) = picture_size(f);
    let x = w / 2;
    let chroma = w * h + (y / 2) * w + x;
    [y * w + x, chroma, chroma + 1].map(|at| f.data[at] as f64)
}

/// Sources "a" (red, 320x240), "big" (blue, 640x480) and "wide" (blue,
/// 640x360).
fn sized_sources() -> tempfile::TempDir {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    const BASE: i64 = 1_800_000_000_000_000_000;
    write_segments_with(root.path(), "a", "red", true, 2);
    write_segments_sized(root.path(), "big", "blue", true, 2, BASE, (640, 480));
    write_segments_sized(root.path(), "wide", "blue", true, 2, BASE, (640, 360));
    root
}

/// "a", then `source` with `extra`, `layout_changes` on.
fn sized_pair(root: &std::path::Path, source: &str, extra: &str) -> Run {
    let clips = format!(
        r#"[{{{A}}}, {{"in": "1800000002:0", "out": "1800000003:0",
            "source": "{source}"{extra}}}]"#
    );
    play(root, &clips, None, true)
}

fn assert_shares(got: [f64; 3], from: [f64; 3], to: [f64; 3], t: f64, what: &str) {
    for (plane, name) in ["Y", "U", "V"].iter().enumerate() {
        let want = lerp(from[plane], to[plane], t);
        assert!(
            (got[plane] - want).abs() <= 3.0,
            "{what}: {name} {}, want {want}",
            got[plane]
        );
    }
}

/// A 400 ms mix between two picture sizes (`layout_changes` on): the output
/// keeps the first size for the whole transition, frames 20 to 29, changes to
/// the second on frame 30 and nowhere else, and each frame of the transition
/// has both pictures. Fails without the fit: the picture cuts on frame 25.
#[test]
fn a_mix_between_picture_sizes_fits_the_incoming_picture() {
    let root = sized_sources();
    let root = root.path();
    let mix = r#", "video_transition": {"type": "mix", "duration_ms": 400}"#;
    let plain = sized_pair(root, "big", "");
    let mixed = sized_pair(root, "big", mix);
    assert_eq!(plain.events, mixed.events);
    let (plain, mixed) = (plain.frames, mixed.frames);
    assert_eq!((plain.len(), mixed.len()), (50, 50));
    let (red, blue) = (sample(&plain[10], 120), sample(&plain[40], 240));
    assert!((red[1] - blue[1]).abs() > 100.0, "{red:?} {blue:?}");
    for (k, (got, want)) in mixed.iter().zip(&plain).enumerate() {
        assert_eq!((got.pts, got.tai), (want.pts, want.tai), "frame {k}");
        let size = if k < 30 { (320, 240) } else { (640, 480) };
        assert_eq!(picture_size(got), size, "frame {k}");
        if (20..30).contains(&k) {
            let t = (k - 19) as f64 / 11.0;
            // Both of 4:3: no border, also near the top.
            for row in [4, 120, 235] {
                assert_shares(sample(got, row), red, blue, t, &format!("frame {k}"));
            }
        } else {
            assert!(got.data == want.data, "frame {k} changed");
        }
    }
}

/// The outgoing source changes size just past the clip's Out, inside what the
/// transition reads. Each picture is fitted by its own size, and the output
/// keeps the size the clip has. Fails when the size of the last segment read
/// is taken for the outgoing clip's: the output changes on frame 25.
#[test]
fn a_size_change_inside_the_reach_is_fitted_picture_by_picture() {
    let root = sized_sources();
    let root = root.path();
    // "a" from 2 s on: the blue 640x480 of "big".
    std::fs::copy(root.join("big/seg_2.ts"), root.join("a/seg_2.ts")).unwrap();
    let mix = r#", "video_transition": {"type": "mix", "duration_ms": 400}"#;
    let mixed = sized_pair(root, "big", mix).frames;
    assert_eq!(mixed.len(), 50);
    let (red, blue) = (sample(&mixed[10], 120), sample(&mixed[40], 240));
    assert!((red[1] - blue[1]).abs() > 100.0, "{red:?} {blue:?}");
    for (k, frame) in mixed.iter().enumerate() {
        let size = if k < 30 { (320, 240) } else { (640, 480) };
        assert_eq!(picture_size(frame), size, "frame {k}");
    }
    for (k, frame) in mixed.iter().enumerate().take(30).skip(20) {
        let t = (k - 19) as f64 / 11.0;
        // From the boundary on, both clips are blue.
        let from = if k < 25 { red } else { blue };
        for row in [4, 120, 235] {
            let what = format!("frame {k}, row {row}");
            assert_shares(sample(frame, row), from, blue, t, &what);
        }
    }
}

/// A 16:9 picture into a 4:3 output is not stretched: 30 rows of black above
/// and below it, mixed with the outgoing picture as the rest is.
#[test]
fn a_fitted_picture_keeps_its_proportions() {
    let root = sized_sources();
    let root = root.path();
    let plain = sized_pair(root, "wide", "").frames;
    let mixed = sized_pair(
        root,
        "wide",
        r#", "video_transition": {"type": "mix", "duration_ms": 400}"#,
    )
    .frames;
    let (red, blue) = (sample(&plain[10], 120), sample(&plain[40], 180));
    let black = [BLACK, 128.0, 128.0];
    for (k, frame) in mixed.iter().enumerate().take(30).skip(20) {
        assert_eq!(picture_size(frame), (320, 240), "frame {k}");
        let t = (k - 19) as f64 / 11.0;
        for (row, incoming) in [
            (4, black),
            (26, black),
            (34, blue),
            (205, blue),
            (214, black),
            (235, black),
        ] {
            let what = format!("frame {k}, row {row}");
            assert_shares(sample(frame, row), red, incoming, t, &what);
        }
    }
    assert_eq!(picture_size(&mixed[30]), (640, 360));
}

/// Every type and alignment changes the size once, on the first frame after
/// the transition; a cut changes it on the boundary.
#[test]
fn the_size_changes_after_the_transition() {
    let root = sized_sources();
    let root = root.path();
    let plain = sized_pair(root, "big", "").frames;
    for (kind, alignment, change) in [
        ("cut", "centred", 25),
        ("wipe", "centred", 30),
        ("fade_in", "centred", 30),
        ("fade_out", "centred", 30),
        ("v_fade", "centred", 30),
        ("mix", "start", 35),
        ("mix", "end", 25),
    ] {
        let extra = format!(
            r#", "video_transition": {{"type": "{kind}", "duration_ms": 400,
                "alignment": "{alignment}"}}"#
        );
        let out = sized_pair(root, "big", &extra).frames;
        assert_eq!(out.len(), plain.len(), "{kind} {alignment}");
        for (k, (got, want)) in out.iter().zip(&plain).enumerate() {
            let what = format!("{kind} {alignment}, frame {k}");
            let size = if k < change { (320, 240) } else { (640, 480) };
            assert_eq!(picture_size(got), size, "{what}");
            assert_eq!((got.pts, got.tai), (want.pts, want.tai), "{what}");
        }
    }
}

/// The audio and its length are the same with a video transition. It passes
/// before this change too: it guards that the two stay apart.
#[test]
fn a_video_transition_leaves_the_audio_alone() {
    let Some(root) = super::transitions::sources(0.5) else {
        return;
    };
    let root = root.path();
    let item = r#""in": "1800000002:0", "out": "1800000003:0", "source": "b""#;
    let plain = super::transitions::run(root, &format!("[{{{A}}}, {{{item}}}]"));
    let mixed = super::transitions::run(
        root,
        &format!(
            r#"[{{{A}}}, {{{item},
                "video_transition": {{"type": "mix", "duration_ms": 400}}}}]"#
        ),
    );
    assert_eq!(mixed.video, plain.video);
    // Past the first decoded frames of each clip, which vary run to run.
    assert_eq!(mixed.audio.len(), plain.audio.len());
    assert_eq!(&mixed.audio[4_800..48_000], &plain.audio[4_800..48_000]);
    assert_eq!(&mixed.audio[52_800..], &plain.audio[52_800..]);
}

#[test]
fn a_video_transition_or_fade_outside_the_limits_is_refused() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_segments_as(root.path(), "a", "smpte", false);
    for (extra, what) in [
        (
            r#""video_transition": {"type": "mix", "duration_ms": 2001}"#,
            "duration_ms 2001",
        ),
        (
            r#""video_transition": {"type": "v_fade", "color": "red"}"#,
            "not #RRGGBB",
        ),
        (
            r#""video_fade_in": {"duration_ms": -1}"#,
            "video_fade_in duration_ms -1",
        ),
        (
            r#""video_fade_out": {"duration_ms": 2001}"#,
            "video_fade_out duration_ms 2001",
        ),
        (r#""video_transition": {"type": "spin"}"#, "spin"),
    ] {
        let clips = format!("[{{{A}}}, {{{A}, {extra}}}]");
        let err = build_export(root.path(), "video_limits", "a", &clips)
            .err()
            .unwrap_or_else(|| panic!("{} was accepted", extra))
            .to_string();
        assert!(err.contains(what), "{}: {}", extra, err);
    }
}
