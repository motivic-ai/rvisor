//! Dirty-page tracking for [`Machine`].

use std::sync::Arc;

use rvisor_kernel_core::PlatformError;

use super::super::sys::EIO;
use super::super::vm::{DirtyTrackingState, RamSlotEntry, RamSlotsState};
use super::{Machine, MachineArch};

/// One host page of guest RAM written since the previous [`Machine::take_dirty`].
///
/// When the same [`crate::kvm::guest_ram::GuestRam`] is mapped in more than one
/// memslot, a dirty page is reported under every slot that maps it, whether
/// written by a guest vCPU or through [`crate::kvm::guest_ram::GuestRam::write`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DirtyPage {
    /// The memslot number given to [`crate::kvm::Vm::set_ram`].
    pub slot: u32,
    /// Page index within that slot's [`crate::kvm::guest_ram::GuestRam`], in units of [`dirty_page_bytes()`].
    pub page: u64,
}

/// The size of the page [`DirtyPage`] counts in: the host page size.
#[inline]
pub fn dirty_page_bytes() -> u64 {
    crate::sys::host_page_size() as u64
}

pub(super) fn reset_dirty_rings_with(
    state: &mut RamSlotsState,
    harvested: usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    state.pending_reset = state.pending_reset.saturating_add(harvested);
    let cleared = reset_rings()?;
    state.pending_reset = state.pending_reset.saturating_sub(cleared);
    if state.pending_reset != 0 {
        return Err(PlatformError::Backend(EIO));
    }
    Ok(())
}

fn cleanup_dirty_tracking_with(
    state: &mut RamSlotsState,
    mut set_slot_logging: impl FnMut(u32, &RamSlotEntry, bool) -> Result<(), PlatformError>,
    mut harvest_rings: impl FnMut() -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    let mut first_err: Option<PlatformError> = None;

    for (&slot, entry) in &state.slots {
        if entry.read_only {
            continue;
        }
        if let Err(err) = set_slot_logging(slot, entry, false) {
            first_err.get_or_insert(err);
        }
    }

    let harvested = harvest_rings();
    if let Err(err) = reset_dirty_rings_with(state, harvested, &mut reset_rings) {
        first_err.get_or_insert(err);
    }

    for entry in state.slots.values() {
        entry.mapping.take_written(|_| {});
    }

    match first_err {
        None => Ok(()),
        Some(err) => Err(err),
    }
}

pub(super) fn start_dirty_tracking_with(
    state: &mut RamSlotsState,
    mut set_slot_logging: impl FnMut(u32, &RamSlotEntry, bool) -> Result<(), PlatformError>,
    mut harvest_rings: impl FnMut() -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    if state.tracking != DirtyTrackingState::Off {
        return Err(PlatformError::InvalidArgument);
    }

    let mut enabled_any = false;
    for (&slot, entry) in &state.slots {
        if entry.read_only {
            continue;
        }
        if let Err(err) = set_slot_logging(slot, entry, true) {
            if enabled_any {
                state.tracking = match cleanup_dirty_tracking_with(
                    state,
                    &mut set_slot_logging,
                    &mut harvest_rings,
                    &mut reset_rings,
                ) {
                    Ok(()) => DirtyTrackingState::Off,
                    Err(_) => DirtyTrackingState::Failed,
                };
            }
            return Err(err);
        }
        enabled_any = true;
    }

    for entry in state.slots.values() {
        entry.mapping.take_written(|_| {});
    }
    let harvested = harvest_rings();
    if let Err(err) = reset_dirty_rings_with(state, harvested, &mut reset_rings) {
        if enabled_any || state.pending_reset != 0 {
            state.tracking = match cleanup_dirty_tracking_with(
                state,
                &mut set_slot_logging,
                &mut harvest_rings,
                &mut reset_rings,
            ) {
                Ok(()) => DirtyTrackingState::Off,
                Err(_) => DirtyTrackingState::Failed,
            };
        }
        return Err(err);
    }

    state.tracking = DirtyTrackingState::On;
    Ok(())
}

pub(super) fn stop_dirty_tracking_with(
    state: &mut RamSlotsState,
    mut set_slot_logging: impl FnMut(u32, &RamSlotEntry, bool) -> Result<(), PlatformError>,
    mut harvest_rings: impl FnMut() -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    if state.tracking == DirtyTrackingState::Off {
        return Err(PlatformError::InvalidArgument);
    }

    match cleanup_dirty_tracking_with(
        state,
        &mut set_slot_logging,
        &mut harvest_rings,
        &mut reset_rings,
    ) {
        Ok(()) => {
            state.tracking = DirtyTrackingState::Off;
            Ok(())
        }
        Err(err) => {
            state.tracking = DirtyTrackingState::Failed;
            Err(err)
        }
    }
}

