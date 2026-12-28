//! The default multiview layout, pinned against the code it had before the
//! larger-tiles layout was added (#1967).
//!
//! `frozen` below is a copy of `pick_grid`, `fit_to_aspect` and
//! `compute_layout` as they were on `main`, flattened to the numbers that reach
//! the screen. It is not to be changed when `layout.rs` is refactored: a
//! difference means stored flows would see another picture.

use super::layout::{self, MultiviewLayout, OverlayLayout, Point, Rect};

/// The default layout as built today.
fn current(w: u32, h: u32, inputs: usize, pips: usize, aspect: f64, swap: bool) -> OverlayLayout {
    let mode = MultiviewLayout::Standard;
    layout::compute_layout(w, h, inputs, pips, aspect, swap, mode)
}

fn flatten(l: &OverlayLayout) -> Vec<f64> {
    fn rect(out: &mut Vec<f64>, r: &Rect) {
        out.extend([r.x, r.y, r.w, r.h]);
    }
    fn point(out: &mut Vec<f64>, p: &Point) {
        out.extend([p.x, p.y]);
    }
    let mut out = vec![l.canvas_width, l.canvas_height];
    out.extend([l.num_inputs as f64, l.num_pips as f64]);
    rect(&mut out, &l.pvw_rect);
    rect(&mut out, &l.pgm_rect);
    for rects in [
        &l.thumbnail_rects,
        &l.thumbnail_slot_rects,
        &l.pip_tile_rects,
        &l.pip_tile_slot_rects,
    ] {
        out.push(rects.len() as f64);
        rects.iter().for_each(|r| rect(&mut out, r));
    }
    for points in [&l.label_positions, &l.pip_label_positions] {
        out.push(points.len() as f64);
        points.iter().for_each(|p| point(&mut out, p));
    }
    point(&mut out, &l.pvw_label_pos);
    point(&mut out, &l.pgm_label_pos);
    out.extend([
        l.label_font_size,
        l.header_font_size,
        l.pvw_border_width,
        l.pgm_border_width,
        l.thumb_border_width,
        l.scale,
    ]);
    out
}

#[test]
fn default_layout_matches_the_frozen_one() {
    const ASPECT: f64 = 16.0 / 9.0;
    for (w, h) in [(1280, 720), (1920, 1080)] {
        for inputs in 2..=16 {
            for pips in 0..=4 {
                for swap in [false, true] {
                    assert_eq!(
                        flatten(&current(w, h, inputs, pips, ASPECT, swap)),
                        frozen::layout(w, h, inputs, pips, ASPECT, swap),
                        "{w}x{h}, {inputs} inputs, {pips} PiPs, swap {swap}"
                    );
                }
            }
        }
    }
}

mod frozen {
    const GAP_FRACTION: f64 = 0.005;

    const TOP_ROW_HEIGHT_FRACTION: f64 = 0.48;

    const DEFAULT_THUMB_ROW_HEIGHT_FRACTION: f64 = 0.235;

    fn pick_grid(
        total_slots: usize,
        area_w: f64,
        area_h: f64,
        source_aspect: f64,
    ) -> (usize, usize) {
        if total_slots == 0 {
            return (1, 1);
        }
        if area_w <= 0.0 || area_h <= 0.0 || source_aspect <= 0.0 {
            return (total_slots.max(1), 1);
        }

        let max_cols = total_slots.clamp(1, 16);

        const EMPTY_CELL_PENALTY: f64 = 1.0;

        let mut best: Option<(usize, usize, f64)> = None;
        for cols in 1..=max_cols {
            let rows = total_slots.div_ceil(cols);
            let cell_w = area_w / cols as f64;
            let cell_h = area_h / rows as f64;
            if cell_w <= 0.0 || cell_h <= 0.0 {
                continue;
            }
            let cell_aspect = cell_w / cell_h;
            let aspect_err = (cell_aspect / source_aspect).ln().abs();
            let empty = (cols * rows).saturating_sub(total_slots);
            let empty_cost = EMPTY_CELL_PENALTY * empty as f64 / total_slots as f64;
            let cost = aspect_err + empty_cost;
            match best {
                None => best = Some((cols, rows, cost)),
                Some((_, br, bc)) => {
                    if cost < bc - 1e-9 || (cost < bc + 1e-9 && rows < br) {
                        best = Some((cols, rows, cost));
                    }
                }
            }
        }
        best.map(|(c, r, _)| (c, r))
            .unwrap_or((total_slots.max(1), 1))
    }

    fn fit_to_aspect(box_w: f64, box_h: f64, source_aspect: f64) -> (f64, f64) {
        if box_w <= 0.0 || box_h <= 0.0 || source_aspect <= 0.0 {
            return (box_w.max(1.0), box_h.max(1.0));
        }
        let cand_w_from_h = box_h * source_aspect;
        if cand_w_from_h <= box_w {
            (cand_w_from_h.floor().max(1.0), box_h.floor().max(1.0))
        } else {
            let h = (box_w / source_aspect).floor().max(1.0);
            (box_w.floor().max(1.0), h)
        }
    }

