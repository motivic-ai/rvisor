use crate::helpers::{
    Captured, CountingReader, GUEST_RAM_BYTES, LINUX_BOOT_DEADLINE, LINUX_CMD_DEADLINE,
    RESTORE_UNIT, capture_mapped, copy_rootfs, create_marked_disk, disk_line, extract_field,
    file_disk, guest_failure, kvm_available, linux_config, locate_fixture, mapped_cfg,
    missing_watch_available, only_disks, open_disk, overlay, read_mapped, restoring_resolver,
    run_guest_script_then, run_guest_script_with, wait_console_after, wait_console_line_containing,
    wait_prompt_after, write_all_console_input,
};
use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::dirty_page_bytes;
use rvisor_vivid::Error;
use rvisor_vivid::arm64::layout::device_memory_start;
use rvisor_vivid::arm64::{
    Arm64Machine, ExtraDevices, FatalExit, LazyMapped, MAX_VIRTIO_DEVICES, MachineExit, Mapped,
    MappedMemory, MappedPrepare,
};
use rvisor_vivid::pmem::PMEM_ALIGN;
use std::fs::{self, File};
use std::io::Cursor;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Extra block devices after the root disk
// ---------------------------------------------------------------------------

/// The guest names the extra disks `vdb`, `vdc`, in the order given, reads each and writes the
/// writable ones; a machine with more devices than virtio slots is refused.
#[test]
fn linux_guest_reads_and_writes_extra_disks_by_name() {
    // Each disk has its own size and its own line at sector 7, so what the guest reads under a
    // name says which backend the name got; the first is read-only.
    const SCRIPT: &str = "for d in vdb vdc vdd vde; do \
        echo \"XD-$d: size=$(cat /sys/block/$d/size) ro=$(cat /sys/block/$d/ro) \
        host=$(dd if=/dev/$d bs=512 skip=7 count=1 2>/dev/null | head -n 1)\"; \
        echo guest-$d-$((6*7)) | dd of=/dev/$d bs=512 seek=3 2>/dev/null; \
        echo \"XD-$d: write=$?\"; done; sync; echo XD\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks");
    let paths: Vec<PathBuf> = (0..4)
        .map(|i| tmp.path().join(format!("extra-{i}.img")))
        .collect();
    let mut disks = Vec::new();
    for (i, path) in (0u64..).zip(&paths) {
        create_marked_disk(path, (i + 1) * 2048, &[(7, &format!("host-disk-{i}\n"))]);
        disks.push(file_disk(open_disk(path, i != 0), i == 0));
    }

    let extra = only_disks(disks);
    let text = run_guest_script_with(&image_path, rootfs_file, extra, SCRIPT, b"XD-DONE");
    for needle in [
        "XD-vdb: size=2048 ro=1 host=host-disk-0",
        "XD-vdc: size=4096 ro=0 host=host-disk-1",
        "XD-vdd: size=6144 ro=0 host=host-disk-2",
        "XD-vde: size=8192 ro=0 host=host-disk-3",
        "XD-vdb: write=1",
        "XD-vdc: write=0",
        "XD-vdd: write=0",
        "XD-vde: write=0",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    assert_eq!(disk_line(&paths[0], 3), "");
    assert_eq!(disk_line(&paths[1], 3), "guest-vdc-42\n");
    assert_eq!(disk_line(&paths[2], 3), "guest-vdd-42\n");
    assert_eq!(disk_line(&paths[3], 3), "guest-vde-42\n");

    // One device more than the machine has virtio slots has no address, and the machine says
    // so instead of starting.
    let (over_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-over");
    let disks = (0..MAX_VIRTIO_DEVICES - 1)
        .map(|i| {
            let path = over_tmp.path().join(format!("extra-{i}.img"));
            create_marked_disk(&path, 8, &[]);
            file_disk(open_disk(&path, true), false)
        })
        .collect();
    let mut kernel = File::open(&image_path).expect("open Image");
    match Arm64Machine::start(
        linux_config(rootfs_file, None, only_disks(disks)),
        &mut kernel,
    ) {
        Err(err) => assert_eq!(
            err,
            Error::Device("no virtio-mmio address available for extra disk")
        ),
        Ok(_) => panic!("a machine with more devices than virtio slots started"),
    }
}

/// An overlay with its lower on one extra disk and its upper on another: a write through it
/// lands on the upper disk and the read-only lower disk is not written.
#[test]
fn linux_overlay_of_a_lower_disk_and_an_upper_disk() {
    // The shape of a root made of two devices: a read-only lower on `vdb` and a writable
    // upper on `vdc`, both copies of the fixture's ext4 image here.
    const SCRIPT: &str = "mkdir /tmp/lo /tmp/up /tmp/m; \
        mount -t ext4 -o ro /dev/vdb /tmp/lo; echo \"OD-LO=$?\"; \
        mount -t ext4 /dev/vdc /tmp/up; echo \"OD-UP=$?\"; mkdir /tmp/up/u /tmp/up/w; \
        mount -t overlay overlay \
        -o lowerdir=/tmp/lo/sbin,upperdir=/tmp/up/u,workdir=/tmp/up/w /tmp/m; \
        echo \"OD-MNT=$?\"; echo \"OD-READ=$(head -n 1 /tmp/m/vivid-init)\"; \
        echo od-data-$((6*7)) >> /tmp/m/vivid-init; \
        echo \"OD-UPPER=$(tail -n 1 /tmp/up/u/vivid-init)\"; \
        echo \"OD-LOWER=$(tail -n 1 /tmp/lo/sbin/vivid-init)\"; \
        umount /tmp/m; umount /tmp/up; echo \"OD-UMNT=$?\"; echo OD\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "overlay-disks");
    let lower_path = tmp.path().join("lower.ext4");
    let upper_path = tmp.path().join("upper.ext4");
    fs::copy(&rootfs_path, &lower_path).expect("copy the lower image");
    fs::copy(&rootfs_path, &upper_path).expect("copy the upper image");
    let disks = vec![
        file_disk(open_disk(&lower_path, false), true),
        file_disk(open_disk(&upper_path, true), false),
    ];

    let extra = only_disks(disks);
    let text = run_guest_script_with(&image_path, rootfs_file, extra, SCRIPT, b"OD-DONE");
    for needle in [
        "OD-LO=0",
        "OD-UP=0",
        "OD-MNT=0",
        "OD-READ=#!/bin/sh",
        "OD-UPPER=od-data-42",
        "OD-LOWER=exec /bin/sh",
        "OD-UMNT=0",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    let fixture = fs::read(&rootfs_path).expect("read the fixture image");
    assert!(
        fs::read(&lower_path).expect("read the lower image") == fixture,
        "the read-only lower disk was written"
    );
    let upper = fs::read(&upper_path).expect("read the upper image");
    let written = b"od-data-42\n";
    assert!(
        upper.windows(written.len()).any(|w| w == written),
        "the line written through the overlay is not on the upper disk"
    );
}

/// A Linux guest gets a mapped file as `/dev/pmem0`, mounts the filesystem on it with `dax`, runs
/// a program from it and writes to it; the host's file is not written.
#[test]
fn linux_guest_maps_a_file_as_persistent_memory() {
    // The mapped file is a copy of the fixture's ext4 image, mounted with `dax`. A program run
    // from the mount is mapped straight from the device, a file written through the mount and
    // synced (a flush request to the device) reads back, and the host's file is unchanged
    // afterwards: the mapping is private. An extra disk sits in the slot before the mapped file
    // and still answers. A second, small mapped file is `/dev/pmem1`; the guest overwrites its
    // first line and the host's file keeps its own.
    const SCRIPT: &str = "echo \"PM-SIZE=$(cat /sys/block/pmem0/size)\"; mkdir /tmp/pm; \
        mount -t ext4 -o dax /dev/pmem0 /tmp/pm; echo \"PM-MNT=$?\"; \
        while read dev dir type opts rest; do \
        [ \"$dir\" = /tmp/pm ] && echo \"PM-OPTS=$opts\"; done < /proc/mounts; \
        echo \"PM-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
        echo pm-data-$((6*7)) > /tmp/pm/pm-file; \
        dd if=/dev/zero of=/tmp/pm/pm-synced bs=4096 count=4 conv=fsync 2>/dev/null; \
        echo \"PM-FSYNC=$?\"; \
        echo \"PM-READ=$(cat /tmp/pm/pm-file)\"; \
        echo \"PM-DISK=$(head -n 1 /dev/vdb)\"; \
        echo \"PM1-SIZE=$(cat /sys/block/pmem1/size)\"; \
        echo \"PM1-HOST=$(head -n 1 /dev/pmem1)\"; \
        echo guest-pmem1-0 > /dev/pmem1; sync; \
        echo \"PM1-GUEST=$(head -n 1 /dev/pmem1)\"; \
        umount /tmp/pm; echo \"PM-UMNT=$?\"; echo PM\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-file");
    let mapped_path = tmp.path().join("mapped.ext4");
    fs::copy(&rootfs_path, &mapped_path).expect("copy the mapped image");
    let image_len = fs::metadata(&mapped_path).expect("mapped image").len();
    let mapped_len = image_len.next_multiple_of(PMEM_ALIGN);
    open_disk(&mapped_path, true)
        .set_len(mapped_len)
        .expect("pad the mapped image");
    let before = fs::read(&mapped_path).expect("read the mapped image");
    let sectors = mapped_len / 512;
    let disk_path = tmp.path().join("disk.img");
    create_marked_disk(&disk_path, 2048, &[(0, "host-disk-0\n")]);
    let small_path = tmp.path().join("small.img");
    create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem1-0\n")]);
    let extra = ExtraDevices {
        disks: vec![file_disk(open_disk(&disk_path, false), true)],
        mapped: vec![
            open_disk(&mapped_path, false).into(),
            open_disk(&small_path, false).into(),
        ],
        ..Default::default()
    };

    let text = run_guest_script_with(&image_path, rootfs_file, extra, SCRIPT, b"PM-DONE");
    for needle in [
        format!("PM-SIZE={sectors}"),
        String::from("PM-MNT=0"),
        String::from("PM-EXEC=ran-42"),
        String::from("PM-FSYNC=0"),
        String::from("PM-READ=pm-data-42"),
        String::from("PM-DISK=host-disk-0"),
        format!("PM1-SIZE={}", PMEM_ALIGN / 512),
        String::from("PM1-HOST=host-pmem1-0"),
        String::from("PM1-GUEST=guest-pmem1-0"),
        String::from("PM-UMNT=0"),
    ] {
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    let opts = text
        .lines()
        .find_map(|l| l.strip_prefix("PM-OPTS="))
        .expect("the guest printed the mount's options");
    assert!(
        opts.split(',').any(|o| o.trim().starts_with("dax")),
        "{opts}"
    );
    assert!(
        fs::read(&mapped_path).expect("read the mapped image") == before,
        "the guest's writes reached the mapped file"
    );
    assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");
}

/// Mapped memory that starts empty is supplied by its resolver where it is first touched, by
/// the guest or by the monitor, by a copy or by mapping a file, and only there.
#[test]
fn linux_guest_uses_lazily_supplied_mapped_memory() {
    const UNIT: u64 = 64 * 1024;
    const SCRIPT: &str = "echo \"LZ-SIZE=$(cat /sys/block/pmem0/size)\"; mkdir /tmp/pm; \
        echo \"LZ-TAIL=$(dd if=/dev/pmem0 bs=4096 \
        skip=$(($(cat /sys/block/pmem0/size)/8-1)) count=1 2>/dev/null | head -n 1)\"; \
        mount -t ext4 -o dax /dev/pmem0 /tmp/pm; echo \"LZ-MNT=$?\"; \
        echo \"LZ-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
        echo lz-data-$((6*7)) > /tmp/pm/lz-file; \
        dd if=/dev/zero of=/tmp/pm/lz-synced bs=4096 count=4 conv=fsync 2>/dev/null; \
        echo \"LZ-FSYNC=$?\"; echo \"LZ-READ=$(cat /tmp/pm/lz-file)\"; \
        umount /tmp/pm; echo \"LZ-UMNT=$?\"; echo LZ\"\"-DONE\n";

    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // The image is followed by 2 MiB the filesystem does not reach, with a line in its first
    // page, which the monitor reads, and one in its last page, the device's last, which the
    // guest reads: every part of the device is the resolver's to supply, whoever touches it.
    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped");
    let mapped_path = tmp.path().join("image.ext4");
    fs::copy(&rootfs_path, &mapped_path).expect("copy the image");
    let len = fs::metadata(&mapped_path)
        .expect("image")
        .len()
        .next_multiple_of(PMEM_ALIGN)
        + PMEM_ALIGN;
    let (monitor_at, tail_at) = (len - PMEM_ALIGN, len - 4096);
    let padded = open_disk(&mapped_path, true);
    padded.set_len(len).expect("pad the image");
    padded
        .write_all_at(b"lz-monitor-0\n", monitor_at)
        .expect("write the monitor's line");
    padded
        .write_all_at(b"lz-tail-0\n", tail_at)
        .expect("write the last page's line");
    let before = fs::read(&mapped_path).expect("read the image");

    let asked = Arc::new(Mutex::new(Vec::new()));
    let image = open_disk(&mapped_path, false);
    let resolve = {
        let asked = Arc::clone(&asked);
        move |memory: &MappedMemory, offset: u64, fault_len: u64| {
            asked.lock().expect("asked").push((offset, fault_len));
            let unit = offset - offset % UNIT;
            if (unit / UNIT).is_multiple_of(2) {
                let mut bytes = vec![0u8; UNIT as usize];
                image
                    .read_exact_at(&mut bytes, unit)
                    .map_err(|_| PlatformError::InvalidArgument)?;
                memory.fill(unit, &bytes)
            } else {
                memory.map_piece(unit, image.as_fd(), unit, UNIT)
            }
        }
    };
    let extra = ExtraDevices {
        mapped: vec![Mapped::Lazy(LazyMapped {
            len,
            missing: None,
            prepare: None,
            resolve: Box::new(resolve),
        })],
        ..Default::default()
    };

    // A read by the monitor of a page nobody touched waits for the resolver as a vCPU does.
    let page = dirty_page_bytes();
    let monitor_reads = |machine: &Arm64Machine| {
        let asked_for = |offset| asked.lock().expect("asked").contains(&(offset, page));
        assert!(!asked_for(monitor_at), "the monitor's page was asked for");
        let mut line = [0u8; 13];
        let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
        machine
            .read_guest_memory(start.checked_add(monitor_at).expect("address"), &mut line)
            .expect("read the monitor's line");
        assert_eq!(&line, b"lz-monitor-0\n");
        assert!(asked_for(monitor_at), "the resolver was not asked");
    };
    let text = run_guest_script_then(
        &image_path,
        rootfs_file,
        extra,
        SCRIPT,
        b"LZ-DONE",
        monitor_reads,
    );
    for needle in [
        format!("LZ-SIZE={}", len / 512),
        String::from("LZ-TAIL=lz-tail-0"),
        String::from("LZ-MNT=0"),
        String::from("LZ-EXEC=ran-42"),
        String::from("LZ-FSYNC=0"),
        String::from("LZ-READ=lz-data-42"),
        String::from("LZ-UMNT=0"),
    ] {
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }

    let asked = asked.lock().expect("asked");
    assert!(!asked.is_empty(), "the resolver was never called");
    let mut units = std::collections::BTreeSet::new();
    for &(offset, fault_len) in asked.iter() {
        assert!(
            offset.is_multiple_of(page) && fault_len == page && offset + fault_len <= len,
            "asked for {offset:#x}+{fault_len:#x} of {len:#x}"
        );
        assert!(
            units.insert(offset / UNIT),
            "asked again for the unit at {offset:#x}, which was supplied"
        );
    }
    // Both ways of supplying were used, and most of the image was never asked for.
    assert!(units.iter().any(|u| u % 2 == 0) && units.iter().any(|u| u % 2 == 1));
    assert!(
        (units.len() as u64) < len / UNIT / 2,
        "{} of {} units were asked for",
        units.len(),
        len / UNIT
    );
    assert!(
        fs::read(&mapped_path).expect("read the image") == before,
        "the guest's writes reached the image"
    );
}

/// A resolver that fails leaves its page inaccessible: the vCPU that touches it ends the machine
/// with a platform error, and stopping the machine does not hang.
#[test]
fn lazy_mapped_resolver_failure_ends_the_machine() {
    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped-fails");
    let calls = Arc::new(AtomicUsize::new(0));
    let resolve = {
        let calls = Arc::clone(&calls);
        move |_: &MappedMemory, _: u64, _: u64| {
            calls.fetch_add(1, Ordering::AcqRel);
            Err(PlatformError::Backend(5))
        }
    };
    let extra = ExtraDevices {
        mapped: vec![Mapped::Lazy(LazyMapped {
            len: PMEM_ALIGN,
            missing: None,
            prepare: None,
            resolve: Box::new(resolve),
        })],
        ..Default::default()
    };
    let mut kernel = File::open(&image_path).expect("open Image");
    let mut machine = Arm64Machine::start(linux_config(rootfs_file, None, extra), &mut kernel)
        .expect("Arm64Machine::start (failing resolver)");

    let exit = machine.wait_exit(Instant::now() + LINUX_BOOT_DEADLINE);
    assert!(
        matches!(
            exit,
            Some(MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::Platform(_),
            })
        ),
        "{exit:?}"
    );
    assert!(calls.load(Ordering::Acquire) >= 1);
    machine.stop();
}

/// Mapped memory supplied from another thread before the machine starts is never asked of its
/// resolver, memory supplied while the guest runs is not asked for again, and supplying what is
/// there leaves the guest's writes.
#[test]
fn mapped_memory_is_supplied_ahead_of_the_guest() {
    // Three mapped devices. The first, an ext4 image, is supplied whole before the machine
    // starts. The second is left to its resolver until the guest has read its first line, then
    // supplied whole while the guest runs. The third is a file and has nothing to supply.
    const UNIT: u64 = 64 * 1024;
    const FIRST: &str = "echo \"AH-HOST=$(head -n 1 /dev/pmem1)\"; echo AH\"\"-FIRST\n";
    const SCRIPT: &str = "mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; \
        echo \"AH-MNT=$?\"; echo \"AH-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
        echo ah-data-$((6*7)) > /tmp/pm/ah-file; sync; \
        echo \"AH-READ=$(cat /tmp/pm/ah-file)\"; \
        dd if=/dev/pmem1 of=/dev/null bs=1M 2>/dev/null; echo \"AH-DD=$?\"; \
        echo \"AH-END=$(dd if=/dev/pmem1 bs=512 skip=8191 count=1 2>/dev/null | head -n 1)\"; \
        echo guest-pmem1-0 > /dev/pmem1; sync; \
        echo \"AH-GUEST=$(head -n 1 /dev/pmem1)\"; echo AH\"\"-DONE\n";

    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((kernel_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-ahead");
    let image_path = tmp.path().join("image.ext4");
    fs::copy(&rootfs_path, &image_path).expect("copy the image");
    let len = fs::metadata(&image_path)
        .expect("image")
        .len()
        .next_multiple_of(PMEM_ALIGN);
    open_disk(&image_path, true)
        .set_len(len)
        .expect("pad the image");
    let image = fs::read(&image_path).expect("read the image");
    let second_path = tmp.path().join("second.img");
    let second_len = 2 * PMEM_ALIGN;
    create_marked_disk(
        &second_path,
        second_len / 512,
        &[(0, "host-pmem1-0\n"), (8191, "host-pmem1-end\n")],
    );
    let second = fs::read(&second_path).expect("read the second device's file");
    let small_path = tmp.path().join("small.img");
    create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem2-0\n")]);

    // Each resolver maps 64 KiB of its file around the touch and counts its calls.
    let lazy = |path: &Path, len: u64, calls: &Arc<AtomicUsize>| {
        let (file, calls) = (open_disk(path, false), Arc::clone(calls));
        Mapped::Lazy(LazyMapped {
            len,
            missing: None,
            prepare: None,
            resolve: Box::new(move |memory, offset, _| {
                calls.fetch_add(1, Ordering::AcqRel);
                let unit = offset - offset % UNIT;
                memory.map_piece(unit, file.as_fd(), unit, UNIT)
            }),
        })
    };
    let (image_calls, second_calls) =
        (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let cfg = mapped_cfg(
        rootfs_file,
        vec![
            lazy(&image_path, len, &image_calls),
            lazy(&second_path, second_len, &second_calls),
            open_disk(&small_path, false).into(),
        ],
    );
    let lens = [len, second_len, PMEM_ALIGN];

    let mut kernel = File::open(&kernel_path).expect("open Image");
    let prepared = Arm64Machine::build(cfg, &mut kernel).expect("Arm64Machine::build");
    let image_memory = prepared
        .mapped_memory(0)
        .expect("the first device's memory");
    let second_memory = prepared
        .mapped_memory(1)
        .expect("the second device's memory");
    assert!(
        prepared.mapped_memory(2).is_none(),
        "a device given as a file has memory to supply"
    );
    assert!(prepared.mapped_memory(3).is_none());

    let supply_whole = |memory: &MappedMemory, path: &Path, len: u64| {
        let (memory, file) = (memory.clone(), open_disk(path, false));
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = memory.map_piece(0, file.as_fd(), 0, len);
            let _ = tx.send(result);
        });
        let result = match rx.recv_timeout(LINUX_CMD_DEADLINE) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!(
                    "supplying thread timed out after {LINUX_CMD_DEADLINE:?} mapping {}",
                    path.display()
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                handle.join().expect("supplying thread panicked");
                unreachable!("supplying thread exited without sending a result");
            }
        };
        handle.join().expect("supplying thread");
        result
    };
    assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));

    let t0 = Instant::now();
    let mut machine = prepared.start().expect("PreparedMachine::start");
    assert!(machine.mapped_memory(2).is_none());
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
        guest_failure(machine, "guest shell prompt did not appear");
    }
    write_all_console_input(&machine, FIRST.as_bytes(), deadline);
    if !machine.wait_console(b"AH-FIRST", deadline) {
        guest_failure(machine, "guest did not read the second device");
    }
    let calls_before = second_calls.load(Ordering::Acquire);
    assert!(
        calls_before >= 1,
        "the second device's resolver was never called"
    );

    // The handle the running machine gives is the same memory. Some of it is there already.
    let running_memory = machine
        .mapped_memory(1)
        .expect("the second device's memory");
    assert_eq!(
        supply_whole(&running_memory, &second_path, second_len),
        Ok(())
    );
    write_all_console_input(&machine, SCRIPT.as_bytes(), deadline);
    if !machine.wait_console(b"AH-DONE", deadline) {
        guest_failure(machine, "guest script did not finish");
    }
    let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    for needle in [
        "AH-HOST=host-pmem1-0",
        "AH-MNT=0",
        "AH-EXEC=ran-42",
        "AH-READ=ah-data-42",
        "AH-DD=0",
        "AH-END=host-pmem1-end",
        "AH-GUEST=guest-pmem1-0",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    assert_eq!(
        image_calls.load(Ordering::Acquire),
        0,
        "the resolver of memory supplied before the start was called"
    );
    assert_eq!(
        second_calls.load(Ordering::Acquire),
        calls_before,
        "the resolver was called for memory that had been supplied"
    );

    // Supplying again, by a mapping or by a copy, leaves what the guest wrote.
    machine.pause().expect("pause");
    let image_now = read_mapped(&machine, &lens, 0);
    let second_now = read_mapped(&machine, &lens, 1);
    assert!(image_now != image, "the guest wrote nothing to the image");
    assert!(second_now.starts_with(b"guest-pmem1-0\n"));
    assert!(second_now[14..] == second[14..]);
    let page = dirty_page_bytes();
    // The guest read all of the second device. On arm64 a read leaves a page the file's even
    // when the vCPU waited for it, so the machine's own is the one page the guest wrote.
    let kept = capture_mapped(&machine, 1, second_len);
    assert_eq!(
        kept.iter()
            .map(|(at, bytes)| (*at, bytes.len()))
            .collect::<Vec<_>>(),
        [(0, page as usize)],
        "the machine's own pages of the second device after {calls_before} calls"
    );
    assert!(kept[0].1 == second_now[..page as usize]);
    assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));
    assert_eq!(
        supply_whole(&second_memory, &second_path, second_len),
        Ok(())
    );
    assert_eq!(second_memory.fill(0, &vec![0xaa; page as usize]), Ok(()));
    assert!(read_mapped(&machine, &lens, 0) == image_now);
    assert!(read_mapped(&machine, &lens, 1) == second_now);
    machine.resume();

    let reset_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
    if machine.wait_exit(reset_deadline) != Some(MachineExit::Reset) {
        guest_failure(machine, "reboot -f did not reset the machine");
    }
    machine.stop();
    drop(machine);

    // A handle does not outlive the machine's memory.
    assert_eq!(
        supply_whole(&image_memory, &image_path, len),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        second_memory.fill(0, &vec![0u8; page as usize]),
        Err(PlatformError::InvalidArgument)
    );
    assert!(
        fs::read(&image_path).expect("read the image") == image,
        "the guest's writes reached the image"
    );
    assert!(fs::read(&second_path).expect("read the second device's file") == second);
}

