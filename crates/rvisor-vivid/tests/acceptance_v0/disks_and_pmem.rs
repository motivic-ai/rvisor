use std::fs::{self, File};
use std::io::Cursor;
use std::path::PathBuf;
use std::time::Instant;

use rvisor_vivid::Error;
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::pmem::PMEM_ALIGN;
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
};

use crate::snapshot_linux::{
    extract_field, wait_console_line_containing, wait_prompt_after, write_console_with_tail,
};
use crate::x86_helpers::*;

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/vivid/root_attributes.rs"
));

#[test]
fn linux_root_is_writable_on_plain_and_quota_images() {
    const EXT4_RO_COMPAT_QUOTA: u32 = 0x0100;
    const EXT4_RO_COMPAT_PROJECT: u32 = 0x2000;
    // The shell echoes what is typed; the quotes keep the end marker out of that echo.
    const SCRIPT: &str = "while read d m f o r; do [ \"$m\" = / ] && echo \"WP-MOUNT=$o\"; \
        done < /proc/mounts; echo wp-data-$((6*7)) | dd of=/wprobe conv=fsync 2>/dev/null; \
        echo \"WP-DD=$?\"; echo \"WP-READ=$(cat /wprobe)\"; echo WP\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let quota_path = rootfs_path.with_file_name("rootfs-quota.ext4");
    assert!(
        quota_path.is_file(),
        "missing {}: rebuild with `cargo xtask fixtures --vivid`",
        quota_path.display()
    );

    let check = |what: &str, text: &str| {
        for needle in ["WP-MOUNT=rw", "WP-DD=0", "WP-READ=wp-data-42"] {
            assert!(
                text.contains(needle),
                "{what}: the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "writable-plain");
    let text = run_guest_script(&vmlinux_path, rootfs_file, "", SCRIPT, b"WP-DONE");
    check("plain image", &text);

    let (_tmp, rootfs_file) = copy_rootfs(&quota_path, "writable-quota");
    let features = ext4_ro_compat_features(&rootfs_file);
    assert_eq!(
        features & (EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT),
        EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT,
        "the image does not have the quota and project features ({features:#x})"
    );
    let text = run_guest_script(&vmlinux_path, rootfs_file, "", SCRIPT, b"WP-DONE");
    check("image with the quota and project features", &text);
}

#[test]
fn linux_guest_honours_file_capabilities_and_acls_on_ext4() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };
    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "ext4-attributes");
    let script = format!(
        "echo 'u:x:{ACL_USER_ID}:{ACL_USER_ID}::/:/bin/sh' >> /etc/passwd; \
            echo 'while read k v; do [ \"$k\" = CapEff: ] && echo $v; done < /proc/self/status' \
            > /probe.sh; \
            echo \"XA-PLAIN=$(/bin/busybox su u -c '/bin/sh /probe.sh' 2>&1)\"; \
            echo \"XA-CAP=$(/bin/busybox su u -c '/cap/sh /probe.sh' 2>&1)\"; \
            echo \"XA-MODE=$(/bin/busybox su u -c 'cat /mode-file' 2>&1)\"; \
            echo \"XA-ACL=$(/bin/busybox su u -c 'cat /acl-file' 2>&1)\"; \
            echo \"XA-ROOT=$(cat /mode-file)\"; \
            echo \"XA-STAT=$(stat -c '%a %u %g' /acl-file)\"; \
            echo \"XA-ID=$(/bin/busybox su u -c 'id -u' 2>&1):$(/bin/busybox su u -c 'id -G' 2>&1):\"; \
            echo XA\"\"-DONE\n"
    );
    let text = run_guest_script(&vmlinux_path, rootfs_file, "", &script, b"XA-DONE");
    for needle in [
        // The user has no capability of its own, and gets the file's from `/cap/sh`.
        String::from("XA-PLAIN=0000000000000000"),
        format!("XA-CAP={CAP_NET_RAW:016x}"),
        // The mode keeps the user out, and the ACL lets it in.
        String::from("XA-MODE=cat: can't open '/mode-file': Permission denied"),
        // By its mode and owner `/acl-file` is root's alone, as `/mode-file` is, and the user
        // is in no group but its own.
        String::from("XA-STAT=640 0 0"),
        format!("XA-ID={ACL_USER_ID}:{ACL_USER_ID}:"),
        format!("XA-ACL={ROOT_FILE_LINE}"),
        format!("XA-ROOT={ROOT_FILE_LINE}"),
    ] {
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
}

#[test]
fn linux_guest_has_overlayfs_and_erofs() {
    // An overlay of a tmpfs upper over a directory of the root: a file is read through it,
    // a write to it lands in the upper, and the lower keeps its last line. EROFS has no
    // image here to mount, so the check is that the guest kernel registered it.
    const SCRIPT: &str = "mkdir /tmp/u /tmp/w /tmp/m; \
        mount -t overlay overlay -o lowerdir=/sbin,upperdir=/tmp/u,workdir=/tmp/w /tmp/m; \
        echo \"OV-MNT=$?\"; echo \"OV-LOWER=$(head -n 1 /tmp/m/vivid-init)\"; \
        echo ov-data-$((6*7)) >> /tmp/m/vivid-init; \
        echo \"OV-UPPER=$(tail -n 1 /tmp/u/vivid-init)\"; \
        echo \"OV-ROOT=$(tail -n 1 /sbin/vivid-init)\"; \
        while read a b; do [ \"$a\" = erofs ] && echo \"FS-BLOCK=$a\"; done < /proc/filesystems; \
        echo OV\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "overlay");
    let text = run_guest_script(&vmlinux_path, rootfs_file, "", SCRIPT, b"OV-DONE");
    // `#!/bin/sh` and `exec /bin/sh` are the first and last lines of the fixture's init
    // script, the file the guest reads through the overlay: a change to that script moves them.
    for needle in [
        "OV-MNT=0",
        "OV-LOWER=#!/bin/sh",
        "OV-UPPER=ov-data-42",
        "OV-ROOT=exec /bin/sh",
        "FS-BLOCK=erofs",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
}

#[test]
fn linux_guest_reads_and_writes_extra_disks_by_name() {
    // Four extra disks make six devices, every virtio interrupt line the x86-64 machine
    // has. Each disk has its own size and its own line at sector 7, so what the guest
    // reads under a name says which backend the name got; the first is read-only.
    const SCRIPT: &str = "for d in vdb vdc vdd vde; do \
        echo \"XD-$d: size=$(cat /sys/block/$d/size) ro=$(cat /sys/block/$d/ro) \
        host=$(dd if=/dev/$d bs=512 skip=7 count=1 2>/dev/null | head -n 1)\"; \
        echo guest-$d-$((6*7)) | dd of=/dev/$d bs=512 seek=3 2>/dev/null; \
        echo \"XD-$d: write=$?\"; done; sync; echo XD\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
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

    let extra = ExtraDevices {
        disks,
        ..Default::default()
    };
    let text = run_guest_script_with(&vmlinux_path, rootfs_file, extra, "", SCRIPT, b"XD-DONE");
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

    // A seventh device has no interrupt line, and the machine says so instead of starting.
    let (over_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-over");
    let mut disks = Vec::new();
    for i in 0..5 {
        let path = over_tmp.path().join(format!("extra-{i}.img"));
        create_marked_disk(&path, 8, &[]);
        disks.push(file_disk(open_disk(&path, true), false));
    }
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let refused = X86_64Machine::start(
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
                disks,
                ..Default::default()
            },
        },
        &mut kernel,
    );
    match refused {
        Err(err) => assert_eq!(err, Error::Device("no IRQ line available for extra disk")),
        Ok(_) => panic!("a machine with seven devices started"),
    }
}

#[test]
fn linux_overlay_of_a_lower_disk_and_an_upper_disk() {
    // The shape of a root made of two devices: a read-only lower on `vdb` and a writable
    // upper on `vdc`, both copies of the fixture's ext4 image here. A file is read through
    // the overlay from the lower, a write to it lands on the upper disk, and the lower disk
    // is not written.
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
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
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

    let extra = ExtraDevices {
        disks,
        ..Default::default()
    };
    let text = run_guest_script_with(&vmlinux_path, rootfs_file, extra, "", SCRIPT, b"OD-DONE");
    // `#!/bin/sh` and `exec /bin/sh` are the first and last lines of the fixture's init
    // script, the file the guest reads through the overlay: a change to that script moves them.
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

#[test]
fn linux_guest_maps_a_file_as_persistent_memory() {
    // The mapped file is a copy of the fixture's ext4 image, mounted with `dax`. A program
    // run from the mount is mapped straight from the device, a file written through the
    // mount and synced (a flush request to the device) reads back, and the host's file is
    // unchanged afterwards: the mapping is private. An extra disk sits in the slot before
    // the mapped file and still answers. A second, small mapped file is `/dev/pmem1`; the
    // guest overwrites its first line and the host's file keeps its own.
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
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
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

    let text = run_guest_script_with(&vmlinux_path, rootfs_file, extra, "", SCRIPT, b"PM-DONE");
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

#[test]
fn snapshot_and_restore_keep_extra_disks() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-snapshot");
    let root_path = tmp.path().join("rootfs.ext4");
    let ro_path = tmp.path().join("ro.img");
    let rw_path = tmp.path().join("rw.img");
    // Sector 2000 of the read-only disk is far from anything the guest reads before the
    // save, so reading it afterwards is a request to the restored device.
    create_marked_disk(&ro_path, 4096, &[(2000, "host-ro-2000\n")]);
    create_marked_disk(&rw_path, 2048, &[(0, "host-rw-0\n"), (1, "host-rw-1\n")]);

    let make_cfg = |root: File, disks: Vec<Block<Box<dyn BlockBackend>>>| MachineConfig {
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
            disks,
            ..Default::default()
        },
    };
    let ro_disk = || file_disk(open_disk(&ro_path, false), true);
    let rw_disk = || file_disk(open_disk(&rw_path, true), false);

    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let t0 = Instant::now();
    let mut machine = X86_64Machine::start(
        make_cfg(rootfs_file, vec![ro_disk(), rw_disk()]),
        &mut kernel,
    )
    .expect("X86_64Machine::start (extra disks snapshot)");
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + BOOT_DEADLINE;
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

    // The guest keeps `vdc` open on fd 4, one sector in, and has written sector 3.
    write_console_with_tail(
        &mut machine,
        b"exec 4</dev/vdc\n\
          S0=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
          echo before-$((6*7)) | dd of=/dev/vdc bs=512 seek=3 2>/dev/null; W0=$?; sync\n\
          echo \"PR\"\"EP:S0=$S0:W0=$W0:END\"\n",
        deadline,
        "setup before the save",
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
        let cfg = make_cfg(open_disk(&root_path, true), disks);
        match X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram)) {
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

    // Each extra disk's saved transport is checked against the disk it is restored into,
    // before any RAM is read: with the two records exchanged, the writable disk is handed
    // the read-only feature it never offered.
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
    let cfg = make_cfg(open_disk(&root_path, true), vec![ro_disk(), rw_disk()]);
    let mut reader = CountingReader::new(&ram);
    match X86_64Machine::restore(cfg, &exchanged, &mut reader) {
        Err(Error::SnapshotMalformed(_)) => {}
        Err(err) => panic!("exchanged disk transports: unexpected error {err:?}"),
        Ok(_) => panic!("restore with exchanged disk transports was accepted"),
    }
    assert_eq!(reader.bytes_read, 0);

    let cfg = make_cfg(open_disk(&root_path, true), vec![ro_disk(), rw_disk()]);
    let mut machine = X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved disks")
        .start()
        .expect("start the restored machine");

    // The open file is still one sector in, the read-only disk answers a read it has not
    // served before, and a write to the writable disk reaches its file.
    let deadline = Instant::now() + BOOT_DEADLINE;
    write_console_with_tail(
        &mut machine,
        b"S1=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
          R=$(dd if=/dev/vdb bs=512 skip=2000 count=1 2>/dev/null | head -n 1)\n\
          echo after-$((6*7)) | dd of=/dev/vdc bs=512 seek=5 2>/dev/null; W1=$?; sync\n\
          echo \"CH\"\"K:S1=$S1:R=$R:W1=$W1:END\"\n",
        deadline,
        "checks after the restore",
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
