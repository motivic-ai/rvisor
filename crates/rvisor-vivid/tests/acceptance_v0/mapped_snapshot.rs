use std::fs::{self, File};
use std::io::{self, Cursor};
use std::os::unix::fs::FileExt as _;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rvisor_vivid::Error;
use rvisor_vivid::pmem::PMEM_ALIGN;
use rvisor_vivid::x86_64::{LazyMapped, MachineExit, Mapped, X86_64Machine};

use crate::mapped_lazy::*;
use crate::snapshot_linux::{
    extract_field, wait_console_line_containing, wait_prompt_after, write_console_with_tail,
};
use crate::x86_helpers::*;

#[test]
fn mapped_file_length_is_checked_and_memory_only_read_is_not_saved() {
    const BAD_LENGTH: Error =
        Error::Device("a mapped file's length is not a non-zero multiple of 2 MiB");

    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-file-checks");
    let root_path = tmp.path().join("rootfs.ext4");
    let mapped_path = tmp.path().join("mapped.img");
    File::create_new(&mapped_path).expect("create the mapped file");
    let make_cfg = |root: File, mapped_len: u64| {
        let mapped = open_disk(&mapped_path, true);
        mapped.set_len(mapped_len).expect("size the mapped file");
        if mapped_len != 0 {
            mapped
                .write_all_at(b"host-mapped-0\n", 0)
                .expect("mark the mapped file");
        }
        mapped_machine_cfg(root, vec![mapped.into()])
    };

    // Refused for what the configuration asks: by a start, and by a restore before the
    // saved state or RAM is looked at.
    for len in [0, 4096, PMEM_ALIGN - 4096, PMEM_ALIGN + 4096] {
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let started = X86_64Machine::start(make_cfg(open_disk(&root_path, true), len), &mut kernel);
        assert_eq!(started.err(), Some(BAD_LENGTH), "length {len}");

        let mut ram = CountingReader::new(&[0u8; 16]);
        let restored = X86_64Machine::restore(
            make_cfg(open_disk(&root_path, true), len),
            b"not a saved machine",
            &mut ram,
        );
        assert_eq!(restored.err(), Some(BAD_LENGTH), "length {len}");
        assert_eq!(ram.bytes_read, 0);
        let restored = X86_64Machine::restore_mapped(
            make_cfg(open_disk(&root_path, true), len),
            b"not a saved machine",
            &[],
        );
        assert_eq!(restored.err(), Some(BAD_LENGTH), "length {len}");
    }

    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let t0 = Instant::now();
    let mut machine = X86_64Machine::start(make_cfg(rootfs_file, PMEM_ALIGN), &mut kernel)
        .expect("X86_64Machine::start (mapped file checks)");
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + BOOT_DEADLINE;
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");
    write_console_with_tail(
        &mut machine,
        b"echo \"RE\"\"AD:L=$(head -n 1 /dev/pmem0):END\"\n",
        deadline,
        "read the device",
    );
    let read = wait_console_line_containing(&mut machine, "READ:", ":END", deadline, "read marker");
    assert_eq!(extract_field(&read, "L="), "host-mapped-0");

    // A device may be handed a buffer in the mapped file's memory, so the monitor reads it
    // like RAM, at the address the layout gives the first mapped file.
    let memory = read_mapped(&machine, &[PMEM_ALIGN], 0);
    assert_eq!(&memory[..14], b"host-mapped-0\n");

    let refused = machine.save_mapped(0, &mut |_, _| panic!("handed a page while running"));
    assert_eq!(refused, Err(Error::NotPaused));
    machine.pause().expect("pause");
    let refused = machine.save_mapped(1, &mut |_, _| panic!("handed a page of no device"));
    assert_eq!(
        refused,
        Err(Error::Device("no mapped device at this index"))
    );
    // The guest's driver, the guest's read and the monitor's read all left the pages the
    // file's own, so there is nothing to keep, and the machine saves like any other.
    assert_eq!(capture_mapped(&machine, 0, PMEM_ALIGN), Captured::new());
    machine.save_state().expect("save_state");
    machine.resume();
    machine.stop();
}

