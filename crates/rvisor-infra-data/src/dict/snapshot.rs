use std::collections::HashMap;
use std::sync::atomic::Ordering;

use super::debit::{DEFAULT_MAX_DEBIT_DEDUP_ENTRIES, DebitDedupLog};
use super::{DictEntry, DictInner, DictObject};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinReader, BinWriter, DictDebitOutcome};
use crate::util::FastBuildHasher;

impl DictObject {
    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        // Header: version(8) + epoch(8) + last_hlc_ms(8) + last_logical(4) + count(4) = 32 bytes,
        // plus trailing debit_dedup count(4) = 36 bytes.
        let mut total = 36usize;
        for (key, entry) in g.store.map() {
            // Entry: key_len(4) + key + version(8) + hlc_ms(8) + logical(4) + region_id(4)
            //      + expires_at_ms(8) + present(1) = 37 + key.len().
            total = total.saturating_add(37).saturating_add(key.len());
            if let Some(val) = &entry.value {
                total = total.saturating_add(5).saturating_add(val.byte_len());
            }
        }
        if let Some(ref dedup) = g.debit_dedup {
            total = total.saturating_add(dedup.estimated_entries_snapshot_bytes());
        }
        total
    }

    /// Capture a point-in-time frozen snapshot with O(1) `Arc::clone` per value so
    /// serialization can run off the Raft actor thread.
    pub fn capture_snapshot(&self) -> FrozenDict {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let entries_map = g.store.map();
        // Header (32 bytes) + trailing debit_dedup count (4 bytes) = 36 bytes.
        let mut estimated_bytes = 36usize;
        let mut entries = Vec::with_capacity(entries_map.len());
        for (key, entry) in entries_map {
            estimated_bytes = estimated_bytes.saturating_add(37).saturating_add(key.len());
            if let Some(val) = &entry.value {
                estimated_bytes = estimated_bytes
                    .saturating_add(5)
                    .saturating_add(val.byte_len());
            }
            entries.push(FrozenDictEntry {
                key: key.clone(),
                version: entry.version,
                hlc_ms: entry.hlc_ms,
                logical: entry.logical,
                region_id: entry.region_id,
                expires_at_ms: entry.expires_at_ms,
                value: entry.value.clone(),
            });
        }
        let debit_dedup = if let Some(ref dedup) = g.debit_dedup {
            estimated_bytes =
                estimated_bytes.saturating_add(dedup.estimated_entries_snapshot_bytes());
            dedup.capture_entries()
        } else {
            Vec::new()
        };
        FrozenDict {
            version: g.version,
            epoch: g.epoch,
            last_hlc_ms: g.last_hlc_ms,
            last_logical: g.last_logical,
            entries,
            debit_dedup,
            estimated_bytes,
        }
    }

    /// Encode canonical self-contained binary state for Raft snapshotting.
    pub fn encode_snapshot(
        &self,
        spiller: &BlobSpiller,
        w: &mut BinWriter,
    ) -> Result<(), DataError> {
        self.capture_snapshot().encode(spiller, w)
    }

    /// Restore dictionary state from a snapshot produced by [`Self::encode_snapshot`].
    /// Drops any derived scan index, rebuilds bounded-capacity and TTL retention indexes, and
    /// resets any active change log to `version`.
    pub fn restore_snapshot(
        &self,
        spiller: &BlobSpiller,
        r: &mut BinReader<'_>,
    ) -> Result<(), DataError> {
        let version = r.read_u64()?;
        let epoch = r.read_u64()?;
        let last_hlc_ms = r.read_u64()?;
        let last_logical = r.read_u32()?;
        let count = r.read_checked_count(37)?;
        let mut entries = HashMap::with_capacity_and_hasher(count, FastBuildHasher::new());
        let mut live_len = 0u64;
        for _ in 0..count {
            let key = r.read_bytes_vec()?;
            let entry_ver = r.read_u64()?;
            let hlc_ms = r.read_u64()?;
            let logical = r.read_u32()?;
            let region_id = r.read_u32()?;
            let expires_at_ms = r.read_u64()?;
            let present = r.read_bool_u8("present")?;
            let value = if present {
                live_len += 1;
                Some(spiller.decode_wal_value(r)?)
            } else {
                None
            };
            entries.insert(
                key,
                DictEntry {
                    value,
                    version: entry_ver,
                    hlc_ms,
                    logical,
                    region_id,
                    expires_at_ms,
                },
            );
        }

        let debit_dedup = DebitDedupLog::decode_snapshot(r, DEFAULT_MAX_DEBIT_DEDUP_ENTRIES)?;

        let old_index = {
            let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            g.version = version;
            g.epoch = epoch | 1;
            g.last_hlc_ms = last_hlc_ms;
            g.last_logical = last_logical;
            g.dirty_gen = 0;
            g.dirty_keys.clear();
            g.debit_dedup = debit_dedup;
            let old = g.store.replace_all(entries, live_len);
            let DictInner {
                ref store,
                ref mut retention,
                ref mut change_log,
                ..
            } = *g;
            retention.rebuild_from_map(store.map());
            if let Some(cl) = change_log {
                cl.reset_to(version);
            }
            self.has_scan_index.store(false, Ordering::Release);
            self.finish_mutation(&g);
            old
        };
        drop(old_index);
        Ok(())
    }
}

struct FrozenDictEntry {
    key: Vec<u8>,
    version: u64,
    hlc_ms: u64,
    logical: u32,
    region_id: u32,
    expires_at_ms: u64,
    value: Option<StoredValue>,
}

/// Point-in-time frozen snapshot of a [`DictObject`] captured with O(1) `Arc::clone` value
/// handles so serialization can execute off the Raft actor thread.
pub struct FrozenDict {
    version: u64,
    epoch: u64,
    last_hlc_ms: u64,
    last_logical: u32,
    entries: Vec<FrozenDictEntry>,
    debit_dedup: Vec<(Vec<u8>, u128, DictDebitOutcome)>,
    estimated_bytes: usize,
}

impl FrozenDict {
    /// Estimated serialized byte length of this frozen dict snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    /// Encode this frozen dict into the canonical `RVDS` v6 dict body format.
    pub fn encode(mut self, spiller: &BlobSpiller, w: &mut BinWriter) -> Result<(), DataError> {
        w.write_u64(self.version);
        w.write_u64(self.epoch);
        w.write_u64(self.last_hlc_ms);
        w.write_u32(self.last_logical);
        self.entries.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        w.write_u32(self.entries.len() as u32);
        for entry in &self.entries {
            w.write_bytes(&entry.key);
            w.write_u64(entry.version);
            w.write_u64(entry.hlc_ms);
            w.write_u32(entry.logical);
            w.write_u32(entry.region_id);
            w.write_u64(entry.expires_at_ms);
            match &entry.value {
                Some(val) => {
                    w.write_u8(1);
                    spiller.encode_wal_value(val, true, w)?;
                }
                None => {
                    w.write_u8(0);
                }
            }
        }
        DebitDedupLog::encode_frozen_entries(&self.debit_dedup, w);
        Ok(())
    }
}
