use crate::asm::Asm64;
use crate::helpers::{
    GUEST_RAM_BYTES, LINUX_BOOT_DEADLINE, LINUX_CMD_DEADLINE, TempDir, copy_rootfs, file_disk,
    guest_failure, kvm_available, locate_fixture, open_disk, run_guest_script, wait_console_after,
    write_all_console_input,
};
use rvisor_vivid::arm64::{Arm64Machine, ConsoleConfig, ExtraDevices, MachineConfig, MachineExit};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::time::Instant;

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/vivid/root_attributes.rs"
));

// ---------------------------------------------------------------------------
// Test 7: Linux boots to user space with its root on virtio block
// ---------------------------------------------------------------------------

#[test]
fn linux_boots_to_user_space_with_its_root_on_virtio_block() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // Boot 1: 256 MiB, 1 vCPU, wait for VIVID-FIXTURE-READY on the virtio console.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "boot");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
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
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start");

        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE);
        let elapsed = t0.elapsed();
        if !saw_ready {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "arm64 guest did not print VIVID-FIXTURE-READY on virtio console within \
                 {LINUX_BOOT_DEADLINE:?} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        eprintln!("arm64 vivid 1-vCPU boot to VIVID-FIXTURE-READY: {elapsed:?}");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "Linux boot must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "Linux boot must have non-zero MMIO exits (counters={counters:?})"
        );
    }

    // Boot 2: prove the root filesystem is the virtio block device via vivid.exit=reboot.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "boot-reboot");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init vivid.exit=reboot"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start (reboot)");

        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE);
        let exit = machine.wait_exit(Instant::now() + LINUX_CMD_DEADLINE);
        if !saw_ready || exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "expected VIVID-FIXTURE-READY and MachineExit::Reset \
                 (saw_ready={saw_ready}, exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "Linux boot+reboot must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "Linux boot+reboot must have non-zero MMIO exits (counters={counters:?})"
        );
        eprintln!(
            "arm64 vivid 1-vCPU boot+reboot completed in {:?}",
            t0.elapsed()
        );
    }
}

// ---------------------------------------------------------------------------
// Test 8: Every configured vCPU comes online in Linux (2 and 3 vCPUs)
// ---------------------------------------------------------------------------

#[test]
fn every_configured_vcpu_comes_online_in_the_guest() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    for vcpus in [2u8, 3u8] {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, &format!("smp{vcpus}"));
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus,
                initrd: None,
                extra_cmdline: String::from(
                    "console=ttyS0 console=hvc0 init=/sbin/vivid-init vivid.exit=reboot",
                ),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .unwrap_or_else(|e| panic!("Arm64Machine::start ({vcpus} vCPUs): {e}"));

        let expected_smp = format!("smp: Brought up 1 node, {vcpus} CPUs");
        let saw_smp = machine.wait_serial(expected_smp.as_bytes(), t0 + LINUX_BOOT_DEADLINE);
        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE);
        let exit = machine.wait_exit(Instant::now() + LINUX_CMD_DEADLINE);
        if !saw_smp || !saw_ready || exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "{vcpus}-vCPU arm64 guest check failed (saw_smp={saw_smp}, saw_ready={saw_ready}, \
                 exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "{vcpus}-vCPU Linux boot must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "{vcpus}-vCPU Linux boot must have non-zero MMIO exits (counters={counters:?})"
        );
        eprintln!(
            "arm64 vivid {vcpus}-vCPU boot+SMP+reboot completed in {:?}",
            t0.elapsed()
        );
    }
}

// ---------------------------------------------------------------------------
// Test 9: Console input runs shell commands, poweroff -f, and reboot -f
// ---------------------------------------------------------------------------

