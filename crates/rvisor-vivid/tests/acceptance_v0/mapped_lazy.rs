use core::sync::atomic::{AtomicUsize, Ordering};
use std::fs::{self, File};
use std::io::Cursor;
use std::os::fd::AsFd as _;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::GuestRam;
use rvisor_vivid::Error;
use rvisor_vivid::console;
use rvisor_vivid::pmem::PMEM_ALIGN;
use rvisor_vivid::x86_64::layout::device_memory_start;
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, FatalExit, LazyMapped, MachineConfig, MachineExit, Mapped,
    MappedMemory, MappedPrepare, MappedResolver, X86_64Machine,
};

use crate::snapshot_linux::{
    extract_field, wait_console_line_containing, wait_prompt_after, write_console_with_tail,
};
use crate::x86_helpers::*;

/// Whether this host lets a process watch its own memory for first touches.
pub(crate) fn missing_watch_available() -> bool {
    let ram = GuestRam::reserve(PMEM_ALIGN).expect("reserve");
    match ram.watch_missing(&[(0, PMEM_ALIGN)], |_, _| Ok(())) {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid lazy mapped memory test: no kernel-mode userfaultfd");
            false
        }
        Err(err) => panic!("watch_missing: {err:?}"),
    }
}

#[test]
fn linux_guest_uses_lazily_supplied_mapped_memory() {
    // The same guest work as on a mapped file, on memory that starts empty. The resolver
    // supplies 64 KiB around each first touch from the image, alternately by a copy and by
    // mapping the file, and notes what it was asked for. The image is followed by 2 MiB
    // the filesystem does not reach, with a line in its first page, which the monitor
    // reads, and one in its last page, the device's last, which the guest reads: every
    // part of the device is the resolver's to supply, whoever touches it.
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
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped");
    let image_path = tmp.path().join("image.ext4");
    fs::copy(&rootfs_path, &image_path).expect("copy the image");
    let len = fs::metadata(&image_path)
        .expect("image")
        .len()
        .next_multiple_of(PMEM_ALIGN)
        + PMEM_ALIGN;
    let (monitor_at, tail_at) = (len - PMEM_ALIGN, len - 4096);
    let padded = open_disk(&image_path, true);
    padded.set_len(len).expect("pad the image");
    padded
        .write_all_at(b"lz-monitor-0\n", monitor_at)
        .expect("write the monitor's line");
    padded
        .write_all_at(b"lz-tail-0\n", tail_at)
        .expect("write the last page's line");
    let before = fs::read(&image_path).expect("read the image");

    let asked = Arc::new(Mutex::new(Vec::new()));
    let image = open_disk(&image_path, false);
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
    let page = rvisor_kernel_platform::dirty_page_bytes();
    let monitor_reads = |machine: &X86_64Machine| {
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
        &vmlinux_path,
        rootfs_file,
        extra,
        "",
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
        fs::read(&image_path).expect("read the image") == before,
        "the guest's writes reached the image"
    );
}

#[test]
fn lazy_mapped_resolver_failure_ends_the_machine() {
    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // The guest's pmem driver reads the device when it finds it, so the boot touches a page
    // the resolver refuses, and the vCPU that waits on it ends the machine.
    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped-fails");
    let calls = Arc::new(AtomicUsize::new(0));
    let resolve = {
        let calls = Arc::clone(&calls);
        move |_: &MappedMemory, _: u64, _: u64| {
            calls.fetch_add(1, Ordering::AcqRel);
            Err(PlatformError::Backend(5))
        }
    };
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let mut machine = X86_64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(file_disk(rootfs_file, false)),
            output_capacity: 0,
            agent_channel: None,
            extra: ExtraDevices {
                mapped: vec![Mapped::Lazy(LazyMapped {
                    len: PMEM_ALIGN,
                    missing: None,
                    prepare: None,
                    resolve: Box::new(resolve),
                })],
                ..Default::default()
            },
        },
        &mut kernel,
    )
    .expect("X86_64Machine::start (failing resolver)");

    let exit = machine.wait_exit(Instant::now() + BOOT_DEADLINE);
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

