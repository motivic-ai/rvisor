//! Distributed `Counter` primitive supporting PN-Counter CRDT (`Regional`) and exact bounded
//! leader counter with CAS (`Global`).

use std::collections::BTreeMap;
use std::sync::RwLock;

use crate::error::DataError;
use crate::proto::{BinReader, BinWriter, Consistency, CounterCasResp, CounterDeltaSlot};
use crate::service::MutationCheck;

/// Result of validating a `CounterCas` precondition without mutating the counter.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CounterCasPreview {
    Match(i64),
    Mismatch(i64),
}

pub(crate) const MAX_PIPELINED_DELTA: i64 = 1 << 36;

struct CounterInner {
    consistency: Consistency,
    region_id: u32,
    min_val: Option<i64>,
    max_val: Option<i64>,
    /// PN-Counter per-region `(pos, neg)` tallies used when `consistency == Regional`.
    slots: BTreeMap<u32, (u64, u64)>,
    /// Exact value used when `consistency == Global`.
    global_value: i64,
    /// Monotonic generation incremented on every local Regional mutation so concurrent writes
    /// during cross-region `SyncCounterDelta` RPCs are never lost.
    dirty_gen: u64,
    /// Highest `dirty_gen` confirmed synced to all configured remote regions.
    synced_gen: u64,
}

impl CounterInner {
    fn current_value(&self) -> i64 {
        match self.consistency {
            Consistency::Global => self.global_value,
            Consistency::Regional => {
                let mut total: i128 = 0;
                for &(pos, neg) in self.slots.values() {
                    total += i128::from(pos);
                    total -= i128::from(neg);
                }
                total.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
            }
        }
    }

    fn check_bounds(&self, current: i64, candidate: i128) -> Result<i64, DataError> {
        let Ok(val) = i64::try_from(candidate) else {
            return Err(DataError::BoundViolated {
                current_value: current,
                min_val: self.min_val,
                max_val: self.max_val,
                msg: format!("counter value {candidate} overflows i64"),
            });
        };
        if let Some(min) = self.min_val
            && val < min
        {
            return Err(DataError::BoundViolated {
                current_value: current,
                min_val: self.min_val,
                max_val: self.max_val,
                msg: format!("counter value {val} violates min bound {min}"),
            });
        }
        if let Some(max) = self.max_val
            && val > max
        {
            return Err(DataError::BoundViolated {
                current_value: current,
                min_val: self.min_val,
                max_val: self.max_val,
                msg: format!("counter value {val} violates max bound {max}"),
            });
        }
        Ok(val)
    }

    fn check_delta_regional(&self, delta: i128) -> Result<(), DataError> {
        let (cur_pos, cur_neg) = self.slots.get(&self.region_id).copied().unwrap_or((0, 0));
        if delta >= 0 {
            let inc = u64::try_from(delta).map_err(|_| {
                DataError::InvalidArgument(format!(
                    "regional counter positive delta {delta} exceeds u64::MAX"
                ))
            })?;
            if cur_pos.checked_add(inc).is_none() {
                return Err(DataError::InvalidArgument(format!(
                    "regional counter positive slot overflow ({cur_pos} + {inc} > u64::MAX)"
                )));
            }
        } else {
            let dec = u64::try_from(delta.unsigned_abs()).map_err(|_| {
                DataError::InvalidArgument(format!(
                    "regional counter negative delta {delta} exceeds u64::MAX"
                ))
            })?;
            if cur_neg.checked_add(dec).is_none() {
                return Err(DataError::InvalidArgument(format!(
                    "regional counter negative slot overflow ({cur_neg} + {dec} > u64::MAX)"
                )));
            }
        }
        Ok(())
    }

