use std::sync::Arc;

use super::super::sys::EIO;
#[cfg(target_arch = "x86_64")]
use super::super::sys::KVM_RUN_MIN_MMAP_SIZE;
use super::super::vm::{DirtyTrackingState, RamSlotEntry, RamSlotsState};
use super::dirty::{
    reset_dirty_rings_with, start_dirty_tracking_with, stop_dirty_tracking_with, take_dirty_with,
};
#[cfg(target_arch = "x86_64")]
use super::vcpu::validate_pio_range;

use std::collections::BTreeSet;

use rvisor_kernel_core::Host;

use crate::host::{BackingRegistry, LinuxHost};

use super::super::guest_ram::GuestRam;
use super::*;

fn alloc_ram(pages: usize) -> (LinuxHost, rvisor_kernel_core::HostRegion, GuestRam) {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host
        .alloc_backing(pages * crate::sys::host_page_size())
        .expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    (host, region, ram)
}

fn insert_slot(state: &mut RamSlotsState, slot: u32, guest_addr: u64, ram: &GuestRam, ro: bool) {
    state.slots.insert(
        slot,
        RamSlotEntry {
            mapping: ram.clone_mapping(),
            guest_addr,
            read_only: ro,
        },
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
fn validate_pio_range_checks_width_and_bounds() {
    let run_size = 4096;
    for width in [1u8, 2, 4] {
        assert_eq!(
            validate_pio_range(width, KVM_RUN_MIN_MMAP_SIZE, run_size),
            Ok(())
        );
        assert_eq!(
            validate_pio_range(width, run_size - width as usize, run_size),
            Ok(())
        );
    }
    for bad_width in [0u8, 3, 5, 8, u8::MAX] {
        assert_eq!(
            validate_pio_range(bad_width, KVM_RUN_MIN_MMAP_SIZE, run_size),
            Err(PlatformError::Backend(EIO))
        );
    }
    assert_eq!(
        validate_pio_range(1, 0, run_size),
        Err(PlatformError::Backend(EIO))
    );
    assert_eq!(
        validate_pio_range(1, KVM_RUN_MIN_MMAP_SIZE - 1, run_size),
        Err(PlatformError::Backend(EIO))
    );
    assert_eq!(
        validate_pio_range(2, run_size - 1, run_size),
        Err(PlatformError::Backend(EIO))
    );
    assert_eq!(
        validate_pio_range(4, usize::MAX, run_size),
        Err(PlatformError::Backend(EIO))
    );
}

#[test]
fn reset_dirty_rings_with_tracks_pending_reset() {
    let mut state = RamSlotsState::default();

    assert_eq!(reset_dirty_rings_with(&mut state, 0, || Ok(0)), Ok(()));
    assert_eq!(state.pending_reset, 0);

    assert_eq!(reset_dirty_rings_with(&mut state, 10, || Ok(10)), Ok(()));
    assert_eq!(state.pending_reset, 0);

    assert_eq!(reset_dirty_rings_with(&mut state, 10, || Ok(12)), Ok(()));
    assert_eq!(state.pending_reset, 0);

    assert_eq!(
        reset_dirty_rings_with(&mut state, 10, || Ok(6)),
        Err(PlatformError::Backend(EIO))
    );
    assert_eq!(state.pending_reset, 4);

    assert_eq!(
        reset_dirty_rings_with(&mut state, 0, || Ok(1)),
        Err(PlatformError::Backend(EIO))
    );
    assert_eq!(state.pending_reset, 3);

    assert_eq!(
        reset_dirty_rings_with(&mut state, 2, || Err(PlatformError::OutOfMemory)),
        Err(PlatformError::OutOfMemory)
    );
    assert_eq!(state.pending_reset, 5);

    assert_eq!(reset_dirty_rings_with(&mut state, 0, || Ok(5)), Ok(()));
    assert_eq!(state.pending_reset, 0);

    state.pending_reset = usize::MAX - 1;
    assert_eq!(
        reset_dirty_rings_with(&mut state, 5, || Err(PlatformError::Backend(EIO))),
        Err(PlatformError::Backend(EIO))
    );
    assert_eq!(state.pending_reset, usize::MAX);
}

#[test]
fn dirty_tracking_start_rollback_leaves_state_off() {
    let (host0, region0, ram0) = alloc_ram(2);
    let (host1, region1, ram1) = alloc_ram(2);
    let (host2, region2, ram2) = alloc_ram(1);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);
    insert_slot(&mut state, 2, 0x20000, &ram2, true);

    let mut first_slot_calls = Vec::new();
    let mut harvest_called = false;
    let mut reset_called = false;
    let err = start_dirty_tracking_with(
        &mut state,
        |slot, _entry, enable| {
            first_slot_calls.push((slot, enable));
            Err(PlatformError::OutOfMemory)
        },
        || {
            harvest_called = true;
            0
        },
        || {
            reset_called = true;
            Ok(0)
        },
    );
    assert_eq!(err, Err(PlatformError::OutOfMemory));
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);
    assert_eq!(first_slot_calls.len(), 1);
    assert!(first_slot_calls[0].1);
    assert!(!harvest_called && !reset_called);

    let mut calls = Vec::new();
    let mut fail_once = true;
    let err = start_dirty_tracking_with(
        &mut state,
        |slot, _entry, enable| {
            calls.push((slot, enable));
            if enable && calls.len() == 2 && fail_once {
                fail_once = false;
                return Err(PlatformError::OutOfMemory);
            }
            Ok(())
        },
        || 3,
        || Ok(3),
    );
    assert_eq!(err, Err(PlatformError::OutOfMemory));
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);
    assert_eq!(calls.len(), 4);
    assert!(calls[0].1);
    assert!(calls[1].1);
    let disabled: BTreeSet<u32> = calls.iter().filter(|(_, e)| !*e).map(|(s, _)| *s).collect();
    assert_eq!(disabled, [0, 1].into_iter().collect());

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 2, || Ok(2)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::On);
    assert_eq!(state.pending_reset, 0);
    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(state.pending_reset, 0);

    drop(state);
    drop(ram0);
    drop(ram1);
    drop(ram2);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
    host2.release_region(region2.id).expect("release region2");
}

