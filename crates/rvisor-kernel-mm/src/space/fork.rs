//! Copy-on-write `fork` and eager child prefaulting.

use super::{ForkHints, MmManager, PAGE_SIZE_U64};
use crate::active::ActiveRun;
use crate::error::MmError;
use crate::file_content::RmapEntry;
use crate::pinned::split_run_by_pinned;
use crate::types::{MappingKind, VmaOrigin, align_down};
use crate::vma::VmaEntry;
use core::sync::atomic::Ordering;
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Maximum number of uninstalled `ActiveRun`s eagerly installed into the child's
/// `Platform` space on `fork` when [`ForkHints::prefault_child`] is set.
const FORK_PREFAULT_MAX_RUNS: usize = 64;
/// Maximum total pages of uninstalled anonymous/CoW-private `ActiveRun`s eagerly
/// installed into the child's `Platform` space on `fork`.
const FORK_PREFAULT_MAX_ANON_PAGES: u64 = 512;
/// Maximum total resident file-backed pages eagerly installed into the child's
/// `Platform` space on `fork`.
const FORK_PREFAULT_MAX_FILE_PAGES: u64 = 1024;

impl<P: Platform> MmManager<P> {
    /// Fork `parent` into a new copy-on-write child [`AddressSpace`].
    ///
    /// Lock ordering and concurrency invariant:
    /// 1. Reads parent's VMAs under `AddressSpaceMapping` (shared, Level 40).
    /// 2. Acquires parent's `AddressSpaceActive` **exclusive** (Level 100) so NO
    ///    concurrent resident `copy_in`/`copy_out`/`zero_user` (which holds
    ///    `AddressSpaceActive` shared) can interleave mid-copy.
    /// 3. Releases parent's `AddressSpaceMapping` BEFORE calling `Platform::protect`.
    /// 4. Materializes any unbacked `MAP_SHARED` ranges, increments `ExtentPool` range
    ///    refcounts for every user `ActiveRun`, and write-protects every installed
    ///    writable `MAP_PRIVATE` run in `parent` via `Platform::protect`.
    /// 5. Populates the child `AddressSpace` with cloned VMAs and shared `ActiveRun`s
    ///    (uninstalled so child pages fault in lazily).
    pub fn fork_cow(
        &self,
        thread: &RegisteredThread,
        parent: Handle<AddressSpace>,
    ) -> Result<Handle<AddressSpace>, MmError> {
        self.fork_cow_with_hints(thread, parent, ForkHints::default())
    }