#[test]
fn snapshot_and_restore_keep_mapped_memory() {
    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // `pmem0` is a copy of the fixture's ext4 image, `pmem1` a small file with one line.
    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-snapshot");
    let root_path = tmp.path().join("rootfs.ext4");
    let image_path = tmp.path().join("image.ext4");
    fs::copy(&rootfs_path, &image_path).expect("copy the image");
    let len = fs::metadata(&image_path)
        .expect("image")
        .len()
        .next_multiple_of(PMEM_ALIGN);
    open_disk(&image_path, true)
        .set_len(len)
        .expect("pad the image");
    let small_path = tmp.path().join("small.img");
    create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem1-0\n")]);
    let lens = [len, PMEM_ALIGN];
    let image = fs::read(&image_path).expect("read the image");
    let small = fs::read(&small_path).expect("read the small file");
    let image_file = || Mapped::from(open_disk(&image_path, false));
    let small_file = || Mapped::from(open_disk(&small_path, false));

    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let t0 = Instant::now();
    let mut machine = X86_64Machine::start(
        mapped_machine_cfg(rootfs_file, vec![image_file(), small_file()]),
        &mut kernel,
    )
    .expect("X86_64Machine::start (mapped snapshot)");
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + BOOT_DEADLINE;
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

    // The guest has the filesystem mounted with `dax`, a file it wrote there open on fd 4,
    // and its own first line on `pmem1`.
    write_console_with_tail(
        &mut machine,
        b"mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; M=$?\n\
          echo before-$((6*7)) > /tmp/pm/kept; sync\n\
          exec 4</tmp/pm/kept\n\
          echo guest-pmem1-0 > /dev/pmem1; sync\n\
          echo \"PR\"\"EP:M=$M:END\"\n",
        deadline,
        "setup before the save",
    );
    let prep =
        wait_console_line_containing(&mut machine, "PREP:", ":END", deadline, "setup marker");
    wait_prompt_after(&mut machine, prep.as_bytes(), deadline, "PREP");
    assert_eq!(extract_field(&prep, "M="), "0");

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    let kept = [
        capture_mapped(&machine, 0, lens[0]),
        capture_mapped(&machine, 1, lens[1]),
    ];
    // An error from the sink ends the save with that error.
    let mut calls = 0;
    let failed = machine.save_mapped(0, &mut |_, _| {
        calls += 1;
        Err(Error::Io(io::ErrorKind::StorageFull))
    });
    assert_eq!(failed, Err(Error::Io(io::ErrorKind::StorageFull)));
    assert_eq!(calls, 1);

    // What was handed over, laid over the files, is the devices' memory: nothing the guest
    // wrote is missing. It is the guest's writes and little else.
    let mut expect = [image.clone(), small.clone()];
    for index in 0..2 {
        overlay(&mut expect[index], &kept[index]);
        assert!(
            read_mapped(&machine, &lens, index) == expect[index],
            "pmem{index}: the file with the saved pages over it is not the device's memory"
        );
    }
    assert!(captured_holds(&kept[0], b"before-42\n"));
    let kept_bytes: u64 = kept[0].iter().map(|(_, b)| b.len() as u64).sum();
    assert!(
        kept_bytes < lens[0] / 2,
        "{kept_bytes} of {} bytes were kept",
        lens[0]
    );
    let page = rvisor_kernel_platform::dirty_page_bytes() as usize;
    assert_eq!(kept[1].len(), 1, "{:?}", kept[1].iter().map(|k| k.0));
    assert_eq!(kept[1][0].0, 0);
    assert_eq!(kept[1][0].1.len(), page);
    assert!(kept[1][0].1.starts_with(b"guest-pmem1-0\n"));
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert!(fs::read(&image_path).expect("read the image") == image);
    assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");

    // A machine with another list of mapped devices is not the one that was saved.
    let refused = |mapped: Vec<Mapped>, field: &'static str| {
        let cfg = mapped_machine_cfg(open_disk(&root_path, true), mapped);
        let mut reader = CountingReader::new(&ram);
        match X86_64Machine::restore(cfg, &state, &mut reader) {
            Err(err) => assert_eq!(err, Error::SnapshotConfigMismatch { field }),
            Ok(_) => panic!("restore with a differing {field} was accepted"),
        }
        assert_eq!(reader.bytes_read, 0);
    };
    refused(Vec::new(), "extra.mapped");
    refused(vec![image_file()], "extra.mapped");
    refused(
        vec![image_file(), small_file(), small_file()],
        "extra.mapped",
    );
    refused(vec![small_file(), image_file()], "extra.mapped.len");
    refused(vec![image_file(), image_file()], "extra.mapped.len");

    // Each mapped device's saved transport is checked against the device it is restored
    // into, before any RAM is read: with the root disk's record in its place, each mapped
    // device in turn is handed the state of a block device.
    let mut pos = snapshot_section_bounds(&state)[3].0 + 7 + 4;
    let mut records = Vec::new();
    for _ in 0..4 {
        let len = u32::from_le_bytes(state[pos..pos + 4].try_into().expect("u32")) as usize;
        records.push(pos + 4..pos + 4 + len);
        pos += 4 + len;
    }
    for mapped_record in &records[2..] {
        assert_eq!(records[1].len(), mapped_record.len());
        let mut replaced = state.clone();
        replaced.copy_within(records[1].clone(), mapped_record.start);
        let cfg = mapped_machine_cfg(
            open_disk(&root_path, true),
            vec![image_file(), small_file()],
        );
        let mut reader = CountingReader::new(&ram);
        match X86_64Machine::restore(cfg, &replaced, &mut reader) {
            Err(Error::SnapshotMalformed(_)) => {}
            Err(err) => panic!("replaced mapped transport: unexpected error {err:?}"),
            Ok(_) => panic!("a block device's state for a mapped device was accepted"),
        }
        assert_eq!(reader.bytes_read, 0);
    }

    // The restored machine's mapped memory starts empty. Each resolver supplies what its
    // file holds with the saved pages over it.
    let supplied = [
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    ];
    let cfg = mapped_machine_cfg(
        open_disk(&root_path, true),
        vec![
            Mapped::Lazy(LazyMapped {
                len: lens[0],
                missing: None,
                prepare: None,
                resolve: restoring_resolver(open_disk(&image_path, false), &kept[0], &supplied[0]),
            }),
            Mapped::Lazy(LazyMapped {
                len: lens[1],
                missing: None,
                prepare: None,
                resolve: restoring_resolver(open_disk(&small_path, false), &kept[1], &supplied[1]),
            }),
        ],
    );
    let mut machine = X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved mapped memory")
        .start()
        .expect("start the restored machine");

    // The open file still reads what was written before the save, a program the guest had
    // not run yet runs from the mount, the line on `pmem1` is the guest's, and a write and
    // a flush after the restore succeed.
    let deadline = Instant::now() + BOOT_DEADLINE;
    write_console_with_tail(
        &mut machine,
        b"K=$(cat <&4)\n\
          X=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\n\
          echo 3 > /proc/sys/vm/drop_caches\n\
          P=$(head -n 1 /dev/pmem1)\n\
          echo after-$((6*7)) > /tmp/pm/later; sync; W=$?\n\
          echo \"CH\"\"K:K=$K:X=$X:P=$P:W=$W:END\"\n",
        deadline,
        "checks after the restore",
    );
    let chk = wait_console_line_containing(&mut machine, "CHK:", ":END", deadline, "check marker");
    wait_prompt_after(&mut machine, chk.as_bytes(), deadline, "CHK");
    assert_eq!(extract_field(&chk, "K="), "before-42");
    assert_eq!(extract_field(&chk, "X="), "ran-42");
    assert_eq!(extract_field(&chk, "P="), "guest-pmem1-0");
    assert_eq!(extract_field(&chk, "W="), "0");
    assert_eq!(
        *supplied[1].lock().expect("supplied"),
        [(0, true)],
        "the read of pmem1 after the restore did not come from its resolver"
    );

    // A second save keeps the pages this machine holds alone: those its resolver copied in,
    // those the guest wrote since, and the page of each first touch the machine waited for
    // (the host takes such a page for writing, so even one mapped from the file and only
    // read is the machine's own afterwards). The rest of a unit mapped from the file is
    // not kept, and neither is a unit nobody has touched.
    machine.pause().expect("pause");
    let before_save = supplied[0].lock().expect("supplied").clone();
    let kept_again = capture_mapped(&machine, 0, lens[0]);
    assert!(captured_holds(&kept_again, b"after-42\n"));
    let mapped_units = before_save.iter().filter(|&&(_, copied)| !copied).count() as u64;
    let mut kept_of_mapped = 0;
    for (start, bytes) in &kept_again {
        for at in (*start..start + bytes.len() as u64).step_by(page) {
            let unit = at - at % RESTORE_UNIT;
            match before_save.iter().find(|&&(u, _)| u == unit) {
                Some(&(_, copied)) => kept_of_mapped += u64::from(!copied),
                None => panic!("kept {at:#x}, in a unit that was never supplied"),
            }
        }
    }
    assert!(mapped_units != 0, "no unit was mapped from the file");
    assert!(
        kept_of_mapped * page as u64 * 2 < mapped_units * RESTORE_UNIT,
        "{kept_of_mapped} pages were kept of {mapped_units} units mapped from the file"
    );
    overlay(&mut expect[0], &kept_again);
    assert!(
        read_mapped(&machine, &lens, 0) == expect[0],
        "pmem0: the second save's pages over the first's are not the device's memory"
    );
    let units: Vec<u64> = supplied[0]
        .lock()
        .expect("supplied")
        .iter()
        .map(|&(unit, _)| unit)
        .collect();
    let distinct: std::collections::BTreeSet<u64> = units.iter().copied().collect();
    assert_eq!(units.len(), distinct.len(), "a unit was supplied twice");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert!(fs::read(&image_path).expect("read the image") == image);
    assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");
}