#[test]
fn dirty_tracking_start_second_slot_and_rollback_disable_fail() {
    let (host0, region0, ram0) = alloc_ram(2);
    let (host1, region1, ram1) = alloc_ram(2);
    let (host2, region2, ram2) = alloc_ram(1);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);
    insert_slot(&mut state, 2, 0x20000, &ram2, true);

    let mut enable_count = 0usize;
    let mut disabled_slots = BTreeSet::new();
    let mut cleanup_reset_called = false;
    let err = start_dirty_tracking_with(
        &mut state,
        |slot, _entry, enable| {
            if enable {
                enable_count += 1;
                if enable_count == 2 {
                    return Err(PlatformError::OutOfMemory);
                }
                Ok(())
            } else {
                disabled_slots.insert(slot);
                if slot == 0 {
                    Err(PlatformError::Backend(EIO))
                } else {
                    Ok(())
                }
            }
        },
        || 2,
        || {
            cleanup_reset_called = true;
            Ok(2)
        },
    );
    assert_eq!(err, Err(PlatformError::OutOfMemory));
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 0);
    assert_eq!(disabled_slots, [0, 1].into_iter().collect());
    assert!(cleanup_reset_called);

    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);

    drop(state);
    drop(ram0);
    drop(ram1);
    drop(ram2);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
    host2.release_region(region2.id).expect("release region2");
}

#[test]
fn dirty_tracking_start_reset_failure_clean_cleanup_ends_off() {
    let (host0, region0, ram0) = alloc_ram(2);
    let (host1, region1, ram1) = alloc_ram(2);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);

    let mut slot_calls = Vec::new();
    let mut harvest_calls = 0usize;
    let mut reset_calls = 0usize;
    let err = start_dirty_tracking_with(
        &mut state,
        |slot, _entry, enable| {
            slot_calls.push((slot, enable));
            Ok(())
        },
        || {
            harvest_calls += 1;
            if harvest_calls == 1 { 7 } else { 2 }
        },
        || {
            reset_calls += 1;
            if reset_calls == 1 {
                Err(PlatformError::OutOfMemory)
            } else {
                Ok(9)
            }
        },
    );
    assert_eq!(err, Err(PlatformError::OutOfMemory));
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);
    assert_eq!(harvest_calls, 2);
    assert_eq!(reset_calls, 2);
    let enabled: BTreeSet<u32> = slot_calls
        .iter()
        .filter(|(_, e)| *e)
        .map(|(s, _)| *s)
        .collect();
    let disabled: BTreeSet<u32> = slot_calls
        .iter()
        .filter(|(_, e)| !*e)
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(enabled, [0, 1].into_iter().collect());
    assert_eq!(disabled, enabled);

    drop(state);
    drop(ram0);
    drop(ram1);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
}

