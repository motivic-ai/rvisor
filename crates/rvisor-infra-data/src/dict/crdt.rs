use super::{DictEntry, DictObject};
use crate::catalog::BlobSpiller;
use crate::error::DataError;
use crate::proto::DictDeltaEntry;

impl DictObject {
    pub fn has_dirty_deltas(&self) -> bool {
        !self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .dirty_keys
            .is_empty()
    }

    /// Snapshot `(dirty_gen, dirty_deltas)` BEFORE cross-region RPCs so concurrent writes made
    /// during the RPC retain `gen > snap_gen` when [`Self::clear_dirty_up_to`] is called.
    pub fn export_dirty_deltas_with_gen(
        &self,
        spiller: &BlobSpiller,
    ) -> Result<(u64, Vec<DictDeltaEntry>), DataError> {
        let (snap_gen, snapshot): (u64, Vec<(Vec<u8>, DictEntry)>) = {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let snap_gen = g.dirty_gen;
            let entries = g.store.map();
            let snap = g
                .dirty_keys
                .keys()
                .filter_map(|k| entries.get(k).cloned().map(|e| (k.clone(), e)))
                .collect();
            (snap_gen, snap)
        };

        let mut out = Vec::with_capacity(snapshot.len());
        for (key, entry) in snapshot {
            let (deleted, value) = match entry.value {
                Some(ref val) => (false, spiller.resolve_to_vec(val)?),
                None => (true, Vec::new()),
            };
            out.push(DictDeltaEntry {
                key,
                deleted,
                hlc_ms: entry.hlc_ms,
                logical: entry.logical,
                region_id: entry.region_id,
                value,
            });
        }
        Ok((snap_gen, out))
    }

    /// Clear dirty markers ONLY for keys whose write generation `<= snap_gen` (without re-reading
    /// any spilled blobs from disk).
    pub fn clear_dirty_up_to(&self, snap_gen: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.dirty_keys
            .retain(|_, &mut write_gen| write_gen > snap_gen);
    }

    /// Export dirty (or all) CRDT LWW entries for cross-region `SyncDictDelta`.
    pub fn export_deltas(
        &self,
        all: bool,
        clear_dirty: bool,
        spiller: &BlobSpiller,
    ) -> Result<Vec<DictDeltaEntry>, DataError> {
        let snapshot: Vec<(Vec<u8>, DictEntry)> = {
            let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<Vec<u8>> = if all {
                g.store.map().keys().cloned().collect()
            } else {
                g.dirty_keys.keys().cloned().collect()
            };
            if clear_dirty {
                g.dirty_keys.clear();
            }
            let entries = g.store.map();
            keys.into_iter()
                .filter_map(|k| entries.get(&k).cloned().map(|e| (k, e)))
                .collect()
        };

        let mut out = Vec::with_capacity(snapshot.len());
        for (key, entry) in snapshot {
            let (deleted, value) = match entry.value {
                Some(ref val) => (false, spiller.resolve_to_vec(val)?),
                None => (true, Vec::new()),
            };
            out.push(DictDeltaEntry {
                key,
                deleted,
                hlc_ms: entry.hlc_ms,
                logical: entry.logical,
                region_id: entry.region_id,
                value,
            });
        }
        Ok(out)
    }

    /// Check whether any incoming delta would win LWW merge (read-only check for WAL ordering).
    pub fn would_merge_any(&self, deltas: &[DictDeltaEntry]) -> bool {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let entries = g.store.map();
        deltas.iter().any(|d| {
            let incoming_ts = (d.hlc_ms, d.logical, d.region_id);
            match entries.get(&d.key) {
                None => true,
                Some(existing) => incoming_ts > existing.lww_key(),
            }
        })
    }

    /// Merge remote LWW-Element-Map deltas. Strictly commutative, associative, and idempotent:
    /// a remote entry wins iff `(remote.hlc_ms, remote.logical, remote.region_id) > local`.
    pub fn merge_delta(
        &self,
        deltas: Vec<DictDeltaEntry>,
        spiller: &BlobSpiller,
    ) -> Result<u32, DataError> {
        let mut prepared = Vec::with_capacity(deltas.len());
        for d in deltas {
            let val = if d.deleted {
                None
            } else {
                Some(spiller.store_owned(d.value)?)
            };
            prepared.push((d.key, val, d.hlc_ms, d.logical, d.region_id));
        }

        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let mut merged = 0u32;
        for (key, value, hlc_ms, logical, region_id) in prepared {
            if hlc_ms > g.last_hlc_ms {
                g.last_hlc_ms = hlc_ms;
                g.last_logical = logical;
            } else if hlc_ms == g.last_hlc_ms && logical > g.last_logical {
                g.last_logical = logical;
            }
            let incoming_ts = (hlc_ms, logical, region_id);
            let should_apply = match g.store.map().get(&key) {
                None => true,
                Some(existing) => incoming_ts > existing.lww_key(),
            };
            if should_apply {
                let ver = g.bump_version();
                let is_deleted = value.is_none();
                let key_copy = key.clone();
                let prev_live = g.store.upsert_entry(
                    key,
                    DictEntry {
                        value,
                        version: ver,
                        hlc_ms,
                        logical,
                        region_id,
                        expires_at_ms: 0,
                    },
                );
                if is_deleted {
                    if let Some((old_ver, old_exp)) = prev_live {
                        g.retention.on_remove(old_ver, old_exp, &key_copy);
                    }
                } else {
                    g.retention.on_put(&key_copy, prev_live, ver, 0);
                }
                if let Some(ref mut cl) = g.change_log {
                    cl.record(ver, &key_copy, is_deleted);
                }
                if !is_deleted && g.retention.max_entries() > 0 {
                    g.evict_for_capacity(ver, (hlc_ms, logical));
                }
                merged += 1;
            }
        }
        if merged > 0 {
            self.finish_mutation(&g);
        }
        Ok(merged)
    }
}
