//! MPEG-TS segment timestamps on the TAMS flow timeline.
//!
//! The TAMS application note "Timing in MPEG-TS" (0002) makes the PTS and DTS
//! of an MPEG-TS segment the flow's timestamp at 90 kHz, modulo 2^33, and the
//! segment's `ts_offset` the last time the 33-bit counter wrapped: flow time
//! is object time plus `ts_offset`. A reader can then place the segment's
//! frames on the timeline from the file alone, and with `ts_offset` also when
//! the timestamps have wrapped.
//!
//! `mpegtsmux` writes the running time of each buffer (plus a base of its own
//! that this module does not need to know). A segment file is therefore
//! rewritten once the muxer has finished it: the first PES packet of the
//! reference stream gets the segment's start as its PTS, and the same shift
//! (modulo 2^33) goes to every PTS, DTS and PCR in the file, so the streams
//! keep their distances to each other and each PCR stays before the DTS it
//! belongs to. Arithmetic is modulo 2^33 throughout: a DTS before the PTS of
//! a B-frame that falls below zero wraps to just under 2^33, as in any
//! MPEG-TS stream that crosses the rollover.
//!
//! The rewrite runs on the segment finisher's thread, never on a streaming
//! thread, and needs no GStreamer.

use std::path::Path;

/// MPEG-TS packet size.
const PACKET: usize = 188;

/// Timestamps are 33 bits at 90 kHz.
const MASK: u64 = (1 << 33) - 1;

/// One rollover of the 33-bit counter, in 90 kHz ticks.
const MODULUS: u64 = 1 << 33;

const TICKS_PER_SEC: u128 = 90_000;
const NS_PER_SEC: u128 = 1_000_000_000;

/// Why a segment file could not be rebased.
#[derive(Debug, PartialEq, Eq)]
pub enum RebaseError {
    /// Not a whole number of 188-byte packets that start with 0x47.
    NotMpegTs,
    /// No PES packet with a PTS: there is nothing to rebase.
    NoTimestamps,
    Io(String),
}

impl std::fmt::Display for RebaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotMpegTs => write!(f, "not an MPEG-TS file"),
            Self::NoTimestamps => write!(f, "no PES packet with a PTS"),
            Self::Io(e) => write!(f, "{}", e),
        }
    }
}

/// The flow time `tai_ns` in 90 kHz ticks, rounded, not wrapped.
fn flow_ticks(tai_ns: u64) -> u64 {
    let t = (tai_ns as u128 * TICKS_PER_SEC + NS_PER_SEC / 2) / NS_PER_SEC;
    u64::try_from(t).unwrap_or(u64::MAX)
}

/// The PTS a segment that starts at `tai_ns` (TAI, nanoseconds) has for its
/// first frame: the flow time at 90 kHz modulo 2^33.
pub fn start_pts(tai_ns: u64) -> u64 {
    flow_ticks(tai_ns) & MASK
}

/// The `ts_offset` of a segment that starts at `tai_ns`, in nanoseconds: the
/// last rollover of the 33-bit counter at or before the start. A segment that
/// runs across the next rollover keeps this one.
pub fn ts_offset_ns(tai_ns: u64) -> i64 {
    let rollovers = (flow_ticks(tai_ns) >> 33) as u128;
    let ticks = rollovers * MODULUS as u128;
    let ns = (ticks * NS_PER_SEC + TICKS_PER_SEC / 2) / TICKS_PER_SEC;
    i64::try_from(ns).unwrap_or(i64::MAX)
}

/// Whether a PES stream id has no optional header (and so no timestamps).
fn bare_stream_id(id: u8) -> bool {
    matches!(id, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF)
}

fn pid(pkt: &[u8]) -> u16 {
    ((pkt[1] as u16 & 0x1f) << 8) | pkt[2] as u16
}

