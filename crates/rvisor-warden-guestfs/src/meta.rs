//! Read-only sandbox metadata files under `/run/rvisor/meta/*` (`0o444`).
//!
//! All metadata fields share a single `RwLock<SandboxMeta>` so clone identity
//! rewrites (`GuestFs::apply_clone_identity`) update `meta/job_id` (and optional
//! `meta/region` / `meta/tier`) atomically.

use std::io::Write;
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{AttrContext, AttrOps, AttrReadMode};
use rvisor_protocol::{JobId, JobTier};

use crate::context::require_readonly_open;

/// Metadata values exposed under `/run/rvisor/meta/*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxMeta {
    pub job_id: JobId,
    pub template: String,
    pub region: String,
    pub tier: JobTier,
}

/// Format a [`JobId`] as `<shard>:<sequence>` matching `rvisor_guest::meta::parse_job_id`.
#[inline]
pub fn format_job_id(job_id: JobId) -> String {
    format!("{}:{}", job_id.shard, job_id.sequence)
}

/// Format a [`JobTier`] as `"on-demand"`, `"spot"` or `"batch"` matching `rvisor_guest::meta::parse_job_tier`.
#[inline]
pub const fn format_job_tier(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

/// Shared metadata store backing `/run/rvisor/meta/*`.
pub(crate) struct MetaState {
    inner: RwLock<SandboxMeta>,
}

impl MetaState {
    pub(crate) fn new(meta: SandboxMeta) -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(meta),
        })
    }

    pub(crate) fn snapshot(&self) -> SandboxMeta {
        self.inner.read().unwrap().clone()
    }

    pub(crate) fn apply_clone_identity(
        &self,
        new_job_id: JobId,
        new_region: Option<String>,
        new_tier: Option<JobTier>,
    ) {
        let mut guard = self.inner.write().unwrap();
        guard.job_id = new_job_id;
        if let Some(region) = new_region {
            guard.region = region;
        }
        if let Some(tier) = new_tier {
            guard.tier = tier;
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum MetaField {
    JobId,
    Template,
    Region,
    Tier,
}

/// `AttrOps` implementation for a single `/run/rvisor/meta/<field>` file (`0o444`).
pub(crate) struct MetaFieldAttr {
    state: Arc<MetaState>,
    field: MetaField,
}

impl MetaFieldAttr {
    pub(crate) fn new(state: Arc<MetaState>, field: MetaField) -> Arc<Self> {
        Arc::new(Self { state, field })
    }
}

impl AttrOps for MetaFieldAttr {
    fn mode(&self) -> u32 {
        0o444
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        require_readonly_open(ctx)
    }

    fn show(&self, _ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        let guard = self.state.inner.read().unwrap();
        match self.field {
            MetaField::JobId => {
                let _ = writeln!(out, "{}:{}", guard.job_id.shard, guard.job_id.sequence);
            }
            MetaField::Template => {
                let _ = writeln!(out, "{}", guard.template);
            }
            MetaField::Region => {
                let _ = writeln!(out, "{}", guard.region);
            }
            MetaField::Tier => {
                let _ = writeln!(out, "{}", format_job_tier(guard.tier));
            }
        }
        Ok(())
    }

    fn store(&self, _ctx: &AttrContext, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EACCES)
    }
}
