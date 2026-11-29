//! Uncached live-migration peer range registry (`PeerServe`, `PeerPull`, `PeerRelease`).
//!
//! Live-migration source sandboxes expose frozen memory extents as memfds under a `transfer_key`,
//! and target sandboxes pull ranges directly into their own destination memfds without caching
//! bytes on disk or in the shared blob cache (`contracts.md` section 4).
//!
//! Every `PeerPull` enforces tenant isolation and streams through a bounded private copy buffer
//! via `pread(2)` / `pwrite(2)` so neither side can cause `SIGBUS` or cross-tenant reads.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, RwLock};

use rvisor_protocol::{JobId, TenantId};
use rvisor_ring::MemfdRegion;

use crate::error::PagerError;

/// Maximum copy chunk size (256 KiB) per `pread` / `pwrite` iteration during `PeerPull`.
const PEER_COPY_CHUNK: usize = 256 * 1024;

#[derive(Debug)]
struct PeerEntry {
    owner_job: JobId,
    tenant_id: TenantId,
    region: MemfdRegion,
    total_len: u64,
}

/// Thread-safe registry of live-migration peer transfers (strictly uncached).
#[derive(Debug, Default)]
pub struct PeerRegistry {
    entries: RwLock<HashMap<String, Arc<PeerEntry>>>,
}

impl PeerRegistry {
    /// Construct an empty [`PeerRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `fd` as a source memory region served under `transfer_key`.
    pub fn serve(
        &self,
        owner_job: JobId,
        tenant_id: TenantId,
        transfer_key: String,
        fd: OwnedFd,
        total_len: u64,
    ) -> Result<(), PagerError> {
        if transfer_key.is_empty() {
            return Err(PagerError::InvalidRequest(
                "peer transfer_key must not be empty".into(),
            ));
        }
        let region = MemfdRegion::from_fd(fd)?;
        let actual_len = region.len()? as u64;
        if actual_len < total_len {
            return Err(PagerError::OutOfBounds {
                offset: 0,
                len: total_len,
                total: actual_len,
            });
        }

        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&transfer_key)
            && existing.tenant_id != tenant_id
        {
            return Err(PagerError::Unauthorized(format!(
                "peer transfer_key {transfer_key:?} is owned by another tenant"
            )));
        }
        guard.insert(
            transfer_key,
            Arc::new(PeerEntry {
                owner_job,
                tenant_id,
                region,
                total_len,
            }),
        );
        Ok(())
    }

    /// Pull `len` bytes from `transfer_key` at `src_offset` into `dst_fd` at `dst_offset`.
    ///
    /// Never writes bytes to disk or caches them in the blob cache.
    pub fn pull(
        &self,
        caller_tenant: TenantId,
        transfer_key: &str,
        src_offset: u64,
        dst_fd: OwnedFd,
        dst_offset: u64,
        len: u64,
    ) -> Result<(), PagerError> {
        let entry = {
            let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
            guard.get(transfer_key).cloned().ok_or_else(|| {
                PagerError::NotFound(format!("unknown peer transfer_key {transfer_key:?}"))
            })?
        };

        if entry.tenant_id != caller_tenant {
            return Err(PagerError::Unauthorized(format!(
                "tenant {caller_tenant} is not authorized to pull peer transfer {transfer_key:?}"
            )));
        }

        let src_end = src_offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset: src_offset,
            len,
            total: entry.total_len,
        })?;
        if src_end > entry.total_len {
            return Err(PagerError::OutOfBounds {
                offset: src_offset,
                len,
                total: entry.total_len,
            });
        }

        let dst_region = MemfdRegion::from_fd(dst_fd)?;
        let dst_total = dst_region.len()? as u64;
        let dst_end = dst_offset.checked_add(len).ok_or(PagerError::OutOfBounds {
            offset: dst_offset,
            len,
            total: dst_total,
        })?;
        if dst_end > dst_total {
            return Err(PagerError::OutOfBounds {
                offset: dst_offset,
                len,
                total: dst_total,
            });
        }

        if len == 0 {
            return Ok(());
        }

        let mut copied: u64 = 0;
        let chunk_cap = (len as usize).min(PEER_COPY_CHUNK);
        let mut buf = vec![0u8; chunk_cap];
        while copied < len {
            let step = ((len - copied) as usize).min(buf.len());
            let s_off =
                usize::try_from(src_offset + copied).map_err(|_| PagerError::OutOfBounds {
                    offset: src_offset,
                    len,
                    total: entry.total_len,
                })?;
            let d_off =
                usize::try_from(dst_offset + copied).map_err(|_| PagerError::OutOfBounds {
                    offset: dst_offset,
                    len,
                    total: dst_total,
                })?;
            entry.region.read_at_private_into(s_off, &mut buf[..step])?;
            dst_region.write_at(d_off, &buf[..step])?;
            copied += step as u64;
        }

        Ok(())
    }

    /// Release `transfer_key` and drop its source memfd.
    pub fn release(&self, caller_tenant: TenantId, transfer_key: &str) -> Result<(), PagerError> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = guard.get(transfer_key) else {
            return Err(PagerError::NotFound(format!(
                "unknown peer transfer_key {transfer_key:?}"
            )));
        };
        if existing.tenant_id != caller_tenant {
            return Err(PagerError::Unauthorized(format!(
                "tenant {caller_tenant} cannot release peer transfer {transfer_key:?}"
            )));
        }
        guard.remove(transfer_key);
        Ok(())
    }

    /// Release all active peer transfers served by `job_id`.
    pub fn release_for_job(&self, job_id: JobId) {
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, entry| entry.owner_job != job_id);
    }

    /// Number of currently active peer transfers.
    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns `true` if no peer transfers are registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