fn sort_and_dedup_tail(out: &mut Vec<DirtyPage>, start_len: usize) {
    if let Some(tail) = out.get_mut(start_len..) {
        tail.sort_unstable();
        let mut unique = 0usize;
        let mut prev: Option<DirtyPage> = None;
        for read in 0..tail.len() {
            if let Some(&page) = tail.get(read)
                && prev != Some(page)
            {
                if unique != read
                    && let Some(dst) = tail.get_mut(unique)
                {
                    *dst = page;
                }
                prev = Some(page);
                unique += 1;
            }
        }
        out.truncate(start_len + unique);
    }
}

fn push_slot_page(
    slot: u32,
    page: u64,
    groups: &[Vec<u32>],
    has_aliases: bool,
    slots: &std::collections::HashMap<u32, RamSlotEntry>,
    out: &mut Vec<DirtyPage>,
) {
    if has_aliases {
        if let Some(group_slots) = groups
            .iter()
            .find(|group_slots| group_slots.contains(&slot))
        {
            for &alias_slot in group_slots {
                out.push(DirtyPage {
                    slot: alias_slot,
                    page,
                });
            }
        }
    } else if slots.contains_key(&slot) {
        out.push(DirtyPage { slot, page });
    }
}

pub(super) fn take_dirty_with(
    state: &mut RamSlotsState,
    out: &mut Vec<DirtyPage>,
    mut harvest_rings: impl FnMut(&mut dyn FnMut(u32, u64)) -> usize,
    mut reset_rings: impl FnMut() -> Result<usize, PlatformError>,
    mut get_dirty_log: impl FnMut(u32, &RamSlotEntry, &mut dyn FnMut(u64)) -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    if state.tracking != DirtyTrackingState::On {
        return Err(PlatformError::InvalidArgument);
    }

    let start_len = out.len();
    let mut groups: Vec<Vec<u32>> = Vec::with_capacity(state.slots.len());
    for (&slot, entry) in &state.slots {
        if let Some(group_slots) = groups.iter_mut().find(|group_slots| {
            group_slots
                .first()
                .and_then(|first| state.slots.get(first))
                .is_some_and(|first_entry| Arc::ptr_eq(&first_entry.mapping, &entry.mapping))
        }) {
            group_slots.push(slot);
        } else {
            groups.push(vec![slot]);
        }
    }
    let has_aliases = groups.len() < state.slots.len();

    let harvested = harvest_rings(&mut |slot, page| {
        push_slot_page(slot, page, &groups, has_aliases, &state.slots, out);
    });

    // Reset KVM dirty rings before returning any pages so harvested pages
    // are write-protected again before the caller can read or copy them.
    if let Err(err) = reset_dirty_rings_with(state, harvested, &mut reset_rings) {
        state.tracking = DirtyTrackingState::Failed;
        out.truncate(start_len);
        return Err(err);
    }

    // Drain backup bitmaps after ring reset so `pending_reset` stays exact on
    // error and kernel out-of-vCPU writes are collected last (kvm-api.rst §8.29).
    if state.dirty_ring_with_bitmap {
        for (&slot, entry) in &state.slots {
            if entry.read_only {
                continue;
            }
            if let Err(err) = get_dirty_log(slot, entry, &mut |page| {
                push_slot_page(slot, page, &groups, has_aliases, &state.slots, out);
            }) {
                state.tracking = DirtyTrackingState::Failed;
                out.truncate(start_len);
                return Err(err);
            }
        }
    }

    for group_slots in &groups {
        if let Some(entry) = group_slots.first().and_then(|s| state.slots.get(s)) {
            entry.mapping.take_written(|page| {
                for &slot in group_slots {
                    out.push(DirtyPage { slot, page });
                }
            });
        }
    }

    sort_and_dedup_tail(out, start_len);
    Ok(())
}

