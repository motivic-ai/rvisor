//! `Table<FrozenStr>` immutable string storage (dentry component names and symlink targets).
//!
//! Every [`FrozenStrChunk`] is an exact 64-byte (`#[repr(C)]`, zero padding)
//! `Plain` row stored in a `FrozenColumn` backed strictly by `Host` (Rule H1):
//! - Strings `<= 52` bytes (>99% of Linux filenames) occupy a **single** 64-byte
//!   cache line with `next == Handle::INVALID`.
//! - Longer strings up to `NAME_MAX` (255 bytes) or `PATH_MAX` (4096 bytes for
//!   symlink targets) chain seamlessly across `next: Handle<FrozenStr>` rows.
//! - Published rows are completely immutable and read lock-free under an
//!   [`OnlinePin`]; old names freed on `rename` / `unlink` / eviction wait for
//!   quiescence before slot reuse.

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::FrozenStr;
use rvisor_kernel_table::{
    FrozenColumn, Handle, OnlinePin, QuiescenceDomain, RegisteredThread, Table, TableConfig,
    TableSet, TableStats, define_plain,
};

/// Inline byte payload per [`FrozenStrChunk`] row (`52` bytes -> `64`-byte total row).
pub const FROZEN_CHUNK_INLINE: usize = 52;

define_plain! {
    /// Single 64-byte immutable string chunk in `Table<FrozenStr>`.
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub struct FrozenStrChunk {
        /// Continuation chunk for strings longer than `FROZEN_CHUNK_INLINE` bytes.
        pub next: Handle<FrozenStr>,
        /// Total length of the complete string (authoritative on the head chunk).
        pub total_len: u16,
        /// Number of valid bytes in `self.bytes` (`0..=FROZEN_CHUNK_INLINE`).
        pub chunk_len: u8,
        /// Explicit zero padding byte (enforced by `define_plain!`).
        pub _pad: u8,
        /// Inline UTF-8 / raw POSIX byte slice.
        pub bytes: [u8; FROZEN_CHUNK_INLINE],
    }
}

const _: () = {
    assert!(core::mem::size_of::<FrozenStrChunk>() == 64);
};

