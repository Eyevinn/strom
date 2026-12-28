//! Keeps `tsdemux` from moving the timestamps behind a hole in the PCR.
//!
//! A muxer that writes the PCR only along with video leaves a hole in it where
//! frames are missing. Past about half a second `tsdemux` estimates the time
//! again from there, and everything after the hole, picture and sound, comes
//! out early (#1666, `docs/UPSTREAM_NOTES.md`). While the clock is one and the
//! same, its first PCR places every timestamp, so the later ones are cleared
//! before the data is demuxed. Replay does it to a whole object
//! ([`bridge_pcr_holes`]), a playlist that plays once to its source as it is
//! read ([`StreamClearer`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

use super::replay::source::local::MAX_SEGMENT_NS;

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
        let base = pcr_base(&p[6..11]);
        if let Some(prev) = last.insert(pid, base) {
            let step = pcr_step(prev, base);
            if step > LONGEST_HOLE {
                return None;
            }
            hole |= step > HOLE;
            later.push(i * PACKET);
        }
    }
    hole.then_some(later)
}

/// The PCR base in the first five bytes of a PCR field.
fn pcr_base(field: &[u8]) -> u64 {
    field.iter().fold(0u64, |v, &b| (v << 8) | u64::from(b)) >> 7
}

/// From `prev` to `base` on the counter. A step back shows as a step of
/// almost the whole counter.
fn pcr_step(prev: u64, base: u64) -> u64 {
    (base + PCR_WRAP - prev) % PCR_WRAP
}

/// Take the PCR out of a packet's adaptation field: the fields after it move
/// up, and stuffing takes its place at the end.
fn clear_pcr(p: &mut [u8]) {
    let end = 5 + usize::from(p[4]);
    p[5] &= !0x10;
    p.copy_within(12..end, 6);
    p[end - 6..end].fill(0xff);
}

/// The bytes of a packet that say whether and how to clear it: its header,
/// the adaptation field's length and flags, and the PCR.
const HEADER: usize = 12;

/// How many PIDs with a PCR are followed. Those beyond are left as they are.
const CLOCKS: usize = 16;

/// No PID, offset or PCR yet.
const NO_PID: u32 = u32::MAX;
const NONE: u64 = u64::MAX;

/// What is known of one PID's PCR.
struct PidClock {
    pid: AtomicU32,
    /// Offset of the first packet seen with a PCR.
    first_at: AtomicU64,
    /// The last PCR base read in this stretch of the source.
    last: AtomicU64,
    /// The next PCR starts a new time base.
    keep_next: AtomicBool,
}

/// Clears every PCR but the first of its PID in 188-byte MPEG-TS, buffer by
/// buffer as a demuxer reads it, in place and without allocating or locking.
///
/// The PCR that starts a new time base is kept too: one flagged discontinuous,
/// or one a step back or a jump from the one before. A buffer may end inside
/// a packet, and the bytes before the end are then already on their way. So
/// the adaptation field behind the flags is all stuffed rather than moved up
/// (an OPCR, splice countdown, private data or extension goes with the PCR;
/// the player uses none of them), and where the end falls between the flags
/// and the PCR's value, a step shows too late to keep that PCR, and the next
/// one is kept instead.
///
/// Reading offset 0 starts over. Input without the sync byte where a packet
/// should start is not 188-byte TS, and is left alone from there on.
///
/// One thread at a time calls [`Self::clear`]: the demuxer's sink pad is fed
/// by one streaming thread. The atomics only make that shareable with a probe.
pub(super) struct StreamClearer {
    /// Where the next buffer starts if the read goes on.
    next: AtomicU64,
    /// The start of the packet the last buffer ended in, as the source has it.
    head: [AtomicU8; HEADER],
    /// How many bytes of `head` are that packet's.
    held: AtomicUsize,
    /// That packet's PCR is being cleared.
    clearing: AtomicBool,
    not_ts: AtomicBool,
    clocks: [PidClock; CLOCKS],
}

