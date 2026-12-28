//! Blending of NV12 pictures in system memory on the CPU, and fitting one
//! picture size into another for it. Frames in GL or CUDA memory are blended
//! and fitted in GL instead (see [`super::video_gl`]).

use super::video_transition::{Blend, Composite, Rgb};
use gstreamer as gst;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use strom_types::replay::ReplayWipeDirection;

/// `rgb` as the Y, U and V of pictures in `info`'s colorimetry.
pub fn yuv(rgb: Rgb, info: &gst_video::VideoInfo) -> [u8; 3] {
    let colorimetry = info.colorimetry();
    let (kr, kb) = if colorimetry.matrix() == gst_video::VideoColorMatrix::Bt601 {
        (0.299, 0.114)
    } else {
        (0.2126, 0.0722)
    };
    let full = colorimetry.range() == gst_video::VideoColorRange::Range0_255;
    let [r, g, b] = rgb.map(|c| c as f64 / 255.0);
    let y = kr * r + (1.0 - kr - kb) * g + kb * b;
    let (cb, cr) = ((b - y) / (2.0 - 2.0 * kb), (r - y) / (2.0 - 2.0 * kr));
    let (lo, span, chroma) = if full {
        (0.0, 255.0, 255.0)
    } else {
        (16.0, 219.0, 224.0)
    };
    [lo + span * y, 128.0 + chroma * cb, 128.0 + chroma * cr]
        .map(|v| v.round().clamp(0.0, 255.0) as u8)
}

/// `a` towards `b` by `t` (0 to 1).
fn lerp(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t).round() as u8
}

/// Where a picture lies in a picture of another size, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// The largest centred area of `to` with the display proportions of `from`
/// (pixel aspect ratios counted), on even pixels so that no NV12 chroma pair
/// is split.
pub fn fitted_rect(from: &gst_video::VideoInfo, to: &gst_video::VideoInfo) -> Rect {
    let (from_par, to_par) = (from.par(), to.par());
    let term = |v: i32| v.max(1) as u128;
    // The width to height the picture has in pixels of `to`: `w / h`.
    let w = from.width() as u128 * term(from_par.numer()) * term(to_par.denom());
    let h = from.height() as u128 * term(from_par.denom()) * term(to_par.numer());
    let (width, height) = (to.width() as u128, to.height() as u128);
    // `n / d` to the nearest even number of pixels, within `full`.
    let even = |n: u128, d: u128, full: u128| {
        let v = (n + d / 2) / d.max(1);
        if v >= full {
            full as usize
        } else {
            ((v + 1) & !1).clamp(2, full.max(2)) as usize
        }
    };
    let (fit_width, fit_height) = if w * height >= h * width {
        (width as usize, even(width * h, w, height))
    } else {
        (even(height * w, h, width), height as usize)
    };
    Rect {
        x: ((width as usize).saturating_sub(fit_width) / 2) & !1,
        y: ((height as usize).saturating_sub(fit_height) / 2) & !1,
        width: fit_width,
        height: fit_height,
    }
}

/// For each of `to` samples, the two of `from` samples it lies between and
/// the share of the second.
fn taps(from: usize, to: usize) -> Vec<(usize, usize, f32)> {
    let last = from.saturating_sub(1);
    (0..to)
        .map(|i| {
            let at = ((i as f32 + 0.5) * from as f32 / to as f32 - 0.5).clamp(0.0, last as f32);
            let low = at as usize;
            (low, (low + 1).min(last), at - low as f32)
        })
        .collect()
}