#[test]
fn linux_console_input_runs_shell_commands_poweroff_and_reboot() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // Session 1: shell commands + `poweroff -f` -> `MachineExit::PowerOff`.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "console-poweroff");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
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
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start (console poweroff)");

        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest did not print VIVID-FIXTURE-READY within {LINUX_BOOT_DEADLINE:?} \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let cmd_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest shell prompt did not appear after VIVID-FIXTURE-READY \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo vivid-$((6*7))\n", cmd_deadline);
        if !machine.wait_console(b"vivid-42", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "first shell command did not produce vivid-42 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo sum-$((100+234))\n", cmd_deadline);
        if !machine.wait_console(b"sum-334", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "second shell command did not produce sum-334 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let exit_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        write_all_console_input(&machine, b"poweroff -f\n", exit_deadline);
        let exit = machine.wait_exit(exit_deadline);
        if exit != Some(MachineExit::PowerOff) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "shell poweroff -f did not produce MachineExit::PowerOff \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(counters.queue_notify_exits, 0);
        assert!(counters.mmio_exits > 0);
        assert_eq!(machine.write_console_input(b"after-poweroff\n"), 0);
        eprintln!(
            "arm64 vivid console+poweroff completed in {:?}",
            t0.elapsed()
        );
    }

    // Session 2: shell command + `reboot -f` -> `MachineExit::Reset`.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "console-reboot");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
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
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start (console reboot)");

        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest did not print VIVID-FIXTURE-READY within {LINUX_BOOT_DEADLINE:?} \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let cmd_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest shell prompt did not appear after VIVID-FIXTURE-READY \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo reboot-$((3*9))\n", cmd_deadline);
        if !machine.wait_console(b"reboot-27", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "shell command before reboot did not produce reboot-27 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let exit_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        write_all_console_input(&machine, b"reboot -f\n", exit_deadline);
        let exit = machine.wait_exit(exit_deadline);
        if exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "shell reboot -f did not produce MachineExit::Reset \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(counters.queue_notify_exits, 0);
        assert!(counters.mmio_exits > 0);
        assert_eq!(machine.write_console_input(b"after-reboot\n"), 0);
        eprintln!("arm64 vivid console+reboot completed in {:?}", t0.elapsed());
    }
}

const INITRD_MARKER: &str = "VIVID-INITRD-INIT";

fn initrd_init_elf() -> Vec<u8> {
    const BASE: u64 = 0x40_0000;
    const HEADERS: usize = 64 + 56;
    let mut payload = INITRD_MARKER.as_bytes().to_vec();
    payload.push(b'\n');
    let marker_len = payload.len();
    payload.resize(marker_len.next_multiple_of(4), 0);
    let entry = BASE + (HEADERS + payload.len()) as u64;

    let mut code = Asm64::new();
    code.movz_x(0, 1, 0); // movz x0, #1
    code.movz_x(1, HEADERS as u16, 0); // movz x1, #0x78
    code.movk_x(1, (BASE >> 16) as u16, 1); // movk x1, #0x40, lsl #16 (marker)
    code.movz_x(2, marker_len as u16, 0); // movz x2, #18
    code.movz_x(8, 64, 0); // movz x8, #64 (write)
    code.svc0(); // svc #0
    let wait = code.pos();
    code.movz_x(0, 0, 0); // wait: movz x0, #0
    code.movz_x(1, 0, 0); // movz x1, #0
    code.movz_x(2, 0, 0); // movz x2, #0
    code.movz_x(3, 0, 0); // movz x3, #0
    code.movz_x(4, 0, 0); // movz x4, #0 (sigsetsize, unused with NULL mask)
    code.movz_x(8, 73, 0); // movz x8, #73 (ppoll)
    code.svc0(); // svc #0
    code.b_back(wait); // b wait
    payload.extend_from_slice(&code.bytes());

    let len = (HEADERS + payload.len()) as u64;
    let mut elf = Vec::new();
    elf.extend_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf.extend_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
    elf.extend_from_slice(&1u32.to_le_bytes());
    elf.extend_from_slice(&entry.to_le_bytes());
    elf.extend_from_slice(&64u64.to_le_bytes()); // e_phoff
    elf.extend_from_slice(&0u64.to_le_bytes());
    elf.extend_from_slice(&0u32.to_le_bytes());
    for half in [64u16, 56, 1, 0, 0, 0] {
        elf.extend_from_slice(&half.to_le_bytes());
    }
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    for word in [0, BASE, BASE, len, len, 1 << 16] {
        elf.extend_from_slice(&word.to_le_bytes());
    }
    elf.extend_from_slice(&payload);
    elf
}

