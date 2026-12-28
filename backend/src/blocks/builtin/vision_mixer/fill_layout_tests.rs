//! The `fill` multiview layout: larger tiles that still fit, and a grid that
//! matches the picture (#1967).

use super::layout::{self, MultiviewLayout, OverlayLayout, Rect};
use super::properties;
use std::collections::HashMap;
use strom_types::PropertyValue;

const ASPECT: f64 = 16.0 / 9.0;

fn layout_720p(inputs: usize, pips: usize, mode: MultiviewLayout) -> OverlayLayout {
    layout::compute_layout(1280, 720, inputs, pips, ASPECT, false, mode)
}

/// Full slots (tile and label band), inputs first, then PiPs.
fn slots(l: &OverlayLayout) -> Vec<Rect> {
    l.thumbnail_slot_rects
        .iter()
        .chain(&l.pip_tile_slot_rects)
        .copied()
        .collect()
}

fn overlaps(a: &Rect, b: &Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// Every tile is visible, inside the canvas, and clear of the other tiles and
/// of PVW and PGM.
fn assert_tiles_fit(l: &OverlayLayout, what: &str) {
    let all = slots(l);
    for (i, a) in all.iter().enumerate() {
        assert!(a.w >= 1.0 && a.h >= 1.0, "{what}: slot {i} is empty {a:?}");
        assert!(
            a.x >= 0.0
                && a.y >= 0.0
                && a.x + a.w <= l.canvas_width
                && a.y + a.h <= l.canvas_height + 1e-6,
            "{what}: slot {i} leaves the canvas {a:?}"
        );
        assert!(!overlaps(a, &l.pvw_rect), "{what}: slot {i} covers PVW");
        assert!(!overlaps(a, &l.pgm_rect), "{what}: slot {i} covers PGM");
        for (j, b) in all.iter().enumerate().skip(i + 1) {
            assert!(!overlaps(a, b), "{what}: slots {i} and {j} overlap");
        }
    }
}

#[test]
fn fill_gives_larger_tiles_for_few_inputs() {
    for inputs in [2, 3, 4] {
        let standard = layout_720p(inputs, 0, MultiviewLayout::Standard);
        let fill = layout_720p(inputs, 0, MultiviewLayout::Fill);
        let area = |l: &OverlayLayout| l.thumbnail_rects[0].w * l.thumbnail_rects[0].h;
        assert!(
            area(&fill) > area(&standard),
            "{inputs} inputs: fill {} is not larger than standard {}",
            area(&fill),
            area(&standard)
        );
        assert_eq!(fill.thumbnail_rects.len(), inputs);
        for r in &fill.thumbnail_rects {
            assert!((r.w / r.h - ASPECT).abs() < 0.03, "tile aspect {r:?}");
        }
        assert_tiles_fit(&fill, &format!("{inputs} inputs"));
    }
}

#[test]
fn fill_leaves_pvw_and_pgm_alone_and_never_shrinks_a_tile() {
    for inputs in 1..=16 {
        for pips in 0..=4 {
            let standard = layout_720p(inputs, pips, MultiviewLayout::Standard);
            let fill = layout_720p(inputs, pips, MultiviewLayout::Fill);
            assert_eq!(standard.pvw_rect.as_ints(), fill.pvw_rect.as_ints());
            assert_eq!(standard.pgm_rect.as_ints(), fill.pgm_rect.as_ints());
            let (s, f) = (standard.thumbnail_rects[0], fill.thumbnail_rects[0]);
            assert!(f.w * f.h >= s.w * s.h, "{inputs}+{pips}: {f:?} < {s:?}");
            assert_tiles_fit(&fill, &format!("{inputs}+{pips}"));
        }
    }
}

#[test]
fn fill_shows_every_tile_of_the_largest_mixer() {
    let fill = layout_720p(16, 4, MultiviewLayout::Fill);
    assert_eq!(fill.thumbnail_rects.len(), 16);
    assert_eq!(fill.pip_tile_rects.len(), 4);
    for r in fill.thumbnail_rects.iter().chain(&fill.pip_tile_rects) {
        assert!(r.w >= 1.0 && r.h >= 1.0, "empty tile {r:?}");
    }
    assert_tiles_fit(&fill, "16+4");
}

#[test]
fn fill_labels_and_video_stay_with_their_tile() {
    for inputs in [1, 2, 3, 4, 5, 12, 16] {
        for pips in [0, 1, 4] {
            let l = layout_720p(inputs, pips, MultiviewLayout::Fill);
            let videos = l.thumbnail_rects.iter().chain(&l.pip_tile_rects);
            let labels = l.label_positions.iter().chain(&l.pip_label_positions);
            for ((video, slot), label) in videos.zip(slots(&l)).zip(labels) {
                assert!(
                    video.x >= slot.x
                        && video.y >= slot.y
                        && video.x + video.w <= slot.x + slot.w
                        && video.y + video.h <= slot.y + slot.h,
                    "{inputs}+{pips}: video {video:?} leaves slot {slot:?}"
                );
                assert!(
                    label.x > slot.x
                        && label.x < slot.x + slot.w
                        && label.y > video.y + video.h
                        && label.y < slot.y + slot.h,
                    "{inputs}+{pips}: label {label:?} leaves slot {slot:?}"
                );
            }
        }
    }
}

#[test]
fn reported_grid_matches_the_tile_positions() {
    for mode in [MultiviewLayout::Standard, MultiviewLayout::Fill] {
        for inputs in [1, 3, 5, 12, 16] {
            for pips in [0, 1] {
                let l = layout_720p(inputs, pips, mode);
                let all = slots(&l);
                let columns = all.iter().filter(|r| r.y == all[0].y).count();
                let mut rows: Vec<i64> = all.iter().map(|r| r.y as i64).collect();
                rows.dedup();
                assert_eq!(
                    (l.cols, l.rows),
                    (columns, rows.len()),
                    "{inputs}+{pips}, {mode:?}"
                );
            }
        }
    }
}

#[test]
fn multiview_layout_property_defaults_to_standard() {
    let mut props = HashMap::new();
    assert_eq!(
        properties::parse_multiview_layout(&props),
        MultiviewLayout::Standard
    );
    for (value, expected) in [
        ("standard", MultiviewLayout::Standard),
        ("fill", MultiviewLayout::Fill),
    ] {
        props.insert(
            "multiview_layout".to_string(),
            PropertyValue::String(value.to_string()),
        );
        assert_eq!(properties::parse_multiview_layout(&props), expected);
    }
}
