//! Volume-level extent compaction driver (`V4` / `V5`).
//!
//! Walks a volume's live directory tree iteratively (never recursing on directory depth), finds
//! fragmented regular files, packs contiguous extent runs into bounded `BlobStore` data blobs
//! (up to `DEFAULT_BLOB_CAP`), and atomically swaps them via [`VolumeRequest::CompactInode`]
//! conditioned on the exact expected `(file_offset, version)` list so concurrent writers never
//! lose writes and historical copy-on-write snapshots remain untouched.

use std::collections::HashSet;

use rvisor_blob::{BlobSlice, BlobStore, DEFAULT_BLOB_CAP};
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::bucket::ExternalObjectStore;
use crate::error::VolumeError;
use crate::proto::{
    CompactSwap, EXTENT_ALIGN, Extent, ExtentBacking, FileKind, InodeId, ROOT_INODE, SessionId,
    VolumeId, VolumeRequest, VolumeRequestEnvelope, VolumeResponse,
};
use crate::service::VolumeService;

/// Default minimum extent count before a regular file is considered fragmented.
pub const DEFAULT_COMPACTION_MIN_EXTENTS: usize = 8;

/// Synthetic job identifier used by [`VolumeCompactor`] when opening a metadata session.
pub const DEFAULT_COMPACTOR_JOB_ID: JobId = JobId {
    shard: u16::MAX,
    sequence: u64::MAX - 1,
};

/// Configuration for [`VolumeCompactor`] and [`compact_volume_extents`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactionConfig {
    /// Minimum number of extents a regular file must have to trigger compaction (values `< 2`
    /// are clamped to `2`). Defaults to [`DEFAULT_COMPACTION_MIN_EXTENTS`] (`8`).
    pub min_extents: usize,
    /// Optional average-extent-size threshold in bytes. When `Some(max_avg)`, any regular file
    /// with at least 2 extents whose average extent length is `<= max_avg` is also compacted even
    /// if its extent count is below `min_extents`. Defaults to `None`.
    pub max_avg_extent_bytes: Option<u64>,
    /// Maximum packed byte size per replacement data blob. Must be in
    /// `[EXTENT_ALIGN, u32::MAX]`. Defaults to [`DEFAULT_BLOB_CAP`] (8 MiB).
    pub blob_cap: usize,
    /// Job identifier used by the compactor session.
    pub compactor_job_id: JobId,
    /// Placement epoch used when opening the compactor session.
    pub placement_epoch: PlacementEpoch,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            min_extents: DEFAULT_COMPACTION_MIN_EXTENTS,
            max_avg_extent_bytes: None,
            blob_cap: DEFAULT_BLOB_CAP,
            compactor_job_id: DEFAULT_COMPACTOR_JOB_ID,
            placement_epoch: PlacementEpoch(1),
        }
    }
}

/// Summary statistics returned by a volume compaction pass.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompactionReport {
    /// Total distinct regular-file inodes inspected during the tree walk.
    pub inodes_scanned: u64,
    /// Number of inodes that had at least one extent run swapped to compacted backing.
    pub inodes_compacted: u64,
    /// Number of inodes where at least one conditional swap was skipped due to a concurrent
    /// write or concurrent unlink.
    pub inodes_skipped_conflict: u64,
    /// Total number of fragmented extents replaced across all successful swaps.
    pub extents_before: u64,
    /// Total number of coalesced extents installed across all successful swaps.
    pub extents_after: u64,
    /// Number of newly packed data blobs written to the `BlobStore`.
    pub blobs_written: u64,
    /// Total logical bytes covered by all successful swaps.
    pub bytes_compacted: u64,
}

/// Safe, conditional extent compactor for [`VolumeService`].
#[derive(Clone, Debug)]
pub struct VolumeCompactor {
    config: CompactionConfig,
}

impl VolumeCompactor {
    /// Create a compactor with the given [`CompactionConfig`].
    pub fn new(config: CompactionConfig) -> Self {
        Self { config }
    }

    /// Create a compactor with [`CompactionConfig::default`].
    pub fn with_defaults() -> Self {
        Self::new(CompactionConfig::default())
    }

    /// Return this compactor's configuration.
    pub fn config(&self) -> &CompactionConfig {
        &self.config
    }

