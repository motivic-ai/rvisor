//! Locked VMA tree and active-run manipulation helpers.

use super::{MmManager, PAGE_SIZE_U64, SpaceSlot};
use crate::device::DeviceRun;
use crate::error::MmError;
use crate::file_content::PendingRmapUnpin;
use crate::types::{MappingFlags, MappingKind, MappingRow, VmaOrigin};
use crate::vma::VmaEntry;
use core::sync::atomic::Ordering;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Mapping};
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, ListLinks, RegisteredThread, RowWriteGuard};
use std::sync::Arc;

pub(super) type DeferredRmapDowngrades = Vec<(Handle<FileContent>, Handle<Mapping>)>;

impl<P: Platform> MmManager<P> {
    /// Unmap all `ActiveRun`s overlapping `[start, end)` while holding `active_w` exclusive
    /// (with `AddressSpaceMapping` already released!), calling `Platform::unmap` on installed
    /// runs, dropping `active_w`, and returning displaced `ExtentSlice`s for lock-free release.
    pub(crate) fn unmap_active_range_locked(
        &self,
        active_w: RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
    ) -> Result<Vec<ExtentSlice>, MmError> {
        self.unmap_active_ranges_locked(active_w, slot, &[(start, end)])
    }

    /// [`Self::unmap_active_range_locked`] over several disjoint `[start, end)` ranges.
    pub(crate) fn unmap_active_ranges_locked(
        &self,
        active_w: RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        ranges: &[(u64, u64)],
    ) -> Result<Vec<ExtentSlice>, MmError> {
        self.unmap_and_install_locked(active_w, slot, ranges, None)
    }

    /// [`Self::unmap_active_ranges_locked`], then install `device` (inside the ranges)
    /// under the same `active_w`.
    pub(crate) fn unmap_and_install_locked(
        &self,
        mut active_w: RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        ranges: &[(u64, u64)],
        device: Option<DeviceRun>,
    ) -> Result<Vec<ExtentSlice>, MmError> {
        let removed = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            let mut extracted = Vec::new();
            for &(start, end) in ranges {
                extracted.extend(active.extract_range(start, end));
            }
            let backed = active.backed_pages();
            let installed = active.installed_pages();
            drop(active);
            self.bump_active_meta(&mut active_w, backed, installed);
            extracted
        };
        let devices: Vec<_> = {
            let mut devs = slot
                .devices
                .try_write()
                .expect("active_lock guarantees exclusivity");
            ranges
                .iter()
                .flat_map(|&(start, end)| devs.extract(start, end))
                .collect()
        };

        // One `Platform::unmap` per contiguous installed span, not per run.
        let mut runs = Vec::with_capacity(removed.len());
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for run in removed {
            let span = run.installed_prot.map(|_| {
                match spans.last_mut() {
                    Some((_, end)) if *end == run.start_va => *end = run.end_va(),
                    _ => spans.push((run.start_va, run.end_va())),
                }
                spans.len() - 1
            });
            runs.push((run.slice, span));
        }
        let mut first_err = None;
        let mut still_mapped = vec![false; spans.len()];
        for (i, (s, e)) in spans.into_iter().enumerate() {
            if let Err(err) = self
                .platform
                .unmap(slot.platform_space, GuestRange::new(s, e - s))
            {
                still_mapped[i] = true;
                first_err.get_or_insert(MmError::from(err));
            }
        }
        // Never release what the platform may still map.
        let mut slices = Vec::with_capacity(runs.len());
        for (slice, span) in runs {
            if span.is_some_and(|i| still_mapped[i]) {
                slot.hold_unconfirmed(slice);
            } else {
                slices.push(slice);
            }
        }
        let mut unmapped_devices = Vec::with_capacity(devices.len());
        for dev in devices {
            match self.platform.unmap(slot.platform_space, dev.range()) {
                Ok(()) => unmapped_devices.push(dev),
                Err(err) => {
                    first_err.get_or_insert(MmError::from(err));
                    // The platform may still map it: never release what keeps it valid.
                    core::mem::forget(dev);
                }
            }
        }
        // On error the new mapping's hold drops after the unlock with the others.
        let mut refused = None;
        if let Some(run) = device {
            let dev = run.device_range();
            let prot = run.prot;
            if first_err.is_some() {
                refused = Some(run);
            } else if let Err(err) =
                self.platform
                    .map_device(slot.platform_space, run.range(), dev, prot)
            {
                first_err = Some(MmError::from(err));
                refused = Some(run);
            } else {
                slot.devices
                    .try_write()
                    .expect("active_lock guarantees exclusivity")
                    .insert(run);
            }
        }
        drop(active_w);
        drop(refused);
        // A device's hold goes only after the platform no longer maps it, with no lock held.
        drop(unmapped_devices);