impl<A: MachineArch + ?Sized> Machine<A> {
    /// Begins tracking host-page writes to guest RAM by both the guest (via
    /// KVM dirty rings) and the monitor (via [`crate::kvm::guest_ram::GuestRam`]).
    ///
    /// Allowed only when tracking is off; returns
    /// [`PlatformError::InvalidArgument`] if tracking is already active or in
    /// the failed state. If an error occurs after enabling any slot, tracking
    /// is cleaned up like [`Self::stop_dirty_tracking`]; if that cleanup
    /// fails, tracking enters the failed state while the original error is
    /// returned.
    ///
    /// To recover from the failed state (after an error from
    /// `start_dirty_tracking`, [`Self::take_dirty`], or
    /// [`Self::stop_dirty_tracking`]), call [`Self::stop_dirty_tracking`] until
    /// it succeeds, then call `start_dirty_tracking`, and copy all RAM again.
    pub fn start_dirty_tracking(&self) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        start_dirty_tracking_with(
            &mut state,
            |slot, entry, enable| self.vm.set_slot_dirty_logging(slot, entry, enable),
            || {
                self.vcpus
                    .iter()
                    .map(|vcpu| vcpu.harvest_dirty_ring(|_, _| {}))
                    .sum()
            },
            || self.vm.reset_dirty_rings(),
        )
    }

    /// Stops dirty-page tracking, clearing `KVM_MEM_LOG_DIRTY_PAGES` on all
    /// writable slots and discarding buffered ring entries and written bits.
    ///
    /// Allowed when tracking is active or in the failed state; returns
    /// [`PlatformError::InvalidArgument`] if tracking is off. Tries every
    /// writable slot even after one fails, drains and resets the dirty rings,
    /// and discards device-written bits. Tracking returns to the off state
    /// only if every step succeeds; otherwise it enters or stays in the failed
    /// state and returns the first error.
    ///
    /// After any error from `stop_dirty_tracking` or [`Self::take_dirty`], the
    /// set of pages written since the last successful `take_dirty` is unknown:
    /// call `stop_dirty_tracking` until it succeeds, then
    /// [`Self::start_dirty_tracking`], and copy all RAM again. When
    /// [`super::VcpuFd::run`] returns [`super::VmExit::DirtyRingFull`] in the failed state,
    /// `stop_dirty_tracking` is what empties the rings.
    pub fn stop_dirty_tracking(&self) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        stop_dirty_tracking_with(
            &mut state,
            |slot, entry, enable| self.vm.set_slot_dirty_logging(slot, entry, enable),
            || {
                self.vcpus
                    .iter()
                    .map(|vcpu| vcpu.harvest_dirty_ring(|_, _| {}))
                    .sum()
            },
            || self.vm.reset_dirty_rings(),
        )
    }

    /// Appends every host page of guest RAM written since the previous
    /// `take_dirty` (or [`Self::start_dirty_tracking`]) to `out`, sorted and
    /// de-duplicated within the slice appended by this call while leaving any
    /// pre-existing elements in `out` untouched.
    ///
    /// May be called while vCPUs are inside [`super::VcpuFd::run`]. When `run` returns
    /// [`super::VmExit::DirtyRingFull`], the monitor calls `take_dirty` and runs the
    /// vCPU again. What `flush_to_guest_ram` writes is reported only by a
    /// `take_dirty` made after it, so the last pass calls this after the flush.
    ///
    /// Returns [`PlatformError::InvalidArgument`] when tracking is off or in
    /// the failed state. If resetting the dirty rings or reading a backup dirty
    /// bitmap fails, `out` is truncated to its length at entry, tracking enters
    /// the failed state, and the error is returned. After any error from
    /// `take_dirty` or [`Self::stop_dirty_tracking`], the set of pages written
    /// since the last successful `take_dirty` is unknown: call
    /// [`Self::stop_dirty_tracking`] until it succeeds (which also empties the
    /// rings if `run` returns [`super::VmExit::DirtyRingFull`] in the failed state),
    /// then [`Self::start_dirty_tracking`], and copy all RAM again.
    pub fn take_dirty(&self, out: &mut Vec<DirtyPage>) -> Result<(), PlatformError> {
        let mut state = self.vm.lock_ram_slots();
        let mut bitmap = Vec::new();
        take_dirty_with(
            &mut state,
            out,
            |on_entry| {
                self.vcpus
                    .iter()
                    .map(|vcpu| vcpu.harvest_dirty_ring(&mut *on_entry))
                    .sum()
            },
            || self.vm.reset_dirty_rings(),
            |slot, entry, on_page| {
                self.vm
                    .get_slot_dirty_log(slot, entry, &mut bitmap, on_page)
            },
        )
    }
}
