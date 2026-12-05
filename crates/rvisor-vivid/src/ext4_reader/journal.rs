//! Read-only JBD2 journal overlay for ext4 images (inode 8, `EXT4_JOURNAL_INO`).
//!
//! Reads committed transactions from the circular JBD2 journal in sequence order,
//! discards any uncommitted tail, respects revoke blocks from later committed
//! transactions, and returns a `HashMap<u64, Vec<u8>>` mapping filesystem block
//! numbers to their latest journaled contents without mutating the disk image.

use std::collections::HashMap;

pub const JBD2_MAGIC: u32 = 0xC03B_3998;
pub const JBD2_DESCRIPTOR_BLOCK: u32 = 1;
pub const JBD2_COMMIT_BLOCK: u32 = 2;
pub const JBD2_SUPERBLOCK_V1: u32 = 3;
pub const JBD2_SUPERBLOCK_V2: u32 = 4;
pub const JBD2_REVOKE_BLOCK: u32 = 5;

pub const JBD2_FEATURE_INCOMPAT_64BIT: u32 = 0x02;
pub const JBD2_FEATURE_INCOMPAT_CSUM_V2: u32 = 0x08;
pub const JBD2_FEATURE_INCOMPAT_CSUM_V3: u32 = 0x10;

pub const JBD2_FLAG_ESCAPE: u32 = 1;
pub const JBD2_FLAG_SAME_UUID: u32 = 2;
pub const JBD2_FLAG_LAST_TAG: u32 = 8;

const JBD2_HEADER_LEN: usize = 12;
const JBD2_UUID_LEN: usize = 16;

fn be_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn be_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn be_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[derive(Debug)]
struct JournalSuperblock {
    block_size: usize,
    max_len: u32,
    first: u32,
    sequence: u32,
    start: u32,
    feature_incompat: u32,
}

fn parse_journal_superblock(block: &[u8]) -> Result<Option<JournalSuperblock>, String> {
    if block.len() < 48 {
        return Ok(None);
    }
    let magic = be_u32(block, 0);
    if magic != JBD2_MAGIC {
        return Ok(None);
    }
    let block_type = be_u32(block, 4);
    if block_type != JBD2_SUPERBLOCK_V1 && block_type != JBD2_SUPERBLOCK_V2 {
        return Err(format!("unexpected JBD2 superblock type {block_type}"));
    }
    let block_size = be_u32(block, 12) as usize;
    let max_len = be_u32(block, 16);
    let first = be_u32(block, 20);
    let sequence = be_u32(block, 24);
    let start = be_u32(block, 28);
    let feature_incompat = if block_type == JBD2_SUPERBLOCK_V2 {
        be_u32(block, 40)
    } else {
        0
    };
    if block_size == 0 || block_size != block.len() {
        return Err(format!(
            "JBD2 block size {block_size} does not match filesystem block size {}",
            block.len()
        ));
    }
    if first == 0 || max_len <= first {
        return Err(format!(
            "invalid JBD2 geometry: s_first={first}, s_maxlen={max_len}"
        ));
    }
    Ok(Some(JournalSuperblock {
        block_size,
        max_len,
        first,
        sequence,
        start,
        feature_incompat,
    }))
}

struct CommittedTxn {
    writes: Vec<(u64, Vec<u8>)>,
    revokes: Vec<u64>,
}

fn next_jblock(cur: u32, first: u32, max_len: u32) -> u32 {
    if cur + 1 >= max_len { first } else { cur + 1 }
}

struct DescriptorTag {
    fs_block: u64,
    escaped: bool,
    last: bool,
    next_off: usize,
}

fn parse_descriptor_tag(
    block: &[u8],
    off: usize,
    limit: usize,
    feature_incompat: u32,
) -> Option<DescriptorTag> {
    let csum_v3 = (feature_incompat & JBD2_FEATURE_INCOMPAT_CSUM_V3) != 0;
    let is_64bit = (feature_incompat & JBD2_FEATURE_INCOMPAT_64BIT) != 0;

    let (fs_block, flags, base_size) = if csum_v3 {
        if off + 16 > limit {
            return None;
        }
        let lo = u64::from(be_u32(block, off));
        let flags = be_u32(block, off + 4);
        let hi = u64::from(be_u32(block, off + 8));
        ((hi << 32) | lo, flags, 16)
    } else {
        let sz = if is_64bit { 12 } else { 8 };
        if off + sz > limit {
            return None;
        }
        let lo = u64::from(be_u32(block, off));
        let flags = u32::from(be_u16(block, off + 6));
        let hi = if is_64bit {
            u64::from(be_u32(block, off + 8))
        } else {
            0
        };
        ((hi << 32) | lo, flags, sz)
    };

    let mut next_off = off + base_size;
    if (flags & JBD2_FLAG_SAME_UUID) == 0 {
        if next_off + JBD2_UUID_LEN > limit {
            return None;
        }
        next_off += JBD2_UUID_LEN;
    }

    Some(DescriptorTag {
        fs_block,
        escaped: (flags & JBD2_FLAG_ESCAPE) != 0,
        last: (flags & JBD2_FLAG_LAST_TAG) != 0,
        next_off,
    })
}

