use rvisor_protocol::{GpuKind, GpuSlotClass, GpuTopologySummary, WorkerId};

use crate::gpu_class::{GpuClassInterner, GpuClassRequirement, WorkerGpuSlot};

use super::WorkerTable;

impl WorkerTable {
    /// Intern `classes` and record per-worker GPU inventory (`gpu_count` and `gpu_classes`)
    /// for an existing worker row. Returns `false` if `worker_id` is not present in the table.
    pub fn set_worker_gpu_classes(
        &mut self,
        worker_id: WorkerId,
        gpu_count: u16,
        classes: &[GpuSlotClass],
    ) -> bool {
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        let slots: Vec<WorkerGpuSlot> = classes
            .iter()
            .map(|slot| WorkerGpuSlot {
                class_id: self.gpu_classes.intern(&slot.class),
                model: slot.model.clone(),
                count: slot.count,
            })
            .collect();
        self.worker_gpu_slots[idx] = slots;
        self.worker_gpu_count[idx] = gpu_count;
        true
    }

    /// Borrow the shard-wide [`GpuClassInterner`].
    #[inline]
    pub fn gpu_class_interner(&self) -> &GpuClassInterner {
        &self.gpu_classes
    }

    /// Return the interned GPU slot entries advertised by `worker_id`, if present.
    #[inline]
    pub fn worker_gpu_slots(&self, worker_id: WorkerId) -> Option<&[WorkerGpuSlot]> {
        let idx = self.index_of(worker_id)?;
        Some(self.worker_gpu_slots[idx].as_slice())
    }

    /// Return the physical `gpu_count` advertised by `worker_id`, if present.
    #[inline]
    pub fn worker_gpu_count(&self, worker_id: WorkerId) -> Option<u16> {
        let idx = self.index_of(worker_id)?;
        Some(self.worker_gpu_count[idx])
    }

    /// Record the [`GpuTopologySummary`] advertised by `worker_id` (`#2901`).
    ///
    /// Returns `false` if `worker_id` is not present in the table.
    pub fn set_worker_gpu_topology(
        &mut self,
        worker_id: WorkerId,
        topology: GpuTopologySummary,
    ) -> bool {
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        self.worker_gpu_topology[idx] = topology;
        true
    }

    /// Return the [`GpuTopologySummary`] advertised by `worker_id`, or
    /// [`GpuTopologySummary::default()`] if unknown or unset.
    #[inline]
    pub fn gpu_topology_of(&self, worker_id: WorkerId) -> GpuTopologySummary {
        self.index_of(worker_id)
            .map_or_else(GpuTopologySummary::default, |idx| {
                self.worker_gpu_topology[idx]
            })
    }

    /// Fast dense-index lookup of a worker's [`GpuTopologySummary`].
    #[inline]
    pub(crate) fn worker_gpu_topology_at(&self, idx: usize) -> GpuTopologySummary {
        self.worker_gpu_topology[idx]
    }

    /// Record a worker's probed Vivid KVM machine view digest and curated CPU generation tags (`#2156`).
    pub fn set_worker_vivid_view(
        &mut self,
        worker_id: WorkerId,
        machine_view_digest: [u8; 32],
        cpu_tags: &[String],
    ) {
        let Some(idx) = self.index_of(worker_id) else {
            return;
        };
        self.worker_vivid_view_digest[idx] = machine_view_digest;
        self.worker_vivid_cpu_tags[idx] = cpu_tags.to_vec();
    }

    /// Return a worker's probed Vivid KVM machine view digest (`[0; 32]` if unknown/unset).
    #[inline]
    pub fn vivid_machine_view_digest_of(&self, worker_id: WorkerId) -> [u8; 32] {
        self.index_of(worker_id)
            .map_or([0; 32], |idx| self.worker_vivid_view_digest[idx])
    }

    /// Return a worker's advertised Vivid CPU generation tags (empty if unknown/unset).
    #[inline]
    pub fn vivid_cpu_tags_of(&self, worker_id: WorkerId) -> &[String] {
        self.index_of(worker_id)
            .map_or(&[], |idx| self.worker_vivid_cpu_tags[idx].as_slice())
    }

    #[inline]
    pub(crate) fn worker_vivid_view_digest_at(&self, idx: usize) -> [u8; 32] {
        self.worker_vivid_view_digest[idx]
    }

    #[inline]
    pub(crate) fn worker_vivid_cpu_tags_at(&self, idx: usize) -> &[String] {
        self.worker_vivid_cpu_tags[idx].as_slice()
    }

    pub(crate) fn free_gpus(&self, idx: usize, kind: GpuKind, batch: &[(GpuKind, u16)]) -> u16 {
        let slots = &self.worker_gpu_slots[idx];
        let total = if slots.is_empty() && kind == GpuKind::ANY {
            self.worker_gpu_count[idx]
        } else {
            slots
                .iter()
                .filter(|slot| kind.matches(&slot.model))
                .fold(0u16, |n, slot| n.saturating_add(slot.count))
        };
        self.gpu_jobs
            .get(&self.worker_id[idx])
            .into_iter()
            .flatten()
            .chain(batch)
            .fold(total, |free, &(held, count)| {
                if held == GpuKind::ANY
                    || kind == held
                    || slots
                        .iter()
                        .any(|s| kind.matches(&s.model) && held.matches(&s.model))
                {
                    free.saturating_sub(count)
                } else {
                    free
                }
            })
    }

    /// Reconstruct the [`GpuSlotClass`] inventory advertised by `worker_id`.
    pub fn worker_gpu_classes(&self, worker_id: WorkerId) -> Vec<GpuSlotClass> {
        let Some(idx) = self.index_of(worker_id) else {
            return Vec::new();
        };
        self.worker_gpu_slots[idx]
            .iter()
            .filter_map(|slot| {
                let class = self.gpu_classes.get(slot.class_id)?.clone();
                Some(GpuSlotClass {
                    class,
                    model: slot.model.clone(),
                    count: slot.count,
                })
            })
            .collect()
    }

    /// Evaluate whether `worker_id` satisfies `req` using its interned [`GpuClass`] inventory
    /// (falling back to legacy `gpu_count` only for count-only requirements when `gpu_classes`
    /// is empty).
    pub fn worker_matches_gpu_requirement(
        &self,
        worker_id: WorkerId,
        req: &GpuClassRequirement,
    ) -> bool {
        if req.count == 0 {
            return true;
        }
        let Some(idx) = self.index_of(worker_id) else {
            return false;
        };
        let slots = &self.worker_gpu_slots[idx];
        if !slots.is_empty() {
            return slots.iter().any(|slot| {
                let Some(class) = self.gpu_classes.get(slot.class_id) else {
                    return false;
                };
                req.matches_slot(class, &slot.model, slot.count)
            });
        }
        req.is_count_only() && self.worker_gpu_count[idx] >= req.count
    }

    /// Return all worker IDs in this table that satisfy `req`.
    pub fn filter_workers_by_gpu_requirement(&self, req: &GpuClassRequirement) -> Vec<WorkerId> {
        self.worker_id
            .iter()
            .copied()
            .filter(|&wid| self.worker_matches_gpu_requirement(wid, req))
            .collect()
    }
}