    /// Like [`Self::fork_cow`], with optional [`ForkHints`] to eagerly duplicate
    /// the active stack page and install bounded read-only mappings in the child
    /// so `fork` + `execve` avoids predictable post-fork page faults.
    pub fn fork_cow_with_hints(
        &self,
        thread: &RegisteredThread,
        parent: Handle<AddressSpace>,
        hints: ForkHints,
    ) -> Result<Handle<AddressSpace>, MmError> {
        let parent_slot = self.get_slot(parent)?;
        self.platform_agrees(&parent_slot)?;

        // Create the child AddressSpace (with its own trampoline) BEFORE touching parent
        // so an OOM leaves parent completely undisturbed.
        let child = self.create_address_space(thread)?;
        let child_slot = self.get_slot(child)?;

        // Step 1: Read parent VMA metadata, then acquire parent AddressSpaceActive exclusive
        // BEFORE releasing parent AddressSpaceMapping.
        let (parent_meta_snap, user_vmas, shared_vmas, mut parent_active_w) = {
            let parent_map_r = match self.mapping_lock.read(&self.as_table, parent) {
                Some(g) => g,
                None => {
                    let _ = self.destroy_address_space(thread, child);
                    return Err(MmError::InvalidAddressSpace);
                }
            };
            let meta = *parent_map_r.read(&self.mapping_meta);
            let mut user_vmas: Vec<(VmaEntry, Option<Arc<VmaOrigin>>)> = Vec::new();
            let mut shared_vmas = Vec::new();
            {
                let idx = parent_slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees reader safety");
                // Device mappings and `MADV_DONTFORK` VMAs are not inherited: the child has a hole.
                for (e, origin) in idx.entries_with_origins() {
                    if !e.flags.is_immutable()
                        && e.kind != MappingKind::Device
                        && !e.flags.is_dontfork()
                    {
                        user_vmas.push((e, origin.cloned()));
                        // Only anonymous MAP_SHARED VMAs need eager zero-frame materialization;
                        // file-backed MAP_SHARED VMAs share backing directly through FileContent.
                        if e.flags.is_shared() && !e.is_file_backed() {
                            shared_vmas.push(e);
                        }
                    }
                }
            }
            let active_w = match self.active_lock.write(&self.as_table, parent) {
                Some(g) => g,
                None => {
                    drop(parent_map_r);
                    let _ = self.destroy_address_space(thread, child);
                    return Err(MmError::InvalidAddressSpace);
                }
            };
            drop(parent_map_r);
            (meta, user_vmas, shared_vmas, active_w)
        };

        // Step 2: Under parent AddressSpaceActive EXCLUSIVE (AddressSpaceMapping already released):
        // 2a. Materialize any unbacked MAP_SHARED demand-zero gaps so parent and child share the same frames.
        for svma in &shared_vmas {
            let gaps = {
                let active = parent_slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                active.unbacked_gaps(svma.start, svma.end)
            };
            for (gap_va, page_count) in gaps {
                let slice = match self.pool.alloc_extent(page_count) {
                    Ok(s) => s,
                    Err(e) => {
                        drop(parent_active_w);
                        let _ = self.destroy_address_space(thread, child);
                        return Err(MmError::from(e));
                    }
                };
                let mut active = parent_slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                active.insert(ActiveRun::new(gap_va, slice, svma.prot, None, svma.flags));
            }
        }

        // 2b. Collect non-immutable, fork-inheritable parent runs to share and writable private
        // runs to write-protect.
        let parent_user_runs: Vec<ActiveRun> = {
            let active = parent_slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active
                .runs()
                .iter()
                .copied()
                .filter(|r| !r.flags.is_immutable() && !r.flags.is_dontfork())
                .collect()
        };

        let mut child_runs: Vec<ActiveRun> = Vec::with_capacity(parent_user_runs.len());
        let mut protect_ops: Vec<(GuestRange, Prot)> = Vec::new();
        // Capture per-FileContent `truncate_shrink_seq` atomically while holding `parent_active_w`
        // (zero extra locks!) so Step 3 detects any `truncate(shrink)` + `truncate(regrow)` ABA
        // window that occurs after `parent_active_w` drops.
        let mut sampled_trunc_seqs: BTreeMap<Handle<FileContent>, u64> = BTreeMap::new();
        let pinned_slices = parent_slot
            .pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_slices();

        // On remote-stub backends (`systrap`, `ptrace`, where `native_dirty_tracking`
        // is false), every `Platform::map_extent` / `Platform::protect` is an IPC or
        // injected syscall to the stub process; eager fork prefaulting regressed
        // `ptrace` on `process_churn` by +5.8%..+7.0% and did not improve `systrap`.
        // Gate eager fork prefaulting strictly on in-process page-table backends (KVM).
        let do_prefault = hints.prefault_child && self.platform.caps().native_dirty_tracking;
        let sp_page = if do_prefault && hints.sp != 0 {
            Some(align_down(
                hints.sp.saturating_sub(8),
                self.layout.page_size,
            ))
        } else {
            None
        };
        let mut did_eager_sp_copy = false;

        for run in &parent_user_runs {
            // File-backed MAP_SHARED runs and clean (unmodified) MAP_PRIVATE file runs are
            // faulted lazily by the child directly from `FileContent`; only anonymous runs
            // and already-CoW-broken `MAP_PRIVATE` file runs are shared via `ActiveState`.
            if run.file_content.is_valid() && !run.is_cow_private {
                continue;
            }
            if run.file_content.is_valid()
                && !sampled_trunc_seqs.contains_key(&run.file_content)
                && let Some(cell) = self
                    .fc_trunc_seq
                    .get_guarded(&self.fc_table, run.file_content)
            {
                sampled_trunc_seqs.insert(run.file_content, cell.load(Ordering::Acquire));
            }
            let eager_sp_in_run = sp_page.filter(|&va| {
                !run.file_content.is_valid()
                    && run.flags.is_private()
                    && run.vma_prot.write()
                    && va >= run.start_va
                    && va < run.end_va()
            });
            if run.flags.is_private() && (!pinned_slices.is_empty() || eager_sp_in_run.is_some()) {
                // Any MAP_PRIVATE subrange overlapping an active pin (or the hinted
                // active stack page) is eagerly copied for the child and NEVER
                // write-protected or shared on parent!
                let base_pieces = if !pinned_slices.is_empty() {
                    split_run_by_pinned(*run, &pinned_slices)
                } else {
                    vec![(*run, false)]
                };
                let mut pieces: Vec<(ActiveRun, bool)> = Vec::with_capacity(base_pieces.len() + 2);
                for (sub, is_pinned) in base_pieces {
                    if !is_pinned
                        && let Some(va) = eager_sp_in_run
                        && va >= sub.start_va
                        && va < sub.end_va()
                    {
                        did_eager_sp_copy = true;
                        let rel = ((va - sub.start_va) / PAGE_SIZE_U64) as u32;
                        let mut cur = sub;
                        if rel > 0 {
                            let (left, right) = cur.split_at_page(rel);
                            pieces.push((left, false));
                            cur = right;
                        }
                        if cur.page_count > 1 {
                            let (mid, right) = cur.split_at_page(1);
                            pieces.push((mid, true));
                            pieces.push((right, false));
                        } else {
                            pieces.push((cur, true));
                        }
                    } else {
                        pieces.push((sub, is_pinned));
                    }
                }
                for (sub, eager_copy) in pieces {
                    let child_slice = if eager_copy {
                        self.pool.duplicate_slice(sub.slice)
                    } else {
                        self.pool.share_range(sub.slice)
                    };
                    match child_slice {
                        Ok(slice) => {
                            child_runs.push(ActiveRun::new_file(
                                sub.start_va,
                                slice,
                                sub.vma_prot,
                                None,
                                sub.flags,
                                sub.file_content,
                                sub.file_page,
                                sub.is_cow_private,
                            ));
                            if !eager_copy
                                && let Some(cur_prot) = sub.installed_prot
                                && cur_prot.write()
                            {
                                let ro_prot = Prot(cur_prot.0 & !Prot::WRITE.0);
                                protect_ops.push((sub.guest_range(), ro_prot));
                            }
                        }
                        Err(e) => {
                            drop(parent_active_w);
                            for cr in child_runs {
                                let _ = self.pool.release_range(cr.slice);
                            }
                            let _ = self.destroy_address_space(thread, child);
                            return Err(MmError::from(e));
                        }
                    }
                }
            } else {
                match self.pool.share_range(run.slice) {
                    Ok(shared_slice) => {
                        child_runs.push(ActiveRun::new_file(
                            run.start_va,
                            shared_slice,
                            run.vma_prot,
                            None,
                            run.flags,
                            run.file_content,
                            run.file_page,
                            run.is_cow_private,
                        ));
                        if run.flags.is_private()
                            && let Some(cur_prot) = run.installed_prot
                            && cur_prot.write()
                        {
                            let ro_prot = Prot(cur_prot.0 & !Prot::WRITE.0);
                            protect_ops.push((run.guest_range(), ro_prot));
                        }
                    }
                    Err(e) => {
                        drop(parent_active_w);
                        for cr in child_runs {
                            let _ = self.pool.release_range(cr.slice);
                        }
                        let _ = self.destroy_address_space(thread, child);
                        return Err(MmError::from(e));
                    }
                }
            }
        }

        // 2c. Downgrade installed writable private pages on parent BEFORE releasing parent_active_w.
        for &(guest_range, ro_prot) in &protect_ops {
            if let Err(e) = self
                .platform
                .protect(parent_slot.platform_space, guest_range, ro_prot)
            {
                drop(parent_active_w);
                for cr in child_runs {
                    let _ = self.pool.release_range(cr.slice);
                }
                let _ = self.destroy_address_space(thread, child);
                return Err(MmError::from(e));
            }
        }

        // 2d. Commit downgraded installed_prot on parent ActiveState.
        let (p_backed, p_installed) = {
            let mut active = parent_slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            if pinned_slices.is_empty() && !did_eager_sp_copy {
                let total = active.runs().len();
                for run in active.runs_mut() {
                    if !run.flags.is_immutable()
                        && !run.flags.is_dontfork()
                        && run.flags.is_private()
                        && (!run.file_content.is_valid() || run.is_cow_private)
                        && let Some(cur_prot) = run.installed_prot
                        && cur_prot.write()
                    {
                        run.installed_prot = Some(Prot(cur_prot.0 & !Prot::WRITE.0));
                    }
                }
                active.finish_bulk_update(0..total);
            } else {
                for &(guest_range, ro_prot) in &protect_ops {
                    let idx_range = active
                        .split_boundaries(guest_range.start, guest_range.start + guest_range.len);
                    for i in idx_range {
                        active.runs_mut()[i].installed_prot = Some(ro_prot);
                    }
                }
                let total = active.runs().len();
                active.finish_bulk_update(0..total);
            }
            (active.backed_pages(), active.installed_pages())
        };
        {
            let pmeta = parent_active_w.write(&self.active_meta);
            pmeta.backed_pages = p_backed;
            pmeta.installed_pages = p_installed;
            pmeta.active_seq = pmeta.active_seq.wrapping_add(1);
        }
        drop(parent_active_w);

        // Step 3: Populate child's VMAs, FileContent rmap entries, and ActiveState
        // (no parent locks held!).
        let mut discarded_slices: Vec<ExtentSlice> = Vec::new();
        {
            let mut child_map_w = match self.mapping_lock.write(&self.as_table, child) {
                Some(g) => g,
                None => {
                    for cr in child_runs {
                        let _ = self.pool.release_range(cr.slice);
                    }
                    return Err(MmError::InvalidAddressSpace);
                }
            };
            {
                let cmeta = child_map_w.write(&self.mapping_meta);
                cmeta.brk_start = parent_meta_snap.brk_start;
                cmeta.brk_current = parent_meta_snap.brk_current;
                cmeta.brk_mapped_end = parent_meta_snap.brk_mapped_end;
                cmeta.mmap_cursor = parent_meta_snap.mmap_cursor;
            }

            let mut file_vmas_inserted: Vec<VmaEntry> = Vec::new();
            for (e, origin) in user_vmas {
                let inserted = if e.is_file_backed() {
                    self.insert_file_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        e.start,
                        e.end,
                        e.prot,
                        e.flags,
                        e.file_content,
                        e.file_offset,
                        origin,
                    )
                } else {
                    self.insert_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        e.start,
                        e.end,
                        e.prot,
                        e.kind,
                        e.flags,
                        e.file_offset,
                        origin,
                    )
                };
                match inserted {
                    Ok(child_vma_h) => {
                        if e.is_file_backed() {
                            file_vmas_inserted.push(VmaEntry::new_file(
                                e.start,
                                e.end,
                                child_vma_h,
                                e.prot,
                                e.kind,
                                e.flags,
                                e.file_content,
                                e.file_offset,
                            ));
                        }
                    }
                    Err(err) => {
                        drop(child_map_w);
                        for cr in child_runs {
                            let _ = self.pool.release_range(cr.slice);
                        }
                        let _ = self.destroy_address_space(thread, child);
                        return Err(err);
                    }
                }
            }
            child_map_w.write(&self.mapping_meta).mapping_seq = child_map_w
                .read(&self.mapping_meta)
                .mapping_seq
                .wrapping_add(1);