/// `picture` (NV12 in `from`'s layout) as a picture in `to`'s: scaled
/// (bilinear) into [`fitted_rect`], with black borders around it.
pub fn fit(
    picture: &gst::BufferRef,
    from: &gst_video::VideoInfo,
    to: &gst_video::VideoInfo,
) -> Result<gst::Buffer, String> {
    let nv12 = gst_video::VideoFormat::Nv12;
    if from.format() != nv12 || to.format() != nv12 {
        return Err(format!("cannot fit {} pictures", from.format().to_str()));
    }
    let src = gst_video::VideoFrameRef::from_buffer_ref_readable(picture, from)
        .map_err(|_| "a picture cannot be read".to_string())?;
    let out = gst::Buffer::with_size(to.size()).map_err(|e| e.to_string())?;
    let mut out = gst_video::VideoFrame::from_buffer_writable(out, to)
        .map_err(|_| "no picture to write".to_string())?;
    let rect = fitted_rect(from, to);
    let black = yuv([0, 0, 0], to);
    for plane in 0..2u32 {
        // In samples of the plane: NV12's second one has a U and V pair for
        // each 2 by 2 pixels.
        let (step, channels) = if plane == 0 { (1, 1) } else { (2, 2) };
        let src_stride = src.plane_stride()[plane as usize] as usize;
        let data = src.plane_data(plane).map_err(|e| e.to_string())?;
        let stride = out.plane_stride()[plane as usize] as usize;
        let dst = out.plane_data_mut(plane).map_err(|e| e.to_string())?;
        let width = (to.width() as usize).div_ceil(step);
        for y in 0..(to.height() as usize).div_ceil(step) {
            let line = &mut dst[y * stride..y * stride + width * channels];
            for (x, o) in line.iter_mut().enumerate() {
                *o = if plane == 0 {
                    black[0]
                } else {
                    black[1 + x % 2]
                };
            }
        }
        let columns = taps(
            (from.width() as usize).div_ceil(step),
            rect.width.div_ceil(step),
        );
        let rows = taps(
            (from.height() as usize).div_ceil(step),
            rect.height.div_ceil(step),
        );
        for (y, &(y0, y1, fy)) in rows.iter().enumerate() {
            let start = (rect.y / step + y) * stride + rect.x / step * channels;
            let line = &mut dst[start..start + columns.len() * channels];
            for (x, &(x0, x1, fx)) in columns.iter().enumerate() {
                for c in 0..channels {
                    let at = |row: usize, col: usize| data[row * src_stride + col * channels + c];
                    let top = lerp(at(y0, x0), at(y0, x1), fx);
                    let bottom = lerp(at(y1, x0), at(y1, x1), fx);
                    line[x * channels + c] = lerp(top, bottom, fy);
                }
            }
        }
    }
    Ok(out.into_buffer())
}