fn parse_revoke_block(block: &[u8], feature_incompat: u32) -> Vec<u64> {
    if block.len() < 16 {
        return Vec::new();
    }
    let r_count = (be_u32(block, 12) as usize).min(block.len());
    let is_64bit = (feature_incompat & JBD2_FEATURE_INCOMPAT_64BIT) != 0;
    let entry_size = if is_64bit { 8 } else { 4 };
    let mut revokes = Vec::new();
    let mut off = 16;
    while off + entry_size <= r_count {
        let blk = if is_64bit {
            be_u64(block, off)
        } else {
            u64::from(be_u32(block, off))
        };
        revokes.push(blk);
        off += entry_size;
    }
    revokes
}

/// Replay all committed JBD2 transactions from the journal into a read-only
/// filesystem block overlay (`fs_block -> block_bytes`).
///
/// `read_jblock` reads logical block `jblk` of inode 8 (`EXT4_JOURNAL_INO`).
pub fn load_journal_overlay<F>(mut read_jblock: F) -> Result<HashMap<u64, Vec<u8>>, String>
where
    F: FnMut(u32) -> Result<Vec<u8>, String>,
{
    let sb_block = read_jblock(0)?;
    let Some(sb) = parse_journal_superblock(&sb_block)? else {
        return Ok(HashMap::new());
    };
    if sb.start == 0 {
        return Ok(HashMap::new());
    }
    if sb.start < sb.first || sb.start >= sb.max_len {
        return Err(format!(
            "JBD2 s_start={} out of range {}..{}",
            sb.start, sb.first, sb.max_len
        ));
    }

    let has_tail_csum = (sb.feature_incompat
        & (JBD2_FEATURE_INCOMPAT_CSUM_V2 | JBD2_FEATURE_INCOMPAT_CSUM_V3))
        != 0;
    let desc_limit = if has_tail_csum {
        sb.block_size.saturating_sub(4)
    } else {
        sb.block_size
    };

    let journal_ring_len = (sb.max_len - sb.first) as usize;
    let mut consumed = 0usize;
    let mut cur = sb.start;
    let mut expected_seq = sb.sequence;
    let mut committed: Vec<CommittedTxn> = Vec::new();

    'txn_loop: while consumed < journal_ring_len {
        let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut revokes: Vec<u64> = Vec::new();

        loop {
            if consumed >= journal_ring_len {
                // Reached full ring without a commit block: discard uncommitted tail.
                break 'txn_loop;
            }
            let block = read_jblock(cur)?;
            if block.len() < JBD2_HEADER_LEN || be_u32(&block, 0) != JBD2_MAGIC {
                break 'txn_loop;
            }
            let block_type = be_u32(&block, 4);
            let seq = be_u32(&block, 8);
            if seq != expected_seq {
                break 'txn_loop;
            }
            cur = next_jblock(cur, sb.first, sb.max_len);
            consumed += 1;

            match block_type {
                JBD2_DESCRIPTOR_BLOCK => {
                    let mut off = JBD2_HEADER_LEN;
                    while let Some(tag) =
                        parse_descriptor_tag(&block, off, desc_limit, sb.feature_incompat)
                    {
                        if consumed >= journal_ring_len {
                            break 'txn_loop;
                        }
                        let mut data = read_jblock(cur)?;
                        if tag.escaped && data.len() >= 4 {
                            data[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
                        }
                        writes.push((tag.fs_block, data));
                        cur = next_jblock(cur, sb.first, sb.max_len);
                        consumed += 1;
                        off = tag.next_off;
                        if tag.last {
                            break;
                        }
                    }
                }
                JBD2_REVOKE_BLOCK => {
                    revokes.extend(parse_revoke_block(&block, sb.feature_incompat));
                }
                JBD2_COMMIT_BLOCK => {
                    committed.push(CommittedTxn { writes, revokes });
                    expected_seq = expected_seq.wrapping_add(1);
                    break;
                }
                _ => {
                    // Unknown or unexpected block type ends replay safely.
                    break 'txn_loop;
                }
            }
        }
    }

    // Map each revoked filesystem block to the latest committed transaction index that revoked it.
    let mut latest_revoke: HashMap<u64, usize> = HashMap::new();
    for (tx_idx, txn) in committed.iter().enumerate() {
        for &blk in &txn.revokes {
            latest_revoke.insert(blk, tx_idx);
        }
    }

    let mut overlay: HashMap<u64, Vec<u8>> = HashMap::new();
    for (tx_idx, txn) in committed.into_iter().enumerate() {
        for (fs_block, data) in txn.writes {
            if latest_revoke
                .get(&fs_block)
                .is_some_and(|&rev_idx| rev_idx >= tx_idx)
            {
                continue;
            }
            overlay.insert(fs_block, data);
        }
    }

    Ok(overlay)
}
