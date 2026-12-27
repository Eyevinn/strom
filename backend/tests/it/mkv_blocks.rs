//! Diagnostic for #1836: what a Matroska file stores, block by block, read from
//! its bytes. Not through `matroskademux`: how it reads a negative block time is
//! one of the questions.

const SEGMENT: u64 = 0x1853_8067;
const INFO: u64 = 0x1549_A966;
const TIMESTAMP_SCALE: u64 = 0x002A_D7B1;
const TRACKS: u64 = 0x1654_AE6B;
const TRACK_ENTRY: u64 = 0xAE;
const TRACK_NUMBER: u64 = 0xD7;
const TRACK_TYPE: u64 = 0x83;
const CODEC_DELAY: u64 = 0x56AA;
const CLUSTER: u64 = 0x1F43_B675;
const CLUSTER_TIMESTAMP: u64 = 0xE7;
const SIMPLE_BLOCK: u64 = 0xA3;
const BLOCK_GROUP: u64 = 0xA0;
const BLOCK: u64 = 0xA1;

struct Element {
    id: u64,
    /// `None` when the size is unknown, as in a live muxer's clusters.
    size: Option<usize>,
    header_len: usize,
}

fn uint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |acc, b| (acc << 8) | u64::from(*b))
}

/// An EBML variable-length integer at `data[pos..]`: its value without the
/// length marker, and the bytes it takes.
fn vint(data: &[u8], pos: usize) -> Option<(u64, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    let bytes = data.get(pos..pos + len)?;
    Some((uint(bytes) & !(1 << (7 * len)), len))
}

fn element(data: &[u8], pos: usize) -> Option<Element> {
    let (_, id_len) = vint(data, pos)?;
    if id_len > 4 {
        return None;
    }
    // An element ID keeps its length marker.
    let id = uint(data.get(pos..pos + id_len)?);
    let (size, size_len) = vint(data, pos + id_len)?;
    let size = if size == (1 << (7 * size_len)) - 1 {
        None
    } else {
        Some(usize::try_from(size).ok()?)
    };
    Some(Element {
        id,
        size,
        header_len: id_len + size_len,
    })
}

/// A SimpleBlock or Block: track number, signed time relative to its cluster,
/// flags, then the frame.
fn block(kind: &str, content: &[u8]) -> String {
    let parsed = vint(content, 0).and_then(|(track, n)| {
        let time = content.get(n..n + 2)?;
        let flags = *content.get(n + 2)?;
        let time = i16::from_be_bytes([time[0], time[1]]);
        Some((track, time, flags, content.len() - n - 3))
    });
    let Some((track, time, flags, size)) = parsed else {
        return format!("parse problem: short {kind} of {} bytes", content.len());
    };
    let laced = if flags & 0x06 != 0 { " (laced)" } else { "" };
    format!("{kind}: track {track} relative {time} size {size} flags {flags:#04x}{laced}")
}

/// One line per thing of interest in `data`, in the order the file stores them.
/// Times are in `TimestampScale` units. Stops with a "parse problem" line at
/// bytes it cannot read; it does not panic.
pub fn block_order(data: &[u8]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some(el) = element(data, pos) else {
            lines.push(format!(
                "parse problem: no element header at byte {pos} of {}",
                data.len()
            ));
            break;
        };
        let body = pos + el.header_len;
        // Read the children of these in place, whether or not the size is known.
        if matches!(
            el.id,
            SEGMENT | INFO | TRACKS | TRACK_ENTRY | CLUSTER | BLOCK_GROUP
        ) {
            pos = body;
            continue;
        }
        let content = el
            .size
            .and_then(|size| data.get(body..body.checked_add(size)?));
        let Some(content) = content else {
            lines.push(format!(
                "parse problem: element {:#x} at byte {pos} has size {:?}, file is {} bytes",
                el.id,
                el.size,
                data.len()
            ));
            break;
        };
        match el.id {
            TIMESTAMP_SCALE => lines.push(format!("TimestampScale {} ns", uint(content))),
            TRACK_NUMBER => lines.push(format!("track number {}", uint(content))),
            TRACK_TYPE => lines.push(format!("track type {} (1 video, 2 audio)", uint(content))),
            CODEC_DELAY => lines.push(format!("CodecDelay {} ns", uint(content))),
            CLUSTER_TIMESTAMP => lines.push(format!("cluster timestamp {}", uint(content))),
            SIMPLE_BLOCK => lines.push(block("SimpleBlock", content)),
            BLOCK => lines.push(block("BlockGroup Block", content)),
            _ => {}
        }
        pos = body + content.len();
    }
    lines
}

/// An EBML header, a Segment and a Cluster of unknown size, and one block of
/// each kind, the first before its cluster's time.
#[cfg(test)]
fn sample() -> Vec<u8> {
    const UNKNOWN: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
    let mut data = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80];
    data.extend([0x18, 0x53, 0x80, 0x67]);
    data.extend(UNKNOWN);
    data.extend([0x15, 0x49, 0xA9, 0x66, 0x87]);
    data.extend([0x2A, 0xD7, 0xB1, 0x83, 0x0F, 0x42, 0x40]);
    data.extend([0x1F, 0x43, 0xB6, 0x75]);
    data.extend(UNKNOWN);
    data.extend([0xE7, 0x81, 0x00]);
    data.extend([0xA3, 0x86, 0x81, 0xFF, 0xEC, 0x80, 0xAA, 0xBB]);
    data.extend([0xA0, 0x87, 0xA1, 0x85, 0x82, 0x00, 0x15, 0x00, 0xCC]);
    data
}

#[test]
fn mkv_block_order_is_read_from_the_bytes() {
    assert_eq!(
        block_order(&sample()),
        [
            "TimestampScale 1000000 ns",
            "cluster timestamp 0",
            "SimpleBlock: track 1 relative -20 size 2 flags 0x80",
            "BlockGroup Block: track 2 relative 21 size 1 flags 0x00",
        ]
    );
}

#[test]
fn mkv_block_order_reports_bytes_it_cannot_read() {
    let mut cut = sample();
    cut.pop();
    for data in [cut, vec![0x00]] {
        let lines = block_order(&data);
        let last = lines.last().expect("a line");
        assert!(last.starts_with("parse problem"), "{lines:?}");
    }
}