/// The picture `op` makes of `first` and `second`, both NV12 in `info`'s
/// layout. `second` is read only when `op` blends.
pub fn blend(
    first: &gst::BufferRef,
    second: &gst::BufferRef,
    info: &gst_video::VideoInfo,
    op: &Composite,
) -> Result<gst::Buffer, String> {
    if info.format() != gst_video::VideoFormat::Nv12 {
        return Err(format!("cannot blend {} pictures", info.format().to_str()));
    }
    let map = |b| {
        gst_video::VideoFrameRef::from_buffer_ref_readable(b, info)
            .map_err(|_| "a picture cannot be read".to_string())
    };
    let (a, b) = (map(first)?, map(second)?);
    let out = gst::Buffer::with_size(info.size()).map_err(|e| e.to_string())?;
    let mut out = gst_video::VideoFrame::from_buffer_writable(out, info)
        .map_err(|_| "no picture to write".to_string())?;
    let tints = op.tints.map(|t| t.map(|(c, v)| (yuv(c, info), v)));
    let width = info.width() as usize;
    let height = info.height() as usize;
    for plane in 0..2u32 {
        // NV12: the second plane is half the height, U and V side by side.
        let (rows, row) = if plane == 0 {
            (height, width)
        } else {
            (height.div_ceil(2), width.div_ceil(2) * 2)
        };
        let stride = |f: &gst_video::VideoFrameRef<&gst::BufferRef>| {
            f.plane_stride()[plane as usize] as usize
        };
        let (sa, sb) = (stride(&a), stride(&b));
        let so = out.plane_stride()[plane as usize] as usize;
        let da = a.plane_data(plane).map_err(|e| e.to_string())?;
        let db = b.plane_data(plane).map_err(|e| e.to_string())?;
        let dst = out.plane_data_mut(plane).map_err(|e| e.to_string())?;
        for y in 0..rows {
            let line = &mut dst[y * so..y * so + row];
            line.copy_from_slice(&da[y * sa..y * sa + row]);
            let other = &db[y * sb..y * sb + row];
            match op.blend {
                None => {}
                Some(Blend::Mix(t)) => {
                    for (o, n) in line.iter_mut().zip(other) {
                        *o = lerp(*o, *n, t);
                    }
                }
                Some(Blend::Wipe(t, direction)) => {
                    // On an even column, so a chroma pair is not split.
                    let edge = ((t * width as f32 / 2.0).round() as usize * 2).min(row);
                    let span = match direction {
                        ReplayWipeDirection::LeftToRight => 0..edge,
                        ReplayWipeDirection::RightToLeft => row - edge..row,
                    };
                    line[span.clone()].copy_from_slice(&other[span]);
                }
            }
            for (color, amount) in tints.iter().flatten() {
                for (x, o) in line.iter_mut().enumerate() {
                    let c = if plane == 0 {
                        color[0]
                    } else {
                        color[1 + x % 2]
                    };
                    *o = lerp(*o, c, *amount);
                }
            }
        }
    }
    Ok(out.into_buffer())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> gst_video::VideoInfo {
        gst::init().unwrap();
        gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, 16, 8)
            .build()
            .unwrap()
    }

    fn flat(info: &gst_video::VideoInfo, v: u8) -> gst::Buffer {
        gst::Buffer::from_mut_slice(vec![v; info.size()])
    }

    fn luma_row(b: &gst::Buffer) -> Vec<u8> {
        b.map_readable().unwrap()[..16].to_vec()
    }

    #[test]
    fn a_wipe_moves_the_way_it_is_told() {
        let info = info();
        let (a, b) = (flat(&info, 40), flat(&info, 200));
        for (direction, new_left) in [
            (ReplayWipeDirection::LeftToRight, true),
            (ReplayWipeDirection::RightToLeft, false),
        ] {
            let op = Composite {
                blend: Some(Blend::Wipe(0.25, direction)),
                ..Default::default()
            };
            let row = luma_row(&blend(&a, &b, &info, &op).unwrap());
            let (first, last) = if new_left { (200, 40) } else { (40, 200) };
            assert_eq!((row[0], row[15]), (first, last), "{direction:?}");
            assert_eq!(row.iter().filter(|v| **v == 200).count(), 4);
        }
    }

    fn sized(width: u32, height: u32) -> gst_video::VideoInfo {
        gst::init().unwrap();
        gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, width, height)
            .build()
            .unwrap()
    }

    #[test]
    fn a_picture_is_fitted_with_its_proportions_kept() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        for (from, to, want) in [
            // Same proportions: all of it.
            ((640, 480), (320, 240), rect(0, 0, 320, 240)),
            // Wider: borders above and below.
            ((640, 360), (320, 240), rect(0, 30, 320, 180)),
            // Narrower: borders left and right.
            ((320, 240), (640, 360), rect(80, 0, 480, 360)),
        ] {
            let got = fitted_rect(&sized(from.0, from.1), &sized(to.0, to.1));
            assert_eq!(got, want, "{from:?} into {to:?}");
        }
    }

    #[test]
    fn a_fitted_picture_has_black_borders() {
        let (from, to) = (sized(16, 8), sized(16, 16));
        let out = fit(&flat(&from, 200), &from, &to).unwrap();
        let map = out.map_readable().unwrap();
        // Luma rows 0 to 3 and 12 to 15 are border, 4 to 11 the picture.
        for (row, want) in [(0, 16), (3, 16), (4, 200), (11, 200), (12, 16), (15, 16)] {
            assert_eq!(map[row * 16 + 8], want, "luma row {row}");
        }
        // The chroma plane: rows 0 and 1 are border, 2 to 5 the picture.
        for (row, want) in [(1, 128), (2, 200), (5, 200), (6, 128)] {
            let at = 16 * 16 + row * 16;
            assert_eq!((map[at], map[at + 1]), (want, want), "chroma row {row}");
        }
    }

    #[test]
    fn a_mix_and_a_tint_give_the_shares_asked_for() {
        let info = info();
        let (a, b) = (flat(&info, 40), flat(&info, 200));
        let mix = Composite {
            blend: Some(Blend::Mix(0.25)),
            ..Default::default()
        };
        assert_eq!(luma_row(&blend(&a, &b, &info, &mix).unwrap())[0], 80);
        let white = Composite {
            tints: [Some(([255, 255, 255], 1.0)), None],
            ..Default::default()
        };
        assert_eq!(luma_row(&blend(&a, &a, &info, &white).unwrap())[0], 235);
    }
}
