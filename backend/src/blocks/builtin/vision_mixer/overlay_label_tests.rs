//! What the overlay draws for the multiview tiles' names (#2057): on the
//! picture in the `fill` layout, and as before in the `standard` one.

use super::{render_overlay, PipInitialState, VisionMixerOverlayState};
use crate::blocks::builtin::vision_mixer::layout::{self, MultiviewLayout, Rect};

const ASPECT: f64 = 16.0 / 9.0;

/// A mixer's overlay state; PiP 1 is on PVW when there is a PiP.
fn state(
    canvas: (u32, u32),
    labels: Vec<String>,
    pips: usize,
    mode: MultiviewLayout,
    vu: bool,
) -> VisionMixerOverlayState {
    let inputs = labels.len();
    let layout = layout::compute_layout(canvas.0, canvas.1, inputs, pips, ASPECT, false, mode);
    let pip = PipInitialState {
        num_pips: pips,
        pip_bgs: vec![Some(0); pips],
        pip_zones: vec![Vec::new(); pips],
        pgm_pip: None,
        pvw_pip: (pips > 0).then_some(0),
    };
    let state = VisionMixerOverlayState::new(inputs, 0, 0, 1, labels, layout, 1920, 1080, vu, pip);
    for i in 0..inputs {
        state.set_input_levels(i, 0.0, -6.0);
    }
    state.set_pgm_levels(-12.0, -3.0);
    state
}

fn names(inputs: usize) -> Vec<String> {
    (1..=inputs).map(|i| format!("Camera {i}")).collect()
}

/// One rendered overlay: premultiplied BGRA.
struct Image {
    width: usize,
    data: Vec<u8>,
}

impl Image {
    fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        let at = (y * self.width + x) * 4;
        self.data[at..at + 4].try_into().expect("four bytes")
    }

    /// Positions of the pixels that are not the same in `other`.
    fn differing(&self, other: &Image) -> Vec<(usize, usize)> {
        (0..self.data.len() / 4)
            .map(|i| (i % self.width, i / self.width))
            .filter(|&(x, y)| self.pixel(x, y) != other.pixel(x, y))
            .collect()
    }
}

type Renderer = fn(
    &VisionMixerOverlayState,
    &cairo::Context,
    Option<usize>,
    Option<usize>,
    bool,
    u32,
    u32,
    u32,
);

fn draw(renderer: Renderer, state: &VisionMixerOverlayState, ftb: bool) -> Image {
    let width = state.layout.canvas_width as i32;
    let height = state.layout.canvas_height as i32;
    let mut surface =
        cairo::ImageSurface::create(cairo::Format::ARgb32, width, height).expect("overlay surface");
    {
        let cr = cairo::Context::new(&surface).expect("cairo context");
        renderer(state, &cr, Some(0), Some(1), ftb, 12, 34, 56);
    }
    surface.flush();
    assert_eq!(surface.stride(), width * 4);
    let data = surface.data().expect("surface data").to_vec();
    Image {
        width: width as usize,
        data,
    }
}

fn render(state: &VisionMixerOverlayState) -> Image {
    draw(render_overlay, state, false)
}

fn tiles(state: &VisionMixerOverlayState) -> Vec<Rect> {
    let l = &state.layout;
    l.thumbnail_rects
        .iter()
        .chain(&l.pip_tile_rects)
        .copied()
        .collect()
}

/// Whether pixel `(x, y)` lies wholly inside `r` shrunk by `inset` each side.
fn inside(r: &Rect, inset: f64, (x, y): (usize, usize)) -> bool {
    x as f64 >= r.x + inset
        && (x + 1) as f64 <= r.x + r.w - inset
        && y as f64 >= r.y + inset
        && (y + 1) as f64 <= r.y + r.h - inset
}