#[test]
fn dirty_tracking_start_reset_failure_short_cleanup_ends_failed() {
    let (host0, region0, ram0) = alloc_ram(2);
    let (host1, region1, ram1) = alloc_ram(2);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);

    let mut harvest_calls = 0usize;
    let mut reset_calls = 0usize;
    let err = start_dirty_tracking_with(
        &mut state,
        |_, _, _| Ok(()),
        || {
            harvest_calls += 1;
            if harvest_calls == 1 { 7 } else { 1 }
        },
        || {
            reset_calls += 1;
            if reset_calls == 1 { Ok(3) } else { Ok(2) }
        },
    );
    assert_eq!(err, Err(PlatformError::Backend(EIO)));
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 3);
    assert_eq!(harvest_calls, 2);
    assert_eq!(reset_calls, 2);

    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(3)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);

    drop(state);
    drop(ram0);
    drop(ram1);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
}

#[test]
fn dirty_tracking_pending_reset_survives_failed_take_until_cleared() {
    let (host, region, ram) = alloc_ram(4);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram, false);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);

    let mut out = Vec::new();
    let err = take_dirty_with(
        &mut state,
        &mut out,
        |on_entry| {
            for p in 0..5 {
                on_entry(0, p);
            }
            5
        },
        || Ok(2),
        |_, _, _| panic!("backup bitmap must not be queried when disabled"),
    );
    assert_eq!(err, Err(PlatformError::Backend(EIO)));
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 3);
    assert!(out.is_empty());

    let err = stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(2));
    assert_eq!(err, Err(PlatformError::Backend(EIO)));
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 1);

    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(1)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);

    drop(state);
    drop(ram);
    host.release_region(region.id).expect("release region");
}

#[test]
fn dirty_tracking_take_failure_enters_failed_and_truncates_out() {
    let (host, region, ram) = alloc_ram(4);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram, false);

    let sentinel = DirtyPage { slot: 9, page: 9 };
    let mut out = vec![sentinel];
    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |_| 0,
            || Ok(0),
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        ),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(out, vec![sentinel]);
    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Err(PlatformError::InvalidArgument)
    );

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);

    let err = take_dirty_with(
        &mut state,
        &mut out,
        |on_entry| {
            on_entry(0, 1);
            on_entry(0, 2);
            2
        },
        || Err(PlatformError::Backend(EIO)),
        |_, _, _| panic!("backup bitmap must not be queried when disabled"),
    );
    assert_eq!(err, Err(PlatformError::Backend(EIO)));
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 2);
    assert_eq!(out, vec![sentinel]);

    let mut harvest_called = false;
    let mut reset_called = false;
    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |_| {
                harvest_called = true;
                0
            },
            || {
                reset_called = true;
                Ok(0)
            },
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        ),
        Err(PlatformError::InvalidArgument)
    );
    assert!(!harvest_called && !reset_called);
    assert_eq!(out, vec![sentinel]);
    let mut slot_called = false;
    assert_eq!(
        start_dirty_tracking_with(
            &mut state,
            |_, _, _| {
                slot_called = true;
                Ok(())
            },
            || {
                harvest_called = true;
                0
            },
            || {
                reset_called = true;
                Ok(0)
            },
        ),
        Err(PlatformError::InvalidArgument)
    );
    assert!(!slot_called && !harvest_called && !reset_called);

    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 3, || Ok(5)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::On);
    assert_eq!(state.pending_reset, 0);

    drop(state);
    drop(ram);
    host.release_region(region.id).expect("release region");
}

