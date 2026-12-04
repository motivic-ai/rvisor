use std::collections::HashMap;
use std::time::Duration;

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Task};
use rvisor_kernel_core::{Platform, Prot, host};
use rvisor_kernel_frames::{ExtentId, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{ClockOffsets, ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::JobId;

use super::freeze_runs::{
    merge_page_ranges, page_u32, read_file_pages_for_isolation, refuse_device_mappings,
};
use super::{InMemoryForkResult, PAGE_SIZE_U64, SnapshotEngine};
use crate::error::SnapshotError;
use crate::manifest::SavedClocks;
use crate::restore::{CloneContext, CloneResetHook, IdentityRewriteHook};

impl SnapshotEngine {
    /// Same-host in-memory fork fast path (Issue #100):
    /// forks parent address spaces and file contents directly via frozen
    /// copy-on-write extent holds in [`ExtentPool`] with **ZERO blob hashing
    /// and ZERO blob uploads**, then applies clone RNG reseed, clock rebase,
    /// identity rewrite, and clone reset hooks.
    #[allow(clippy::too_many_arguments)]
    pub fn fork_in_memory<P: Platform>(
        mm: &MmManager<P>,
        tasks: &TaskTables,
        stw: &StopTheWorldCoordinator,
        quiescence: &QuiescenceDomain,
        thread: &RegisteredThread,
        clock_rebase: Option<&ClockRebase>,
        parent_spaces: &[(u64, Handle<AddressSpace>)],
        parent_files: &[(u64, Handle<FileContent>)],
        new_job_id: JobId,
        new_network_identity: Option<String>,
        stw_timeout: Duration,
        identity_hook: Option<&dyn IdentityRewriteHook>,
        clone_hooks: &[&dyn CloneResetHook],
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<InMemoryForkResult, SnapshotError> {
        let stw_guard = stw.stop_the_world(tasks, quiescence, stw_timeout, kick_vcpu)?;
        refuse_device_mappings(mm, parent_spaces)?;
        let pause_start_ns = host().monotonic_nanos();

        let saved_clocks = match clock_rebase {
            Some(rebase) => SavedClocks::from(rebase.capture_snapshot_clocks()),
            None => {
                let h = host();
                SavedClocks {
                    monotonic_ns: h.monotonic_nanos(),
                    realtime_ns: h.realtime_nanos(),
                    boottime_ns: h.boottime_nanos(),
                }
            }
        };

        struct ForkCleanupGuard<'a, P: Platform> {
            mm: &'a MmManager<P>,
            thread: &'a RegisteredThread,
            child_spaces: Vec<(u64, Handle<AddressSpace>)>,
            child_files: Vec<(u64, Handle<FileContent>)>,
            owned_slices: Vec<ExtentSlice>,
            armed: bool,
        }

        impl<P: Platform> Drop for ForkCleanupGuard<'_, P> {
            fn drop(&mut self) {
                for slice in self.owned_slices.drain(..) {
                    let _ = self.mm.pool().release_range(slice);
                }
                if !self.armed {
                    return;
                }
                // Destroy AddressSpaces before FileContents so all rmap entries detach cleanly.
                for (_, as_h) in self.child_spaces.drain(..) {
                    let _ = self.mm.destroy_address_space(self.thread, as_h);
                }
                for (_, fc_h) in self.child_files.drain(..) {
                    let _ = self.mm.destroy_file_content(self.thread, fc_h);
                }
            }
        }

        let mut guard = ForkCleanupGuard {
            mm,
            thread,
            child_spaces: Vec::with_capacity(parent_spaces.len()),
            child_files: Vec::with_capacity(parent_files.len()),
            owned_slices: Vec::new(),
            armed: true,
        };
        let mut parent_fc_to_child_fc: HashMap<Handle<FileContent>, Handle<FileContent>> =
            HashMap::with_capacity(parent_files.len());
        let mut shared_pages = 0usize;

        for &(raw_id, fc) in parent_files {
            let info = mm.file_content_info(fc)?;
            shared_pages += info.cached_pages as usize;
            let cloned = mm.clone_file_content(thread, fc)?;
            parent_fc_to_child_fc.insert(fc, cloned);
            guard.child_files.push((raw_id, cloned));
        }

        // Read every parent space BEFORE `fork_cow` materializes shared gaps, so each parent
        // backing gets exactly one child copy that every child space shares.
        let mut parent_vmas = Vec::with_capacity(parent_spaces.len());
        let mut anon_shared_runs: Vec<Vec<(u64, ExtentSlice)>> =
            Vec::with_capacity(parent_spaces.len());
        let mut anon_ranges = Vec::new();
        let mut file_ranges = Vec::new();
        for &(_, as_h) in parent_spaces {
            let vmas = mm.list_vmas(as_h)?;
            let mut runs = Vec::new();
            for vma in &vmas {
                if vma.flags.is_immutable() || !vma.flags.is_shared() {
                    continue;
                }
                if !vma.is_file_backed() {
                    for (va, slice) in mm.resident_runs_in_range(as_h, vma.start, vma.end)? {
                        let start = u64::from(slice.start_page);
                        anon_ranges.push((
                            slice.extent,
                            start,
                            start + u64::from(slice.page_count),
                        ));
                        runs.push((va, slice));
                    }
                } else if !parent_fc_to_child_fc.contains_key(&vma.file_content) {
                    let start = vma.file_offset / PAGE_SIZE_U64;
                    file_ranges.push((vma.file_content, start, start + vma.len() / PAGE_SIZE_U64));
                }
            }
            parent_vmas.push(vmas);
            anon_shared_runs.push(runs);
        }

        let mut anon_backing: HashMap<ExtentId, Vec<(u64, ExtentSlice)>> = HashMap::new();
        for (extent, ranges) in merge_page_ranges(anon_ranges) {
            let copies = anon_backing.entry(extent).or_default();
            for (start, end) in ranges {
                let parent = ExtentSlice::new(extent, page_u32(start)?, page_u32(end - start)?);
                let child = mm.pool().duplicate_slice(parent)?;
                guard.owned_slices.push(child);
                copies.push((start, child));
            }
        }

        // Unlisted shared files become one anonymous shared copy per parent FileContent, so
        // mutations never reach the parent and no FileContent handle is orphaned.
        let mut file_backing: HashMap<Handle<FileContent>, Vec<(u64, ExtentSlice)>> =
            HashMap::new();
        for (fc, ranges) in merge_page_ranges(file_ranges) {
            let copies = file_backing.entry(fc).or_default();
            for (start, end) in ranges {
                let child = mm.pool().alloc_extent(page_u32(end - start)?)?;
                guard.owned_slices.push(child);
                let runs = read_file_pages_for_isolation(
                    mm,
                    fc,
                    start * PAGE_SIZE_U64,
                    (end - start) * PAGE_SIZE_U64,
                )?;
                for (rel, bytes) in runs {
                    mm.pool()
                        .copy_to_guest(child.extent, child.byte_offset() + rel, &bytes)
                        .map_err(|_| {
                            SnapshotError::InvalidArgument(
                                "failed writing isolated MAP_SHARED file copy".into(),
                            )
                        })?;
                }
                copies.push((start, child));
            }
        }

        let rw_prot = Prot::READ.union(Prot::WRITE);
        for (space_idx, &(raw_id, as_h)) in parent_spaces.iter().enumerate() {
            let child_as = mm.fork_cow(thread, as_h)?;
            guard.child_spaces.push((raw_id, child_as));

            for vma in &parent_vmas[space_idx] {
                if vma.flags.is_immutable() {
                    continue;
                }

                if vma.is_file_backed() && vma.flags.is_shared() {
                    if let Some(&child_fc) = parent_fc_to_child_fc.get(&vma.file_content) {
                        // Rebind child's file-backed MAP_SHARED VMA to the CoW-cloned child FileContent
                        // so parent and child sandboxes never mutate each other's file cache.
                        mm.mmap_file(
                            thread,
                            child_as,
                            vma.start,
                            vma.len(),
                            vma.prot,
                            MAP_SHARED | MAP_FIXED,
                            child_fc,
                            vma.file_offset,
                        )?;
                    } else {
                        mm.mmap_anonymous(
                            thread,
                            child_as,
                            vma.start,
                            vma.len(),
                            vma.prot,
                            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
                        )?;
                        let child = child_backing_slice(
                            &file_backing,
                            &vma.file_content,
                            vma.file_offset / PAGE_SIZE_U64,
                            page_u32(vma.len() / PAGE_SIZE_U64)?,
                        )?;
                        mm.map_shared_anon_slice(child_as, vma.start, child)?;
                    }
                } else if vma.is_file_backed() && !vma.flags.is_shared() {
                    if let Some(&child_fc) = parent_fc_to_child_fc.get(&vma.file_content) {
                        // Rebind child's MAP_PRIVATE file VMA to `child_fc` while preserving
                        // any CoW-broken private pages inherited from `parent_as`.
                        let cow_runs = mm.resident_runs_in_range(child_as, vma.start, vma.end)?;
                        let mut cow_bytes = Vec::with_capacity(cow_runs.len());
                        for (run_va, slice) in cow_runs {
                            let byte_len = (slice.page_count as usize) * PAGE_SIZE;
                            let mut buf = vec![0u8; byte_len];
                            mm.pool()
                                .copy_from_guest(slice.extent, slice.byte_offset(), &mut buf)
                                .map_err(|_| {
                                    SnapshotError::InvalidArgument(
                                        "failed reading CoW-broken MAP_PRIVATE extent".into(),
                                    )
                                })?;
                            cow_bytes.push((run_va, buf));
                        }
                        let install_prot = if cow_bytes.is_empty() {
                            vma.prot
                        } else {
                            rw_prot
                        };
                        mm.mmap_file(
                            thread,
                            child_as,
                            vma.start,
                            vma.len(),
                            install_prot,
                            MAP_PRIVATE | MAP_FIXED,
                            child_fc,
                            vma.file_offset,
                        )?;
                        for (va, bytes) in cow_bytes {
                            mm.copy_out(child_as, va, &bytes)?;
                        }
                        if install_prot != vma.prot {
                            mm.mprotect(thread, child_as, vma.start, vma.len(), vma.prot)?;
                        }
                    } else {
                        for (_, slice) in mm.resident_runs_in_range(child_as, vma.start, vma.end)? {
                            shared_pages += slice.page_count as usize;
                        }
                    }
                } else if !vma.is_file_backed() && vma.flags.is_shared() {
                    // Replace the parent-shared backing with the one child copy of each parent
                    // extent, so child spaces keep sharing with each other but not the parent.
                    mm.mmap_anonymous(
                        thread,
                        child_as,
                        vma.start,
                        vma.len(),
                        vma.prot,
                        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
                    )?;
                    for &(va, parent) in &anon_shared_runs[space_idx] {
                        if va < vma.start || va >= vma.end {
                            continue;
                        }
                        let child = child_backing_slice(
                            &anon_backing,
                            &parent.extent,
                            u64::from(parent.start_page),
                            parent.page_count,
                        )?;
                        mm.map_shared_anon_slice(child_as, va, child)?;
                    }
                } else {
                    // Anonymous MAP_PRIVATE VMA: already 100% CoW-shared and isolated by `fork_cow`.
                    for (_, slice) in mm.resident_runs_in_range(child_as, vma.start, vma.end)? {
                        shared_pages += slice.page_count as usize;
                    }
                }
            }
        }

        let stw_pause_ns = host().monotonic_nanos().saturating_sub(pause_start_ns);
        let _ = stw_guard.resume();

        // Post-STW clone specialization (zero blob hashing/upload!).
        // `guard` remains armed until all hooks succeed so any error releases all child resources!
        let mut reseeded_rng_seed = [0u8; 32];
        host().fill_random(&mut reseeded_rng_seed)?;

        let host_mono = host().monotonic_nanos();
        let clock_offsets = ClockOffsets::for_restore(
            saved_clocks.monotonic_ns,
            saved_clocks.boottime_ns,
            host_mono,
            0,
        );
        let child_sandbox_epoch = tasks.sandbox_epoch().saturating_add(1);

        if let Some(hook) = identity_hook {
            hook.rewrite_identity(new_job_id, new_network_identity.as_deref())?;
        }
        let clone_ctx = CloneContext {
            new_job_id,
            new_network_identity: new_network_identity.as_deref(),
            sandbox_epoch: child_sandbox_epoch,
            reseeded_rng_seed,
            clock_offsets,
        };
        for hook in clone_hooks {
            hook.on_clone_reset(&clone_ctx)?;
        }

        guard.armed = false;
        let child_spaces = core::mem::take(&mut guard.child_spaces);
        let child_files = core::mem::take(&mut guard.child_files);

        Ok(InMemoryForkResult {
            new_job_id,
            child_spaces,
            child_files,
            clock_offsets,
            saved_clocks,
            reseeded_rng_seed,
            child_sandbox_epoch,
            stw_pause_ns,
            shared_pages,
            blobs_written: 0,
            bytes_hashed: 0,
        })
    }
}

/// Child slice standing in for parent pages `[start, start + count)` of backing `key`.
fn child_backing_slice<K: std::hash::Hash + Eq>(
    backing: &HashMap<K, Vec<(u64, ExtentSlice)>>,
    key: &K,
    start: u64,
    count: u32,
) -> Result<ExtentSlice, SnapshotError> {
    let missing =
        || SnapshotError::InvalidArgument("fork_in_memory: unmapped shared backing".into());
    let copies = backing.get(key).ok_or_else(missing)?;
    let idx = copies.partition_point(|&(s, _)| s <= start);
    let &(copy_start, child) = idx
        .checked_sub(1)
        .and_then(|i| copies.get(i))
        .ok_or_else(missing)?;
    Ok(child.subrange(page_u32(start - copy_start)?, count)?)
}