    pub(super) fn layout(
        canvas_width: u32,
        canvas_height: u32,
        num_inputs: usize,
        num_pips: usize,
        source_aspect: f64,
        swap_pvw_pgm: bool,
    ) -> Vec<f64> {
        let cw = canvas_width as f64;
        let ch = canvas_height as f64;
        let scale = ch / 720.0;
        let gap = (cw * GAP_FRACTION).round();
        let source_aspect = if source_aspect > 0.0 {
            source_aspect
        } else {
            16.0 / 9.0
        };

        let top_h_box = (ch * TOP_ROW_HEIGHT_FRACTION).round();
        let half_w_box = ((cw - gap * 3.0) / 2.0).round();
        let (big_w, big_h) = fit_to_aspect(half_w_box, top_h_box, source_aspect);
        let big_pad_left = ((half_w_box - big_w) / 2.0).max(0.0);
        let big_pad_top = ((top_h_box - big_h) / 2.0).max(0.0);
        let left_x = gap + big_pad_left;
        let right_x = gap * 2.0 + half_w_box + big_pad_left;
        let (pvw_x, pgm_x) = if swap_pvw_pgm {
            (right_x, left_x)
        } else {
            (left_x, right_x)
        };
        let big_y = gap + big_pad_top;
        let pvw_rect = [pvw_x, big_y, big_w, big_h];
        let pgm_rect = [pgm_x, big_y, big_w, big_h];

        let thumb_y_start = gap + top_h_box + gap;
        let grid_area_w = (cw - gap * 2.0).max(0.0);
        let grid_area_h = (ch - thumb_y_start - gap).max(0.0);
        let total_slots = num_inputs + num_pips;
        let (cols, rows) = pick_grid(total_slots, grid_area_w, grid_area_h, source_aspect);

        let column_box_w = ((grid_area_w - gap * (cols as f64 - 1.0)) / cols as f64).max(1.0);
        let available_h = (grid_area_h - gap * (rows as f64 - 1.0)).max(0.0);
        let default_thumb_h = (ch * DEFAULT_THUMB_ROW_HEIGHT_FRACTION).round();
        let row_box_h = (available_h / rows as f64).min(default_thumb_h).max(1.0);

        let label_font_size = (row_box_h * 0.10).max(1.0);
        let label_area_h = label_font_size * 1.6;
        let video_box_h = (row_box_h - label_area_h).max(1.0);
        let (video_w, video_h) = fit_to_aspect(column_box_w, video_box_h, source_aspect);
        let slot_w = video_w; // tight slot around the aspect-correct video
        let slot_h = video_h + label_area_h;

        let row_total_w = slot_w * cols as f64 + gap * (cols as f64 - 1.0);
        let row_x_start = gap + ((grid_area_w - row_total_w) / 2.0).max(0.0);

        let mut thumbnail_rects = Vec::with_capacity(num_inputs);
        let mut thumbnail_slot_rects = Vec::with_capacity(num_inputs);
        let mut label_positions = Vec::with_capacity(num_inputs);
        let mut pip_tile_rects = Vec::with_capacity(num_pips);
        let mut pip_tile_slot_rects = Vec::with_capacity(num_pips);
        let mut pip_label_positions = Vec::with_capacity(num_pips);

        let slot_xy = |i: usize| -> (f64, f64) {
            let row = i / cols;
            let col = i % cols;
            let x = row_x_start + col as f64 * (slot_w + gap);
            let y = thumb_y_start + row as f64 * (slot_h + gap);
            (x, y)
        };

        for i in 0..num_inputs {
            let (x, y) = slot_xy(i);
            thumbnail_rects.push([x, y, video_w, video_h]);
            thumbnail_slot_rects.push([x, y, slot_w, slot_h]);
            label_positions.push([
                x + slot_w / 2.0,
                y + video_h + label_area_h / 2.0 + label_font_size * 0.35,
            ]);
        }

        for i in 0..num_pips {
            let (x, y) = slot_xy(num_inputs + i);
            pip_tile_rects.push([x, y, video_w, video_h]);
            pip_tile_slot_rects.push([x, y, slot_w, slot_h]);
            pip_label_positions.push([
                x + slot_w / 2.0,
                y + video_h + label_area_h / 2.0 + label_font_size * 0.35,
            ]);
        }

        let header_font_size = big_h * 0.06;

        let pvw_label = [
            pvw_rect[0] + pvw_rect[2] / 2.0,
            pvw_rect[1] + pvw_rect[3] - header_font_size * 0.6,
        ];
        let pgm_label = [
            pgm_rect[0] + pgm_rect[2] / 2.0,
            pgm_rect[1] + pgm_rect[3] - header_font_size * 0.6,
        ];
        let mut out = vec![cw, ch, num_inputs as f64, num_pips as f64];
        out.extend(pvw_rect);
        out.extend(pgm_rect);
        for rects in [
            &thumbnail_rects,
            &thumbnail_slot_rects,
            &pip_tile_rects,
            &pip_tile_slot_rects,
        ] {
            out.push(rects.len() as f64);
            rects.iter().for_each(|r| out.extend(r));
        }
        for points in [&label_positions, &pip_label_positions] {
            out.push(points.len() as f64);
            points.iter().for_each(|p| out.extend(p));
        }
        out.extend(pvw_label);
        out.extend(pgm_label);
        out.extend([
            label_font_size,
            header_font_size,
            strom_types::vision_mixer::PVW_BORDER_WIDTH * scale,
            strom_types::vision_mixer::PGM_BORDER_WIDTH * scale,
            strom_types::vision_mixer::THUMBNAIL_BORDER_WIDTH * scale,
            scale,
        ]);
        out
    }
}