    fn apply_delta_regional(&mut self, delta: i128) -> Result<(), DataError> {
        self.check_delta_regional(delta)?;
        let slot = self.slots.entry(self.region_id).or_insert((0, 0));
        if delta >= 0 {
            let inc = u64::try_from(delta).expect("checked in check_delta_regional");
            slot.0 = slot
                .0
                .checked_add(inc)
                .expect("checked in check_delta_regional");
        } else {
            let dec = u64::try_from(delta.unsigned_abs()).expect("checked in check_delta_regional");
            slot.1 = slot
                .1
                .checked_add(dec)
                .expect("checked in check_delta_regional");
        }
        self.dirty_gen += 1;
        Ok(())
    }
}

/// Thread-safe counter supporting PN-Counter CRDT (`Regional`) and exact bounded CAS (`Global`).
pub struct CounterObject {
    inner: RwLock<CounterInner>,
}

impl std::fmt::Debug for CounterObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("CounterObject")
            .field("consistency", &g.consistency)
            .field("value", &g.current_value())
            .field("min_val", &g.min_val)
            .field("max_val", &g.max_val)
            .finish()
    }
}

impl CounterObject {
    pub fn new(
        consistency: Consistency,
        region_id: u32,
        min_val: Option<i64>,
        max_val: Option<i64>,
    ) -> Result<Self, DataError> {
        if let (Some(lo), Some(hi)) = (min_val, max_val)
            && lo > hi
        {
            return Err(DataError::InvalidArgument(format!(
                "counter min_val ({lo}) > max_val ({hi})"
            )));
        }
        if consistency == Consistency::Regional && (min_val.is_some() || max_val.is_some()) {
            return Err(DataError::InvalidArgument(
                "bounded counters (min_val / max_val) require Consistency::Global".into(),
            ));
        }
        // Start at 0 if within bounds, otherwise clamp initial value to min_val (or max_val).
        // Regional counters have no bounds and always start at 0 (no multi-region initial sum
        // multiplication!).
        let initial = match (min_val, max_val) {
            (Some(lo), _) if 0 < lo => lo,
            (_, Some(hi)) if 0 > hi => hi,
            _ => 0,
        };
        Ok(Self {
            inner: RwLock::new(CounterInner {
                consistency,
                region_id,
                min_val,
                max_val,
                slots: BTreeMap::new(),
                global_value: initial,
                dirty_gen: 0,
                synced_gen: 0,
            }),
        })
    }

    pub fn is_unbounded(&self) -> bool {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        g.min_val.is_none() && g.max_val.is_none()
    }

    /// Returns `true` when the counter is unbounded and far from `i64`/`u64` overflow limits so
    /// concurrent durable `CounterAdd`s can safely coalesce via the ordered post-sync apply queue.
    pub fn is_safe_to_pipeline_add(&self, delta: i64) -> bool {
        self.is_safe_to_pipeline_add_with_pending(delta, 0)
    }

    /// Stronger variant checked under `durable_gate` against the number of in-flight pending
    /// applies so concurrent pipelined adds (or a racing `CounterSet`) can never overflow `i64`
    /// or `u64` after commit.
    pub fn is_safe_to_pipeline_add_with_pending(&self, delta: i64, pending_count: usize) -> bool {
        if pending_count >= 65_536 {
            return false;
        }
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if g.min_val.is_some() || g.max_val.is_some() {
            return false;
        }
        let cur = g.current_value();
        let max_cur = i64::MAX / 4;
        if cur.saturating_abs() > max_cur || delta.saturating_abs() > MAX_PIPELINED_DELTA {
            return false;
        }
        if g.consistency == Consistency::Regional {
            let (pos, neg) = g.slots.get(&g.region_id).copied().unwrap_or((0, 0));
            let limit = u64::MAX / 4;
            if pos > limit || neg > limit {
                return false;
            }
        }
        true
    }