/// A lazy device with ranges for its resolver watches those and nothing else: the rest holds
/// what `prepare` placed and reads as zeroes elsewhere, a save leaves out the zeroes nothing was
/// placed under, and a restore from the same parts and the saved pages reads as the save did.
#[test]
fn lazy_mapped_device_watches_only_its_missing_ranges() {
    // `pmem0` is 4 MiB in four parts of 1 MiB: nothing, a file piece placed while the
    // machine is built, the range its resolver supplies, nothing. `pmem1` has no range for
    // its resolver and is placed whole. The file behind `pmem0` has a line in every part,
    // so a part that has to read as zeroes shows if the file reaches it.
    const MIB: u64 = 1 << 20;
    const LEN: u64 = 4 * MIB;
    const FILLED_AT: u64 = 3 * MIB + 4196;
    const ZEROED_AT: u64 = 3 * MIB + 2 * 4096;
    const REFUSED: Result<(), PlatformError> = Err(PlatformError::InvalidArgument);

    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((kernel_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-ranges");
    let root_path = tmp.path().join("rootfs.ext4");
    let parts_path = tmp.path().join("parts.img");
    create_marked_disk(
        &parts_path,
        LEN / 512,
        &[
            (0, "host-hole-0\n"),
            (2048, "host-resident-0\n"),
            (2056, "host-resident-1\n"),
            (4096, "host-missing-0\n"),
            (6144, "host-hole-3\n"),
        ],
    );
    let whole_path = tmp.path().join("whole.img");
    create_marked_disk(&whole_path, PMEM_ALIGN / 512, &[(0, "host-whole-0\n")]);
    let lens = [LEN, PMEM_ALIGN];
    let parts = fs::read(&parts_path).expect("read the parts file");
    let page = dirty_page_bytes();
    if page != 4096 {
        eprintln!(
            "skipping arm64 Vivid lazy ranges test: written for 4 KiB host pages, not {page}"
        );
        return;
    }
    let pages_of = |kept: &Captured| -> Captured {
        kept.iter()
            .flat_map(|(at, bytes)| {
                (*at..)
                    .step_by(page as usize)
                    .zip(bytes.chunks(page as usize).map(<[u8]>::to_vec))
            })
            .collect()
    };

    // Ranges that are not whole pages inside the device and apart from each other are
    // refused by a start, and by a restore before the saved state or RAM is looked at.
    let lazy_cfg = |missing: Vec<(u64, u64)>, prepare: Option<MappedPrepare>| {
        mapped_cfg(
            open_disk(&root_path, true),
            vec![Mapped::Lazy(LazyMapped {
                len: LEN,
                missing: Some(missing),
                prepare,
                resolve: Box::new(|_, _, _| Ok(())),
            })],
        )
    };
    for (missing, error) in [
        (vec![(0, 0)], Error::RamPieceEmpty),
        (
            vec![(1, page)],
            Error::RamPieceNotAligned {
                field: "image_offset",
                value: 1,
                align: page,
            },
        ),
        (
            vec![(0, page + 1)],
            Error::RamPieceNotAligned {
                field: "len",
                value: page + 1,
                align: page,
            },
        ),
        (
            vec![(LEN, page)],
            Error::RamPieceOutOfBounds {
                image_offset: LEN,
                len: page,
                ram_bytes: LEN,
            },
        ),
        (vec![(0, 2 * page), (page, page)], Error::RamPieceOverlap),
    ] {
        let mut kernel = File::open(&kernel_path).expect("open Image");
        let started = Arm64Machine::start(lazy_cfg(missing.clone(), None), &mut kernel);
        assert_eq!(started.err(), Some(error), "{missing:?}");
        let mut ram = CountingReader::new(&[0u8; 16]);
        let restored = Arm64Machine::restore(
            lazy_cfg(missing.clone(), None),
            b"not a saved machine",
            &mut ram,
        );
        assert_eq!(restored.err(), Some(error), "{missing:?}");
        assert_eq!(ram.bytes_read, 0);
    }
    // A `prepare` that fails is the start's error.
    let mut kernel = File::open(&kernel_path).expect("open Image");
    let failing: MappedPrepare = Box::new(|_| Err(PlatformError::Backend(5)));
    let started = Arm64Machine::start(lazy_cfg(Vec::new(), Some(failing)), &mut kernel);
    assert_eq!(
        started.err(),
        Some(Error::Platform(PlatformError::Backend(5)))
    );

    // `pmem0` as a start or a restore gives it. While the machine is built: the file piece
    // and two lines copied in, the same at a restore as at the start, then the pages `kept`
    // has outside the resolver's range over them. The resolver has the rest, in 64 KiB
    // units, with `kept` over the file.
    let parts_device = |kept: &Captured, supplied: &Arc<Mutex<Vec<(u64, bool)>>>| {
        let file = open_disk(&parts_path, false);
        let outside: Captured = pages_of(kept)
            .into_iter()
            .filter(|(at, _)| !(2 * MIB..3 * MIB).contains(at))
            .collect();
        let prepare = move |memory: &MappedMemory| {
            // Nothing is placed in the resolver's range ahead of its watch.
            assert_eq!(
                memory.map_piece(2 * MIB, file.as_fd(), 2 * MIB, RESTORE_UNIT),
                REFUSED
            );
            assert_eq!(memory.fill(2 * MIB - 2, &[1, 2, 3, 4]), REFUSED);
            // The file piece in two halves, the upper first.
            for at in [MIB + MIB / 2, MIB] {
                memory.map_piece(at, file.as_fd(), at, MIB / 2)?;
            }
            memory.fill(FILLED_AT, b"host-filled-0\n")?;
            memory.fill(ZEROED_AT, b"host-zeroed-0\n")?;
            for (at, bytes) in &outside {
                memory.fill(*at, bytes)?;
            }
            Ok(())
        };
        Mapped::Lazy(LazyMapped {
            len: LEN,
            missing: Some(vec![(2 * MIB + MIB / 2, MIB / 2), (2 * MIB, MIB / 2)]),
            prepare: Some(Box::new(prepare)),
            resolve: restoring_resolver(open_disk(&parts_path, false), kept, supplied),
        })
    };
    let whole_calls = Arc::new(AtomicUsize::new(0));
    let whole_device = || {
        let (file, calls) = (open_disk(&whole_path, false), Arc::clone(&whole_calls));
        Mapped::Lazy(LazyMapped {
            len: PMEM_ALIGN,
            missing: Some(Vec::new()),
            prepare: Some(Box::new(move |memory| {
                memory.map_piece(0, file.as_fd(), 0, PMEM_ALIGN)
            })),
            resolve: Box::new(move |_, _, _| {
                calls.fetch_add(1, Ordering::AcqRel);
                Err(PlatformError::Backend(5))
            }),
        })
    };

    let supplied = Arc::new(Mutex::new(Vec::new()));
    let cfg = mapped_cfg(
        rootfs_file,
        vec![parts_device(&Captured::new(), &supplied), whole_device()],
    );
    let mut kernel = File::open(&kernel_path).expect("open Image");
    let prepared = Arm64Machine::build(cfg, &mut kernel).expect("Arm64Machine::build");

    // Built, a handle supplies the resolver's range and nothing else.
    let memory = prepared
        .mapped_memory(0)
        .expect("the first device's memory");
    let parts_file = open_disk(&parts_path, false);
    let a_page = vec![0xaa_u8; page as usize];
    let last_unit = 3 * MIB - RESTORE_UNIT;
    assert_eq!(memory.map_piece(0, parts_file.as_fd(), 0, page), REFUSED);
    assert_eq!(
        memory.map_piece(MIB, parts_file.as_fd(), MIB, page),
        REFUSED
    );
    assert_eq!(memory.fill(3 * MIB, &a_page), REFUSED);
    assert_eq!(
        memory.map_piece(3 * MIB - page, parts_file.as_fd(), 3 * MIB - page, 2 * page),
        REFUSED
    );
    assert_eq!(
        memory.map_piece(last_unit, parts_file.as_fd(), last_unit, RESTORE_UNIT),
        Ok(())
    );
    // The two ranges given are one: a supply across where they meet is inside it.
    let meet = 2 * MIB + MIB / 2 - page;
    assert_eq!(
        memory.map_piece(meet, parts_file.as_fd(), meet, 2 * page),
        Ok(())
    );
    let whole_memory = prepared
        .mapped_memory(1)
        .expect("the second device's memory");
    let whole_file = open_disk(&whole_path, false);
    assert_eq!(
        whole_memory.map_piece(0, whole_file.as_fd(), 0, page),
        REFUSED
    );
    assert_eq!(whole_memory.fill(0, &a_page), REFUSED);

    let t0 = Instant::now();
    let mut machine = prepared.start().expect("PreparedMachine::start");
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + LINUX_BOOT_DEADLINE;
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

    // The guest reads every part, writes a line where nothing was and zeroes over the
    // first page of the file piece and over the second line copied in, and then reads the
    // whole device.
    write_all_console_input(
        &machine,
        b"z() { dd if=/dev/pmem0 bs=512 skip=$1 count=$2 2>/dev/null | /bin/busybox tr -d '\\000' | wc -c; }\n\
          l() { dd if=/dev/pmem0 bs=512 skip=$1 count=1 2>/dev/null | head -n 1; }\n\
          f() { dd if=/dev/pmem0 bs=1 skip=3149924 count=14 2>/dev/null; }\n\
          H0=$(z 0 2048); H3=$(z 6144 8); C=$(z 2048 8); R=$(l 2048); M=$(l 4096); F=$(f)\n\
          P=$(head -n 1 /dev/pmem1); Y=$(l 6160)\n\
          echo guest-hole-0 | dd of=/dev/pmem0 bs=512 seek=16 conv=notrunc 2>/dev/null\n\
          dd if=/dev/zero of=/dev/pmem0 bs=4096 seek=256 count=1 conv=notrunc 2>/dev/null\n\
          dd if=/dev/zero of=/dev/pmem0 bs=4096 seek=770 count=1 conv=notrunc 2>/dev/null\n\
          sync; dd if=/dev/pmem0 of=/dev/null bs=1M 2>/dev/null; D=$?\n\
          echo \"HO\"\"LE:H0=$H0:H3=$H3:C=$C:R=$R:M=$M:F=$F:P=$P:Y=$Y:D=$D:G=$(l 16):Z=$(z 2048 8):X=$(z 6160 8):END\"\n",
        deadline,
    );
    let line = wait_console_line_containing(&mut machine, "HOLE:", ":END", deadline, "marker");
    wait_prompt_after(&mut machine, line.as_bytes(), deadline, "HOLE");
    for (key, value) in [
        ("H0=", "0"),
        ("H3=", "0"),
        // The count is of bytes that are not zero: the file piece's first page has its line.
        ("C=", "16"),
        ("R=", "host-resident-0"),
        ("M=", "host-missing-0"),
        ("F=", "host-filled-0"),
        ("P=", "host-whole-0"),
        ("Y=", "host-zeroed-0"),
        ("D=", "0"),
        ("G=", "guest-hole-0"),
        ("Z=", "0"),
        ("X=", "0"),
    ] {
        assert_eq!(extract_field(&line, key).trim(), value, "{key} in {line:?}");
    }
    let running = machine.mapped_memory(0).expect("the first device's memory");
    assert_eq!(running.map_piece(0, parts_file.as_fd(), 0, page), REFUSED);

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    let kept = capture_mapped(&machine, 0, LEN);

    // The device's memory is its parts with what was written: zeroes where nothing was
    // placed, whatever the file holds there.
    let mut base = vec![0u8; LEN as usize];
    base[MIB as usize..3 * MIB as usize].copy_from_slice(&parts[MIB as usize..3 * MIB as usize]);
    let mut expect = base.clone();
    expect[FILLED_AT as usize..][..14].copy_from_slice(b"host-filled-0\n");
    expect[8192..][..13].copy_from_slice(b"guest-hole-0\n");
    expect[MIB as usize..][..page as usize].fill(0);
    assert!(
        read_mapped(&machine, &lens, 0) == expect,
        "pmem0 does not read as its parts with the guest's writes over them"
    );
    // What was handed over, laid over the parts, is that memory.
    overlay(&mut base, &kept);
    assert!(
        base == expect,
        "the parts with the saved pages over them are not the device's memory"
    );
    // Outside the file piece and the resolver's range the guest read every page, and
    // three are handed over: the one it wrote and the two `prepare` copied bytes into. A
    // page of zeroes where nothing was placed is not.
    let kept_pages = pages_of(&kept);
    let outside: Vec<u64> = kept_pages
        .iter()
        .map(|&(at, _)| at)
        .filter(|at| !(MIB..3 * MIB).contains(at))
        .collect();
    assert_eq!(outside, [8192, 3 * MIB + 4096, ZEROED_AT]);
    // The pages of zeroes the guest wrote over the file piece and over the line copied in
    // are handed over: what a restore places there again is not zeroes.
    for zeroed in [MIB, ZEROED_AT] {
        assert!(
            kept_pages
                .iter()
                .any(|(at, bytes)| *at == zeroed && bytes.iter().all(|&byte| byte == 0)),
            "the zeroed page at {zeroed:#x} was not handed over"
        );
    }
    assert!(
        capture_mapped(&machine, 1, PMEM_ALIGN).is_empty(),
        "a device that was only read handed pages over"
    );
    // The resolver was asked for its range only, and not for the unit supplied ahead.
    let in_its_range = |supplied: &Arc<Mutex<Vec<(u64, bool)>>>| {
        let units: Vec<u64> = supplied
            .lock()
            .expect("supplied")
            .iter()
            .map(|&(unit, _)| unit)
            .collect();
        assert!(
            !units.is_empty() && units.iter().all(|unit| (2 * MIB..3 * MIB).contains(unit)),
            "the resolver supplied {units:x?}"
        );
        units
    };
    assert!(!in_its_range(&supplied).contains(&last_unit));
    assert_eq!(whole_calls.load(Ordering::Acquire), 0);
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(
        memory.map_piece(last_unit, parts_file.as_fd(), last_unit, RESTORE_UNIT),
        REFUSED
    );
    assert!(fs::read(&parts_path).expect("read the parts file") == parts);

    // A restore gives the same parts and the saved pages, and the guest reads what it
    // read before.
    let supplied = Arc::new(Mutex::new(Vec::new()));
    let cfg = mapped_cfg(
        open_disk(&root_path, true),
        vec![parts_device(&kept, &supplied), whole_device()],
    );
    let mut machine = Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved mapped memory")
        .start()
        .expect("start the restored machine");
    let deadline = Instant::now() + LINUX_BOOT_DEADLINE;
    write_all_console_input(
        &machine,
        b"echo 3 > /proc/sys/vm/drop_caches\n\
          echo \"AG\"\"AIN:G=$(l 16):Z=$(z 2048 8):X=$(z 6160 8):S=$(l 2056):M=$(l 4096):F=$(f):P=$(head -n 1 /dev/pmem1):END\"\n",
        deadline,
    );
    let line = wait_console_line_containing(&mut machine, "AGAIN:", ":END", deadline, "marker");
    wait_prompt_after(&mut machine, line.as_bytes(), deadline, "AGAIN");
    for (key, value) in [
        ("G=", "guest-hole-0"),
        ("Z=", "0"),
        ("X=", "0"),
        ("S=", "host-resident-1"),
        ("M=", "host-missing-0"),
        ("F=", "host-filled-0"),
        ("P=", "host-whole-0"),
    ] {
        assert_eq!(extract_field(&line, key).trim(), value, "{key} in {line:?}");
    }
    machine.pause().expect("pause");
    assert!(
        read_mapped(&machine, &lens, 0) == expect,
        "the restored pmem0 does not read as it did at the save"
    );
    in_its_range(&supplied);
    assert_eq!(whole_calls.load(Ordering::Acquire), 0);
    assert_eq!(machine.stop(), MachineExit::Stopped);
}