/// Deterministic 64-bit FNV-1a + avalanche hash for path component names.
#[inline]
pub fn hash_name(name: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in name {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // SplitMix64 finalizer for uniform bucket distribution.
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Mix a parent dentry handle and a precomputed component `name_hash` into a
/// per-filesystem child hash-table key.
#[inline]
pub fn hash_parent_name(parent: Handle<rvisor_kernel_core::kind::Dentry>, name_hash: u64) -> u64 {
    let mut h = parent.to_u64().wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ name_hash;
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h
}

/// Per-filesystem immutable frozen-string table backed by `Table<FrozenStr>`.
pub struct FrozenStrTable {
    table: Table<FrozenStr>,
    chunks: FrozenColumn<FrozenStr, FrozenStrChunk>,
}

impl FrozenStrTable {
    /// Create a new [`FrozenStrTable`] scoped to `table_set`.
    pub fn new(table_set: &TableSet, config: TableConfig) -> Result<Self, HostError> {
        let table = table_set.create_table::<FrozenStr>(config);
        let chunks = table.add_frozen_column::<FrozenStrChunk>()?;
        Ok(Self { table, chunks })
    }

    /// Create a standalone [`FrozenStrTable`] (primarily for unit tests).
    pub fn standalone(
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
    ) -> Result<Self, HostError> {
        let table = Table::new(quiescence, config);
        let chunks = table.add_frozen_column::<FrozenStrChunk>()?;
        Ok(Self { table, chunks })
    }

    /// Allocate and publish an immutable frozen copy of `bytes` in `Table<FrozenStr>`.
    ///
    /// Builds overflow chains tail-to-head so every `next` handle is already
    /// published before its predecessor becomes reachable.
    pub fn alloc(
        &self,
        thread: &RegisteredThread,
        bytes: &[u8],
    ) -> Result<Handle<FrozenStr>, Errno> {
        if bytes.len() > u16::MAX as usize {
            return Err(Errno::ENAMETOOLONG);
        }
        let total_len = bytes.len() as u16;

        // Fast path: empty or single-chunk string (<= 52 bytes).
        if bytes.len() <= FROZEN_CHUNK_INLINE {
            let mut chunk = FrozenStrChunk {
                next: Handle::INVALID,
                total_len,
                chunk_len: bytes.len() as u8,
                _pad: 0,
                bytes: [0u8; FROZEN_CHUNK_INLINE],
            };
            chunk.bytes[..bytes.len()].copy_from_slice(bytes);
            let mut draft = self.table.alloc_draft(thread).map_err(host_to_errno)?;
            self.chunks.init(&mut draft, chunk);
            return Ok(draft.publish());
        }

        // Multi-chunk string: build from last chunk backwards so every published
        // chunk has an already-live `next` handle.
        let mut next = Handle::INVALID;
        let mut published_tail: Vec<Handle<FrozenStr>> = Vec::new();
        let num_chunks = bytes.len().div_ceil(FROZEN_CHUNK_INLINE);
        for c_idx in (0..num_chunks).rev() {
            let start = c_idx * FROZEN_CHUNK_INLINE;
            let end = (start + FROZEN_CHUNK_INLINE).min(bytes.len());
            let slice = &bytes[start..end];
            let mut chunk = FrozenStrChunk {
                next,
                total_len,
                chunk_len: slice.len() as u8,
                _pad: 0,
                bytes: [0u8; FROZEN_CHUNK_INLINE],
            };
            chunk.bytes[..slice.len()].copy_from_slice(slice);

            let mut draft = match self.table.alloc_draft(thread) {
                Ok(d) => d,
                Err(e) => {
                    // Clean up already-published tail chunks on OOM.
                    for h in published_tail {
                        let _ = self.table.free(thread, h);
                    }
                    return Err(host_to_errno(e));
                }
            };
            self.chunks.init(&mut draft, chunk);
            let h = draft.publish();
            published_tail.push(h);
            next = h;
        }
        Ok(next)
    }

    /// Lock-free exact byte comparison against `target` under an [`OnlinePin`].
    ///
    /// Returns `Some(true)` on exact match, `Some(false)` on mismatch, or
    /// `None` if `head` is stale / invalid.
    #[inline]
    pub fn eq_bytes(
        &self,
        pin: &OnlinePin<'_>,
        head: Handle<FrozenStr>,
        target: &[u8],
    ) -> Option<bool> {
        let first = self.chunks.get(pin, &self.table, head)?;
        if first.total_len as usize != target.len() {
            return Some(false);
        }
        let clen = first.chunk_len as usize;
        if clen > target.len() || first.bytes[..clen] != target[..clen] {
            return Some(false);
        }
        if !first.next.is_valid() {
            return Some(clen == target.len());
        }

        let mut offset = clen;
        let mut cur = first.next;
        while cur.is_valid() {
            let chunk = self.chunks.get(pin, &self.table, cur)?;
            let len = chunk.chunk_len as usize;
            if offset + len > target.len() || chunk.bytes[..len] != target[offset..offset + len] {
                return Some(false);
            }
            offset += len;
            cur = chunk.next;
        }
        Some(offset == target.len())
    }

    /// Copy the frozen string's full bytes into a `Vec<u8>` lock-free under an [`OnlinePin`].
    pub fn read_to_vec(&self, pin: &OnlinePin<'_>, head: Handle<FrozenStr>) -> Option<Vec<u8>> {
        let first = self.chunks.get(pin, &self.table, head)?;
        let total = first.total_len as usize;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&first.bytes[..first.chunk_len as usize]);

        let mut cur = first.next;
        while cur.is_valid() {
            let chunk = self.chunks.get(pin, &self.table, cur)?;
            out.extend_from_slice(&chunk.bytes[..chunk.chunk_len as usize]);
            cur = chunk.next;
        }
        Some(out)
    }

    /// Free a frozen string (and any continuation chunks) via quiescence-safe `Table::free`.
    pub fn free(&self, thread: &RegisteredThread, head: Handle<FrozenStr>) {
        if !head.is_valid() {
            return;
        }
        // Collect chain handles under OnlinePin before freeing so we never read
        // a chunk after freeing it.
        let mut handles = Vec::with_capacity(4);
        {
            let pin = thread.pin();
            let mut cur = head;
            while cur.is_valid() {
                handles.push(cur);
                let Some(chunk) = self.chunks.get(&pin, &self.table, cur) else {
                    break;
                };
                cur = chunk.next;
            }
        }
        for h in handles {
            let _ = self.table.free(thread, h);
        }
    }

    /// Drain ready limbo entries and reclaim empty chunks.
    pub fn poll_reclaim(&self) {
        self.table.poll_reclaim();
    }

    /// Flush magazines and reclaim empty chunks back to `Host` (for budget enforcement / snapshots).
    pub fn flush_for_snapshot(&self, thread: &mut RegisteredThread) {
        self.table.flush_for_snapshot(thread);
    }

    /// Current table statistics (`live_rows`, `header_bytes`, `column_bytes`, etc.).
    pub fn stats(&self) -> TableStats {
        self.table.stats()
    }

    /// Total bytes held from `Host` (headers + frozen chunk column).
    pub fn allocated_bytes(&self) -> usize {
        let s = self.table.stats();
        s.header_bytes + s.column_bytes
    }
}

#[inline]
pub(crate) fn host_to_errno(err: HostError) -> Errno {
    match err {
        HostError::OutOfMemory => Errno::ENOMEM,
        HostError::InvalidArgument => Errno::EINVAL,
        HostError::NotFound => Errno::ENOENT,
        HostError::Unsupported => Errno::EOPNOTSUPP,
        HostError::Io(e) => Errno(e),
    }
}