#[test]
fn mapped_memory_is_supplied_ahead_of_the_guest() {
    // Three mapped devices. The first, an ext4 image, is supplied whole before the machine
    // starts, from another thread: its resolver is never called. The second is left to its
    // resolver until the guest has read its first line, then supplied whole from another
    // thread while the guest runs: its resolver is not called again. The third is a file
    // and has nothing to supply.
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
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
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
    let cfg = mapped_machine_cfg(
        rootfs_file,
        vec![
            lazy(&image_path, len, &image_calls),
            lazy(&second_path, second_len, &second_calls),
            open_disk(&small_path, false).into(),
        ],
    );
    let lens = [len, second_len, PMEM_ALIGN];

    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let prepared = X86_64Machine::build(cfg, &mut kernel).expect("X86_64Machine::build");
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
        thread::spawn(move || memory.map_piece(0, file.as_fd(), 0, len))
            .join()
            .expect("supplying thread")
    };
    assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));

    let t0 = Instant::now();
    let mut machine = prepared.start().expect("PreparedMachine::start");
    assert!(machine.mapped_memory(2).is_none());
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + BOOT_DEADLINE;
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
    let page = rvisor_kernel_platform::dirty_page_bytes();
    // The guest read all of the second device. What was supplied ahead of it is still the
    // file's: the machine's own pages are the one the guest wrote and one for each call
    // of the resolver, at most.
    let kept: u64 = capture_mapped(&machine, 1, second_len)
        .iter()
        .map(|(_, bytes)| bytes.len() as u64)
        .sum();
    assert!(
        kept >= page && kept <= (calls_before as u64 + 1) * page,
        "{kept} bytes of the second device are the machine's own after {calls_before} calls"
    );
    assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));
    assert_eq!(
        supply_whole(&second_memory, &second_path, second_len),
        Ok(())
    );
    assert_eq!(second_memory.fill(0, &vec![0xaa; page as usize]), Ok(()));
    assert!(read_mapped(&machine, &lens, 0) == image_now);
    assert!(read_mapped(&machine, &lens, 1) == second_now);
    machine.resume();

    let reset_deadline = Instant::now() + RESET_DEADLINE;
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

/// What `save_mapped` handed over for one device, in the order given.
pub(crate) type Captured = Vec<(u64, Vec<u8>)>;

/// Runs `save_mapped` on a paused machine and checks the shape of what it hands over:
/// whole host pages inside the device, in ascending order.
pub(crate) fn capture_mapped(machine: &X86_64Machine, index: usize, len: u64) -> Captured {
    let page = rvisor_kernel_platform::dirty_page_bytes();
    let mut captured = Captured::new();
    let mut end = 0;
    machine
        .save_mapped(index, &mut |offset, bytes| {
            let bytes_len = bytes.len() as u64;
            assert!(
                offset >= end
                    && offset.is_multiple_of(page)
                    && bytes_len != 0
                    && bytes_len.is_multiple_of(page)
                    && offset + bytes_len <= len,
                "save_mapped gave {offset:#x}+{bytes_len:#x} after {end:#x} of {len:#x}"
            );
            end = offset + bytes_len;
            captured.push((offset, bytes.to_vec()));
            Ok(())
        })
        .expect("save_mapped");
    captured
}

pub(crate) fn overlay(image: &mut [u8], captured: &Captured) {
    for (offset, bytes) in captured {
        image[*offset as usize..][..bytes.len()].copy_from_slice(bytes);
    }
}

pub(crate) fn captured_holds(captured: &Captured, needle: &[u8]) -> bool {
    captured
        .iter()
        .any(|(_, bytes)| bytes.windows(needle.len()).any(|w| w == needle))
}

/// The memory of the `index`th mapped device of a machine whose devices are `lens` long.
pub(crate) fn read_mapped(machine: &X86_64Machine, lens: &[u64], index: usize) -> Vec<u8> {
    let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
    let before: u64 = lens[..index].iter().sum();
    let mut memory = vec![0u8; lens[index] as usize];
    machine
        .read_guest_memory(
            start.checked_add(before).expect("mapped device address"),
            &mut memory,
        )
        .expect("read a mapped device's memory");
    memory
}

