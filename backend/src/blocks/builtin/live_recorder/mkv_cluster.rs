//! Just enough Matroska reading to make each split file start at zero.
//!
//! Every cluster carries an absolute `Timestamp` (in `TimestampScale` units,
//! 1 ms by default); the blocks inside are relative to it. `matroskamux`
//! emits each cluster's header as a buffer of its own, starting with the
//! Cluster element ID. The sink moves every cluster timestamp in a file back by
//! the time the file starts at: the first cluster's, or that of its earliest
//! block if that is older. A smaller value always fits the bytes the larger one
//! had, so nothing changes size.

const CLUSTER_ID: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
const TIMESTAMP_ID: u8 = 0xE7;
const SIMPLE_BLOCK_ID: u8 = 0xA3;
const BLOCK_GROUP_ID: u8 = 0xA0;
const BLOCK_ID: u8 = 0xA1;

/// An EBML variable-length size at `data[pos..]`: (value, bytes it takes).
fn vint(data: &[u8], pos: usize) -> Option<(u64, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    let mut value = (first as u64) & (0xFF >> len);
    for i in 1..len {
        value = (value << 8) | *data.get(pos + i)? as u64;
    }
    Some((value, len))
}

/// Where a cluster header's timestamp sits: (offset, length, value).
fn timestamp(data: &[u8]) -> Option<(usize, usize, u64)> {
    if data.get(..4)? != CLUSTER_ID {
        return None;
    }
    let (_, size_len) = vint(data, 4)?;
    let pos = 4 + size_len;
    if *data.get(pos)? != TIMESTAMP_ID {
        return None;
    }
    let (len, len_len) = vint(data, pos + 1)?;
    let start = pos + 1 + len_len;
    let len = len as usize;
    if len == 0 || len > 8 {
        return None;
    }
    let bytes = data.get(start..start + len)?;
    let value = bytes.iter().fold(0u64, |acc, b| (acc << 8) | *b as u64);
    Some((start, len, value))
}

/// The timestamp of a cluster header, if `data` starts with one.
pub fn cluster_timestamp(data: &[u8]) -> Option<u64> {
    timestamp(data).map(|(_, _, v)| v)
}

/// The earliest time, relative to its cluster's, of any block in `cluster`: a
/// whole cluster, header first, with the muxer's buffers joined, since a block
/// does not end where a buffer does. `None` if it is no cluster or has no block.
pub fn earliest_block_time(cluster: &[u8]) -> Option<i16> {
    timestamp(cluster)?;
    let (_, size_len) = vint(cluster, 4)?;
    let mut pos = 4 + size_len;
    let mut earliest: Option<i16> = None;
    // The IDs looked for are one byte long, and a longer ID never starts with
    // one of them.
    while let Some(&id) = cluster.get(pos) {
        let Some((_, id_len)) = vint(cluster, pos) else {
            break;
        };
        let Some((size, size_len)) = vint(cluster, pos + id_len) else {
            break;
        };
        let body = pos + id_len + size_len;
        match id {
            BLOCK_GROUP_ID => {
                pos = body;
                continue;
            }
            SIMPLE_BLOCK_ID | BLOCK_ID => {
                earliest = earliest.into_iter().chain(block_time(cluster, body)).min();
            }
            _ => {}
        }
        let next = usize::try_from(size)
            .ok()
            .and_then(|size| body.checked_add(size));
        let Some(next) = next else {
            break;
        };
        pos = next;
    }
    earliest
}

/// The time of the block whose content starts at `data[pos..]`: it follows the
/// track number, signed and relative to the cluster's.
fn block_time(data: &[u8], pos: usize) -> Option<i16> {
    let (_, track_len) = vint(data, pos)?;
    let at = pos + track_len;
    let bytes = data.get(at..at + 2)?;
    Some(i16::from_be_bytes([bytes[0], bytes[1]]))
}

/// Move a cluster header's timestamp back by `base`, in place.
pub fn shift_cluster_timestamp(data: &mut [u8], base: u64) {
    let Some((start, len, value)) = timestamp(data) else {
        return;
    };
    let shifted = value.saturating_sub(base).to_be_bytes();
    data[start..start + len].copy_from_slice(&shifted[8 - len..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cluster header as matroskamux writes it: unknown size, then Timestamp.
    fn cluster(ts: &[u8]) -> Vec<u8> {
        let mut v = CLUSTER_ID.to_vec();
        v.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        v.push(TIMESTAMP_ID);
        v.push(0x80 | ts.len() as u8);
        v.extend_from_slice(ts);
        v
    }

    #[test]
    fn reads_a_cluster_timestamp() {
        assert_eq!(cluster_timestamp(&cluster(&[0x94, 0x70])), Some(38_000));
        assert_eq!(cluster_timestamp(b"not a cluster"), None);
    }

    /// A SimpleBlock of track 1 with a 2 byte frame.
    fn simple_block(time: i16) -> Vec<u8> {
        let mut v = vec![SIMPLE_BLOCK_ID, 0x86, 0x81];
        v.extend_from_slice(&time.to_be_bytes());
        v.extend_from_slice(&[0x80, 0xAA, 0xBB]);
        v
    }

    #[test]
    fn finds_a_block_before_its_cluster() {
        let mut c = cluster(&[0x05, 0x56]);
        // PrevSize, as matroskamux puts after every cluster header but the first.
        c.extend_from_slice(&[0xAB, 0x81, 0x10]);
        c.extend(simple_block(0));
        c.extend(simple_block(-19));
        c.extend(simple_block(21));
        assert_eq!(earliest_block_time(&c), Some(-19));
    }

    #[test]
    fn finds_a_block_inside_a_block_group() {
        let mut c = cluster(&[0x05, 0x56]);
        c.extend(simple_block(0));
        c.extend_from_slice(&[BLOCK_GROUP_ID, 0x87, BLOCK_ID, 0x85, 0x82]);
        c.extend_from_slice(&(-7i16).to_be_bytes());
        c.extend_from_slice(&[0x00, 0xCC]);
        assert_eq!(earliest_block_time(&c), Some(-7));
    }

    #[test]
    fn a_cluster_with_no_block_before_it_has_none_below_zero() {
        let mut c = cluster(&[0x05, 0x56]);
        assert_eq!(earliest_block_time(&c), None);
        c.extend(simple_block(0));
        c.extend(simple_block(12));
        assert_eq!(earliest_block_time(&c), Some(0));
        assert_eq!(earliest_block_time(b"not a cluster"), None);
    }

    #[test]
    fn a_block_cut_short_is_not_read() {
        let mut c = cluster(&[0x05, 0x56]);
        c.extend(simple_block(0));
        // Up to the first byte of the second block's time.
        c.extend_from_slice(&simple_block(-19)[..4]);
        assert_eq!(earliest_block_time(&c), Some(0));
    }

    #[test]
    fn shifting_keeps_the_length_and_moves_the_value() {
        let mut c = cluster(&[0x94, 0x70]);
        let len = c.len();
        shift_cluster_timestamp(&mut c, 37_990);
        assert_eq!(c.len(), len);
        assert_eq!(cluster_timestamp(&c), Some(10));
    }
}