    /// Walk `volume_id` iteratively and compact all regular files exceeding the configured
    /// fragmentation threshold.
    pub fn compact_volume(
        &self,
        service: &VolumeService,
        volume_id: VolumeId,
    ) -> Result<CompactionReport, VolumeError> {
        self.compact_volume_with_before_commit(service, volume_id, |_, _| {})
    }

    /// Like [`Self::compact_volume`], invoking `before_commit(inode, replacements)` immediately
    /// after packing replacement blobs and right before submitting `VolumeRequest::CompactInode`.
    ///
    /// Useful for observability and deterministic concurrent-write race testing.
    pub fn compact_volume_with_before_commit<F>(
        &self,
        service: &VolumeService,
        volume_id: VolumeId,
        mut before_commit: F,
    ) -> Result<CompactionReport, VolumeError>
    where
        F: FnMut(InodeId, &[CompactSwap]),
    {
        validate_config(&self.config)?;

        let tenant_id = match service.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::GetVolumeInfo { volume_id },
        })? {
            VolumeResponse::VolumeInfo { config, .. } => config.tenant_id,
            other => {
                return Err(VolumeError::InvalidArgument(format!(
                    "unexpected response to GetVolumeInfo: {other:?}"
                )));
            }
        };

        let (session_id, _term, _revoked) = service.open_session(
            volume_id,
            tenant_id,
            self.config.compactor_job_id,
            self.config.placement_epoch,
            Vec::new(),
        )?;
        let mut seq = 1u64;
        let mut report = CompactionReport::default();

        // Iterative DFS over directories; visited set avoids revisiting hard-linked files.
        let mut dir_stack = vec![ROOT_INODE];
        let mut visited = HashSet::new();
        visited.insert(ROOT_INODE);

        while let Some(dir_inode) = dir_stack.pop() {
            let entries = match exec_session(
                service,
                session_id,
                &mut seq,
                VolumeRequest::Readdir { dir: dir_inode },
            ) {
                Ok(VolumeResponse::Readdir { entries }) => entries,
                Err(VolumeError::NotFound(_)) => continue,
                Ok(other) => {
                    return Err(VolumeError::InvalidArgument(format!(
                        "unexpected response to Readdir: {other:?}"
                    )));
                }
                Err(e) => return Err(e),
            };

            for entry in entries {
                match entry.kind {
                    FileKind::Directory => {
                        if visited.insert(entry.inode) {
                            dir_stack.push(entry.inode);
                        }
                    }
                    FileKind::Regular => {
                        if visited.insert(entry.inode) {
                            self.compact_single_inode(
                                service,
                                session_id,
                                &mut seq,
                                entry.inode,
                                &mut report,
                                &mut before_commit,
                            )?;
                        }
                    }
                    FileKind::Symlink => {}
                }
            }
        }

        Ok(report)
    }

    fn compact_single_inode<F>(
        &self,
        service: &VolumeService,
        session_id: SessionId,
        seq: &mut u64,
        inode: InodeId,
        report: &mut CompactionReport,
        before_commit: &mut F,
    ) -> Result<(), VolumeError>
    where
        F: FnMut(InodeId, &[CompactSwap]),
    {
        report.inodes_scanned += 1;

        let (mut attr, mut extents, mut has_more) =
            match exec_session(service, session_id, seq, VolumeRequest::Getattr { inode }) {
                Ok(VolumeResponse::Getattr {
                    attr,
                    extents,
                    has_more_extents,
                }) => (attr, extents, has_more_extents),
                Err(VolumeError::NotFound(_)) => return Ok(()),
                Ok(other) => {
                    return Err(VolumeError::InvalidArgument(format!(
                        "unexpected response to Getattr: {other:?}"
                    )));
                }
                Err(e) => return Err(e),
            };
        while has_more {
            let Some(after_offset) = extents.last().map(|e| e.file_offset) else {
                return Err(VolumeError::InvalidArgument(
                    "Getattr/GetExtents returned empty page with has_more=true".into(),
                ));
            };
            match exec_session(
                service,
                session_id,
                seq,
                VolumeRequest::GetExtents {
                    inode,
                    after_offset: Some(after_offset),
                    max_bytes: 0,
                },
            ) {
                Ok(VolumeResponse::Extents {
                    size,
                    extents: page,
                    has_more: next_has_more,
                }) => {
                    if page.is_empty() && next_has_more {
                        return Err(VolumeError::InvalidArgument(
                            "GetExtents returned empty page with has_more=true".into(),
                        ));
                    }
                    attr.size = size;
                    extents.extend(page);
                    has_more = next_has_more;
                }
                Err(VolumeError::NotFound(_)) => return Ok(()),
                Ok(other) => {
                    return Err(VolumeError::InvalidArgument(format!(
                        "unexpected response to GetExtents: {other:?}"
                    )));
                }
                Err(e) => return Err(e),
            }
        }

        if attr.kind != FileKind::Regular || !should_compact(&extents, &self.config) {
            return Ok(());
        }

        let runs = build_contiguous_runs(&extents, attr.size, self.config.blob_cap as u64);
        if runs.is_empty() {
            return Ok(());
        }

        let store = service.blob_store();
        let ext_store = service.external_store().map(|s| s.as_ref());
        let (replacements, blobs_written) =
            pack_runs_to_blobs(store.as_ref(), ext_store, &runs, self.config.blob_cap)?;
        report.blobs_written += blobs_written;

        if replacements.is_empty() {
            return Ok(());
        }

        before_commit(inode, &replacements);

        let compact_resp = match exec_session(
            service,
            session_id,
            seq,
            VolumeRequest::CompactInode {
                inode,
                replacements: replacements.clone(),
            },
        ) {
            Ok(VolumeResponse::Compact {
                swapped_offsets,
                skipped_offsets,
            }) => (swapped_offsets, skipped_offsets),
            Err(VolumeError::NotFound(_)) => {
                report.inodes_skipped_conflict += 1;
                return Ok(());
            }
            Ok(other) => {
                return Err(VolumeError::InvalidArgument(format!(
                    "unexpected response to CompactInode: {other:?}"
                )));
            }
            Err(e) => return Err(e),
        };

        let (swapped_offsets, skipped_offsets) = compact_resp;
        if !swapped_offsets.is_empty() {
            let swapped_set: HashSet<u64> = swapped_offsets.iter().copied().collect();
            for swap in &replacements {
                if swapped_set.contains(&swap.file_offset) {
                    report.extents_before += swap.expected_versions.len() as u64;
                    report.extents_after += 1;
                    report.bytes_compacted += swap.len;
                }
            }
            report.inodes_compacted += 1;
        }
        if !skipped_offsets.is_empty() {
            report.inodes_skipped_conflict += 1;
        }

        Ok(())
    }
}