        if let Some(err) = first_err {
            self.release_slices(slices);
            return Err(err);
        }
        Ok(slices)
    }

    /// Allocate a unique synthetic `Handle<Mapping>` with an even, non-zero generation for
    /// temporary `PendingRmapUnpin` entries (guaranteed disjoint from all live odd-generation
    /// `Table<Mapping>` handles and `Handle::INVALID`).
    pub(crate) fn alloc_unmap_token_handle(&self) -> Handle<Mapping> {
        let tok = self.next_unmap_token.fetch_add(1, Ordering::Relaxed);
        let index = (tok & 0xFFFF_FFFF) as u32;
        let generation = (((tok >> 32) as u32).wrapping_shl(1)).wrapping_add(2);
        let generation = if generation == 0 { 2 } else { generation };
        Handle::from_raw_parts(index, generation)
    }

    /// Complete active-state & platform teardown for a `MAP_FIXED` range whose VMAs were
    /// already removed/trimmed by `unmap_vmas_locked` before a subsequent step failed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_fixed_unmap_on_error(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        mut map_w: RowWriteGuard<'_, AddressSpace>,
        start: u64,
        end: u64,
        pending_unpins: Vec<PendingRmapUnpin>,
    ) {
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
        let active_w = self.active_lock.write(&self.as_table, as_handle);
        drop(map_w);
        if let Some(active_w) = active_w
            && let Ok(released) = self.unmap_active_range_locked(active_w, slot, start, end)
        {
            self.release_slices(released);
        }
        self.release_pending_rmap_unpins(thread, &pending_unpins);
    }

    /// Unlink and free a single `Mapping` row from `Table<Mapping>` and `VmaIndex`
    /// while holding `map_w` (does NOT touch any `FileContent` reverse map).
    pub(crate) fn remove_single_vma_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        vma_handle: Handle<Mapping>,
    ) {
        let mut head = map_w.read(&self.mapping_meta).mappings;
        head.remove_container(
            map_w,
            &self.mapping_owner,
            &self.mapping_table,
            &self.mapping_links,
            vma_handle,
        );
        map_w.write(&self.mapping_meta).mappings = head;
        self.mapping_table.free(thread, vma_handle);

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        if let Some(pos) = idx.entries().iter().position(|e| e.handle == vma_handle) {
            idx.remove_at(pos);
        }
    }

    // -------------------------------------------------------------------------
    // Table<Mapping> <-> VmaIndex synchronized edit primitives (under map_w)
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_vma_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<Handle<Mapping>, MmError> {
        self.insert_vma_inner_locked(
            thread,
            map_w,
            slot,
            start,
            end,
            prot,
            kind,
            flags,
            Handle::INVALID,
            file_offset,
            origin,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_file_vma_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        prot: Prot,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<Handle<Mapping>, MmError> {
        self.insert_vma_inner_locked(
            thread,
            map_w,
            slot,
            start,
            end,
            prot,
            MappingKind::File,
            flags,
            file_content,
            file_offset,
            origin,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_vma_inner_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<Handle<Mapping>, MmError> {
        let (pos, prev_handle, next_handle) = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let pos = idx.insert_pos(start);
            let prev = if pos > 0 {
                idx.entries()[pos - 1].handle
            } else {
                Handle::INVALID
            };
            let next = idx.entries().get(pos).map_or(Handle::INVALID, |e| e.handle);
            (pos, prev, next)
        };

        let row = if file_content.is_valid() {
            MappingRow::new_file(start, end - start, prot, flags, file_content, file_offset)
        } else if file_offset != 0 {
            MappingRow::new_with_offset(start, end - start, prot, kind, flags, file_offset)
        } else {
            MappingRow::new(start, end - start, prot, kind, flags)
        };
        let mut draft = self.mapping_table.alloc_draft(thread)?;
        self.mapping_links.init(&mut draft, ListLinks::unlinked());
        self.mapping_row.init(&mut draft, row);
        let handle = draft.publish();

        self.mapping_owner
            .attach(map_w, &self.mapping_table, handle)
            .expect("freshly allocated Mapping row cannot already have an owner");

        // Splice into sorted intrusive doubly-linked list in O(1) using VmaIndex neighbors.
        {
            let links =
                self.mapping_links
                    .write(map_w, &self.mapping_owner, &self.mapping_table, handle);
            links.prev = prev_handle;
            links.next = next_handle;
        }
        let mut head = map_w.read(&self.mapping_meta).mappings;
        if prev_handle.is_valid() {
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, prev_handle)
                .next = handle;
        } else {
            head.head = handle;
        }
        if next_handle.is_valid() {
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, next_handle)
                .prev = handle;
        } else {
            head.tail = handle;
        }
        head.len += 1;
        map_w.write(&self.mapping_meta).mappings = head;

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        idx.insert_at(
            pos,
            VmaEntry::new_file(
                start,
                end,
                handle,
                prot,
                kind,
                flags,
                file_content,
                file_offset,
            ),
            origin,
        );
        Ok(handle)
    }

    /// Remove, trim, or split all VMAs overlapping `[start, end)` in `Table<Mapping>`,
    /// `VmaIndex`, and any affected `FileContent` reverse maps (strictly `40 -> 50`).
    ///
    /// For every unmapped file-backed subrange, inserts a temporary [`PendingRmapUnpin`]
    /// entry so `rmap` stays covered across `Platform::unmap`; the caller MUST invoke
    /// `release_pending_rmap_unpins` with zero locks held after `unmap_active_range_locked`.
    ///
    /// Returns `Ok((changed, pending_unpins))`.
    pub(crate) fn unmap_vmas_locked(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
    ) -> Result<(bool, Vec<PendingRmapUnpin>), MmError> {
        let (ov_range, overlaps) = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            if idx.overlaps_immutable(start, end) {
                return Err(MmError::ImmutableMapping);
            }
            let r = idx.overlapping_range(start, end);
            let entries: Vec<_> = r
                .clone()
                .map(|i| (idx.entries()[i], idx.origin_at(i).cloned()))
                .collect();
            (r, entries)
        };

        if overlaps.is_empty() {
            return Ok((false, Vec::new()));
        }

        let mut pending_unpins: Vec<PendingRmapUnpin> = Vec::new();

        // Special case: single VMA strictly encloses `[start, end)` -> split into left + right!
        if overlaps.len() == 1 && overlaps[0].0.start < start && overlaps[0].0.end > end {
            let orig = overlaps[0].0;
            // Pre-allocate right half row before mutating left half so OOM is atomic.
            let right_draft_entry = orig.trimmed(end, orig.end, Handle::INVALID);
            let mut right_draft = self.mapping_table.alloc_draft(thread)?;
            self.mapping_links
                .init(&mut right_draft, ListLinks::unlinked());
            self.mapping_row
                .init(&mut right_draft, right_draft_entry.to_row());
            let right_handle = right_draft.publish();
            self.mapping_owner
                .attach(map_w, &self.mapping_table, right_handle)
                .expect("freshly allocated Mapping row cannot already have an owner");

            // Shrink left half in Table<Mapping>.
            let left_entry = orig.trimmed(orig.start, start, orig.handle);
            let right_entry = orig.trimmed(end, orig.end, right_handle);
            *self
                .mapping_row
                .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle) =
                left_entry.to_row();

            // Splice `right_handle` directly after `orig.handle` in intrusive list.
            let orig_next = self
                .mapping_links
                .try_read_from_write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
                .expect("orig owned by this AddressSpace")
                .next;
            {
                let rl = self.mapping_links.write(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    right_handle,
                );
                rl.prev = orig.handle;
                rl.next = orig_next;
            }
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
                .next = right_handle;
            let mut head = map_w.read(&self.mapping_meta).mappings;
            if orig_next.is_valid() {
                self.mapping_links
                    .write(map_w, &self.mapping_owner, &self.mapping_table, orig_next)
                    .prev = right_handle;
            } else {
                head.tail = right_handle;
            }
            head.len += 1;
            map_w.write(&self.mapping_meta).mappings = head;

            // Update FileContent reverse map under AddressSpaceMapping (40) -> FileContent (50)
            // and pin the unmapped hole `[start, end)` until Platform::unmap finishes.
            if orig.is_file_backed()
                && let Some(unpin) = self.rmap_split_with_unpin_under_mapping_lock(
                    orig.file_content,
                    orig.file_offset / PAGE_SIZE_U64,
                    as_handle,
                    left_entry,
                    right_entry,
                    start,
                    end - start,
                    orig.file_offset_at(start),
                )
            {
                pending_unpins.push(unpin);
            }

            // Update VmaIndex.
            let mut idx = slot
                .vma_index
                .try_write()
                .expect("mapping_lock guarantees exclusivity");
            idx.replace_with_split(ov_range.start, left_entry, right_entry);
            return Ok((true, pending_unpins));
        }

        // General case: 0..=1 left trim, 0..=N full removals, 0..=1 right trim.
        let mut replacement: Vec<(VmaEntry, Option<Arc<VmaOrigin>>)> = Vec::with_capacity(2);
        let mut head = map_w.read(&self.mapping_meta).mappings;

        for (entry, origin) in overlaps {
            if entry.start < start {
                // Trim right tail of left boundary VMA: keep [entry.start, start),
                // unmap [start, entry.end).
                debug_assert!(entry.end <= end);
                let trimmed = entry.trimmed(entry.start, start, entry.handle);
                *self.mapping_row.write(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    entry.handle,
                ) = trimmed.to_row();
                if entry.is_file_backed()
                    && let Some(unpin) = self.rmap_update_with_unpin_under_mapping_lock(
                        entry.file_content,
                        entry.file_offset / PAGE_SIZE_U64,
                        as_handle,
                        trimmed,
                        start,
                        entry.end - start,
                        entry.file_offset_at(start),
                    )
                {
                    pending_unpins.push(unpin);
                }
                replacement.push((trimmed, origin));
            } else if entry.end > end {
                // Trim left head of right boundary VMA: keep [end, entry.end) (advances file_offset!),
                // unmap [entry.start, end).
                let trimmed = entry.trimmed(end, entry.end, entry.handle);
                *self.mapping_row.write(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    entry.handle,
                ) = trimmed.to_row();
                if entry.is_file_backed()
                    && let Some(unpin) = self.rmap_update_with_unpin_under_mapping_lock(
                        entry.file_content,
                        entry.file_offset / PAGE_SIZE_U64,
                        as_handle,
                        trimmed,
                        entry.start,
                        end - entry.start,
                        entry.file_offset,
                    )
                {
                    pending_unpins.push(unpin);
                }
                replacement.push((trimmed, origin));
            } else {
                // Completely covered: replace rmap entry with temporary unpin, unlink, and free row.
                if entry.is_file_backed()
                    && let Some(unpin) = self.rmap_replace_with_unpin_under_mapping_lock(
                        entry.file_content,
                        entry.file_offset / PAGE_SIZE_U64,
                        as_handle,
                        entry.handle,
                        entry.start,
                        entry.len(),
                        entry.file_offset,
                        entry.flags.is_shared(),
                        entry.prot,
                    )
                {
                    pending_unpins.push(unpin);
                }
                head.remove_container(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    &self.mapping_links,
                    entry.handle,
                );
                self.mapping_table.free(thread, entry.handle);
            }
        }
        map_w.write(&self.mapping_meta).mappings = head;

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        idx.splice_range(ov_range, replacement);
        Ok((true, pending_unpins))
    }

    /// Split boundary VMAs as needed and update `prot` to `new_prot` across `[start, end)`.
    ///
    /// Returns file-backed `(file_content, vma_handle)` pairs whose `Prot::EXEC` bit is being
    /// cleared so the caller can defer dropping `EXEC` in `rmap` until after `Platform::protect`
    /// succeeds (ensuring concurrent `write_file`/`truncate_file` never mutate a still-installed
    /// executable page in place).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn protect_vmas_locked(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        new_prot: Prot,
    ) -> Result<DeferredRmapDowngrades, MmError> {
        {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            if idx.overlaps_immutable(start, end) {
                return Err(MmError::ImmutableMapping);
            }
            if !idx.is_fully_covered(start, end) {
                return Err(MmError::NotMapped);
            }
            let denied = |v: &VmaEntry| {
                (new_prot.write() && v.flags.contains(MappingFlags::NO_MAYWRITE))
                    || (new_prot.exec() && v.flags.contains(MappingFlags::DEVICE))
            };
            if idx.entries()[idx.overlapping_range(start, end)]
                .iter()
                .any(denied)
            {
                return Err(MmError::PermissionDenied);
            }
        }

        // Split any VMA strictly straddling `start`, then any VMA strictly straddling `end`.
        self.split_vma_at_boundary(thread, as_handle, map_w, slot, start)?;
        self.split_vma_at_boundary(thread, as_handle, map_w, slot, end)?;

        // Update prot on every VMA strictly within `[start, end)`, tracking whether any
        // file-backed VMA is dropping `Prot::EXEC`.
        let (targets, old_exec_handles): (Vec<VmaEntry>, Vec<Handle<Mapping>>) = {
            let mut idx = slot
                .vma_index
                .try_write()
                .expect("mapping_lock guarantees exclusivity");
            let prev_exec = if !new_prot.exec() {
                idx.entries()[idx.overlapping_range(start, end)]
                    .iter()
                    .filter(|v| v.is_file_backed() && v.prot.exec())
                    .map(|v| v.handle)
                    .collect()
            } else {
                Vec::new()
            };
            (idx.set_prot_in_range(start, end, new_prot), prev_exec)
        };

        let mut deferred_exec_drop = Vec::new();
        for entry in targets {
            *self.mapping_row.write(
                map_w,
                &self.mapping_owner,
                &self.mapping_table,
                entry.handle,
            ) = entry.to_row();
            if entry.is_file_backed() {
                if old_exec_handles.contains(&entry.handle) {
                    deferred_exec_drop.push((entry.file_content, entry.handle));
                } else {
                    self.rmap_update_prot_under_mapping_lock(entry.file_content, as_handle, entry);
                }
            }
        }
        Ok(deferred_exec_drop)
    }

    /// If an existing VMA strictly contains `boundary` (`vma.start < boundary < vma.end`),
    /// split it into `[vma.start, boundary)` and `[boundary, vma.end)`.
    pub(super) fn split_vma_at_boundary(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        boundary: u64,
    ) -> Result<(), MmError> {
        let hit = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let pos = idx.entries().partition_point(|e| e.end <= boundary);
            idx.entries().get(pos).copied().and_then(|e| {
                if e.start < boundary && e.end > boundary {
                    Some((pos, e))
                } else {
                    None
                }
            })
        };

        let Some((pos, orig)) = hit else {
            return Ok(());
        };

        let right_draft_entry = orig.trimmed(boundary, orig.end, Handle::INVALID);
        let mut right_draft = self.mapping_table.alloc_draft(thread)?;
        self.mapping_links
            .init(&mut right_draft, ListLinks::unlinked());
        self.mapping_row
            .init(&mut right_draft, right_draft_entry.to_row());
        let right_handle = right_draft.publish();
        self.mapping_owner
            .attach(map_w, &self.mapping_table, right_handle)
            .expect("freshly allocated Mapping row cannot already have an owner");

        let left_entry = orig.trimmed(orig.start, boundary, orig.handle);
        let right_entry = orig.trimmed(boundary, orig.end, right_handle);
        *self
            .mapping_row
            .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle) =
            left_entry.to_row();

        let orig_next = self
            .mapping_links
            .try_read_from_write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
            .expect("orig owned by this AddressSpace")
            .next;
        {
            let rl = self.mapping_links.write(
                map_w,
                &self.mapping_owner,
                &self.mapping_table,
                right_handle,
            );
            rl.prev = orig.handle;
            rl.next = orig_next;
        }
        self.mapping_links
            .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
            .next = right_handle;
        let mut head = map_w.read(&self.mapping_meta).mappings;
        if orig_next.is_valid() {
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, orig_next)
                .prev = right_handle;
        } else {
            head.tail = right_handle;
        }
        head.len += 1;
        map_w.write(&self.mapping_meta).mappings = head;

        if orig.is_file_backed() {
            self.rmap_split_under_mapping_lock(
                orig.file_content,
                orig.file_offset / PAGE_SIZE_U64,
                as_handle,
                left_entry,
                right_entry,
            );
        }

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        idx.replace_with_split(pos, left_entry, right_entry);
        Ok(())
    }
}
