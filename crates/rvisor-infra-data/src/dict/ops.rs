use super::{DictCasPreview, DictObject, PreparedDictTxWrite};
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{BinWriter, DictCasResp, DictTxWrite, MAX_DATA_FRAME_LEN};
use crate::service::MutationCheck;

impl DictObject {
    /// Snapshot raw `(version, StoredValue)` handles for a batch of keys under a single read lock,
    /// filtering out entries expired at `eval_now_ms` when `Some`.
    pub(crate) fn get_batch_raw(
        &self,
        keys: &[&[u8]],
        eval_now_ms: Option<u64>,
    ) -> Vec<Option<(u64, StoredValue)>> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let eval_now = if g.retention.has_expiring_entries() {
            eval_now_ms
        } else {
            None
        };
        let entries = g.store.map();
        let mut out = Vec::with_capacity(keys.len());
        for &k in keys {
            if let Some(entry) = entries.get(k)
                && entry.is_live_at(eval_now)
                && let Some(ref val) = entry.value
            {
                out.push(Some((entry.version, val.clone())));
            } else {
                out.push(None);
            }
        }
        out
    }

    /// Snapshot the raw `(version, StoredValue)` handle for a single key under a read lock,
    /// filtering out an entry expired at `eval_now_ms` when `Some`.
    pub(crate) fn get_raw(
        &self,
        key: &[u8],
        eval_now_ms: Option<u64>,
    ) -> Option<(u64, StoredValue)> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let eval_now = if g.retention.has_expiring_entries() {
            eval_now_ms
        } else {
            None
        };
        g.store
            .map()
            .get(key)
            .filter(|e| e.is_live_at(eval_now))
            .and_then(|e| e.value.as_ref().map(|v| (e.version, v.clone())))
    }

    /// Batched `DictGet` encoding directly into `out`.
    /// Enforces `MAX_DATA_FRAME_LEN` BEFORE allocating snapshots or writing wire bytes so
    /// repeated-key amplification requests cannot OOM the server.
    pub fn get_batch_into_writer(
        &self,
        keys: &[&[u8]],
        eval_now_ms: Option<u64>,
        spiller: &BlobSpiller,
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let deferred: Option<Vec<Option<(u64, StoredValue)>>>;
        {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let eval_now = if g.retention.has_expiring_entries() {
                eval_now_ms
            } else {
                None
            };
            let entries = g.store.map();
            let mut any_spilled = false;
            let mut wire_bytes = 4usize; // count: u32
            for &k in keys {
                let entry_wire = if let Some(entry) = entries.get(k)
                    && entry.is_live_at(eval_now)
                    && let Some(ref val) = entry.value
                {
                    if val.is_spilled() {
                        any_spilled = true;
                    }
                    13usize.saturating_add(val.byte_len()) // present(1) + ver(8) + len(4) + bytes
                } else {
                    1usize // present(1)
                };
                wire_bytes = wire_bytes.saturating_add(entry_wire);
                if wire_bytes > max_frame {
                    return Err(DataError::InvalidFrame(format!(
                        "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                    )));
                }
            }
            if !any_spilled {
                out.reserve(wire_bytes);
                out.write_u32(keys.len() as u32);
                for &k in keys {
                    if let Some(entry) = entries.get(k)
                        && entry.is_live_at(eval_now)
                        && let Some(ref val) = entry.value
                    {
                        out.write_u8(1);
                        out.write_u64(entry.version);
                        if let Some(slice) = val.as_inline_slice() {
                            out.write_bytes(slice);
                        }
                    } else {
                        out.write_u8(0);
                    }
                }
                return Ok(());
            }

            let mut snap = Vec::with_capacity(keys.len());
            for &k in keys {
                if let Some(entry) = entries.get(k)
                    && entry.is_live_at(eval_now)
                    && let Some(ref val) = entry.value
                {
                    snap.push(Some((entry.version, val.clone())));
                } else {
                    snap.push(None);
                }
            }
            deferred = Some(snap);
        }

        if let Some(snap) = deferred {
            let start_len = out.len();
            out.write_u32(snap.len() as u32);
            for item in snap {
                match item {
                    Some((ver, val)) => {
                        let next_wire = (out.len() - start_len)
                            .saturating_add(13)
                            .saturating_add(val.byte_len());
                        if next_wire > max_frame {
                            return Err(DataError::InvalidFrame(format!(
                                "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                            )));
                        }
                        out.write_u8(1);
                        out.write_u64(ver);
                        spiller.write_resolved_bytes(&val, out)?;
                        if out.len() - start_len > max_frame {
                            return Err(DataError::InvalidFrame(format!(
                                "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                            )));
                        }
                    }
                    None => out.write_u8(0),
                }
            }
        }
        Ok(())
    }

    /// Batched `DictPut`. Returns `(new_version, written_count)`.
    pub fn put_batch(&self, pairs: Vec<(Vec<u8>, StoredValue)>, now_ms: u64) -> (u64, u32) {
        self.put_batch_checked(MutationCheck::default(), pairs, now_ms)
            .expect("unrestricted mutation")
    }

    pub(crate) fn put_batch_checked(
        &self,
        check: MutationCheck<'_>,
        pairs: Vec<(Vec<u8>, StoredValue)>,
        now_ms: u64,
    ) -> Result<(u64, u32), DataError> {
        #[cfg(test)]
        let _unwind = crate::service::parked_export::AfterDictUnlock;
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        if pairs.is_empty() {
            return Ok((g.version, 0));
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        g.sweep_expired(now_ms, ver, hlc);
        let written = pairs.len() as u32;
        for (k, v) in pairs {
            g.put_internal(k, v, ver, hlc, now_ms);
            #[cfg(test)]
            if crate::service::parked_export::PANIC_AFTER_KEY.replace(false) {
                panic!("injected fault after first dict key");
            }
        }
        self.finish_mutation(&g);
        Ok((ver, written))
    }

    /// Batched `DictDelete`. Returns `(deleted_count, version)`.
    pub fn delete_batch(&self, keys: &[Vec<u8>], now_ms: u64) -> (u32, u64) {
        self.delete_batch_checked(MutationCheck::default(), keys, now_ms)
            .expect("unrestricted mutation")
    }

    pub(crate) fn delete_batch_checked(
        &self,
        check: MutationCheck<'_>,
        keys: &[Vec<u8>],
        now_ms: u64,
    ) -> Result<(u32, u64), DataError> {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        if keys.is_empty() {
            return Ok((0, g.version));
        }
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        g.sweep_expired(now_ms, ver, hlc);
        let mut deleted = 0u32;
        for k in keys {
            if g.delete_internal(k, ver, hlc) {
                deleted += 1;
            }
        }
        self.finish_mutation(&g);
        Ok((deleted, ver))
    }

    /// Validate a `DictCas` precondition WITHOUT mutating the dictionary (caller holds
    /// `durable_gate` so no concurrent durable writer can race before WAL commit).
    pub fn preview_cas(
        &self,
        key: &[u8],
        expected: Option<&[u8]>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasPreview, DataError> {
        let snap = {
            let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let eval_now = g.retention.has_expiring_entries().then_some(now_ms);
            g.store
                .map()
                .get(key)
                .filter(|e| e.is_live_at(eval_now))
                .and_then(|e| e.value.as_ref().map(|v| (e.version, v.clone())))
        };
        let (cur_bytes, cur_ver) = match snap {
            Some((ver, val)) => (Some(spiller.resolve_to_vec(&val)?), ver),
            None => (None, 0),
        };
        let matches = match (cur_bytes.as_deref(), expected) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if matches {
            Ok(DictCasPreview::Match)
        } else {
            Ok(DictCasPreview::Mismatch {
                version: cur_ver,
                current: cur_bytes,
            })
        }
    }

    /// Apply a previously validated & WAL-committed `DictCas` mutation.
    pub fn apply_cas_swap(
        &self,
        key: Vec<u8>,
        stored_new: Option<StoredValue>,
        now_ms: u64,
    ) -> u64 {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        g.sweep_expired(now_ms, ver, hlc);
        match stored_new {
            Some(v) => g.put_internal(key, v, ver, hlc, now_ms),
            None => {
                g.delete_internal(&key, ver, hlc);
            }
        }
        self.finish_mutation(&g);
        ver
    }

    /// Atomic compare-and-swap on a single key (non-durable direct path).
    pub fn cas(
        &self,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasResp, DataError> {
        let stored_new = match new_value {
            Some(ref bytes) => Some(spiller.store_slice(bytes)?),
            None => None,
        };
        self.cas_with_stored(key, expected, stored_new, new_value, now_ms, spiller)
    }

    /// Atomic compare-and-swap using an already-spilled candidate [`StoredValue`].
    pub fn cas_with_stored(
        &self,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        stored_new: Option<StoredValue>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasResp, DataError> {
        self.cas_with_stored_checked(
            MutationCheck::default(),
            key,
            expected,
            stored_new,
            new_value,
            now_ms,
            spiller,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cas_with_stored_checked(
        &self,
        check: MutationCheck<'_>,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        stored_new: Option<StoredValue>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictCasResp, DataError> {
        let (mut g, cur_bytes, cur_ver) = check.locked(|| {
            let g = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let eval_now = g.retention.has_expiring_entries().then_some(now_ms);
            let (cur_bytes, cur_ver) = match g.store.map().get(&key) {
                Some(entry) if entry.is_live_at(eval_now) => {
                    let bytes = spiller.resolve_to_vec(entry.value.as_ref().unwrap())?;
                    (Some(bytes), entry.version)
                }
                _ => (None, 0),
            };
            Ok::<_, DataError>((g, cur_bytes, cur_ver))
        })??;

        let matches = match (cur_bytes.as_deref(), expected) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        };

        if !matches {
            return Ok(DictCasResp {
                swapped: false,
                version: cur_ver,
                current: cur_bytes,
            });
        }

        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        g.sweep_expired(now_ms, ver, hlc);
        match stored_new {
            Some(v) => g.put_internal(key, v, ver, hlc, now_ms),
            None => {
                g.delete_internal(&key, ver, hlc);
            }
        }
        self.finish_mutation(&g);
        Ok(DictCasResp {
            swapped: true,
            version: ver,
            current: new_value,
        })
    }

    /// Atomic compare-and-swap on an encrypted dictionary (non-durable direct path), unsealing the
    /// currently stored ciphertext under the write lock before comparing against `expected`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cas_with_stored_and_unseal_checked<F>(
        &self,
        check: MutationCheck<'_>,
        key: Vec<u8>,
        expected: Option<&[u8]>,
        stored_new: Option<StoredValue>,
        new_value: Option<Vec<u8>>,
        now_ms: u64,
        spiller: &BlobSpiller,
        unseal: F,
    ) -> Result<DictCasResp, DataError>
    where
        F: FnOnce(&[u8]) -> Result<Vec<u8>, DataError>,
    {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        let eval_now = g.retention.has_expiring_entries().then_some(now_ms);
        let (cur_bytes, cur_ver) = match g.store.map().get(&key) {
            Some(entry) if entry.is_live_at(eval_now) => {
                let raw = spiller.resolve_to_vec(entry.value.as_ref().unwrap())?;
                let plaintext = unseal(&raw)?;
                (Some(plaintext), entry.version)
            }
            _ => (None, 0),
        };

        let matches = match (cur_bytes.as_deref(), expected) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        };

        if !matches {
            return Ok(DictCasResp {
                swapped: false,
                version: cur_ver,
                current: cur_bytes,
            });
        }

        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        g.sweep_expired(now_ms, ver, hlc);
        match stored_new {
            Some(v) => g.put_internal(key, v, ver, hlc, now_ms),
            None => {
                g.delete_internal(&key, ver, hlc);
            }
        }
        self.finish_mutation(&g);
        Ok(DictCasResp {
            swapped: true,
            version: ver,
            current: new_value,
        })
    }

    /// Validate OCC `DictTx` read checks WITHOUT mutating the dictionary.
    pub fn validate_tx(
        &self,
        read_checks: &[(Vec<u8>, u64)],
        now_ms: u64,
    ) -> Result<(), DataError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let eval_now = g.retention.has_expiring_entries().then_some(now_ms);
        let entries = g.store.map();
        for (key, expected_ver) in read_checks {
            let actual_ver = entries
                .get(key)
                .filter(|e| e.is_live_at(eval_now))
                .map_or(0, |e| e.version);
            if actual_ver != *expected_ver {
                return Err(DataError::TxConflict(format!(
                    "version conflict on key len {}: expected {expected_ver}, actual {actual_ver}",
                    key.len()
                )));
            }
        }
        Ok(())
    }

    /// Apply a pre-spilled list of `DictTx` writes atomically under a single write lock and a
    /// single version bump (used by both durable commit and deterministic WAL replay).
    pub fn apply_prepared_tx(&self, writes: Vec<PreparedDictTxWrite>, now_ms: u64) -> u64 {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        g.sweep_expired(now_ms, ver, hlc);
        for w in writes {
            match w {
                PreparedDictTxWrite::Put(k, v) => g.put_internal(k, v, ver, hlc, now_ms),
                PreparedDictTxWrite::Delete(k) => {
                    g.delete_internal(&k, ver, hlc);
                }
            }
        }
        self.finish_mutation(&g);
        ver
    }

    /// Execute an atomic multi-key optimistic concurrency transaction (`DictTx`) using already
    /// pre-spilled writes (non-durable direct path).
    pub fn tx_prepared(
        &self,
        read_checks: &[(Vec<u8>, u64)],
        prepared: Vec<PreparedDictTxWrite>,
        now_ms: u64,
    ) -> Result<u64, DataError> {
        self.tx_prepared_checked(MutationCheck::default(), read_checks, prepared, now_ms)
    }

    pub(crate) fn tx_prepared_checked(
        &self,
        check: MutationCheck<'_>,
        read_checks: &[(Vec<u8>, u64)],
        prepared: Vec<PreparedDictTxWrite>,
        now_ms: u64,
    ) -> Result<u64, DataError> {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        let eval_now = g.retention.has_expiring_entries().then_some(now_ms);
        for (key, expected_ver) in read_checks {
            let actual_ver = g
                .store
                .map()
                .get(key)
                .filter(|e| e.is_live_at(eval_now))
                .map_or(0, |e| e.version);
            if actual_ver != *expected_ver {
                return Err(DataError::TxConflict(format!(
                    "version conflict on key len {}: expected {expected_ver}, actual {actual_ver}",
                    key.len()
                )));
            }
        }

        let ver = g.bump_version();
        let hlc = g.next_hlc(now_ms);
        g.sweep_expired(now_ms, ver, hlc);
        for w in prepared {
            match w {
                PreparedDictTxWrite::Put(k, v) => g.put_internal(k, v, ver, hlc, now_ms),
                PreparedDictTxWrite::Delete(k) => {
                    g.delete_internal(&k, ver, hlc);
                }
            }
        }
        self.finish_mutation(&g);
        Ok(ver)
    }

    /// Execute an atomic multi-key optimistic concurrency transaction (`DictTx`).
    ///
    /// Each `(key, expected_version)` requires the key to be absent when `expected_version == 0`,
    /// or present with exact `version == expected_version` otherwise. Any mismatch aborts the
    /// entire transaction with [`DataError::TxConflict`].
    pub fn tx(
        &self,
        read_checks: &[(Vec<u8>, u64)],
        writes: Vec<DictTxWrite>,
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<u64, DataError> {
        let mut prepared = Vec::with_capacity(writes.len());
        for w in writes {
            match w {
                DictTxWrite::Put { key, value } => {
                    prepared.push(PreparedDictTxWrite::Put(key, spiller.store_owned(value)?));
                }
                DictTxWrite::Delete { key } => {
                    prepared.push(PreparedDictTxWrite::Delete(key));
                }
            }
        }
        self.tx_prepared(read_checks, prepared, now_ms)
    }
}
