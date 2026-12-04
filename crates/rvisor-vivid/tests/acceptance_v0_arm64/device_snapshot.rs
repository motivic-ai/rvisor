use crate::helpers::{
    Captured, CountingReader, GUEST_RAM_BYTES, LINUX_BOOT_DEADLINE, LINUX_CMD_DEADLINE,
    RESTORE_UNIT, capture_mapped, captured_holds, copy_rootfs, create_marked_disk, disk_line,
    extract_field, file_disk, kvm_available, linux_config, locate_fixture, mapped_cfg,
    missing_watch_available, only_disks, open_disk, overlay, read_mapped, restoring_resolver,
    snapshot_section_bounds, virtio_disk_name, wait_console_line_containing, wait_prompt_after,
    write_all_console_input,
};
use rvisor_kernel_platform::dirty_page_bytes;
use rvisor_vivid::Error;
use rvisor_vivid::arm64::layout::{IPA_LIMIT, device_memory_start};
use rvisor_vivid::arm64::{
    AgentChannelConfig, Arm64Machine, LazyMapped, MAX_VIRTIO_DEVICES, MachineExit, Mapped,
};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::pmem::PMEM_ALIGN;
use std::fs::{self, File};
use std::io::{self, Cursor};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A mapped file the guest cannot map or the machine cannot place is refused by a start and by a
/// restore, and a save keeps nothing of mapped memory that was only read.
#[test]
fn mapped_file_length_is_checked_and_memory_only_read_is_not_saved() {
    const BAD_LENGTH: Error =
        Error::Device("a mapped file's length is not a non-zero multiple of 2 MiB");
    const TOO_LONG: Error =
        Error::Device("a mapped file does not fit in the guest's address space");

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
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
        mapped_cfg(root, vec![mapped.into()])
    };

    // Refused for what the configuration asks: by a start, and by a restore before the saved
    // state or RAM is looked at. The last length would end above the guest's physical address
    // limit; that file is sparse and takes no space on the host.
    let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
    let too_long = IPA_LIMIT - start.raw() + PMEM_ALIGN;
    for (len, refusal) in [
        (0, BAD_LENGTH),
        (4096, BAD_LENGTH),
        (PMEM_ALIGN - 4096, BAD_LENGTH),
        (PMEM_ALIGN + 4096, BAD_LENGTH),
        (too_long, TOO_LONG),
    ] {
        let mut kernel = File::open(&image_path).expect("open Image");
        let started = Arm64Machine::start(make_cfg(open_disk(&root_path, true), len), &mut kernel);
        assert_eq!(started.err().as_ref(), Some(&refusal), "length {len}");

        let mut ram = CountingReader::new(&[0u8; 16]);
        let restored = Arm64Machine::restore(
            make_cfg(open_disk(&root_path, true), len),
            b"not a saved machine",
            &mut ram,
        );
        assert_eq!(restored.err().as_ref(), Some(&refusal), "length {len}");
        assert_eq!(ram.bytes_read, 0);
        let restored = Arm64Machine::restore_mapped(
            make_cfg(open_disk(&root_path, true), len),
            b"not a saved machine",
            &[],
        );
        assert_eq!(restored.err().as_ref(), Some(&refusal), "length {len}");
    }

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(make_cfg(rootfs_file, PMEM_ALIGN), &mut kernel)
        .expect("Arm64Machine::start (mapped file checks)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"echo \"RE\"\"AD:L=$(head -n 1 /dev/pmem0):END\"\n",
        deadline,
    );
    let read = wait_console_line_containing(&mut machine, "READ:", ":END", deadline, "read marker");
    assert_eq!(extract_field(&read, "L="), "host-mapped-0");

    // A device may be handed a buffer in the mapped file's memory, so the monitor reads it like
    // RAM, at the address the layout gives the first mapped file.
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
    // The guest's driver, the guest's read and the monitor's read all left the pages the file's
    // own, so there is nothing to keep, and the machine saves like any other.
    assert_eq!(capture_mapped(&machine, 0, PMEM_ALIGN), Captured::new());
    machine.save_state().expect("save_state");
    machine.resume();
    machine.stop();
}

