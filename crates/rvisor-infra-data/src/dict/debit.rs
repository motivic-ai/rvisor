//! Atomic batched quota debit/credit engine (`Opcode::DictDebit`) and bounded FIFO idempotency
//! log for `DictObject`.

use std::collections::{HashMap, VecDeque};

use super::DictObject;
use crate::catalog::{BlobSpiller, StoredValue};
use crate::error::DataError;
use crate::proto::{
    BinReader, BinWriter, DICT_DEBIT_FLAG_CREATE_IF_MISSING, DICT_DEBIT_FLAG_SATURATING,
    DICT_DEBIT_OUTCOME_WIRE_LEN, DictDebitItem, DictDebitOutcome, DictDebitResp, DictDebitStatus,
    QuotaAccountValue,
};
use crate::service::MutationCheck;
use crate::util::FastBuildHasher;

/// Default maximum number of `(account_key, debit_id)` outcomes retained in a dictionary's
/// idempotency ring before strict FIFO eviction.
pub const DEFAULT_MAX_DEBIT_DEDUP_ENTRIES: usize = 65_536;

/// Minimum serialized byte length of one dedup entry in an `RVDS` snapshot:
/// `key_len(4) + debit_id(16) + outcome(36) = 56`.
const MIN_DEDUP_ENTRY_SNAPSHOT_BYTES: usize = 4 + 16 + DICT_DEBIT_OUTCOME_WIRE_LEN;

/// Bounded deterministic FIFO idempotency ring keyed by `(account_key, debit_id)`.
///
/// Only allocated lazily inside `DictInner` on dictionaries that execute `DictDebit` with a
/// non-zero `debit_id`, keeping zero memory and CPU overhead for ordinary dictionaries.
#[derive(Clone, Debug)]
pub(super) struct DebitDedupLog {
    max_entries: usize,
    map: HashMap<(Vec<u8>, u128), DictDebitOutcome, FastBuildHasher>,
    order: VecDeque<(Vec<u8>, u128)>,
}

impl DebitDedupLog {
    pub(super) fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            map: HashMap::with_hasher(FastBuildHasher::new()),
            order: VecDeque::new(),
        }
    }

    #[inline]
    pub(super) fn get(&self, account_key: &[u8], debit_id: u128) -> Option<DictDebitOutcome> {
        self.map.get(&(account_key.to_vec(), debit_id)).copied()
    }

    pub(super) fn insert(&mut self, key: (Vec<u8>, u128), outcome: DictDebitOutcome) {
        if self.max_entries == 0 {
            return;
        }
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = outcome;
            return;
        }
        while self.order.len() >= self.max_entries {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, outcome);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    /// Exact serialized byte length of the dedup entries (excluding the 4-byte count prefix).
    pub(super) fn estimated_entries_snapshot_bytes(&self) -> usize {
        let mut total = 0usize;
        for (key, _) in &self.order {
            total = total
                .saturating_add(MIN_DEDUP_ENTRY_SNAPSHOT_BYTES)
                .saturating_add(key.len());
        }
        total
    }

    /// Capture entries in exact FIFO order for `FrozenDict`.
    pub(super) fn capture_entries(&self) -> Vec<(Vec<u8>, u128, DictDebitOutcome)> {
        let mut out = Vec::with_capacity(self.order.len());
        for key in &self.order {
            if let Some(&outcome) = self.map.get(key) {
                out.push((key.0.clone(), key.1, outcome));
            }
        }
        out
    }

    /// Encode frozen dedup entries (`count: u32` followed by FIFO entries).
    pub(super) fn encode_frozen_entries(
        entries: &[(Vec<u8>, u128, DictDebitOutcome)],
        w: &mut BinWriter,
    ) {
        w.write_u32(entries.len() as u32);
        for (key, debit_id, outcome) in entries {
            w.write_bytes(key);
            w.write_u128(*debit_id);
            outcome.encode(w);
        }
    }

    /// Decode dedup entries from a snapshot. Returns `Ok(None)` when `count == 0` so ordinary
    /// dictionaries retain zero dedup allocation overhead.
    pub(super) fn decode_snapshot(
        r: &mut BinReader<'_>,
        max_entries: usize,
    ) -> Result<Option<Self>, DataError> {
        let count = r.read_checked_count(MIN_DEDUP_ENTRY_SNAPSHOT_BYTES)?;
        if count == 0 {
            return Ok(None);
        }
        let mut log = Self::new(max_entries.max(count));
        log.map.reserve(count);
        log.order.reserve(count);
        for _ in 0..count {
            let key = r.read_bytes_vec()?;
            let debit_id = r.read_u128()?;
            let outcome = DictDebitOutcome::decode(r)?;
            log.insert((key, debit_id), outcome);
        }
        Ok(Some(log))
    }
}