            // Partition child runs: file-backed CoW-broken runs vs non-file runs.
            let mut non_file_runs = Vec::with_capacity(child_runs.len());
            let mut file_cow_runs = Vec::new();
            for cr in child_runs {
                if cr.file_content.is_valid() {
                    file_cow_runs.push(cr);
                } else {
                    non_file_runs.push(cr);
                }
            }

            // Register every cloned file VMA in its FileContent's rmap under
            // `child.AddressSpaceMapping (40)` -> `FileContent (50)`.
            // For any VMA carrying inherited CoW-broken private runs, ALSO install
            // the in-bounds runs under `40 -> 50 -> child.AddressSpaceActive (100)`
            // (zero Platform calls!) so a concurrent `truncate_file` cannot race past them.
            for fvma in file_vmas_inserted {
                // Match `file_cow_runs` by VA overlap and split any coalesced run straddling
                // `mprotect`-split VMA boundaries so no CoW-broken pages are ever dropped.
                let matching: Vec<ActiveRun> = {
                    let mut matched = Vec::new();
                    let mut rest = Vec::with_capacity(file_cow_runs.len());
                    for cr in file_cow_runs {
                        if cr.file_content == fvma.file_content
                            && cr.end_va() > fvma.start
                            && cr.start_va < fvma.end
                        {
                            let mut cur = cr;
                            if cur.start_va < fvma.start {
                                let rel = ((fvma.start - cur.start_va) / PAGE_SIZE_U64) as u32;
                                let (left, right) = cur.split_at_page(rel);
                                rest.push(left);
                                cur = right;
                            }
                            if cur.end_va() > fvma.end {
                                let rel = ((fvma.end - cur.start_va) / PAGE_SIZE_U64) as u32;
                                let (mid, right) = cur.split_at_page(rel);
                                matched.push(mid);
                                rest.push(right);
                            } else {
                                matched.push(cur);
                            }
                        } else {
                            rest.push(cr);
                        }
                    }
                    file_cow_runs = rest;
                    matched
                };

                let Ok(fc_slot) = self.get_fc_slot(fvma.file_content) else {
                    for cr in matching {
                        discarded_slices.push(cr.slice);
                    }
                    self.remove_single_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        fvma.handle,
                    );
                    continue;
                };
                let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fvma.file_content) else {
                    for cr in matching {
                        discarded_slices.push(cr.slice);
                    }
                    self.remove_single_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        fvma.handle,
                    );
                    continue;
                };

                let maybe_valid_pages = {
                    let mut fc_state = fc_slot
                        .state
                        .try_write()
                        .expect("fc_lock guarantees exclusivity");
                    if fc_state.destroyed {
                        None
                    } else {
                        fc_state.rmap.insert(RmapEntry::new(
                            child,
                            fvma.handle,
                            fvma.start,
                            fvma.len(),
                            fvma.file_offset,
                            fvma.flags.is_shared(),
                            fvma.prot,
                        ));
                        let min_valid = sampled_trunc_seqs
                            .get(&fvma.file_content)
                            .map_or(0, |&seq| fc_state.min_valid_pages_since(seq));
                        Some((min_valid, fc_state.rmap.len()))
                    }
                };
                let Some((valid_pages, rmap_len)) = maybe_valid_pages else {
                    drop(fc_w);
                    for cr in matching {
                        discarded_slices.push(cr.slice);
                    }
                    self.remove_single_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        fvma.handle,
                    );
                    continue;
                };
                fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;

                if !matching.is_empty() {
                    let mut child_active_w = self
                        .active_lock
                        .write(&self.as_table, child)
                        .ok_or(MmError::InvalidAddressSpace)?;
                    let (c_backed, c_installed) = {
                        let mut active = child_slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        for cr in matching {
                            let run_file_start = fvma.file_offset_at(cr.start_va) / PAGE_SIZE_U64;
                            debug_assert_eq!(run_file_start, cr.file_page);
                            let run_file_end = run_file_start + (cr.page_count as u64);
                            if run_file_start >= valid_pages {
                                discarded_slices.push(cr.slice);
                            } else if run_file_end <= valid_pages {
                                active.insert(cr);
                            } else {
                                let keep = (valid_pages - run_file_start) as u32;
                                let (kept_run, dropped_run) = cr.split_at_page(keep);
                                active.insert(kept_run);
                                discarded_slices.push(dropped_run.slice);
                            }
                        }
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut child_active_w, c_backed, c_installed);
                    drop(child_active_w);
                }
                drop(fc_w);
            }

            // Release any unmatched leftover file_cow_runs defensively.
            for cr in file_cow_runs {
                discarded_slices.push(cr.slice);
            }

            let mut child_active_w = self
                .active_lock
                .write(&self.as_table, child)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(child_map_w);

            if !non_file_runs.is_empty() {
                let (c_backed, c_installed) = {
                    let mut active = child_slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    for cr in non_file_runs {
                        active.insert(cr);
                    }
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut child_active_w, c_backed, c_installed);
            }
        }
        self.release_slices(discarded_slices);

        if do_prefault {
            self.prefault_forked_child(child, hints.ip, sp_page);
        }

        Ok(child)
    }

    /// Best-effort bounded prefault of a freshly forked child address space.
    ///
    /// Installs:
    /// 1. Backed anonymous and CoW-private runs (all of them if within
    ///    `FORK_PREFAULT_MAX_RUNS` / `FORK_PREFAULT_MAX_ANON_PAGES`, otherwise
    ///    only the run containing `sp_page`), mapping shared private runs
    ///    read-only and unshared private runs (such as the eagerly copied stack
    ///    page) with their full VMA protection.
    /// 2. Already-resident file-backed VMAs (prioritizing the VMA containing
    ///    `ip`), capped at `FORK_PREFAULT_MAX_FILE_PAGES`, read-only for
    ///    `MAP_PRIVATE`.
    fn prefault_forked_child(&self, child: Handle<AddressSpace>, ip: u64, sp_page: Option<u64>) {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "prefault_forked_child must be invoked with zero kernel locks held"
        );
        let Ok(child_slot) = self.get_slot(child) else {
            return;
        };

        // 1. Install backed anonymous & CoW-private ActiveRuns under AddressSpaceActive (write).
        // Caller guarantees `native_dirty_tracking == true` (in-process page tables).
        if let Some(mut active_w) = self.active_lock.write(&self.as_table, child) {
            let candidates: Vec<ActiveRun> = {
                let active = child_slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                let install_all = {
                    let mut count = 0usize;
                    let mut pages = 0u64;
                    for r in active.runs() {
                        if !r.flags.is_immutable() && r.installed_prot.is_none() {
                            count += 1;
                            pages += u64::from(r.page_count);
                        }
                    }
                    count <= FORK_PREFAULT_MAX_RUNS && pages <= FORK_PREFAULT_MAX_ANON_PAGES
                };
                active
                    .runs()
                    .iter()
                    .copied()
                    .filter(|r| {
                        if r.flags.is_immutable() || r.installed_prot.is_some() {
                            return false;
                        }
                        if install_all {
                            true
                        } else {
                            sp_page.is_some_and(|va| va >= r.start_va && va < r.end_va())
                        }
                    })
                    .collect()
            };

            let mut installed_updates: Vec<(u64, u64, Prot)> = Vec::with_capacity(candidates.len());
            for run in candidates {
                if run.vma_prot == Prot::NONE {
                    continue;
                }
                let target_prot = if run.flags.is_private() && run.vma_prot.write() {
                    if !run.file_content.is_valid()
                        && !self.is_slice_externally_shared(&child_slot, run.slice)
                    {
                        run.vma_prot
                    } else {
                        Prot(run.vma_prot.0 & !Prot::WRITE.0)
                    }
                } else {
                    run.vma_prot
                };
                if target_prot == Prot::NONE {
                    continue;
                }
                let Ok(extent_run) = self.pool.extent_run(run.slice) else {
                    break;
                };
                if target_prot.write() {
                    let _ = self.pool.mark_slice_dirty(run.slice);
                }
                if self
                    .platform
                    .map_extent(
                        child_slot.platform_space,
                        run.guest_range(),
                        extent_run,
                        target_prot,
                    )
                    .is_err()
                {
                    break;
                }
                installed_updates.push((run.start_va, run.end_va(), target_prot));
            }

            if !installed_updates.is_empty() {
                let (c_backed, c_installed) = {
                    let mut active = child_slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    for (start, end, prot) in installed_updates {
                        let idx_range = active.split_boundaries(start, end);
                        for i in idx_range {
                            active.runs_mut()[i].installed_prot = Some(prot);
                        }
                    }
                    let total = active.runs().len();
                    active.finish_bulk_update(0..total);
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, c_backed, c_installed);
            }
        }

        // 2. Prefault already-resident file-backed VMAs (prioritizing `ip`),
        // capped at `FORK_PREFAULT_MAX_FILE_PAGES`.
        let mut file_ranges: Vec<(u64, u64, bool)> = Vec::new();
        if let Some(map_r) = self.mapping_lock.read(&self.as_table, child) {
            let idx = child_slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees reader safety");
            for e in idx.entries() {
                if !e.is_file_backed() || e.prot == Prot::NONE {
                    continue;
                }
                let ro_prot = Prot(e.prot.0 & !Prot::WRITE.0);
                if e.flags.is_private() && ro_prot == Prot::NONE {
                    continue;
                }
                let contains_ip = ip != 0 && ip >= e.start && ip < e.end;
                file_ranges.push((e.start, e.len(), contains_ip));
            }
            drop(map_r);
        }
        // Put the VMA containing `ip` first so even huge processes prefault their hot code.
        file_ranges.sort_by_key(|&(_, _, has_ip)| !has_ip);

        let page = self.layout.page_size;
        let mut remaining_pages = FORK_PREFAULT_MAX_FILE_PAGES;
        for (start, len, contains_ip) in file_ranges {
            if remaining_pages == 0 {
                break;
            }
            let vma_pages = len / page;
            let (pf_start, pf_len) = if vma_pages <= remaining_pages {
                (start, len)
            } else if contains_ip {
                let win_pages = u64::from(self.file_fault_around_pages).min(remaining_pages);
                let win_bytes = win_pages * page;
                let ip_page = align_down(ip, page);
                let lo = (ip_page - (ip_page % win_bytes)).max(start);
                let hi = lo.saturating_add(win_bytes).min(start + len);
                if hi <= lo {
                    continue;
                }
                (lo, hi - lo)
            } else {
                continue;
            };
            match self.prefault_file_range(child, pf_start, pf_len) {
                Ok(installed) => {
                    remaining_pages = remaining_pages.saturating_sub(installed.max(1));
                }
                Err(_) => break,
            }
        }
    }
}