/// Convenience helper to run a single compaction pass over `volume_id` with `config`.
pub fn compact_volume_extents(
    service: &VolumeService,
    volume_id: VolumeId,
    config: &CompactionConfig,
) -> Result<CompactionReport, VolumeError> {
    VolumeCompactor::new(config.clone()).compact_volume(service, volume_id)
}

fn validate_config(config: &CompactionConfig) -> Result<(), VolumeError> {
    if config.blob_cap < EXTENT_ALIGN as usize || config.blob_cap > u32::MAX as usize {
        return Err(VolumeError::InvalidArgument(format!(
            "compaction blob_cap {} out of range {}..={}",
            config.blob_cap,
            EXTENT_ALIGN,
            u32::MAX
        )));
    }
    Ok(())
}

fn exec_session(
    service: &VolumeService,
    session_id: SessionId,
    seq: &mut u64,
    request: VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    let cur = *seq;
    *seq = seq.saturating_add(1);
    service.execute(VolumeRequestEnvelope {
        session_id,
        seq: cur,
        request,
    })
}

fn should_compact(extents: &[Extent], config: &CompactionConfig) -> bool {
    if extents.len() < 2 {
        return false;
    }
    if extents.len() >= config.min_extents.max(2) {
        return true;
    }
    if let Some(max_avg) = config.max_avg_extent_bytes {
        let total: u64 = extents
            .iter()
            .map(|e| e.len)
            .fold(0u64, u64::saturating_add);
        let avg = total / (extents.len() as u64);
        if avg <= max_avg {
            return true;
        }
    }
    false
}

struct CandidateRun<'a> {
    file_offset: u64,
    len: u64,
    extents: Vec<&'a Extent>,
}