/// A save hands over the mapped memory the guest wrote. A machine restored with resolvers that
/// supply the files with those pages over them keeps its mount and its open file, and its own
/// save keeps what it holds alone.
#[test]
fn snapshot_and_restore_keep_mapped_memory() {
    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((kernel_path, rootfs_path)) = locate_fixture() else {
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

    let mut kernel = File::open(&kernel_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        mapped_cfg(rootfs_file, vec![image_file(), small_file()]),
        &mut kernel,
    )
    .expect("Arm64Machine::start (mapped snapshot)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );

    // The guest has the filesystem mounted with `dax`, a file it wrote there open on fd 4, and
    // its own first line on `pmem1`.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; M=$?\n\
          echo before-$((6*7)) > /tmp/pm/kept; sync\n\
          exec 4</tmp/pm/kept\n\
          echo guest-pmem1-0 > /dev/pmem1; sync\n\
          echo \"PR\"\"EP:M=$M:END\"\n",
        deadline,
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
    let page = dirty_page_bytes() as usize;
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
        let cfg = mapped_cfg(open_disk(&root_path, true), mapped);
        let mut reader = CountingReader::new(&ram);
        match Arm64Machine::restore(cfg, &state, &mut reader) {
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

    // Each mapped device's saved transport is checked against the device it is restored into,
    // before any RAM is read: with the root disk's record in its place, each mapped device in
    // turn is handed the state of a block device.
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
        let cfg = mapped_cfg(
            open_disk(&root_path, true),
            vec![image_file(), small_file()],
        );
        let mut reader = CountingReader::new(&ram);
        match Arm64Machine::restore(cfg, &replaced, &mut reader) {
            Err(Error::SnapshotMalformed(_)) => {}
            Err(err) => panic!("replaced mapped transport: unexpected error {err:?}"),
            Ok(_) => panic!("a block device's state for a mapped device was accepted"),
        }
        assert_eq!(reader.bytes_read, 0);
    }

    // The restored machine's mapped memory starts empty. Each resolver supplies what its file
    // holds with the saved pages over it.
    let supplied = [
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    ];
    let cfg = mapped_cfg(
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
    let mut machine = Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved mapped memory")
        .start()
        .expect("start the restored machine");

    // The open file still reads what was written before the save, a program the guest had not
    // run yet runs from the mount, the line on `pmem1` is the guest's, and a write and a flush
    // after the restore succeed.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"K=$(cat <&4)\n\
          X=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\n\
          echo 3 > /proc/sys/vm/drop_caches\n\
          P=$(head -n 1 /dev/pmem1)\n\
          echo after-$((6*7)) > /tmp/pm/later; sync; W=$?\n\
          echo \"CH\"\"K:K=$K:X=$X:P=$P:W=$W:END\"\n",
        deadline,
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

    // A second save keeps the pages this machine holds alone. The rest of a unit mapped from
    // the file is not kept, and neither is a unit nobody has touched.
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

/// Scratch probe, not for a pull request: what a second task in a one-vCPU guest gets done while
/// a first waits for a cold page of lazily supplied mapped memory, by who touches the page.
/// A machine saved with extra disks is restored only into the same list of disks, and the
/// restored guest goes on reading and writing them.
#[test]
fn snapshot_and_restore_keep_extra_disks() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-snapshot");
    let root_path = tmp.path().join("rootfs.ext4");
    let ro_path = tmp.path().join("ro.img");
    let rw_path = tmp.path().join("rw.img");
    // Sector 2000 of the read-only disk is far from anything the guest reads before the save,
    // so reading it afterwards is a request to the restored device.
    create_marked_disk(&ro_path, 4096, &[(2000, "host-ro-2000\n")]);
    create_marked_disk(&rw_path, 2048, &[(0, "host-rw-0\n"), (1, "host-rw-1\n")]);
    let ro_disk = || file_disk(open_disk(&ro_path, false), true);
    let rw_disk = || file_disk(open_disk(&rw_path, true), false);

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        linux_config(rootfs_file, None, only_disks(vec![ro_disk(), rw_disk()])),
        &mut kernel,
    )
    .expect("Arm64Machine::start (extra disks snapshot)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );

    // The guest keeps `vdc` open on fd 4, one sector in, and has written sector 3.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"exec 4</dev/vdc\n\
          S0=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
          echo before-$((6*7)) | dd of=/dev/vdc bs=512 seek=3 2>/dev/null; W0=$?; sync\n\
          echo \"PR\"\"EP:S0=$S0:W0=$W0:END\"\n",
        deadline,
    );
    let prep =
        wait_console_line_containing(&mut machine, "PREP:", ":END", deadline, "setup marker");
    wait_prompt_after(&mut machine, prep.as_bytes(), deadline, "PREP");
    assert_eq!(extract_field(&prep, "S0="), "host-rw-0");
    assert_eq!(extract_field(&prep, "W0="), "0");

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(disk_line(&rw_path, 3), "before-42\n");

    // A machine with another list of extra disks is not the one that was saved.
    let refused = |disks: Vec<Block<Box<dyn BlockBackend>>>, field: &'static str| {
        let cfg = linux_config(open_disk(&root_path, true), None, only_disks(disks));
        match Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram)) {
            Err(err) => assert_eq!(err, Error::SnapshotConfigMismatch { field }),
            Ok(_) => panic!("restore with a differing {field} was accepted"),
        }
    };
    refused(Vec::new(), "extra.disks");
    refused(vec![ro_disk()], "extra.disks");
    refused(vec![rw_disk(), ro_disk()], "extra.disks.sectors");
    refused(
        vec![file_disk(open_disk(&ro_path, true), false), rw_disk()],
        "extra.disks.read_only",
    );
    let small_queue = Block::new(
        Box::new(FileBlockBackend::new(open_disk(&rw_path, true)).expect("FileBlockBackend"))
            as Box<dyn BlockBackend>,
        false,
        128,
    )
    .expect("Block::new");
    refused(vec![ro_disk(), small_queue], "extra.disks.queue_size");

    // Each extra disk's saved transport is checked against the disk it is restored into, before
    // any RAM is read: with the two records exchanged, the writable disk is handed the
    // read-only feature it never offered.
    let mut pos = snapshot_section_bounds(&state)[3].0 + 7 + 4;
    let mut records = Vec::new();
    for _ in 0..4 {
        let len = u32::from_le_bytes(state[pos..pos + 4].try_into().expect("u32")) as usize;
        records.push(pos + 4..pos + 4 + len);
        pos += 4 + len;
    }
    assert_eq!(records[2].len(), records[3].len());
    let mut exchanged = state.clone();
    exchanged[records[2].clone()].copy_from_slice(&state[records[3].clone()]);
    exchanged[records[3].clone()].copy_from_slice(&state[records[2].clone()]);
    let cfg = linux_config(
        open_disk(&root_path, true),
        None,
        only_disks(vec![ro_disk(), rw_disk()]),
    );
    let mut reader = CountingReader::new(&ram);
    match Arm64Machine::restore(cfg, &exchanged, &mut reader) {
        Err(Error::SnapshotMalformed(_)) => {}
        Err(err) => panic!("exchanged disk transports: unexpected error {err:?}"),
        Ok(_) => panic!("restore with exchanged disk transports was accepted"),
    }
    assert_eq!(reader.bytes_read, 0);

    let cfg = linux_config(
        open_disk(&root_path, true),
        None,
        only_disks(vec![ro_disk(), rw_disk()]),
    );
    let mut machine = Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved disks")
        .start()
        .expect("start the restored machine");

    // The open file is still one sector in, the read-only disk answers a read it has not served
    // before, and a write to the writable disk reaches its file.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"S1=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
          R=$(dd if=/dev/vdb bs=512 skip=2000 count=1 2>/dev/null | head -n 1)\n\
          echo after-$((6*7)) | dd of=/dev/vdc bs=512 seek=5 2>/dev/null; W1=$?; sync\n\
          echo \"CH\"\"K:S1=$S1:R=$R:W1=$W1:END\"\n",
        deadline,
    );
    let chk = wait_console_line_containing(&mut machine, "CHK:", ":END", deadline, "check marker");
    assert_eq!(extract_field(&chk, "S1="), "host-rw-1");
    assert_eq!(extract_field(&chk, "R="), "host-ro-2000");
    assert_eq!(extract_field(&chk, "W1="), "0");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(disk_line(&rw_path, 3), "before-42\n");
    assert_eq!(disk_line(&rw_path, 5), "after-42\n");
}