/// Where the PTS of the PES packet that starts in `pkt` begins (and whether a
/// DTS follows it), `None` when no PES packet starts here or it has none.
fn pes_timestamps(pkt: &[u8]) -> Option<(usize, bool)> {
    // payload_unit_start_indicator, and a payload.
    if pkt[1] & 0x40 == 0 || pkt[3] & 0x10 == 0 {
        return None;
    }
    let mut at = 4;
    if pkt[3] & 0x20 != 0 {
        at += 1 + pkt[4] as usize;
    }
    // Start code, stream id, length, two flag bytes, header length, PTS.
    if at + 14 > PACKET || pkt[at..at + 3] != [0, 0, 1] || bare_stream_id(pkt[at + 3]) {
        return None;
    }
    if pkt[at + 6] & 0xC0 != 0x80 {
        return None;
    }
    match pkt[at + 7] >> 6 {
        2 => Some((at + 9, false)),
        3 if at + 19 <= PACKET => Some((at + 9, true)),
        _ => None,
    }
}

/// Where the 6-byte PCR in `pkt` begins, `None` when it carries none.
fn pcr_at(pkt: &[u8]) -> Option<usize> {
    (pkt[3] & 0x20 != 0 && pkt[4] >= 7 && pkt[5] & 0x10 != 0).then_some(6)
}

fn read_ts(b: &[u8]) -> u64 {
    ((((b[0] as u64) >> 1) & 7) << 30)
        | ((b[1] as u64) << 22)
        | (((b[2] as u64) >> 1) << 15)
        | ((b[3] as u64) << 7)
        | ((b[4] as u64) >> 1)
}

/// Write `v` into the 5 bytes of a PTS or DTS, keeping its 4-bit prefix.
fn write_ts(b: &mut [u8], v: u64) {
    b[0] = (b[0] & 0xF0) | ((((v >> 30) & 7) as u8) << 1) | 1;
    b[1] = (v >> 22) as u8;
    b[2] = ((((v >> 15) & 0x7F) as u8) << 1) | 1;
    b[3] = (v >> 7) as u8;
    b[4] = (((v & 0x7F) as u8) << 1) | 1;
}

fn shift(v: u64, delta: u64) -> u64 {
    v.wrapping_add(delta) & MASK
}

/// Shift every PTS, DTS and PCR in `data`, a whole MPEG-TS file, by the same
/// number of ticks (modulo 2^33) so that the first PES packet of PID `pid_of`
/// (of any PID when `None`, or when `pid_of` has no PES packet) has the PTS
/// `first_pts`. Returns the PTS that packet had before. `data` is left as it
/// was on an error.
pub fn rebase(data: &mut [u8], pid_of: Option<u16>, first_pts: u64) -> Result<u64, RebaseError> {
    if !data.len().is_multiple_of(PACKET) || data.chunks(PACKET).any(|p| p[0] != 0x47) {
        return Err(RebaseError::NotMpegTs);
    }
    let first_of = |want: Option<u16>| {
        data.chunks(PACKET)
            .filter(|p| want.is_none_or(|w| pid(p) == w))
            .find_map(|p| pes_timestamps(p).map(|(at, _)| read_ts(&p[at..at + 5])))
    };
    // A file in which the reference stream has no packet (it was stopped
    // before the first one was written) starts at its first stream's PTS.
    let first = first_of(pid_of)
        .or_else(|| first_of(None))
        .ok_or(RebaseError::NoTimestamps)?;
    let delta = (first_pts & MASK).wrapping_add(MODULUS - first) & MASK;
    for pkt in data.chunks_mut(PACKET) {
        if let Some((at, has_dts)) = pes_timestamps(pkt) {
            let pts = shift(read_ts(&pkt[at..at + 5]), delta);
            write_ts(&mut pkt[at..at + 5], pts);
            if has_dts {
                let dts = shift(read_ts(&pkt[at + 5..at + 10]), delta);
                write_ts(&mut pkt[at + 5..at + 10], dts);
            }
        }
        if let Some(at) = pcr_at(pkt) {
            // 33-bit base, 6 reserved bits, 9-bit extension.
            let base = ((pkt[at] as u64) << 25)
                | ((pkt[at + 1] as u64) << 17)
                | ((pkt[at + 2] as u64) << 9)
                | ((pkt[at + 3] as u64) << 1)
                | ((pkt[at + 4] as u64) >> 7);
            let base = shift(base, delta);
            pkt[at] = (base >> 25) as u8;
            pkt[at + 1] = (base >> 17) as u8;
            pkt[at + 2] = (base >> 9) as u8;
            pkt[at + 3] = (base >> 1) as u8;
            pkt[at + 4] = (((base & 1) as u8) << 7) | (pkt[at + 4] & 0x7F);
        }
    }
    Ok(first)
}