impl Default for StreamClearer {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(0),
            head: std::array::from_fn(|_| AtomicU8::new(0)),
            held: AtomicUsize::new(0),
            clearing: AtomicBool::new(false),
            not_ts: AtomicBool::new(false),
            clocks: std::array::from_fn(|_| PidClock {
                pid: AtomicU32::new(NO_PID),
                first_at: AtomicU64::new(NONE),
                last: AtomicU64::new(NONE),
                keep_next: AtomicBool::new(false),
            }),
        }
    }
}

impl StreamClearer {
    /// Clear `data`, which starts at byte `offset` of the source; `None` for
    /// right after the buffer before.
    pub(super) fn clear(&self, offset: Option<u64>, data: &mut [u8]) {
        let next = self.next.load(Ordering::Relaxed);
        let at = offset.unwrap_or(next);
        if at == 0 {
            self.start_over();
        } else if at != next {
            self.lose_place();
        }
        self.next.store(at + data.len() as u64, Ordering::Relaxed);
        if self.not_ts.load(Ordering::Relaxed) {
            return;
        }
        // The bytes of a packet that started before this buffer.
        let lead = (PACKET - (at % PACKET as u64) as usize) % PACKET;
        // All sync bytes first, so that input which is not TS is not touched.
        if data.iter().skip(lead).step_by(PACKET).any(|&b| b != 0x47) {
            self.not_ts.store(true, Ordering::Relaxed);
            return;
        }
        let (rest, packets) = data.split_at_mut(lead.min(data.len()));
        if !rest.is_empty() {
            let pos = PACKET - lead;
            // Only of a packet whose start was seen.
            if self.held.load(Ordering::Relaxed) == pos.min(HEADER) {
                self.packet(at - pos as u64, pos, rest);
            }
        }
        let mut start = at + lead as u64;
        for part in packets.chunks_mut(PACKET) {
            self.packet(start, 0, part);
            start += PACKET as u64;
        }
    }

    fn start_over(&self) {
        self.lose_place();
        self.not_ts.store(false, Ordering::Relaxed);
        for clock in &self.clocks {
            clock.pid.store(NO_PID, Ordering::Relaxed);
            clock.first_at.store(NONE, Ordering::Relaxed);
        }
    }

    /// The read goes on elsewhere: what came just before says nothing about
    /// what comes now.
    fn lose_place(&self) {
        self.held.store(0, Ordering::Relaxed);
        self.clearing.store(false, Ordering::Relaxed);
        for clock in &self.clocks {
            clock.last.store(NONE, Ordering::Relaxed);
            clock.keep_next.store(false, Ordering::Relaxed);
        }
    }

    /// The clock of `pid`, taking a free one if it has none.
    fn clock(&self, pid: u16) -> Option<&PidClock> {
        self.clocks.iter().find(|clock| {
            let held = clock.pid.load(Ordering::Relaxed);
            if held == NO_PID {
                clock.pid.store(u32::from(pid), Ordering::Relaxed);
            }
            held == NO_PID || held == u32::from(pid)
        })
    }

    /// Whether to keep the PCR of the packet at `start`. `base` is its value,
    /// where this buffer reaches it.
    fn keep(clock: &PidClock, start: u64, flagged: bool, base: Option<u64>) -> bool {
        let first = start <= clock.first_at.load(Ordering::Relaxed);
        if first {
            clock.first_at.store(start, Ordering::Relaxed);
        }
        let announced = clock.keep_next.swap(false, Ordering::Relaxed);
        let last = clock.last.load(Ordering::Relaxed);
        let stepped = base.is_some_and(|base| last != NONE && pcr_step(last, base) > LONGEST_HOLE);
        first || flagged || announced || stepped
    }

