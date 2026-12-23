//! Keeps `tsdemux` from moving the timestamps behind a hole in an object's PCR.
//!
//! A muxer that writes the PCR only along with video leaves a hole in it where
//! frames are missing. Past about half a second `tsdemux` estimates the time
//! again from there, and everything after the hole, picture and sound, comes
//! out early (#1666, `docs/UPSTREAM_NOTES.md`). While the clock is one and the
//! same through the object, its first PCR places every timestamp, so the later
//! ones are cleared before the object is demuxed.

use std::collections::HashMap;
use std::sync::Arc;

use super::source::local::MAX_SEGMENT_NS;

const PACKET: usize = 188;

/// The PCR base is a 33-bit counter at 90 kHz.
const PCR_WRAP: u64 = 1 << 33;

/// The shortest step between two PCRs that counts as a hole, under the half
/// second at which `tsdemux` acts.
const HOLE: u64 = 90_000 * 2 / 5;

/// A longer step is not missing media: no segment is that long.
const LONGEST_HOLE: u64 = MAX_SEGMENT_NS as u64 / 1_000_000_000 * 90_000;

/// The MPEG-TS object `bytes`, with every PCR but the first of its PID cleared
/// if there is a hole in its PCR. An object with no hole, or whose clock steps
/// back, jumps further than a segment is long or is flagged discontinuous, is
/// returned as it is.
pub(super) fn bridge_pcr_holes(bytes: Arc<Vec<u8>>) -> Arc<Vec<u8>> {
    let Some(later) = later_pcrs_over_a_hole(&bytes) else {
        return bytes;
    };
    let mut out = bytes.to_vec();
    for at in later {
        clear_pcr(&mut out[at..at + PACKET]);
    }
    Arc::new(out)
}

/// Where the packets with a PCR other than the first of their PID start, if
/// the clock is continuous and has a hole.
fn later_pcrs_over_a_hole(ts: &[u8]) -> Option<Vec<usize>> {
    let mut last: HashMap<u16, u64> = HashMap::new();
    let mut later = Vec::new();
    let mut hole = false;
    for (i, p) in ts.as_chunks::<PACKET>().0.iter().enumerate() {
        if p[0] != 0x47 {
            return None;
        }
        // An adaptation field with its flags.
        let len = usize::from(p[4]);
        if p[3] & 0x20 == 0 || len == 0 || len > PACKET - 5 {
            continue;
        }
        let pid = u16::from_be_bytes([p[1] & 0x1f, p[2]]);
        let flags = p[5];
        // A new time base: `tsdemux` needs the PCRs to follow it.
        if flags & 0x80 != 0 && last.contains_key(&pid) {
            return None;
        }
        // PCR_flag, and room for the six bytes of it.
        if flags & 0x10 == 0 || len < 7 {
            continue;
        }
        let base = p[6..11].iter().fold(0u64, |v, &b| (v << 8) | u64::from(b)) >> 7;
        if let Some(prev) = last.insert(pid, base) {
            // A step back shows as a step of almost the whole counter.
            let step = (base + PCR_WRAP - prev) % PCR_WRAP;
            if step > LONGEST_HOLE {
                return None;
            }
            hole |= step > HOLE;
            later.push(i * PACKET);
        }
    }
    hole.then_some(later)
}

/// Take the PCR out of a packet's adaptation field: the fields after it move
/// up, and stuffing takes its place at the end.
fn clear_pcr(p: &mut [u8]) {
    let end = 5 + usize::from(p[4]);
    p[5] &= !0x10;
    p.copy_within(12..end, 6);
    p[end - 6..end].fill(0xff);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packet of PID 65 with a PCR at `base`, an OPCR after it (bytes 1 to
    /// 6), two bytes of stuffing and a payload of 0xab.
    fn packet(base: u64, flags: u8) -> Vec<u8> {
        let mut p = vec![0x47, 0x00, 65, 0x30, 15, 0x18 | flags];
        p.extend_from_slice(&((base << 15) | 0x7e00).to_be_bytes()[2..]);
        p.extend_from_slice(&[1, 2, 3, 4, 5, 6, 0xff, 0xff]);
        p.resize(PACKET, 0xab);
        p
    }

    fn stream(bases: &[u64]) -> Arc<Vec<u8>> {
        Arc::new(bases.iter().flat_map(|&b| packet(b, 0)).collect())
    }

    /// 40 ms steps at 90 kHz, one of them over a hole of 520 ms, running over
    /// the counter's wrap.
    const HOLED: [u64; 4] = [PCR_WRAP - 3600, 0, 46_800, 50_400];

    #[test]
    fn a_hole_leaves_only_the_first_pcr() {
        let ts = stream(&HOLED);
        let got = bridge_pcr_holes(Arc::clone(&ts));
        assert_eq!(got.len(), ts.len());
        assert_eq!(got[..PACKET], ts[..PACKET]);
        for (new, old) in got.chunks(PACKET).zip(ts.chunks(PACKET)).skip(1) {
            assert_eq!(new[..5], old[..5]);
            // The OPCR flag stays, the PCR flag goes.
            assert_eq!(new[5], 0x08);
            assert_eq!(new[6..12], [1, 2, 3, 4, 5, 6]);
            assert_eq!(new[12..20], [0xff; 8]);
            assert_eq!(new[20..], old[20..]);
        }
    }

    #[test]
    fn an_object_with_no_hole_or_another_clock_is_not_touched() {
        let flagged: Vec<u8> = HOLED
            .iter()
            .enumerate()
            .flat_map(|(i, &b)| packet(b, if i == 3 { 0x80 } else { 0 }))
            .collect();
        for ts in [
            // No hole.
            stream(&[0, 3600, 7200]),
            // A step back after the hole.
            stream(&[0, 46_800, 3600]),
            // A jump longer than any segment.
            stream(&[0, 46_800, 46_800 + LONGEST_HOLE + 1]),
            // A new time base.
            Arc::new(flagged),
            // Not MPEG-TS.
            Arc::new(vec![0; 2 * PACKET]),
        ] {
            assert!(Arc::ptr_eq(&ts, &bridge_pcr_holes(Arc::clone(&ts))));
        }
    }
}