/// How far into a file [`name_first_pcr`] looks: the packet it wants comes
/// right after the PAT and PMT.
const HEAD_PACKETS: usize = 64;

/// Move `mpegtsmux`'s first PCR-only packet from PID 0 to `pcr_pid`, in the
/// file at `path`. With a PCR PID of its own the muxer writes that one packet
/// before it has set the PID (docs/UPSTREAM_NOTES.md). A segment of a few
/// frames has no other PCR there, and `tsdemux` then gets no frame out of it.
/// A file with no such packet is left as it is.
pub fn name_first_pcr(path: &Path, pcr_pid: u16) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let mut head = Vec::new();
    (&file)
        .take((HEAD_PACKETS * PACKET) as u64)
        .read_to_end(&mut head)?;
    for (i, p) in head.as_chunks::<PACKET>().0.iter().enumerate() {
        if p[0] != 0x47 {
            break;
        }
        // PID 0, an adaptation field and no payload, with a PCR.
        if pid(p) == 0 && p[3] & 0x30 == 0x20 && pcr_at(p).is_some() {
            let [high, low] = pcr_pid.to_be_bytes();
            file.seek(SeekFrom::Start((i * PACKET + 1) as u64))?;
            file.write_all(&[(p[1] & 0xE0) | (high & 0x1F), low])?;
            break;
        }
    }
    Ok(())
}