/// Group contiguous, in-bounds extents into bounded runs of at least 2 extents each, preserving
/// sparse holes without materializing zeroes.
fn build_contiguous_runs<'a>(
    extents: &'a [Extent],
    file_size: u64,
    blob_cap: u64,
) -> Vec<CandidateRun<'a>> {
    let mut runs: Vec<CandidateRun<'a>> = Vec::new();
    let mut current: Option<CandidateRun<'a>> = None;

    let flush = |runs: &mut Vec<CandidateRun<'a>>, cur: &mut Option<CandidateRun<'a>>| {
        if let Some(run) = cur.take()
            && run.extents.len() >= 2
        {
            runs.push(run);
        }
    };

    for ext in extents {
        let Some(ext_end) = ext.file_offset.checked_add(ext.len) else {
            flush(&mut runs, &mut current);
            continue;
        };
        if ext.len == 0 || ext_end > file_size || ext.len > blob_cap {
            flush(&mut runs, &mut current);
            continue;
        }

        match &mut current {
            Some(run)
                if run.file_offset + run.len == ext.file_offset
                    && run.len + ext.len <= blob_cap =>
            {
                run.len += ext.len;
                run.extents.push(ext);
            }
            _ => {
                flush(&mut runs, &mut current);
                current = Some(CandidateRun {
                    file_offset: ext.file_offset,
                    len: ext.len,
                    extents: vec![ext],
                });
            }
        }
    }
    flush(&mut runs, &mut current);

    runs
}

struct PendingSwap<'a> {
    run: &'a CandidateRun<'a>,
    blob_offset: u32,
}

fn pack_runs_to_blobs(
    store: &dyn BlobStore,
    external_store: Option<&dyn ExternalObjectStore>,
    runs: &[CandidateRun<'_>],
    blob_cap: usize,
) -> Result<(Vec<CompactSwap>, u64), VolumeError> {
    let mut swaps = Vec::with_capacity(runs.len());
    let mut pack_buf = Vec::new();
    let mut pending: Vec<PendingSwap<'_>> = Vec::new();
    let mut blobs_written = 0u64;

    let flush_blob = |pack_buf: &mut Vec<u8>,
                      pending: &mut Vec<PendingSwap<'_>>,
                      swaps: &mut Vec<CompactSwap>,
                      blobs_written: &mut u64|
     -> Result<(), VolumeError> {
        if pending.is_empty() {
            return Ok(());
        }
        let (blob_id, _) = store.put_data(pack_buf)?;
        *blobs_written += 1;
        for p in pending.drain(..) {
            let expected_versions = p
                .run
                .extents
                .iter()
                .map(|e| (e.file_offset, e.version))
                .collect();
            swaps.push(CompactSwap {
                file_offset: p.run.file_offset,
                len: p.run.len,
                expected_versions,
                new_backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: p.blob_offset,
                    len: p.run.len as u32,
                }),
            });
        }
        pack_buf.clear();
        Ok(())
    };

    for run in runs {
        let run_len = run.len as usize;
        if !pack_buf.is_empty() && pack_buf.len().saturating_add(run_len) > blob_cap {
            flush_blob(&mut pack_buf, &mut pending, &mut swaps, &mut blobs_written)?;
        }
        let blob_offset = pack_buf.len() as u32;
        for ext in &run.extents {
            let bytes = read_extent_bytes(store, external_store, ext)?;
            if bytes.len() as u64 != ext.len {
                return Err(VolumeError::InvalidArgument(format!(
                    "extent read length mismatch at offset {}: expected {}, got {}",
                    ext.file_offset,
                    ext.len,
                    bytes.len()
                )));
            }
            pack_buf.extend_from_slice(&bytes);
        }
        pending.push(PendingSwap { run, blob_offset });
    }

    flush_blob(&mut pack_buf, &mut pending, &mut swaps, &mut blobs_written)?;

    Ok((swaps, blobs_written))
}

fn read_extent_bytes(
    store: &dyn BlobStore,
    external_store: Option<&dyn ExternalObjectStore>,
    ext: &Extent,
) -> Result<Vec<u8>, VolumeError> {
    match &ext.backing {
        ExtentBacking::Blob(slice) => {
            Ok(store.get_range(&slice.blob_id, u64::from(slice.offset), ext.len as usize)?)
        }
        ExtentBacking::External(ext_ref) => {
            let Some(ext_store) = external_store else {
                return Err(VolumeError::ExternalStore(
                    "external object store not configured for external extent compaction".into(),
                ));
            };
            ext_store.get_range_pinned(
                &ext_ref.bucket,
                &ext_ref.key,
                &ext_ref.pin,
                ext_ref.offset,
                ext.len,
            )
        }
    }
}