#[test]
fn dirty_tracking_stop_tries_every_slot_and_stays_failed_until_clean() {
    let (host0, region0, ram0) = alloc_ram(2);
    let (host1, region1, ram1) = alloc_ram(2);
    let (host2, region2, ram2) = alloc_ram(1);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);
    insert_slot(&mut state, 2, 0x20000, &ram2, true);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);

    ram0.write(0, &[0xaa]).expect("ram0.write");

    let mut attempted_slots = BTreeSet::new();
    let mut reset_called = false;
    let err = stop_dirty_tracking_with(
        &mut state,
        |slot, _entry, enable| {
            assert!(!enable);
            attempted_slots.insert(slot);
            if slot == 0 {
                Err(PlatformError::OutOfMemory)
            } else {
                Ok(())
            }
        },
        || 5,
        || {
            reset_called = true;
            Err(PlatformError::Backend(EIO))
        },
    );
    assert_eq!(err, Err(PlatformError::OutOfMemory));
    assert_eq!(attempted_slots, [0, 1].into_iter().collect());
    assert!(reset_called);
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 5);

    let mut remaining_device = Vec::new();
    state
        .slots
        .get(&0)
        .unwrap()
        .mapping
        .take_written(|p| remaining_device.push(p));
    assert!(remaining_device.is_empty());

    let mut retry_slots = BTreeSet::new();
    let err = stop_dirty_tracking_with(
        &mut state,
        |slot, _, _| {
            retry_slots.insert(slot);
            Ok(())
        },
        || 2,
        || Err(PlatformError::Backend(EIO)),
    );
    assert_eq!(err, Err(PlatformError::Backend(EIO)));
    assert_eq!(retry_slots, [0, 1].into_iter().collect());
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 7);

    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(7)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::Off);
    assert_eq!(state.pending_reset, 0);

    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Err(PlatformError::InvalidArgument)
    );

    drop(state);
    drop(ram0);
    drop(ram1);
    drop(ram2);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
    host2.release_region(region2.id).expect("release region2");
}

#[test]
fn dirty_tracking_take_reports_aliased_slots_for_ring_and_device_writes() {
    let (host, region, ram) = alloc_ram(4);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram, false);
    insert_slot(&mut state, 1, 0x10000, &ram, false);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);
    ram.write(crate::sys::host_page_size() as u64, &[0x42])
        .expect("ram.write page 1");

    let mut out = Vec::new();
    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |on_entry| {
                on_entry(0, 2);
                on_entry(1, 3);
                2
            },
            || Ok(2),
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        ),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);
    assert_eq!(
        out,
        vec![
            DirtyPage { slot: 0, page: 1 },
            DirtyPage { slot: 0, page: 2 },
            DirtyPage { slot: 0, page: 3 },
            DirtyPage { slot: 1, page: 1 },
            DirtyPage { slot: 1, page: 2 },
            DirtyPage { slot: 1, page: 3 },
        ]
    );

    drop(state);
    drop(ram);
    host.release_region(region.id).expect("release region");
}

#[test]
fn dirty_tracking_take_sorts_and_dedups_tail_in_place() {
    let (host0, region0, ram0) = alloc_ram(4);
    let (host1, region1, ram1) = alloc_ram(4);
    let mut state = RamSlotsState::default();
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);

    let prefix = vec![
        DirtyPage { slot: 5, page: 9 },
        DirtyPage { slot: 1, page: 2 },
        DirtyPage { slot: 5, page: 9 },
        DirtyPage { slot: 0, page: 1 },
    ];
    let mut out = prefix.clone();

    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |_| 0,
            || Ok(0),
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        ),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);
    assert_eq!(out, prefix);

    let page_size = crate::sys::host_page_size() as u64;
    ram0.write(page_size, &[0x11]).expect("ram0.write page 1");
    ram0.write(2 * page_size, &[0x22])
        .expect("ram0.write page 2");

    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |on_entry| {
                on_entry(0, 3);
                on_entry(0, 1);
                on_entry(1, 0);
                on_entry(0, 3);
                on_entry(0, 2);
                5
            },
            || Ok(5),
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        ),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);
    assert_eq!(&out[..prefix.len()], prefix.as_slice());
    assert_eq!(
        &out[prefix.len()..],
        &[
            DirtyPage { slot: 0, page: 1 },
            DirtyPage { slot: 0, page: 2 },
            DirtyPage { slot: 0, page: 3 },
            DirtyPage { slot: 1, page: 0 },
        ]
    );

    let after_second = out.clone();
    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |_| 0,
            || Ok(0),
            |_, _, _| panic!("backup bitmap must not be queried when disabled"),
        ),
        Ok(())
    );
    assert_eq!(state.pending_reset, 0);
    assert_eq!(out, after_second);

    drop(state);
    drop(ram0);
    drop(ram1);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
}