/// Rebase the file at `path` so that it starts at the flow time `tai_start_ns`
/// (see [`rebase`]). The file is replaced whole, or left as it was.
pub fn rebase_file(path: &Path, pid_of: Option<u16>, tai_start_ns: u64) -> Result<(), RebaseError> {
    let io = |e: std::io::Error| RebaseError::Io(e.to_string());
    let mut data = std::fs::read(path).map_err(io)?;
    rebase(&mut data, pid_of, start_pts(tai_start_ns))?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".rebase");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, &data).map_err(io)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: u16 = 0x41;
    const AUDIO: u16 = 0x42;

    /// One TS packet that starts a PES packet with a PTS (and a DTS when
    /// given), padded with an adaptation field.
    fn pes(pid: u16, pts: u64, dts: Option<u64>) -> Vec<u8> {
        let mut p = vec![0u8; PACKET];
        p[0] = 0x47;
        p[1] = 0x40 | (pid >> 8) as u8;
        p[2] = pid as u8;
        // Adaptation field and payload; the adaptation field pads the packet.
        p[3] = 0x30;
        let header = if dts.is_some() { 10 } else { 5 };
        let pes_len = 9 + header;
        let af_len = PACKET - 5 - pes_len;
        p[4] = af_len as u8;
        p[5] = 0;
        let at = 5 + af_len;
        p[at..at + 4].copy_from_slice(&[0, 0, 1, 0xE0]);
        p[at + 6] = 0x80;
        p[at + 7] = if dts.is_some() { 0xC0 } else { 0x80 };
        p[at + 8] = header as u8;
        p[at + 9] = if dts.is_some() { 0x31 } else { 0x21 };
        write_ts(&mut p[at + 9..at + 14], pts);
        if let Some(d) = dts {
            p[at + 14] = 0x11;
            write_ts(&mut p[at + 14..at + 19], d);
        }
        p
    }

    /// A packet with a PCR and no payload.
    fn pcr(pid: u16, base: u64) -> Vec<u8> {
        let mut p = vec![0xFFu8; PACKET];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x20;
        p[4] = 183;
        p[5] = 0x10;
        p[6] = (base >> 25) as u8;
        p[7] = (base >> 17) as u8;
        p[8] = (base >> 9) as u8;
        p[9] = (base >> 1) as u8;
        p[10] = (((base & 1) as u8) << 7) | 0x7E;
        p[11] = 0;
        p
    }

    fn timestamps(data: &[u8]) -> Vec<(u16, u64, Option<u64>)> {
        data.chunks(PACKET)
            .filter_map(|p| {
                let (at, dts) = pes_timestamps(p)?;
                Some((
                    pid(p),
                    read_ts(&p[at..at + 5]),
                    dts.then(|| read_ts(&p[at + 5..at + 10])),
                ))
            })
            .collect()
    }

    fn pcrs(data: &[u8]) -> Vec<u64> {
        data.chunks(PACKET)
            .filter(|p| pcr_at(p).is_some())
            .map(|p| {
                ((p[6] as u64) << 25)
                    | ((p[7] as u64) << 17)
                    | ((p[8] as u64) << 9)
                    | ((p[9] as u64) << 1)
                    | ((p[10] as u64) >> 7)
            })
            .collect()
    }

    fn file(packets: Vec<Vec<u8>>) -> Vec<u8> {
        packets.concat()
    }

    /// A segment as `mpegtsmux` writes it: a base of an hour, video in decode
    /// order with B-frames (DTS before PTS), audio between.
    fn muxer_segment() -> Vec<u8> {
        let base = 3_600 * 90_000;
        file(vec![
            pcr(VIDEO, base - 9_000),
            // I-frame, P-frame, then the B-frames shown before the P-frame.
            pes(VIDEO, base + 7_200, Some(base)),
            pes(AUDIO, base + 1_000, None),
            pes(VIDEO, base + 14_400, Some(base + 3_600)),
            pes(VIDEO, base + 9_000, Some(base + 7_200)),
            pcr(VIDEO, base + 4_000),
        ])
    }

    #[test]
    fn the_first_video_pts_becomes_the_start_and_the_rest_keeps_its_distances() {
        let mut data = muxer_segment();
        let was = rebase(&mut data, Some(VIDEO), 1_000_000).unwrap();
        assert_eq!(was, 3_600 * 90_000 + 7_200);
        let ts = timestamps(&data);
        assert_eq!(ts[0], (VIDEO, 1_000_000, Some(1_000_000 - 7_200)));
        // The audio is 6 200 ticks before the first video PTS, as it was.
        assert_eq!(ts[1], (AUDIO, 1_000_000 - 6_200, None));
        assert_eq!(ts[2], (VIDEO, 1_000_000 + 7_200, Some(1_000_000 - 3_600)));
        // PCR moves with them: it is still 9 000 ticks before the first DTS.
        assert_eq!(
            pcrs(&data),
            [1_000_000 - 7_200 - 9_000, 1_000_000 - 7_200 + 4_000]
        );
    }

    /// A segment that starts just past a rollover: the DTS of the first
    /// frames and the PCR are below zero and wrap to just under 2^33.
    #[test]
    fn a_dts_below_zero_wraps_instead_of_underflowing() {
        let mut data = muxer_segment();
        rebase(&mut data, Some(VIDEO), 1_800).unwrap();
        let ts = timestamps(&data);
        assert_eq!(ts[0].1, 1_800);
        assert_eq!(ts[0].2, Some(MODULUS - 5_400));
        assert_eq!(ts[1].1, MODULUS - 4_400);
        assert_eq!(pcrs(&data)[0], MODULUS - 5_400 - 9_000);
        // Every value stays inside 33 bits.
        assert!(ts
            .iter()
            .all(|(_, p, d)| *p < MODULUS && d.is_none_or(|d| d < MODULUS)));
    }

    /// A segment that starts just before a rollover wraps in the middle.
    #[test]
    fn a_segment_that_crosses_a_rollover_wraps_inside() {
        let mut data = muxer_segment();
        rebase(&mut data, Some(VIDEO), MODULUS - 3_600).unwrap();
        let ts = timestamps(&data);
        assert_eq!(ts[0].1, MODULUS - 3_600);
        // 7 200 ticks later: past the rollover.
        assert_eq!(ts[2].1, 3_600);
    }

    #[test]
    fn the_reference_pid_is_the_one_asked_for() {
        let mut data = muxer_segment();
        // Audio first: its PTS (1 000 after the base) becomes the start.
        let was = rebase(&mut data, Some(AUDIO), 500).unwrap();
        assert_eq!(was, 3_600 * 90_000 + 1_000);
        assert_eq!(timestamps(&data)[1].1, 500);
    }

    #[test]
    fn a_file_without_the_reference_stream_starts_at_its_first_stream() {
        let mut data = file(vec![pes(AUDIO, 3_000, None), pes(AUDIO, 4_920, None)]);
        assert_eq!(rebase(&mut data, Some(VIDEO), 100), Ok(3_000));
        assert_eq!(timestamps(&data)[1].1, 2_020);
    }

    #[test]
    fn a_file_that_is_not_mpeg_ts_is_left_alone() {
        let mut data = muxer_segment();
        data.push(0);
        let before = data.clone();
        assert_eq!(rebase(&mut data, None, 0), Err(RebaseError::NotMpegTs));
        assert_eq!(data, before);
        let mut none = file(vec![pcr(VIDEO, 5)]);
        assert_eq!(rebase(&mut none, None, 0), Err(RebaseError::NoTimestamps));
    }

    #[test]
    fn the_start_is_the_flow_time_at_90_khz_and_the_offset_the_last_rollover() {
        // The time of the n-th rollover, in nanoseconds.
        let roll = |n: u128| ((n * MODULUS as u128 * NS_PER_SEC + 45_000) / TICKS_PER_SEC) as u64;
        // About what TAI is now: a rollover every 26.5 hours.
        let k = 18_500u128;
        // Half a second past a rollover: 45 000 ticks.
        let start = roll(k) + 500_000_000;
        assert_eq!(start_pts(start), 45_000);
        let off = ts_offset_ns(start);
        assert_eq!(off, roll(k) as i64);
        // The PTS and the offset give the start back, to a tick.
        let back = off as i128 + start_pts(start) as i128 * 1_000_000_000 / 90_000;
        assert!(
            (back - start as i128).abs() <= 1_000_000_000 / 90_000,
            "{}",
            back
        );
        // A start just before the next rollover keeps the offset of the last one.
        let before = roll(k + 1) - 1_000_000_000;
        assert_eq!(ts_offset_ns(before), off);
        assert_eq!(start_pts(before), MODULUS - 90_000);
        // Before the first rollover there is none to add.
        assert_eq!(ts_offset_ns(10_000_000_000), 0);
    }

    #[test]
    fn the_first_pcr_of_pid_0_moves_to_the_pcr_pid_and_nothing_else_changes() {
        let dir = std::env::temp_dir().join(format!("strom-pcr-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("seg.ts");
        let written = file(vec![
            pes(AUDIO, 1_000, None),
            pcr(0, 5),
            pes(VIDEO, 7_200, None),
        ]);
        std::fs::write(&path, &written).unwrap();
        name_first_pcr(&path, 0x100).unwrap();
        let mut expected = written;
        expected[PACKET + 1] = 0x01;
        expected[PACKET + 2] = 0x00;
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_is_rebased_in_place_to_the_start_of_its_segment() {
        let dir = std::env::temp_dir().join(format!("strom-rebase-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("seg.ts");
        std::fs::write(&path, muxer_segment()).unwrap();
        // One second past TAI zero: PTS 90 000.
        rebase_file(&path, Some(VIDEO), 1_000_000_000).unwrap();
        let ts = timestamps(&std::fs::read(&path).unwrap());
        assert_eq!(ts[0].1, 90_000);
        assert!(!dir.join("seg.ts.rebase").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
