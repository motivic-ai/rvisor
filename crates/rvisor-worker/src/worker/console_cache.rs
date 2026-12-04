//! Per-tenant bounded cache of recently exited sandbox console buffers.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::console::Console;

struct ExitedConsoleEntry {
    epoch: PlacementEpoch,
    tenant_id: u64,
    console: Arc<Console>,
    bytes: usize,
    seq: u64,
}

#[derive(Default)]
pub(super) struct TenantExitedConsoles {
    bytes: usize,
    count: usize,
    order: VecDeque<(JobId, u64)>,
}

/// Exited-job console output cache bounded by a global byte budget with
/// per-tenant fairness: when over budget, evicts the oldest exited console
/// belonging to the tenant currently holding the most exited bytes (breaking
/// ties by globally oldest entry), so one noisy tenant cannot evict a quiet
/// tenant's exited output.
pub(super) struct ExitedConsoleCache {
    budget_bytes: usize,
    pub(super) total_bytes: usize,
    next_seq: u64,
    entries: HashMap<JobId, ExitedConsoleEntry>,
    pub(super) tenants: HashMap<u64, TenantExitedConsoles>,
}

impl ExitedConsoleCache {
    pub(super) fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            total_bytes: 0,
            next_seq: 0,
            entries: HashMap::new(),
            tenants: HashMap::new(),
        }
    }

    pub(super) fn insert(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        tenant_id: u64,
        console: Arc<Console>,
    ) {
        self.remove(job_id);
        let bytes = console.held_bytes();
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.total_bytes += bytes;
        self.entries.insert(
            job_id,
            ExitedConsoleEntry {
                epoch,
                tenant_id,
                console,
                bytes,
                seq,
            },
        );
        let tenant = self.tenants.entry(tenant_id).or_default();
        tenant.bytes += bytes;
        tenant.count += 1;
        tenant.order.push_back((job_id, seq));

        while self.total_bytes > self.budget_bytes && self.entries.len() > 1 {
            let Some(victim) = self.pick_eviction_victim(job_id) else {
                break;
            };
            self.remove(victim);
        }
    }

    fn pick_eviction_victim(&self, protect: JobId) -> Option<JobId> {
        let mut best: Option<(usize, std::cmp::Reverse<u64>, JobId)> = None;
        for tenant in self.tenants.values() {
            let oldest = tenant.order.iter().find_map(|&(jid, seq)| {
                (jid != protect && self.entries.get(&jid).is_some_and(|entry| entry.seq == seq))
                    .then_some((jid, seq))
            });
            if let Some((jid, seq)) = oldest {
                let candidate = (tenant.bytes, std::cmp::Reverse(seq), jid);
                if best.is_none_or(|cur| {
                    candidate.0 > cur.0 || (candidate.0 == cur.0 && candidate.1 > cur.1)
                }) {
                    best = Some(candidate);
                }
            }
        }
        best.map(|(_, _, jid)| jid)
    }

    pub(super) fn remove(&mut self, job_id: JobId) {
        let Some(entry) = self.entries.remove(&job_id) else {
            return;
        };
        self.total_bytes -= entry.bytes;
        if let Some(tenant) = self.tenants.get_mut(&entry.tenant_id) {
            tenant.bytes -= entry.bytes;
            tenant.count -= 1;
            if tenant.count == 0 {
                self.tenants.remove(&entry.tenant_id);
            } else {
                while let Some(&(front_jid, front_seq)) = tenant.order.front() {
                    if self
                        .entries
                        .get(&front_jid)
                        .is_some_and(|e| e.seq == front_seq)
                    {
                        break;
                    }
                    tenant.order.pop_front();
                }
                if tenant.order.len() > tenant.count * 2 + 16 {
                    let entries = &self.entries;
                    tenant
                        .order
                        .retain(|&(jid, seq)| entries.get(&jid).is_some_and(|e| e.seq == seq));
                }
            }
        }
    }

    pub(super) fn get(&self, job_id: JobId, epoch: PlacementEpoch) -> Option<Arc<Console>> {
        self.entries
            .get(&job_id)
            .filter(|e| e.epoch == epoch)
            .map(|e| Arc::clone(&e.console))
    }
}