#[test]
fn standard_multiview_is_drawn_as_before() {
    let long = "A camera with a name far too long for its tile".to_string();
    for canvas in [(1280, 720), (1920, 1080)] {
        for (inputs, pips) in [(2, 0), (6, 2), (16, 4)] {
            for (vu, ftb) in [(false, false), (true, true)] {
                let mut labels = names(inputs);
                labels[1] = long.clone();
                let s = state(canvas, labels, pips, MultiviewLayout::Standard, vu);
                let now = draw(render_overlay, &s, ftb);
                let before = draw(frozen::render_overlay, &s, ftb);
                assert!(now.data.iter().any(|&b| b != 0), "nothing was drawn");
                assert!(
                    now.data == before.data,
                    "{canvas:?}, {inputs}+{pips}, VU {vu}, FTB {ftb}: {} pixels differ",
                    now.differing(&before).len()
                );
            }
        }
    }
}

/// Relative luminance of a grey level (sRGB).
fn luminance(grey: f64) -> f64 {
    let c = grey / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// The white name on its background, over an all-white and an all-black
/// picture. A missing font fails here: there are then no white pixels.
#[test]
fn fill_names_can_be_read_on_a_white_and_a_black_picture() {
    for pips in [0, 2] {
        let s = state(
            (1280, 720),
            names(8 - pips),
            pips,
            MultiviewLayout::Fill,
            false,
        );
        let image = render(&s);
        for (i, tile) in tiles(&s).iter().enumerate() {
            let (x, y, w, h) = tile.as_ints();
            let (xs, ys) = (x as usize..(x + w) as usize, y as usize..(y + h) as usize);
            let text: Vec<(usize, usize)> = ys
                .flat_map(|py| xs.clone().map(move |px| (px, py)))
                .filter(|&(px, py)| image.pixel(px, py) == [255; 4])
                .collect();
            assert!(
                text.len() > 20,
                "tile {i}: no name on the picture ({} white pixels)",
                text.len()
            );

            let left = text.iter().map(|p| p.0).min().expect("text");
            let right = text.iter().map(|p| p.0).max().expect("text");
            let top = text.iter().map(|p| p.1).min().expect("text");
            let bottom = text.iter().map(|p| p.1).max().expect("text");
            let mut background = 0;
            for py in top..=bottom {
                for px in left..=right {
                    let [b, g, r, a] = image.pixel(px, py);
                    assert!(a >= 150, "tile {i}: no background at {px},{py} (alpha {a})");
                    if (b, g, r) != (0, 0, 0) {
                        continue; // glyph or its edge
                    }
                    background += 1;
                    for picture in [255.0, 0.0] {
                        let behind = picture * f64::from(255 - a) / 255.0;
                        let contrast = 1.05 / (luminance(behind) + 0.05);
                        assert!(
                            contrast >= 4.5,
                            "tile {i} on {picture}: contrast {contrast:.2} at {px},{py}"
                        );
                    }
                }
            }
            assert!(background > 0, "tile {i}: no background behind the name");
        }
    }
}

#[test]
fn fill_cuts_a_long_name_off_inside_its_tile() {
    for canvas in [(1280, 720), (1920, 1080)] {
        let mut labels = names(8);
        labels[2] = "W".repeat(200);
        let long = state(canvas, labels.clone(), 0, MultiviewLayout::Fill, false);
        labels[2] = String::new();
        let unnamed = state(canvas, labels, 0, MultiviewLayout::Fill, false);

        let name = render(&long).differing(&render(&unnamed));
        assert!(!name.is_empty(), "{canvas:?}: the name is not drawn");
        let tile = long.layout.thumbnail_rects[2];
        // Clear of the status rings too, which end 3.5 border widths in. The
        // clip's antialiased edge may reach one pixel further.
        let inset = 3.5 * long.layout.thumb_border_width - 1.0;
        for &p in &name {
            assert!(
                inside(&tile, inset, p),
                "{canvas:?}: the name reaches {p:?}, outside {tile:?}"
            );
        }
        let width = name.iter().map(|p| p.0).max().expect("name")
            - name.iter().map(|p| p.0).min().expect("name");
        assert!(width as f64 > tile.w * 0.75, "{canvas:?}: {width} px wide");
    }
}

#[test]
fn fill_meters_stay_clear_of_the_names() {
    let long: Vec<String> = vec!["W".repeat(200); 8];
    let unnamed = vec![String::new(); 8];
    let canvas = (1280, 720);
    let fill = MultiviewLayout::Fill;
    let named = state(canvas, long, 0, fill, false);
    let silent = state(canvas, unnamed.clone(), 0, fill, false);
    let metered = state(canvas, unnamed, 0, fill, true);

    let without = render(&silent);
    let name = render(&named).differing(&without);
    let meter = render(&metered).differing(&without);
    for (i, tile) in tiles(&silent).iter().enumerate() {
        let meter: Vec<_> = meter.iter().filter(|&&p| inside(tile, 0.0, p)).collect();
        assert!(!meter.is_empty(), "tile {i}: no meter");
        assert!(
            !meter.iter().any(|p| name.contains(p)),
            "tile {i}: the meter and the name overlap"
        );
    }
}

/// Time to draw the overlay with eight tiles, printed for both layouts. A
/// measurement, not a check: it has no bound.
#[test]
fn measure_overlay_draw_time() {
    use std::io::Write;

    const FRAMES: u32 = 30;
    for (mode, layout) in [
        (MultiviewLayout::Standard, "standard"),
        (MultiviewLayout::Fill, "fill"),
    ] {
        let s = state((1920, 1080), names(8), 0, mode, true);
        render(&s); // font loading
        let start = std::time::Instant::now();
        for _ in 0..FRAMES {
            render(&s);
        }
        let per_frame = start.elapsed().as_secs_f64() * 1000.0 / f64::from(FRAMES);
        writeln!(
            std::io::stderr(),
            "overlay draw, 8 tiles 1920x1080, {layout}: {per_frame:.2} ms per frame"
        )
        .unwrap();
    }
}

/// `render_overlay` and its label drawing as they were on `main` at 981e4b06,
/// before names could go on the pictures. Not to be changed with
/// `overlay.rs`: a difference means the standard multiview looks different.
/// The border and meter helpers are the live ones.
mod frozen {
    use super::super::*;

    fn text_size(cr: &cairo::Context, text: &str) -> (f64, f64) {
        match cr.text_extents(text) {
            Ok(ext) => (ext.width(), ext.height()),
            Err(_) => (text.len() as f64 * 8.0, 12.0), // rough fallback
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_label_centered(
        cr: &cairo::Context,
        text: &str,
        cx: f64,
        y: f64,
        bg_r: f64,
        bg_g: f64,
        bg_b: f64,
        bg_a: f64,
        pad_x: f64,
        pad_y: f64,
    ) {
        let (tw, th) = text_size(cr, text);
        let x = cx - tw / 2.0;
        cr.set_source_rgba(bg_r, bg_g, bg_b, bg_a);
        cr.rectangle(
            x - pad_x,
            y - th - pad_y,
            tw + pad_x * 2.0,
            th + pad_y * 2.0,
        );
        let _ = cr.fill();
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.move_to(x, y);
        let _ = cr.show_text(text);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_overlay(
        state: &VisionMixerOverlayState,
        cr: &cairo::Context,
        pgm: Option<usize>,
        pvw: Option<usize>,
        ftb: bool,
        h: u32,
        m: u32,
        s: u32,
    ) {
        let layout = &state.layout;

        // --- PVW large border ---
        cr.set_source_rgb(PVW_R, PVW_G, PVW_B);
        cr.set_line_width(layout.pvw_border_width);
        let r = &layout.pvw_rect;
        cr.rectangle(r.x, r.y, r.w, r.h);
        let _ = cr.stroke();

        // --- PGM large border ---
        cr.set_source_rgb(PGM_R, PGM_G, PGM_B);
        cr.set_line_width(layout.pgm_border_width);
        let r = &layout.pgm_rect;
        cr.rectangle(r.x, r.y, r.w, r.h);
        let _ = cr.stroke();

        // PiPs currently on PGM/PVW determine which thumbnails get a via-PiP
        // status ring. Collect their participating input indices once.
        let pgm_pip_idx = state.pgm_pip();
        let pvw_pip_idx = state.pvw_pip();
        let via_pgm_pip = collect_pip_inputs(state, pgm_pip_idx);
        let via_pvw_pip = collect_pip_inputs(state, pvw_pip_idx);

        // --- Thumbnail borders (drawn around full slot including label area) ---
        // Status rings in weak→strong order: indirect-PVW (dark green), indirect-PGM
        // (dark red), direct-PVW (green), direct-PGM (red). PGM ends up innermost.
        let mut colors: Vec<(f64, f64, f64)> = Vec::with_capacity(4);
        for i in 0..layout.num_inputs.min(layout.thumbnail_slot_rects.len()) {
            colors.clear();
            if via_pvw_pip.contains(&i) {
                colors.push((PVW_VIA_PIP_R, PVW_VIA_PIP_G, PVW_VIA_PIP_B));
            }
            if via_pgm_pip.contains(&i) {
                colors.push((PGM_VIA_PIP_R, PGM_VIA_PIP_G, PGM_VIA_PIP_B));
            }
            if pvw == Some(i) {
                colors.push((PVW_R, PVW_G, PVW_B));
            }
            if pgm == Some(i) {
                colors.push((PGM_R, PGM_G, PGM_B));
            }
            if colors.is_empty() {
                colors.push((GRAY, GRAY, GRAY));
            }
            draw_status_border(
                cr,
                &layout.thumbnail_slot_rects[i],
                layout.thumb_border_width,
                &colors,
            );
        }

        // --- PiP tile borders ---
        // Mirror the thumbnail color scheme: red if this PiP is on PGM, green if on
        // PVW, gray otherwise. PGM wins over PVW if both somehow apply.
        for (i, r) in layout
            .pip_tile_slot_rects
            .iter()
            .take(layout.num_pips)
            .enumerate()
        {
            if pgm_pip_idx == Some(i) {
                cr.set_source_rgb(PGM_R, PGM_G, PGM_B);
            } else if pvw_pip_idx == Some(i) {
                cr.set_source_rgb(PVW_R, PVW_G, PVW_B);
            } else {
                cr.set_source_rgb(GRAY, GRAY, GRAY);
            }
            cr.set_line_width(layout.thumb_border_width);
            cr.rectangle(r.x, r.y, r.w, r.h);
            let _ = cr.stroke();
        }

        // --- VU meters ---
        if state.show_vu_meters() {
            // Per-input meters: bottom-left of each thumbnail video rect.
            for i in 0..layout.num_inputs.min(layout.thumbnail_rects.len()) {
                let r = &layout.thumbnail_rects[i];
                let peak = state
                    .input_peak
                    .get(i)
                    .map(|v| v.load(Ordering::Relaxed))
                    .unwrap_or(0);
                let decay = state
                    .input_decay
                    .get(i)
                    .map(|v| v.load(Ordering::Relaxed))
                    .unwrap_or(0);
                draw_vu_meter(cr, r, peak, decay, layout.scale);
            }

            // PVW meter — draw the PVW source's level across the full PVW rect.
            if let Some(src_idx) = pvw {
                if let (Some(peak_slot), Some(decay_slot)) = (
                    state.input_peak.get(src_idx),
                    state.input_decay.get(src_idx),
                ) {
                    let peak = peak_slot.load(Ordering::Relaxed);
                    let decay = decay_slot.load(Ordering::Relaxed);
                    draw_vu_meter(cr, &layout.pvw_rect, peak, decay, layout.scale);
                }
            }

            // PGM meter — master PGM mix from the audio mixer at the full PGM rect.
            let pgm_peak = state.pgm_peak.load(Ordering::Relaxed);
            let pgm_decay = state.pgm_decay.load(Ordering::Relaxed);
            draw_vu_meter(cr, &layout.pgm_rect, pgm_peak, pgm_decay, layout.scale);
        }

        // --- Input labels on thumbnails ---
        cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
        cr.set_font_size(layout.label_font_size);

        let sc = layout.scale;
        let labels = state.labels();
        for i in 0..layout.num_inputs.min(layout.label_positions.len()) {
            let pos = &layout.label_positions[i];
            let label = labels.get(i).map_or("", String::as_str);
            draw_label_centered(
                cr,
                label,
                pos.x,
                pos.y,
                0.0,
                0.0,
                0.0,
                0.6,
                2.0 * sc,
                2.0 * sc,
            );
        }

        // --- PiP tile labels (e.g. "PiP 1") ---
        for (i, pos) in layout
            .pip_label_positions
            .iter()
            .take(layout.num_pips)
            .enumerate()
        {
            let label = format!("PiP {}", i + 1);
            draw_label_centered(
                cr,
                &label,
                pos.x,
                pos.y,
                0.0,
                0.0,
                0.0,
                0.6,
                2.0 * sc,
                2.0 * sc,
            );
        }

        // --- PVW / PGM header labels ---
        cr.set_font_size(layout.header_font_size);

        draw_label_centered(
            cr,
            "PVW",
            layout.pvw_label_pos.x,
            layout.pvw_label_pos.y,
            PVW_R,
            PVW_G,
            PVW_B,
            0.7,
            4.0 * sc,
            2.0 * sc,
        );
        draw_label_centered(
            cr,
            "PGM",
            layout.pgm_label_pos.x,
            layout.pgm_label_pos.y,
            PGM_R,
            PGM_G,
            PGM_B,
            0.7,
            4.0 * sc,
            2.0 * sc,
        );

        // --- Clock ---
        // "HH:MM:SS ABCD" — 8 time chars + space + up to 7 tz chars = 16 max
        let mut buf = [b' '; 16];
        buf[0] = b'0' + (h / 10) as u8;
        buf[1] = b'0' + (h % 10) as u8;
        buf[2] = b':';
        buf[3] = b'0' + (m / 10) as u8;
        buf[4] = b'0' + (m % 10) as u8;
        buf[5] = b':';
        buf[6] = b'0' + (s / 10) as u8;
        buf[7] = b'0' + (s % 10) as u8;
        let mut tz_buf = [0u8; 7];
        let tz_len = state.tz_abbr_bytes(&mut tz_buf);
        buf[9..9 + tz_len].copy_from_slice(&tz_buf[..tz_len]);
        let total_len = 9 + tz_len;
        // SAFETY: buf contains only ASCII digits, colons, spaces, and ASCII tz abbreviation
        let clock_str = unsafe { std::str::from_utf8_unchecked(&buf[..total_len]) };

        cr.set_font_size(layout.header_font_size * 0.8);
        let clock_cx = layout.canvas_width / 2.0;
        let clock_y = layout.header_font_size * 1.2;

        draw_label_centered(
            cr,
            clock_str,
            clock_cx,
            clock_y,
            0.0,
            0.0,
            0.0,
            0.7,
            8.0 * sc,
            4.0 * sc,
        );

        // --- FTB indicator ---
        if ftb {
            let r = &layout.pgm_rect;
            let ftb_cx = r.x + r.w / 2.0;
            let ftb_cy = r.y + r.h / 2.0;
            cr.set_font_size(layout.header_font_size * 2.0);
            draw_label_centered(
                cr,
                "FTB",
                ftb_cx,
                ftb_cy,
                0.0,
                0.0,
                0.8,
                0.8,
                12.0 * sc,
                6.0 * sc,
            );
        }
    }
}