/// Every virtio slot the arm64 machine has is in use: the console, the root disk, the agent
/// channel, and disks up to the last slot. The guest finds the channel third and the disks
/// after it in the order given, and the machine is saved and restored with its last disk still
/// answering.
#[test]
fn linux_machine_with_every_virtio_slot_in_use_runs_and_is_restored() {
    const SCRIPT: &str = "echo \"FS-CH\"\"AN=$(cat /sys/bus/virtio/devices/virtio2/device)\"; \
        for b in /sys/block/vd*; do d=${b##*/}; [ $d = vda ] && continue; \
        echo \"FS-$d: size=$(cat $b/size) \
        host=$(dd if=/dev/$d bs=512 skip=7 count=1 2>/dev/null | head -n 1)\"; done; \
        echo FS\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "every-slot");
    let root_path = tmp.path().join("rootfs.ext4");
    let count = MAX_VIRTIO_DEVICES as usize - 3;
    let paths: Vec<PathBuf> = (0..count)
        .map(|i| tmp.path().join(format!("extra-{i}.img")))
        .collect();
    // Each disk has its own size and its own line at sector 7. Sector 2000 of the last one is
    // far from anything the guest reads before the save.
    for (i, path) in (0u64..).zip(&paths) {
        create_marked_disk(path, 2048 + 8 * i, &[(7, &format!("host-disk-{i}\n"))]);
    }
    let last_path = &paths[count - 1];
    open_disk(last_path, true)
        .write_all_at(b"host-late-2000\n", 2000 * 512)
        .expect("write the late marker");
    let last = virtio_disk_name(count);
    let config = |root: File| {
        let disks = paths
            .iter()
            .map(|path| file_disk(open_disk(path, true), false))
            .collect();
        linux_config(root, Some(AgentChannelConfig::default()), only_disks(disks))
    };

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(config(rootfs_file), &mut kernel)
        .expect("Arm64Machine::start (every slot)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, SCRIPT.as_bytes(), deadline);
    wait_prompt_after(&mut machine, b"FS-DONE", deadline, "the list of disks");
    let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    assert!(
        text.contains("FS-CHAN=0x0003"),
        "the third device is not the channel\n--- hvc0 ---\n{text}"
    );
    for (i, sectors) in (0..count).zip((2048u64..).step_by(8)) {
        let needle = format!(
            "FS-{}: size={sectors} host=host-disk-{i}",
            virtio_disk_name(i + 1)
        );
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    assert!(
        !text.contains(&format!("FS-{}:", virtio_disk_name(count + 1))),
        "the guest has a disk more than it was given\n--- hvc0 ---\n{text}"
    );

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let mut machine = Arm64Machine::restore(
        config(open_disk(&root_path, true)),
        &state,
        &mut Cursor::new(&ram),
    )
    .expect("restore with every slot in use")
    .start()
    .expect("start the restored machine");

    // The disk in the last slot answers a read it has not served before and takes a write.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    let check = format!(
        "L=$(dd if=/dev/{last} bs=512 skip=2000 count=1 2>/dev/null | head -n 1)\n\
         echo after-$((6*7)) | dd of=/dev/{last} bs=512 seek=3 2>/dev/null; W=$?; sync\n\
         echo \"FS\"\"CHK:L=$L:W=$W:END\"\n"
    );
    write_all_console_input(&machine, check.as_bytes(), deadline);
    let chk =
        wait_console_line_containing(&mut machine, "FSCHK:", ":END", deadline, "check marker");
    assert_eq!(extract_field(&chk, "L="), "host-late-2000");
    assert_eq!(extract_field(&chk, "W="), "0");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(disk_line(last_path, 3), "after-42\n");
}