#[inline]
fn decode_stored_account(
    val: &StoredValue,
    spiller: &BlobSpiller,
) -> Result<QuotaAccountValue, DataError> {
    if let Some(slice) = val.as_inline_slice() {
        QuotaAccountValue::decode(slice)
    } else {
        let bytes = spiller.resolve_to_vec(val)?;
        QuotaAccountValue::decode(&bytes)
    }
}

impl DictObject {
    /// Validate that every item in `items` is well-formed and that every existing live key
    /// referenced by `items` (not expired at `now_ms`) holds a valid 16-byte
    /// [`QuotaAccountValue`], without mutating state.
    pub fn validate_debit_batch(
        &self,
        items: &[DictDebitItem],
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<(), DataError> {
        for item in items {
            item.validate()?;
        }
        if items.is_empty() {
            return Ok(());
        }
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let eval_now = g.retention.has_expiring_entries().then_some(now_ms);
        let entries = g.store.map();
        for item in items {
            if let Some(entry) = entries.get(&item.account_key)
                && entry.is_live_at(eval_now)
                && let Some(ref val) = entry.value
            {
                let _ = decode_stored_account(val, spiller)?;
            }
        }
        Ok(())
    }

    /// Atomically apply a batch of quota debits, credits, or balance queries.
    ///
    /// - Validates every existing value touched by `items` before mutating any key so malformed
    ///   non-16-byte values fail atomically with [`DataError::InvalidArgument`].
    /// - Processes items sequentially in request order so repeated keys and duplicate `debit_id`s
    ///   within the same batch observe prior updates.
    /// - Only [`DictDebitStatus::Applied`] outcomes with `debit_id != 0` are cached in the bounded
    ///   FIFO dedup log (`Missing`, `Insufficient`, and `Overflow` are NOT cached so retries after
    ///   account creation or top-up succeed cleanly).
    pub fn debit_batch(
        &self,
        items: &[DictDebitItem],
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictDebitResp, DataError> {
        self.debit_batch_checked(MutationCheck::default(), items, now_ms, spiller)
    }

    pub(crate) fn debit_batch_checked(
        &self,
        check: MutationCheck<'_>,
        items: &[DictDebitItem],
        now_ms: u64,
        spiller: &BlobSpiller,
    ) -> Result<DictDebitResp, DataError> {
        for item in items {
            item.validate()?;
        }

        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        if items.is_empty() {
            return Ok(DictDebitResp {
                version: g.version,
                outcomes: Vec::new(),
            });
        }

        // Pre-validate every referenced existing live value BEFORE mutating anything so the batch
        // is atomic on invalid non-16-byte dict entries. Ignore entries already expired at now_ms.
        let eval_now = g.retention.has_expiring_entries().then_some(now_ms);
        for item in items {
            if let Some(entry) = g.store.map().get(&item.account_key)
                && entry.is_live_at(eval_now)
                && let Some(ref val) = entry.value
            {
                let _ = decode_stored_account(val, spiller)?;
            }
        }

        let mut outcomes = Vec::with_capacity(items.len());
        let mut batch_ver_hlc: Option<(u64, (u64, u32))> = None;

        // Sweep expired entries deterministically before applying debits, bumping version lazily
        // only when at least one entry is actually expired.
        if g.retention.has_expiring_entries() && g.retention.count_expired_at(now_ms) > 0 {
            let ver = g.bump_version();
            let hlc = g.next_hlc(now_ms);
            g.sweep_expired(now_ms, ver, hlc);
            batch_ver_hlc = Some((ver, hlc));
        }

        for item in items {
            // 1. Exact-once idempotency lookup for non-zero debit_id.
            if item.debit_id != 0
                && let Some(ref dedup) = g.debit_dedup
                && let Some(mut cached) = dedup.get(&item.account_key, item.debit_id)
            {
                cached.deduplicated = true;
                outcomes.push(cached);
                continue;
            }

            // 2. Lookup current account state.
            let existing = match g.store.map().get(&item.account_key) {
                Some(entry) if entry.value.is_some() => Some(decode_stored_account(
                    entry.value.as_ref().expect("checked is_some"),
                    spiller,
                )?),
                _ => None,
            };

            let (created, acct) = match existing {
                Some(a) => (false, a),
                None => {
                    if item.flags & DICT_DEBIT_FLAG_CREATE_IF_MISSING == 0 {
                        outcomes.push(DictDebitOutcome {
                            status: DictDebitStatus::Missing,
                            deduplicated: false,
                            crossed_floor: false,
                            exhausted: false,
                            prev_balance: 0,
                            new_balance: 0,
                            actual_debited: 0,
                            total_debited: 0,
                        });
                        continue;
                    }
                    (true, QuotaAccountValue::new(0, 0))
                }
            };

            // 3. Apply debit (> 0), credit (< 0), or balance query / touch (== 0).
            let (status, new_balance, actual_debited, new_total, crossed_floor, mutated) =
                if item.amount > 0 {
                    let prev_i128 = i128::from(acct.balance);
                    let amt_i128 = i128::from(item.amount);
                    let floor_i128 = i128::from(item.floor);
                    let cand_i128 = prev_i128 - amt_i128;

                    if cand_i128 >= floor_i128 {
                        match (
                            i64::try_from(cand_i128).ok(),
                            acct.total_debited.checked_add(item.amount as u64),
                        ) {
                            (Some(nb), Some(nt)) => {
                                let crossed = acct.balance > item.floor && nb <= item.floor;
                                (DictDebitStatus::Applied, nb, item.amount, nt, crossed, true)
                            }
                            _ => (
                                DictDebitStatus::Overflow,
                                acct.balance,
                                0,
                                acct.total_debited,
                                false,
                                false,
                            ),
                        }
                    } else if item.flags & DICT_DEBIT_FLAG_SATURATING != 0 {
                        if acct.balance <= item.floor {
                            (
                                DictDebitStatus::Applied,
                                acct.balance,
                                0,
                                acct.total_debited,
                                false,
                                created,
                            )
                        } else {
                            let deduct_i128 = prev_i128 - floor_i128;
                            match (
                                i64::try_from(deduct_i128).ok(),
                                u64::try_from(deduct_i128)
                                    .ok()
                                    .and_then(|d| acct.total_debited.checked_add(d)),
                            ) {
                                (Some(deduct), Some(nt)) => {
                                    (DictDebitStatus::Applied, item.floor, deduct, nt, true, true)
                                }
                                _ => (
                                    DictDebitStatus::Overflow,
                                    acct.balance,
                                    0,
                                    acct.total_debited,
                                    false,
                                    false,
                                ),
                            }
                        }
                    } else {
                        (
                            DictDebitStatus::Insufficient,
                            acct.balance,
                            0,
                            acct.total_debited,
                            false,
                            false,
                        )
                    }
                } else if item.amount < 0 {
                    let credit_i128 = i128::from(item.amount).abs();
                    let cand_i128 = i128::from(acct.balance) + credit_i128;
                    match i64::try_from(cand_i128) {
                        Ok(nb) => (
                            DictDebitStatus::Applied,
                            nb,
                            0,
                            acct.total_debited,
                            false,
                            true,
                        ),
                        Err(_) => (
                            DictDebitStatus::Overflow,
                            acct.balance,
                            0,
                            acct.total_debited,
                            false,
                            false,
                        ),
                    }
                } else {
                    (
                        DictDebitStatus::Applied,
                        acct.balance,
                        0,
                        acct.total_debited,
                        false,
                        created,
                    )
                };

            let exists_after = !created || mutated;
            let outcome = DictDebitOutcome {
                status,
                deduplicated: false,
                crossed_floor,
                exhausted: exists_after && new_balance <= item.floor,
                prev_balance: acct.balance,
                new_balance,
                actual_debited,
                total_debited: new_total,
            };

            if mutated {
                let (ver, hlc) = *batch_ver_hlc.get_or_insert_with(|| {
                    let v = g.bump_version();
                    let h = g.next_hlc(now_ms);
                    (v, h)
                });
                let encoded = QuotaAccountValue::new(new_balance, new_total).encode();
                let sv = spiller.store_slice(&encoded)?;
                g.put_internal(item.account_key.clone(), sv, ver, hlc, now_ms);
            }

            if item.debit_id != 0 && status == DictDebitStatus::Applied {
                let dedup = g
                    .debit_dedup
                    .get_or_insert_with(|| DebitDedupLog::new(DEFAULT_MAX_DEBIT_DEDUP_ENTRIES));
                dedup.insert((item.account_key.clone(), item.debit_id), outcome);
            }

            outcomes.push(outcome);
        }

        if batch_ver_hlc.is_some() {
            self.finish_mutation(&g);
        }

        Ok(DictDebitResp {
            version: g.version,
            outcomes,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_debit_dedup_capacity_for_test(&self, max_entries: usize) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.debit_dedup = Some(DebitDedupLog::new(max_entries));
    }

    #[cfg(test)]
    pub(crate) fn debit_dedup_len_for_test(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .debit_dedup
            .as_ref()
            .map_or(0, DebitDedupLog::len)
    }
}