    pub fn get(&self) -> i64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current_value()
    }

    /// Validate `add(delta)` bounds and slot overflow WITHOUT mutating state.
    pub fn validate_add(&self, delta: i64) -> Result<(), DataError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let cur = g.current_value();
        let _ = g.check_bounds(cur, i128::from(cur) + i128::from(delta))?;
        if g.consistency == Consistency::Regional {
            g.check_delta_regional(i128::from(delta))?;
        }
        Ok(())
    }

    /// Validate `set(value)` bounds and slot overflow WITHOUT mutating state.
    pub fn validate_set(&self, value: i64) -> Result<(), DataError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let prev = g.current_value();
        let checked = g.check_bounds(prev, i128::from(value))?;
        if g.consistency == Consistency::Regional {
            let diff = i128::from(checked) - i128::from(prev);
            g.check_delta_regional(diff)?;
        }
        Ok(())
    }

    /// Validate `cas(expected, new_value)` precondition, bounds, and overflow WITHOUT mutating.
    pub fn preview_cas(
        &self,
        expected: i64,
        new_value: i64,
    ) -> Result<CounterCasPreview, DataError> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let cur = g.current_value();
        if cur != expected {
            return Ok(CounterCasPreview::Mismatch(cur));
        }
        let checked = g.check_bounds(cur, i128::from(new_value))?;
        if g.consistency == Consistency::Regional {
            let diff = i128::from(checked) - i128::from(cur);
            g.check_delta_regional(diff)?;
        }
        Ok(CounterCasPreview::Match(checked))
    }

    pub fn add(&self, delta: i64) -> Result<i64, DataError> {
        self.add_checked(MutationCheck::default(), delta)
    }

    pub(crate) fn add_checked(
        &self,
        check: MutationCheck<'_>,
        delta: i64,
    ) -> Result<i64, DataError> {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        let cur = g.current_value();
        let next = g.check_bounds(cur, i128::from(cur) + i128::from(delta))?;
        match g.consistency {
            Consistency::Global => {
                g.global_value = next;
            }
            Consistency::Regional => {
                g.apply_delta_regional(i128::from(delta))?;
            }
        }
        Ok(g.current_value())
    }

    pub fn set(&self, value: i64) -> Result<(i64, i64), DataError> {
        self.set_checked(MutationCheck::default(), value)
    }

    pub(crate) fn set_checked(
        &self,
        check: MutationCheck<'_>,
        value: i64,
    ) -> Result<(i64, i64), DataError> {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        let prev = g.current_value();
        let checked = g.check_bounds(prev, i128::from(value))?;
        match g.consistency {
            Consistency::Global => {
                g.global_value = checked;
            }
            Consistency::Regional => {
                let diff = i128::from(checked) - i128::from(prev);
                g.apply_delta_regional(diff)?;
            }
        }
        Ok((prev, g.current_value()))
    }

    pub fn cas(&self, expected: i64, new_value: i64) -> Result<CounterCasResp, DataError> {
        self.cas_checked(MutationCheck::default(), expected, new_value)
    }

    pub(crate) fn cas_checked(
        &self,
        check: MutationCheck<'_>,
        expected: i64,
        new_value: i64,
    ) -> Result<CounterCasResp, DataError> {
        let mut g = check.locked(|| self.inner.write().unwrap_or_else(|e| e.into_inner()))?;
        let cur = g.current_value();
        if cur != expected {
            return Ok(CounterCasResp {
                swapped: false,
                current_value: cur,
            });
        }
        let checked = g.check_bounds(cur, i128::from(new_value))?;
        match g.consistency {
            Consistency::Global => {
                g.global_value = checked;
            }
            Consistency::Regional => {
                let diff = i128::from(checked) - i128::from(cur);
                g.apply_delta_regional(diff)?;
            }
        }
        Ok(CounterCasResp {
            swapped: true,
            current_value: g.current_value(),
        })
    }

    /// Update cached local value for a remote-homed `Global` counter.
    pub fn apply_cache_value(&self, value: i64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.global_value = value;
    }

    pub fn is_dirty(&self) -> bool {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        g.dirty_gen > g.synced_gen
    }

    /// Snapshot `(dirty_gen, slots)` BEFORE cross-region RPCs so concurrent updates made during
    /// the RPC keep `dirty_gen > snap_gen` when [`Self::clear_dirty_up_to`] is called.
    pub fn export_delta_with_gen(&self) -> (u64, Vec<CounterDeltaSlot>) {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let slots = g
            .slots
            .iter()
            .map(|(&region_id, &(pos, neg))| CounterDeltaSlot {
                region_id,
                pos,
                neg,
            })
            .collect();
        (g.dirty_gen, slots)
    }

    /// Mark writes up to `snap_gen` as synced; leaves the counter dirty if newer writes landed.
    pub fn clear_dirty_up_to(&self, snap_gen: u64) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if snap_gen > g.synced_gen {
            g.synced_gen = snap_gen;
        }
    }

    /// Export PN-Counter CRDT slots for cross-region `SyncCounterDelta`.
    pub fn export_delta(&self, clear_dirty: bool) -> Vec<CounterDeltaSlot> {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if clear_dirty {
            g.synced_gen = g.dirty_gen;
        }
        g.slots
            .iter()
            .map(|(&region_id, &(pos, neg))| CounterDeltaSlot {
                region_id,
                pos,
                neg,
            })
            .collect()
    }

    /// Component-wise max merge for PN-Counter CRDT (commutative, associative, idempotent).
    pub fn merge_delta(&self, slots: &[CounterDeltaSlot]) -> i64 {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        for s in slots {
            let entry = g.slots.entry(s.region_id).or_insert((0, 0));
            if s.pos > entry.0 {
                entry.0 = s.pos;
            }
            if s.neg > entry.1 {
                entry.1 = s.neg;
            }
        }
        g.current_value()
    }

    /// Estimate the serialized byte size produced by [`Self::encode_snapshot`].
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        12usize.saturating_add(g.slots.len().saturating_mul(20))
    }

    /// Capture a point-in-time frozen snapshot so serialization can run off the Raft actor thread.
    pub fn capture_snapshot(&self) -> FrozenCounter {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let estimated_bytes = 12usize.saturating_add(g.slots.len().saturating_mul(20));
        let slots = g
            .slots
            .iter()
            .map(|(&region_id, &(pos, neg))| (region_id, pos, neg))
            .collect();
        FrozenCounter {
            global_value: g.global_value,
            slots,
            estimated_bytes,
        }
    }

    /// Encode canonical binary state for Raft snapshotting.
    pub fn encode_snapshot(&self, w: &mut BinWriter) {
        self.capture_snapshot().encode(w);
    }

    /// Restore counter state from a snapshot produced by [`Self::encode_snapshot`].
    pub fn restore_snapshot(&self, r: &mut BinReader<'_>) -> Result<(), DataError> {
        let global_value = r.read_i64()?;
        let count = r.read_checked_count(20)?;
        let mut slots = BTreeMap::new();
        for _ in 0..count {
            let region_id = r.read_u32()?;
            let pos = r.read_u64()?;
            let neg = r.read_u64()?;
            slots.insert(region_id, (pos, neg));
        }
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.global_value = global_value;
        g.slots = slots;
        g.dirty_gen = 0;
        g.synced_gen = 0;
        Ok(())
    }
}

/// Point-in-time frozen snapshot of a [`CounterObject`].
pub struct FrozenCounter {
    global_value: i64,
    slots: Vec<(u32, u64, u64)>,
    estimated_bytes: usize,
}

impl FrozenCounter {
    /// Estimated serialized byte length of this frozen counter snapshot.
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes
    }

    /// Encode this frozen counter into the canonical `RVDS` v3 counter body format.
    pub fn encode(self, w: &mut BinWriter) {
        w.write_i64(self.global_value);
        w.write_u32(self.slots.len() as u32);
        for (region_id, pos, neg) in self.slots {
            w.write_u32(region_id);
            w.write_u64(pos);
            w.write_u64(neg);
        }
    }
}