fn newc_entry(out: &mut Vec<u8>, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
    let ino = out.len() as u32 + 1;
    out.extend_from_slice(b"070701");
    for field in [
        ino,
        mode,
        0,
        0,
        1,
        0,
        data.len() as u32,
        0,
        0,
        rdev.0,
        rdev.1,
        name.len() as u32 + 1,
        0,
    ] {
        write!(out, "{field:08x}").unwrap();
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn boot_initial_ram_disk(with_root_disk: bool, with_init: bool) {
    if !kvm_available() {
        return;
    }
    let Some((kernel, rootfs)) = locate_fixture() else {
        return;
    };
    let config = fs::read_to_string(kernel.with_file_name("kernel.config"))
        .expect("read Vivid fixture kernel.config");
    assert!(
        config.lines().any(|line| line == "CONFIG_BLK_DEV_INITRD=y"),
        "Vivid fixture is old: rebuild with CONFIG_BLK_DEV_INITRD=y"
    );

    let tmp = TempDir::new("initrd");
    let mut archive = Vec::new();
    newc_entry(&mut archive, "dev", 0o040755, (0, 0), &[]);
    newc_entry(&mut archive, "dev/console", 0o020600, (5, 1), &[]);
    let root_disk = with_root_disk.then(|| {
        let path = tmp.path().join("rootfs.ext4");
        fs::copy(rootfs, &path).expect("copy root disk");
        file_disk(open_disk(&path, true), false)
    });
    let marker = if with_init {
        newc_entry(&mut archive, "init", 0o100755, (0, 0), &initrd_init_elf());
        INITRD_MARKER
    } else {
        "VIVID-FIXTURE-READY"
    };
    newc_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
    let mut machine = Arm64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: Some(archive),
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk,
            output_capacity: 0,
            agent_channel: None,
            extra: ExtraDevices::default(),
        },
        &mut File::open(kernel).expect("open Image"),
    )
    .expect("boot with initial RAM disk");
    if !machine.wait_console(marker.as_bytes(), Instant::now() + LINUX_BOOT_DEADLINE) {
        guest_failure(
            machine,
            &format!("arm64 guest did not print {marker} within {LINUX_BOOT_DEADLINE:?}"),
        );
    }
    assert_eq!(machine.stop(), MachineExit::Stopped);
}

#[test]
fn linux_guest_runs_init_from_an_initial_ram_disk() {
    boot_initial_ram_disk(false, true);
}

#[test]
fn linux_guest_runs_init_from_an_initial_ram_disk_before_its_root_disk() {
    boot_initial_ram_disk(true, true);
}

#[test]
fn linux_guest_boots_root_disk_when_initial_ram_disk_has_no_init() {
    boot_initial_ram_disk(true, false);
}

// ---------------------------------------------------------------------------
// A writable root on plain and quota images; overlayfs and EROFS in the guest
// ---------------------------------------------------------------------------

/// The read-only-compatible feature word of an ext4 image's superblock.
fn ext4_ro_compat_features(image: &File) -> u32 {
    let mut word = [0u8; 4];
    image
        .read_exact_at(&mut word, 1024 + 0x64)
        .expect("read the feature word");
    u32::from_le_bytes(word)
}

/// The Linux guest's root is mounted read-write and a file created there is written, synced and
/// read back, on both the plain fixture image and the image with the ext4 quota and project features.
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
    let Some((image_path, rootfs_path)) = locate_fixture() else {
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
    let text = run_guest_script(&image_path, rootfs_file, SCRIPT, b"WP-DONE");
    check("plain image", &text);

    let (_tmp, rootfs_file) = copy_rootfs(&quota_path, "writable-quota");
    let features = ext4_ro_compat_features(&rootfs_file);
    assert_eq!(
        features & (EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT),
        EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT,
        "the image does not have the quota and project features ({features:#x})"
    );
    let text = run_guest_script(&image_path, rootfs_file, SCRIPT, b"WP-DONE");
    check("image with the quota and project features", &text);
}

/// The guest kernel has ext4's security and ACL attributes: a file capability on the root disk
/// takes effect for an unprivileged user, and an ACL lets in a user the mode keeps out.
#[test]
fn linux_guest_honours_file_capabilities_and_acls_on_ext4() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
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
    let text = run_guest_script(&image_path, rootfs_file, &script, b"XA-DONE");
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

/// The Linux guest mounts an overlay whose writes land in the upper and leave the lower alone,
/// and has EROFS among its filesystems.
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
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "overlay");
    let text = run_guest_script(&image_path, rootfs_file, SCRIPT, b"OV-DONE");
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
