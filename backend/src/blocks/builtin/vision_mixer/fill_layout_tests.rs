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

/// Full slots (tile and, in the standard layout, label band), inputs first,
/// then PiPs.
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
                // No label band: the borders go around the picture.
                assert_eq!(
                    (video.x, video.y, video.w, video.h),
                    (slot.x, slot.y, slot.w, slot.h),
                    "{inputs}+{pips}"
                );
                assert!(
                    label.x > video.x
                        && label.x < video.x + video.w
                        && label.y > video.y + video.h / 2.0
                        && label.y < video.y + video.h,
                    "{inputs}+{pips}: label {label:?} is not on the picture {video:?}"
                );
            }
        }
    }
}

#[test]
fn reported_grid_matches_the_tile_positions() {
    for mode in [MultiviewLayout::Standard, MultiviewLayout::Fill] {
        for tiles in [1, 3, 5, 8, 12, 13, 16] {
            // Without a PiP, and with one of the tiles being a PiP.
            for (inputs, pips) in [(tiles, 0), (tiles - 1, 1), (tiles, 1)] {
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
fn fill_tiles_are_at_least_460_wide_at_1080p_with_5_to_8_tiles() {
    for tiles in 5..=8 {
        for pips in 0..=4 {
            let inputs = tiles - pips;
            let l = layout::compute_layout(
                1920,
                1080,
                inputs,
                pips,
                ASPECT,
                false,
                MultiviewLayout::Fill,
            );
            for r in l.thumbnail_rects.iter().chain(&l.pip_tile_rects) {
                assert!(r.w >= 460.0, "{inputs}+{pips}: {r:?}");
            }
        }
    }
}

/// The Replay page lays its click areas with its own copy of this maths
/// (`replay_multiview_hits.test.js` pins the same figures).
#[test]
fn fill_tiles_are_where_the_replay_page_expects_them() {
    let l = layout_720p(8, 0, MultiviewLayout::Fill);
    assert_eq!(l.thumbnail_rects[0].as_ints(), (9, 358, 311, 175));
    assert_eq!(l.thumbnail_rects[7].as_ints(), (960, 539, 311, 175));
}

#[test]
fn no_picture_is_smaller_than_with_the_label_band() {
    for (w, h) in [(1280, 720), (1920, 1080)] {
        for tiles in 1..=20 {
            for pips in 0..=4usize.min(tiles) {
                let inputs = tiles - pips;
                if inputs > 16 {
                    continue;
                }
                let l = layout::compute_layout(
                    w,
                    h,
                    inputs,
                    pips,
                    ASPECT,
                    false,
                    MultiviewLayout::Fill,
                );
                let what = format!("{w}x{h}, {inputs}+{pips}");
                let before = with_label_band::tile(w, h, tiles);
                for r in l.thumbnail_rects.iter().chain(&l.pip_tile_rects) {
                    assert!(
                        r.w >= before.w && r.h >= before.h,
                        "{what}: {r:?} is smaller than {}x{}",
                        before.w,
                        before.h
                    );
                }
                assert_tiles_fit(&l, &what);
            }
        }
    }
}

#[test]
fn fill_font_is_not_smaller_with_8_tiles_at_720p() {
    let before = with_label_band::tile(1280, 720, 8);
    for pips in [0, 2] {
        let l = layout_720p(8 - pips, pips, MultiviewLayout::Fill);
        assert!(l.label_font_size >= before.font, "{}", l.label_font_size);
    }
}

/// The `fill` tile as sized with a label band under it: a copy of
/// `pick_fill_grid` and `size_cell` as they were on `main` at dc4ca72, for the
/// default 16:9 aspect. Not to be changed with `layout.rs`.
mod with_label_band {
    pub(super) struct Tile {
        pub w: f64,
        pub h: f64,
        pub font: f64,
    }

    fn fit_to_aspect(box_w: f64, box_h: f64, aspect: f64) -> (f64, f64) {
        let cand_w_from_h = box_h * aspect;
        if cand_w_from_h <= box_w {
            (cand_w_from_h.floor().max(1.0), box_h.floor().max(1.0))
        } else {
            let h = (box_w / aspect).floor().max(1.0);
            (box_w.floor().max(1.0), h)
        }
    }

    pub(super) fn tile(canvas_w: u32, canvas_h: u32, total_slots: usize) -> Tile {
        let (cw, ch) = (canvas_w as f64, canvas_h as f64);
        let aspect = super::ASPECT;
        let gap = (cw * 0.005).round();
        let area_w = cw - gap * 2.0;
        let area_h = ch - (gap + (ch * 0.48).round() + gap) - gap;
        let standard_max_h = (ch * 0.235).round();

        // (tile area, empty cells, rows, tile)
        let mut best: Option<(f64, usize, usize, Tile)> = None;
        for cols in 1..=total_slots {
            let rows = total_slots.div_ceil(cols);
            let column_w = ((area_w - gap * (cols as f64 - 1.0)) / cols as f64).max(1.0);
            let max_row_h = (column_w / aspect / (1.0 - 0.10 * 1.6)).max(standard_max_h);
            let available_h = (area_h - gap * (rows as f64 - 1.0)).max(0.0);
            let row_h = (available_h / rows as f64).min(max_row_h).max(1.0);
            let font = (row_h * 0.10).max(1.0);
            let (w, h) = fit_to_aspect(column_w, (row_h - font * 1.6).max(1.0), aspect);
            let area = w * h;
            let empty = cols * rows - total_slots;
            let better = match &best {
                None => true,
                Some((best_area, best_empty, best_rows, _)) => {
                    area > *best_area
                        || (area == *best_area && (empty, rows) < (*best_empty, *best_rows))
                }
            };
            if better {
                best = Some((area, empty, rows, Tile { w, h, font }));
            }
        }
        best.expect("at least one slot").3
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
