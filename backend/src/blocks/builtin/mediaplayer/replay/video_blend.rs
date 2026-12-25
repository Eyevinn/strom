//! Blending of NV12 pictures in system memory on the CPU. Frames in GL or
//! CUDA memory are blended in GL instead (see [`super::video_gl`]).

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