#[test]
fn dirty_tracking_take_merges_backup_bitmap_with_ring_and_device_writes() {
    let (host0, region0, ram0) = alloc_ram(4);
    let (host1, region1, ram1) = alloc_ram(4);
    let (host2, region2, ram2) = alloc_ram(2);
    let mut state = RamSlotsState {
        dirty_ring_with_bitmap: true,
        ..RamSlotsState::default()
    };
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);
    insert_slot(&mut state, 2, 0x20000, &ram2, true);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );

    let page_size = crate::sys::host_page_size() as u64;
    ram0.write(page_size, &[0x11]).expect("ram0.write page 1");

    let prefix = vec![DirtyPage { slot: 9, page: 9 }];
    let mut out = prefix.clone();
    let mut queried_slots = BTreeSet::new();
    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |on_entry| {
                on_entry(0, 2);
                1
            },
            || Ok(1),
            |slot, entry, on_page| {
                assert!(!entry.read_only);
                queried_slots.insert(slot);
                match slot {
                    0 => {
                        on_page(2);
                        on_page(3);
                    }
                    1 => {
                        on_page(0);
                    }
                    other => panic!("unexpected slot {other}"),
                }
                Ok(())
            },
        ),
        Ok(())
    );
    assert_eq!(queried_slots, [0, 1].into_iter().collect());
    assert_eq!(&out[..prefix.len()], prefix.as_slice());
    assert_eq!(
        &out[prefix.len()..],
        &[
            DirtyPage { slot: 0, page: 1 },
            DirtyPage { slot: 0, page: 2 },
            DirtyPage { slot: 0, page: 3 },
            DirtyPage { slot: 1, page: 0 },
        ]
    );

    drop(state);
    drop(ram0);
    drop(ram1);
    drop(ram2);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
    host2.release_region(region2.id).expect("release region2");
}

#[test]
fn dirty_tracking_take_reports_aliased_slots_for_backup_bitmap() {
    let (host, region, ram) = alloc_ram(4);
    let mut state = RamSlotsState {
        dirty_ring_with_bitmap: true,
        ..RamSlotsState::default()
    };
    insert_slot(&mut state, 0, 0x0, &ram, false);
    insert_slot(&mut state, 1, 0x10000, &ram, false);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );

    let mut out = Vec::new();
    assert_eq!(
        take_dirty_with(
            &mut state,
            &mut out,
            |_| 0,
            || Ok(0),
            |slot, _, on_page| {
                if slot == 0 {
                    on_page(2);
                }
                Ok(())
            },
        ),
        Ok(())
    );
    assert_eq!(
        out,
        vec![
            DirtyPage { slot: 0, page: 2 },
            DirtyPage { slot: 1, page: 2 },
        ]
    );

    drop(state);
    drop(ram);
    host.release_region(region.id).expect("release region");
}

#[test]
fn dirty_tracking_take_backup_bitmap_failure_enters_failed_and_truncates_out() {
    let (host0, region0, ram0) = alloc_ram(4);
    let (host1, region1, ram1) = alloc_ram(4);
    let mut state = RamSlotsState {
        dirty_ring_with_bitmap: true,
        ..RamSlotsState::default()
    };
    insert_slot(&mut state, 0, 0x0, &ram0, false);
    insert_slot(&mut state, 1, 0x10000, &ram1, false);

    assert_eq!(
        start_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );

    let sentinel = DirtyPage { slot: 7, page: 7 };
    let mut out = vec![sentinel];
    let mut calls = 0usize;
    let err = take_dirty_with(
        &mut state,
        &mut out,
        |on_entry| {
            on_entry(0, 1);
            1
        },
        || Ok(1),
        |_, _, on_page| {
            calls += 1;
            if calls == 1 {
                on_page(2);
                Ok(())
            } else {
                Err(PlatformError::Backend(EIO))
            }
        },
    );
    assert_eq!(calls, 2);
    assert_eq!(err, Err(PlatformError::Backend(EIO)));
    assert_eq!(state.tracking, DirtyTrackingState::Failed);
    assert_eq!(state.pending_reset, 0);
    assert_eq!(out, vec![sentinel]);

    assert_eq!(
        stop_dirty_tracking_with(&mut state, |_, _, _| Ok(()), || 0, || Ok(0)),
        Ok(())
    );
    assert_eq!(state.tracking, DirtyTrackingState::Off);

    drop(state);
    drop(ram0);
    drop(ram1);
    host0.release_region(region0.id).expect("release region0");
    host1.release_region(region1.id).expect("release region1");
}