pub(crate) const RESTORE_UNIT: u64 = 64 * 1024;

/// A resolver for memory that reads as `file` with `captured` over it. A 64 KiB unit that
/// holds a captured page is copied in, any other is mapped from the file; each unit
/// supplied is noted in `supplied` with whether it was copied.
pub(crate) fn restoring_resolver(
    file: File,
    captured: &Captured,
    supplied: &Arc<Mutex<Vec<(u64, bool)>>>,
) -> MappedResolver {
    let captured = captured.clone();
    let supplied = Arc::clone(supplied);
    Box::new(move |memory, offset, _| {
        let unit = offset - offset % RESTORE_UNIT;
        let mut bytes = vec![0u8; RESTORE_UNIT as usize];
        file.read_exact_at(&mut bytes, unit)
            .map_err(|_| PlatformError::InvalidArgument)?;
        let mut copied = false;
        for (start, page) in &captured {
            let end = start + page.len() as u64;
            let (from, to) = ((*start).max(unit), end.min(unit + RESTORE_UNIT));
            if from < to {
                bytes[(from - unit) as usize..(to - unit) as usize]
                    .copy_from_slice(&page[(from - start) as usize..(to - start) as usize]);
                copied = true;
            }
        }
        supplied.lock().expect("supplied").push((unit, copied));
        if copied {
            memory.fill(unit, &bytes)
        } else {
            memory.map_piece(unit, file.as_fd(), unit, RESTORE_UNIT)
        }
    })
}

pub(crate) fn mapped_machine_cfg(root: File, mapped: Vec<Mapped>) -> MachineConfig {
    MachineConfig {
        ram_bytes: GUEST_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::from("init=/sbin/vivid-init"),
        console: ConsoleConfig {
            output_capacity: 64 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(file_disk(root, false)),
        output_capacity: 0,
        agent_channel: None,
        extra: ExtraDevices {
            mapped,
            ..Default::default()
        },
    }
}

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
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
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
    let page = rvisor_kernel_platform::dirty_page_bytes();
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
        mapped_machine_cfg(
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
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let started = X86_64Machine::start(lazy_cfg(missing.clone(), None), &mut kernel);
        assert_eq!(started.err(), Some(error), "{missing:?}");
        let mut ram = CountingReader::new(&[0u8; 16]);
        let restored = X86_64Machine::restore(
            lazy_cfg(missing.clone(), None),
            b"not a saved machine",
            &mut ram,
        );
        assert_eq!(restored.err(), Some(error), "{missing:?}");
        assert_eq!(ram.bytes_read, 0);
    }
    // A `prepare` that fails is the start's error.
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let failing: MappedPrepare = Box::new(|_| Err(PlatformError::Backend(5)));
    let started = X86_64Machine::start(lazy_cfg(Vec::new(), Some(failing)), &mut kernel);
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
    let cfg = mapped_machine_cfg(
        rootfs_file,
        vec![parts_device(&Captured::new(), &supplied), whole_device()],
    );
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let prepared = X86_64Machine::build(cfg, &mut kernel).expect("X86_64Machine::build");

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
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + BOOT_DEADLINE;
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

    // The guest reads every part, writes a line where nothing was and zeroes over the
    // first page of the file piece and over the second line copied in, and then reads the
    // whole device.
    write_console_with_tail(
        &mut machine,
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
        "the guest's reads and writes",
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
    let cfg = mapped_machine_cfg(
        open_disk(&root_path, true),
        vec![parts_device(&kept, &supplied), whole_device()],
    );
    let mut machine = X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved mapped memory")
        .start()
        .expect("start the restored machine");
    let deadline = Instant::now() + BOOT_DEADLINE;
    write_console_with_tail(
        &mut machine,
        b"echo 3 > /proc/sys/vm/drop_caches\n\
          echo \"AG\"\"AIN:G=$(l 16):Z=$(z 2048 8):X=$(z 6160 8):S=$(l 2056):M=$(l 4096):F=$(f):P=$(head -n 1 /dev/pmem1):END\"\n",
        deadline,
        "checks after the restore",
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
