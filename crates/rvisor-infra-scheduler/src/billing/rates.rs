//! Rate card arithmetic, tenant account key formatting, and deterministic exact-once
//! heartbeat debit ID generation.

use rvisor_protocol::{Attempt, JobId, ProjectId};
use sha2::{Digest as _, Sha256};

const HEARTBEAT_DEBIT_ID_DOMAIN: &[u8] = b"rvisor.billing.heartbeat.v1";

/// Configurable micro-credit pricing rates per resource unit-second.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BillingRateCard {
    pub micro_credits_per_vcpu_sec: u64,
    pub micro_credits_per_gib_sec: u64,
    pub micro_credits_per_gpu_sec: u64,
    pub min_debit_micro_credits: u64,
}

impl Default for BillingRateCard {
    fn default() -> Self {
        Self {
            micro_credits_per_vcpu_sec: 1_000,
            micro_credits_per_gib_sec: 250,
            micro_credits_per_gpu_sec: 10_000,
            min_debit_micro_credits: 1,
        }
    }
}

impl BillingRateCard {
    /// Compute the saturating, overflow-safe micro-credit debit for a job's resource
    /// reservation over `elapsed_ms`.
    ///
    /// Uses ceiling division so any non-zero usage over a non-zero `elapsed_ms` debits
    /// at least `min_debit_micro_credits`. Returns `0` when `elapsed_ms == 0`.
    pub fn compute_heartbeat_debit(
        &self,
        cpu_millis: u32,
        memory_mib: u32,
        gpu_count: u16,
        elapsed_ms: u64,
    ) -> i64 {
        if elapsed_ms == 0 {
            return 0;
        }
        let elapsed = u128::from(elapsed_ms);

        // cpu_millis / 1_000 vCPU * elapsed_ms / 1_000 sec -> denominator 1_000_000
        let cpu_num = u128::from(cpu_millis)
            .saturating_mul(u128::from(self.micro_credits_per_vcpu_sec))
            .saturating_mul(elapsed);
        let cpu_cost = ceil_div_u128(cpu_num, 1_000_000);

        // memory_mib / 1_024 GiB * elapsed_ms / 1_000 sec -> denominator 1_024_000
        let mem_num = u128::from(memory_mib)
            .saturating_mul(u128::from(self.micro_credits_per_gib_sec))
            .saturating_mul(elapsed);
        let mem_cost = ceil_div_u128(mem_num, 1_024_000);

        // gpu_count * elapsed_ms / 1_000 sec -> denominator 1_000
        let gpu_num = u128::from(gpu_count)
            .saturating_mul(u128::from(self.micro_credits_per_gpu_sec))
            .saturating_mul(elapsed);
        let gpu_cost = ceil_div_u128(gpu_num, 1_000);

        let mut total = cpu_cost.saturating_add(mem_cost).saturating_add(gpu_cost);
        let has_usage = cpu_millis > 0 || memory_mib > 0 || gpu_count > 0;
        if has_usage && total < u128::from(self.min_debit_micro_credits) {
            total = u128::from(self.min_debit_micro_credits);
        }
        total.min(i64::MAX as u128) as i64
    }
}

/// Convenience wrapper around [`BillingRateCard::compute_heartbeat_debit`].
pub fn compute_heartbeat_debit(
    rate_card: &BillingRateCard,
    cpu_millis: u32,
    memory_mib: u32,
    gpu_count: u16,
    elapsed_ms: u64,
) -> i64 {
    rate_card.compute_heartbeat_debit(cpu_millis, memory_mib, gpu_count, elapsed_ms)
}

/// Canonical `Dict` account key for a tenant's quota balance (`"tenant:<id>"`).
pub fn tenant_account_key(tenant_id: ProjectId) -> Vec<u8> {
    format!("tenant:{tenant_id}").into_bytes()
}

/// Deterministic, non-zero `u128` idempotency key for a job's heartbeat billing window,
/// allowing `Opcode::DictDebit` to deduplicate replayed heartbeats exact-once.
pub fn heartbeat_debit_id(
    tenant_id: ProjectId,
    job_id: JobId,
    attempt: Attempt,
    window_end_ms: u64,
) -> u128 {
    let mut hasher = Sha256::new();
    hasher.update(HEARTBEAT_DEBIT_ID_DOMAIN);
    hasher.update(tenant_id.to_le_bytes());
    hasher.update(job_id.to_le_bytes());
    hasher.update(attempt.0.to_le_bytes());
    hasher.update(window_end_ms.to_le_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    let raw = u128::from_le_bytes(bytes);
    if raw == 0 { 1 } else { raw }
}

fn ceil_div_u128(num: u128, denom: u128) -> u128 {
    if num == 0 {
        0
    } else {
        num.saturating_add(denom - 1) / denom
    }
}
