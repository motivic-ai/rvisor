//! Distributed `Counter` primitive supporting PN-Counter CRDT (`Regional`) and exact bounded
//! leader counter with CAS (`Global`).

use std::collections::BTreeMap;
use std::sync::RwLock;

use crate::error::DataError;
use crate::proto::{Consistency, CounterCasResp, CounterDeltaSlot};

struct CounterInner {
    consistency: Consistency,
    region_id: u32,
    min_val: Option<i64>,
    max_val: Option<i64>,
    /// PN-Counter per-region `(pos, neg)` tallies used when `consistency == Regional`.
    slots: BTreeMap<u32, (u64, u64)>,
    /// Exact value used when `consistency == Global`.
    global_value: i64,
    dirty: bool,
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

    fn apply_delta_regional(&mut self, delta: i128) {
        let slot = self.slots.entry(self.region_id).or_insert((0, 0));
        if delta >= 0 {
            slot.0 = slot
                .0
                .saturating_add(u64::try_from(delta).unwrap_or(u64::MAX));
        } else {
            slot.1 = slot
                .1
                .saturating_add(u64::try_from(delta.unsigned_abs()).unwrap_or(u64::MAX));
        }
        self.dirty = true;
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
        // Start at 0 if within bounds, otherwise clamp initial value to min_val (or max_val).
        let initial = match (min_val, max_val) {
            (Some(lo), _) if 0 < lo => lo,
            (_, Some(hi)) if 0 > hi => hi,
            _ => 0,
        };
        let mut slots = BTreeMap::new();
        if consistency == Consistency::Regional && initial != 0 {
            if initial > 0 {
                slots.insert(region_id, (initial as u64, 0));
            } else {
                slots.insert(region_id, (0, initial.unsigned_abs()));
            }
        }
        Ok(Self {
            inner: RwLock::new(CounterInner {
                consistency,
                region_id,
                min_val,
                max_val,
                slots,
                global_value: initial,
                dirty: false,
            }),
        })
    }

    pub fn get(&self) -> i64 {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current_value()
    }

    pub fn add(&self, delta: i64) -> Result<i64, DataError> {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let cur = g.current_value();
        let next = g.check_bounds(cur, i128::from(cur) + i128::from(delta))?;
        match g.consistency {
            Consistency::Global => {
                g.global_value = next;
            }
            Consistency::Regional => {
                g.apply_delta_regional(i128::from(delta));
            }
        }
        Ok(g.current_value())
    }

    pub fn set(&self, value: i64) -> Result<(i64, i64), DataError> {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let prev = g.current_value();
        let checked = g.check_bounds(prev, i128::from(value))?;
        match g.consistency {
            Consistency::Global => {
                g.global_value = checked;
            }
            Consistency::Regional => {
                let diff = i128::from(checked) - i128::from(prev);
                g.apply_delta_regional(diff);
            }
        }
        Ok((prev, g.current_value()))
    }

    pub fn cas(&self, expected: i64, new_value: i64) -> Result<CounterCasResp, DataError> {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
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
                g.apply_delta_regional(diff);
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
        self.inner.read().unwrap_or_else(|e| e.into_inner()).dirty
    }

    /// Export PN-Counter CRDT slots for cross-region `SyncCounterDelta`.
    pub fn export_delta(&self, clear_dirty: bool) -> Vec<CounterDeltaSlot> {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if clear_dirty {
            g.dirty = false;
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
}
