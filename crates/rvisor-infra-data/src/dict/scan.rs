use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::RwLock;
use std::sync::atomic::Ordering;

use super::store::DictStore;
use super::{DictEntry, DictInner, DictObject};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinWriter, DictKeysResp, MAX_DATA_FRAME_LEN, MAX_DICT_SCAN_LIMIT, MAX_DICT_SCAN_PREVIEW_BYTES,
};

/// Live key bytes copied into one flat buffer, with each key's end offset.
pub(super) fn live_key_arena(store: &DictStore) -> (Vec<u8>, Vec<usize>) {
    let live = store.live_len() as usize;
    let mut arena = Vec::with_capacity(live.saturating_mul(24));
    let mut ends = Vec::with_capacity(live);
    for (k, entry) in store.map() {
        if entry.value.is_some() {
            arena.extend_from_slice(k);
            ends.push(arena.len());
        }
    }
    (arena, ends)
}

pub(super) fn build_btree_from_arena(arena: &[u8], ends: &[usize]) -> BTreeSet<Box<[u8]>> {
    let mut slices: Vec<&[u8]> = Vec::with_capacity(ends.len());
    let mut prev = 0usize;
    for &end in ends {
        slices.push(&arena[prev..end]);
        prev = end;
    }
    slices.sort_unstable();
    slices.into_iter().map(Box::<[u8]>::from).collect()
}

impl DictObject {
    /// Paginated prefix scan over live keys sorted lexicographically, strictly bounded to
    /// `MAX_DATA_FRAME_LEN` wire bytes (truncating the page with `done = false` & `next_cursor`).
    pub fn keys(
        &self,
        prefix: &[u8],
        cursor: u64,
        limit: u32,
        eval_now_ms: Option<u64>,
    ) -> DictKeysResp {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let eval_now = if g.retention.has_expiring_entries() {
            eval_now_ms
        } else {
            None
        };
        let mut matching: Vec<&[u8]> = g
            .store
            .map()
            .iter()
            .filter(|(k, e)| e.is_live_at(eval_now) && k.starts_with(prefix))
            .map(|(k, _)| k.as_slice())
            .collect();
        matching.sort_unstable();
        let total_len = matching.len() as u64;
        let start = usize::try_from(cursor)
            .unwrap_or(usize::MAX)
            .min(matching.len());
        let lim = if limit == 0 { 1024 } else { limit as usize };
        let max_end = start.saturating_add(lim).min(matching.len());

        // DictKeys response header: next_cursor(8) + done(1) + total_len(8) + count(4) = 21 bytes.
        let frame_budget = MAX_DATA_FRAME_LEN as usize;
        let mut wire_bytes = 21usize;
        let mut keys = Vec::new();
        for &k in &matching[start..max_end] {
            let key_wire = 4usize.saturating_add(k.len());
            if wire_bytes.saturating_add(key_wire) > frame_budget {
                break;
            }
            wire_bytes += key_wire;
            keys.push(k.to_vec());
        }
        let actual_end = start + keys.len();
        let next_cursor = actual_end as u64;
        let done = actual_end >= matching.len();
        DictKeysResp {
            next_cursor,
            done,
            total_len,
            keys,
        }
    }

    /// Build the derived live-key ordered index with sorting and `BTreeSet` construction running
    /// outside the dictionary lock. Concurrent key-set mutations during the build are buffered in
    /// `ScanIndexState::Building` and applied before installation.
    fn ensure_scan_index(&self, now_ms: u64) {
        let _build_guard = self
            .scan_build_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            if g.store.is_scan_index_ready() {
                self.last_scan_ms.fetch_max(now_ms, Ordering::AcqRel);
                return;
            }
        }