    /// `part` holds the bytes from `pos` on of the packet at `start`.
    fn packet(&self, start: u64, pos: usize, part: &mut [u8]) {
        let end = pos + part.len();
        // The header as the source has it, from this buffer and the one before.
        let mut header = [0u8; HEADER];
        for (i, (byte, held)) in header.iter_mut().zip(&self.head).enumerate() {
            if i >= pos && i < end {
                *byte = part[i - pos];
                held.store(*byte, Ordering::Relaxed);
            } else {
                *byte = held.load(Ordering::Relaxed);
            }
        }
        self.held.store(end.min(HEADER), Ordering::Relaxed);
        // Nothing to say or change before the flags.
        if end <= 5 {
            return;
        }
        let len = usize::from(header[4]);
        let adaptation = header[3] & 0x20 != 0 && len != 0 && len <= PACKET - 5;
        let pid = u16::from_be_bytes([header[1] & 0x1f, header[2]]);
        let flags = header[5];
        let has_pcr = adaptation && flags & 0x10 != 0 && len >= 7;
        let value = (end > 10).then(|| pcr_base(&header[6..11]));

        // Decided once, in the buffer that holds the flags.
        if pos <= 5 {
            let discontinuity = adaptation && flags & 0x80 != 0;
            let mut clearing = false;
            if has_pcr {
                if let Some(clock) = self.clock(pid) {
                    clearing = !Self::keep(clock, start, discontinuity, value);
                }
            } else if discontinuity {
                // Flagged ahead of the PCR that starts the new time base.
                if let Some(clock) = self.clock(pid) {
                    clock.keep_next.store(true, Ordering::Relaxed);
                }
            }
            self.clearing.store(clearing, Ordering::Relaxed);
        }
        if !has_pcr {
            return;
        }
        let clearing = self.clearing.load(Ordering::Relaxed);
        if let (true, Some(base), Some(clock)) = (pos <= 10, value, self.clock(pid)) {
            let last = clock.last.swap(base, Ordering::Relaxed);
            // A step that showed only after the flags had gone on.
            if clearing && last != NONE && pcr_step(last, base) > LONGEST_HOLE {
                clock.keep_next.store(true, Ordering::Relaxed);
            }
        }
        if clearing {
            for (i, byte) in (pos..).zip(part.iter_mut()) {
                if i == 5 {
                    // Discontinuity, random access and priority stay.
                    *byte &= 0xe0;
                } else if (6..5 + len).contains(&i) {
                    *byte = 0xff;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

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

    /// A packet of PID 65 with a PCR at `base` and nothing else in its
    /// adaptation field, as `mpegtsmux` writes it.
    fn plain(base: u64, flags: u8) -> Vec<u8> {
        let mut p = vec![0x47, 0x00, 65, 0x30, 7, 0x10 | flags];
        p.extend_from_slice(&((base << 15) | 0x7e00).to_be_bytes()[2..]);
        p.resize(PACKET, 0xab);
        p
    }

    /// A packet of PID 65 with a payload and no adaptation field.
    fn payload() -> Vec<u8> {
        let mut p = vec![0x47, 0x00, 65, 0x10];
        p.resize(PACKET, 0xab);
        p
    }

    /// Clear `ts` in buffers that end at `cuts`.
    fn streamed(ts: &[u8], cuts: &[usize]) -> Vec<u8> {
        let clearer = StreamClearer::default();
        let mut out = ts.to_vec();
        let mut from = 0;
        for to in cuts.iter().copied().chain([ts.len()]) {
            clearer.clear(Some(from as u64), &mut out[from..to]);
            from = to;
        }
        out
    }

    /// Which packets of `ts` still carry a PCR.
    fn with_pcr(ts: &[u8]) -> Vec<usize> {
        ts.chunks(PACKET)
            .enumerate()
            .filter(|(_, p)| p[5] & 0x10 != 0)
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn a_stream_is_cleared_as_replay_clears_an_object() {
        let ts: Vec<u8> = HOLED.iter().flat_map(|&b| plain(b, 0)).collect();
        let whole = streamed(&ts, &[]);
        assert_eq!(with_pcr(&whole), [0]);
        assert!(whole == *bridge_pcr_holes(Arc::new(ts)));
    }

    #[test]
    fn a_packet_split_anywhere_is_cleared_like_a_whole_one() {
        // With and without other fields behind the PCR, a flagged new time
        // base and a packet with no adaptation field.
        let ts: Vec<u8> = [
            plain(HOLED[0], 0),
            packet(HOLED[1], 0),
            payload(),
            plain(HOLED[2], 0),
            plain(900_000, 0x80),
            packet(903_600, 0),
        ]
        .concat();
        let whole = streamed(&ts, &[]);
        assert_eq!(with_pcr(&whole), [0, 4], "{whole:?}");
        // Packet 2 has no adaptation field: its bytes are payload.
        assert_eq!(whole[2 * PACKET..3 * PACKET], ts[2 * PACKET..3 * PACKET]);
        for packet_at in 0..ts.len() / PACKET {
            for split in 1..PACKET {
                let cut = packet_at * PACKET + split;
                assert!(
                    streamed(&ts, &[cut]) == whole,
                    "packet {packet_at} split at byte {split}"
                );
            }
        }
        // Buffers far smaller than a packet.
        let cuts: Vec<usize> = (1..ts.len()).step_by(3).collect();
        assert!(streamed(&ts, &cuts) == whole, "3-byte buffers");
    }

    #[test]
    fn a_new_time_base_keeps_its_pcr() {
        let stream = |packets: &[(u64, u8)]| -> Vec<u8> {
            packets.iter().flat_map(|&(b, f)| plain(b, f)).collect()
        };
        // A step back, then a jump longer than any segment.
        for base in [3600, 46_800 + LONGEST_HOLE + 1] {
            let ts = stream(&[(7200, 0), (46_800, 0), (base, 0), (base + 3600, 0)]);
            assert_eq!(with_pcr(&streamed(&ts, &[])), [0, 2], "{base}");
            // The buffer ends between the flags and the PCR: the next is kept.
            let split = streamed(&ts, &[2 * PACKET + 8]);
            assert_eq!(with_pcr(&split), [0, 3], "{base}");
        }
        // The flag on a packet of the PID that carries no PCR itself.
        let mut ts = stream(&[(0, 0), (3600, 0), (7200, 0), (10_800, 0)]);
        ts[PACKET + 5] = 0x80;
        assert_eq!(with_pcr(&streamed(&ts, &[])), [0, 2]);
    }

    #[test]
    fn reading_again_keeps_the_same_pcr() {
        let ts: Vec<u8> = HOLED.iter().flat_map(|&b| plain(b, 0)).collect();
        let clearer = StreamClearer::default();
        let read = |at: usize| {
            let mut out = ts[at..].to_vec();
            clearer.clear(Some(at as u64), &mut out);
            out
        };
        let first = read(0);
        // The demuxer looks at the end, then seeks to where it started.
        assert_eq!(with_pcr(&read(2 * PACKET)), Vec::<usize>::new());
        assert!(read(0) == first);
        // Into the middle of a packet: its start was not seen.
        let tail = read(PACKET + 100);
        assert_eq!(tail[..PACKET - 100], ts[PACKET + 100..2 * PACKET]);
    }

    #[test]
    fn input_that_is_not_188_byte_ts_is_not_touched() {
        // 192-byte packets, a time code ahead of each.
        let m2ts: Vec<u8> = HOLED
            .iter()
            .flat_map(|&b| [vec![0, 1, 2, 3], plain(b, 0)].concat())
            .collect();
        for input in [m2ts, vec![0; 4 * PACKET]] {
            assert!(streamed(&input, &[]) == input);
        }
    }

    /// Not a check: what clearing costs, for the PR.
    #[test]
    fn report_what_clearing_a_megabyte_takes() {
        // A PCR on every 40th packet, about one a frame at 6 Mbit/s and 25 fps.
        let payload = payload();
        let ts: Vec<u8> = (0..40 * 1000u64)
            .flat_map(|i| match i % 40 {
                0 => plain(i * 90, 0),
                _ => payload.clone(),
            })
            .collect();
        let mut out = ts.clone();
        let clearer = StreamClearer::default();
        let mut spent = std::time::Duration::ZERO;
        let rounds = 20;
        for _ in 0..rounds {
            out.copy_from_slice(&ts);
            let started = std::time::Instant::now();
            for (n, buffer) in out.chunks_mut(20_800).enumerate() {
                clearer.clear(Some(n as u64 * 20_800), buffer);
            }
            spent += started.elapsed();
        }
        let megabytes = (rounds * ts.len()) as f64 / 1e6;
        // Not `println!`: libtest captures that for a passing test (#1528).
        let _ = writeln!(
            std::io::stderr(),
            "pcr clearer: {:.0} ns per MB",
            spent.as_nanos() as f64 / megabytes
        );
    }
}