        // Reset `Building -> None` if an allocation panic unwinds mid-build so writers never keep
        // buffering delta ops.
        struct BuildResetGuard<'a> {
            inner: &'a RwLock<DictInner>,
            active: bool,
        }
        impl Drop for BuildResetGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
                    g.store.abort_scan_index_build();
                }
            }
        }

        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .store
            .begin_scan_index_build();
        let mut reset_guard = BuildResetGuard {
            inner: &self.inner,
            active: true,
        };

        // One pass under the read lock; the sort and the set are built with no lock held.
        let (arena, ends) = {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            live_key_arena(&g.store)
        };
        let set = build_btree_from_arena(&arena, &ends);
        drop((arena, ends));

        self.install_scan_index_build(set, now_ms);
        reset_guard.active = false;
    }

    /// Install a set built outside the lock, replaying the writes logged meanwhile. If a snapshot
    /// restore or a delta-log overflow raced the build, the index is built under the write lock.
    pub(super) fn install_scan_index_build(&self, mut set: BTreeSet<Box<[u8]>>, now_ms: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !g.store.finish_scan_index_build(&mut set) {
            let (arena, ends) = live_key_arena(&g.store);
            g.store
                .install_scan_index(build_btree_from_arena(&arena, &ends));
        }
        self.last_scan_ms.fetch_max(now_ms, Ordering::AcqRel);
        self.has_scan_index.store(true, Ordering::Release);
        self.scan_builds.fetch_add(1, Ordering::Relaxed);
        drop(g);
        drop(set);
    }

    /// Key-cursor paginated scan over live entries matching `prefix` strictly above `after_key`,
    /// ascending in byte order. Builds a derived live-key ordered index on the first scan and
    /// serves each page as a bounded range read under the read lock; any spilled preview range
    /// reads execute after releasing the read lock.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_into_writer(
        &self,
        prefix: &[u8],
        after_key: Option<&[u8]>,
        limit: u32,
        preview_bytes: u32,
        now_ms: u64,
        eval_now_ms: Option<u64>,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let lim = if limit == 0 {
            MAX_DICT_SCAN_LIMIT
        } else {
            limit.min(MAX_DICT_SCAN_LIMIT)
        } as usize;
        let preview_cap = preview_bytes.min(MAX_DICT_SCAN_PREVIEW_BYTES) as usize;
        let max_frame = MAX_DATA_FRAME_LEN as usize;

        struct DeferredScanPage {
            done: bool,
            dict_version: u64,
            live_len: u64,
            entries: Vec<(Vec<u8>, u64, StoredValue)>,
        }

        let lower = match after_key {
            Some(after) if after >= prefix => Bound::Excluded(after),
            _ if !prefix.is_empty() => Bound::Included(prefix),
            _ => Bound::Unbounded,
        };

        let deferred: Option<DeferredScanPage>;
        loop {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let Some(index) = g.store.scan_index_ready() else {
                drop(g);
                self.ensure_scan_index(now_ms);
                continue;
            };

            self.last_scan_ms.fetch_max(now_ms, Ordering::AcqRel);
            debug_assert_eq!(
                index.len(),
                g.store.live_len() as usize,
                "scan index length drifted from live_len"
            );

            let eval_now = if g.retention.has_expiring_entries() {
                eval_now_ms
            } else {
                None
            };
            let dict_version = g.version;
            let live_len = g.live_len_at(eval_now);
            let entries = g.store.map();

            // Response header: done(1) + dict_version(8) + live_len(8) + count(4) = 21 bytes.
            let mut wire_bytes = 21usize;
            let mut selected: Vec<(&[u8], &DictEntry)> = Vec::with_capacity(lim);
            let mut has_more = false;
            let mut any_spilled_preview = false;
            let mut examined = 0u64;

            for k in index.range::<[u8], _>((lower, Bound::Unbounded)) {
                let k_slice: &[u8] = k.as_ref();
                if !k_slice.starts_with(prefix) {
                    break;
                }
                examined += 1;

                let Some(entry) = entries.get(k_slice) else {
                    debug_assert!(false, "scan index contains key absent from map");
                    continue;
                };
                if !entry.is_live_at(eval_now) {
                    continue;
                }
                let Some(val) = entry.value.as_ref() else {
                    debug_assert!(false, "scan index contains tombstoned key");
                    continue;
                };

                if selected.len() == lim {
                    has_more = true;
                    break;
                }

                let preview_len = preview_cap.min(val.byte_len());
                // Entry: key_len(4) + key + version(8) + value_len(8) + preview_len(4) + preview.
                let entry_wire = 24usize
                    .saturating_add(k_slice.len())
                    .saturating_add(preview_len);
                if wire_bytes.saturating_add(entry_wire) > max_frame {
                    if selected.is_empty() {
                        return Err(DataError::InvalidFrame(format!(
                            "DictScan entry exceeds max frame size {MAX_DATA_FRAME_LEN}"
                        )));
                    }
                    has_more = true;
                    break;
                }
                wire_bytes += entry_wire;
                if preview_len > 0 && val.is_spilled() {
                    any_spilled_preview = true;
                }
                selected.push((k_slice, entry));
            }

            self.indexed_scans.fetch_add(1, Ordering::Relaxed);
            self.last_scan_keys_examined
                .store(examined, Ordering::Relaxed);

            let done = !has_more;
            if !any_spilled_preview {
                out.reserve(wire_bytes);
                out.write_u8(u8::from(done));
                out.write_u64(dict_version);
                out.write_u64(live_len);
                out.write_u32(selected.len() as u32);
                for (k_slice, entry) in &selected {
                    let val = entry.value.as_ref().expect("scan filtered to live entries");
                    out.write_bytes(k_slice);
                    out.write_u64(entry.version);
                    out.write_u64(val.byte_len() as u64);
                    let take = preview_cap.min(val.byte_len());
                    if take == 0 {
                        out.write_bytes(&[]);
                    } else if let Some(slice) = val.as_inline_slice() {
                        out.write_bytes(&slice[..take]);
                    }
                }
                return Ok(());
            }

            let mut snap = Vec::with_capacity(selected.len());
            for (k_slice, entry) in &selected {
                let val = entry.value.as_ref().expect("scan filtered to live entries");
                snap.push((k_slice.to_vec(), entry.version, val.clone()));
            }
            deferred = Some(DeferredScanPage {
                done,
                dict_version,
                live_len,
                entries: snap,
            });
            break;
        }

        if let Some(page) = deferred {
            out.write_u8(u8::from(page.done));
            out.write_u64(page.dict_version);
            out.write_u64(page.live_len);
            out.write_u32(page.entries.len() as u32);
            for (key, version, val) in page.entries {
                out.write_bytes(&key);
                out.write_u64(version);
                out.write_u64(val.byte_len() as u64);
                spiller.write_preview_bytes(&val, preview_cap, out)?;
            }
        }
        Ok(())
    }
}
