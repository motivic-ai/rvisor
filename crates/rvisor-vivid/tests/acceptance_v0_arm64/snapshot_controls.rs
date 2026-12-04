use crate::asm::{Asm64, PSCI_CPU_ON_64, build_arm64_image};
use crate::helpers::{
    CountingReader, GUEST_RAM_BYTES, LINUX_BOOT_DEADLINE, LINUX_CMD_DEADLINE, PAUSE_DEADLINE,
    TINY_DEADLINE, copy_rootfs, kvm_available, locate_fixture, make_block, make_pattern_disk,
    read_guest_u64, snapshot_section_bounds, tiny_config, wait_console_after,
    write_all_console_input,
};
use crate::snapshot_round_trip::{Phase1Mode, build_snapshot_round_trip_guest_image};
use rvisor_vivid::arm64::layout::{MIN_RAM_BYTES, RAM_ALIGN, RAM_BASE};
use rvisor_vivid::arm64::{Arm64Machine, ConsoleConfig, MachineConfig, MachineExit};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::{Error, console};
use std::fs::File;
use std::io::Cursor;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Test 10: Pause stops every vCPU and device and resume continues
// ---------------------------------------------------------------------------

#[test]
fn pause_stops_every_vcpu_and_device_and_resume_continues() {
    if !kvm_available() {
        return;
    }

    // Part A (no fixture needed): 2-vCPU tiny counter guest proves pause freezes both vCPUs'
    // guest RAM counters, `save_isa_state` returns a non-empty blob while paused, resume
    // continues both counters, and `pause` + `stop` / `pause` + `drop` return promptly.
    {
        const SEC_OFF: usize = 0x1000;
        const SEC_ENTRY: u64 = RAM_BASE.raw() + SEC_OFF as u64;
        const COUNTER0_ADDR: u64 = RAM_BASE.raw() + 0x8000;
        const COUNTER1_ADDR: u64 = RAM_BASE.raw() + 0x8008;

        // Boot CPU: starts vCPU 1 via PSCI CPU_ON, then spins incrementing COUNTER0. MPIDR 1 is
        // what KVM gives vCPU 1; a wrong value fails the wait on COUNTER1 below.
        let mut boot = Asm64::new();
        boot.movz_x(1, 1, 0); // target_mpidr = 1
        boot.mov_u64(2, SEC_ENTRY); // entry_point = SEC_ENTRY
        boot.movz_x(3, 0, 0); // context_id = 0
        boot.mov_u32(0, PSCI_CPU_ON_64);
        boot.hvc0();
        boot.mov_u64(4, COUNTER0_ADDR);
        boot.movz_x(5, 0, 0);
        let loop0 = boot.pos();
        boot.add_x_imm(5, 5, 1);
        boot.stlr_x(5, 4);
        boot.b_back(loop0);

        // Secondary CPU: spins incrementing COUNTER1.
        let mut sec = Asm64::new();
        sec.mov_u64(4, COUNTER1_ADDR);
        sec.movz_x(5, 0, 0);
        let loop1 = sec.pos();
        sec.add_x_imm(5, 5, 1);
        sec.stlr_x(5, 4);
        sec.b_back(loop1);

        let sec_bytes = sec.bytes();
        let img = build_arm64_image(0, 0x1_0000, 0, boot.words(), &[(SEC_OFF, &sec_bytes)]);

        // Pause, check frozen counters and `save_isa_state`, resume, then pause+stop.
        {
            let t0 = Instant::now();
            let mut machine = Arm64Machine::start(tiny_config(2), &mut Cursor::new(&img))
                .expect("Arm64Machine::start (2-vCPU counter)");

            let deadline = t0 + PAUSE_DEADLINE;
            while read_guest_u64(&machine, COUNTER0_ADDR) == 0
                || read_guest_u64(&machine, COUNTER1_ADDR) == 0
            {
                assert!(
                    Instant::now() < deadline,
                    "both vCPUs did not advance counters before deadline"
                );
                thread::sleep(Duration::from_millis(1));
            }

            assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));
            machine.pause().expect("pause 2-vCPU counter guest");
            assert!(machine.is_paused());
            assert_eq!(machine.pause(), Ok(()));

            let paused0 = read_guest_u64(&machine, COUNTER0_ADDR);
            let paused1 = read_guest_u64(&machine, COUNTER1_ADDR);
            for sample in 0..4 {
                if sample > 0 {
                    thread::sleep(Duration::from_millis(50));
                }
                assert_eq!(
                    read_guest_u64(&machine, COUNTER0_ADDR),
                    paused0,
                    "vCPU 0 counter moved while paused (sample {sample})"
                );
                assert_eq!(
                    read_guest_u64(&machine, COUNTER1_ADDR),
                    paused1,
                    "vCPU 1 counter moved while paused (sample {sample})"
                );
            }

            assert_eq!(
                machine.wait_exit(Instant::now() + Duration::from_millis(25)),
                None
            );
            assert!(machine.is_paused());

            let blob = machine
                .save_isa_state()
                .expect("save_isa_state while paused");
            assert!(!blob.is_empty(), "saved ISA state blob must be non-empty");

            machine.resume();
            assert!(!machine.is_paused());
            machine.resume(); // no-op while running
            assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));

            let resume_deadline = Instant::now() + PAUSE_DEADLINE;
            while read_guest_u64(&machine, COUNTER0_ADDR) <= paused0
                || read_guest_u64(&machine, COUNTER1_ADDR) <= paused1
            {
                assert!(
                    Instant::now() < resume_deadline,
                    "both vCPUs did not advance after resume"
                );
                thread::sleep(Duration::from_millis(1));
            }

            machine.pause().expect("second pause before stop");
            let t_stop = Instant::now();
            assert_eq!(machine.stop(), MachineExit::Stopped);
            assert!(
                t_stop.elapsed() < PAUSE_DEADLINE,
                "stop while paused took {:?}",
                t_stop.elapsed()
            );
            assert_eq!(machine.pause(), Err(Error::MachineEnded));
            assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));
            eprintln!(
                "arm64 tiny 2-vCPU pause+resume+stop completed in {:?}",
                t0.elapsed()
            );
        }

        // Pause then drop returns promptly.
        {
            let mut machine = Arm64Machine::start(tiny_config(2), &mut Cursor::new(&img))
                .expect("Arm64Machine::start (pause+drop)");
            let deadline = Instant::now() + PAUSE_DEADLINE;
            while read_guest_u64(&machine, COUNTER0_ADDR) == 0
                || read_guest_u64(&machine, COUNTER1_ADDR) == 0
            {
                assert!(Instant::now() < deadline, "counters did not advance");
                thread::sleep(Duration::from_millis(1));
            }
            machine.pause().expect("pause before drop");
            assert!(machine.is_paused());
            let t_drop = Instant::now();
            drop(machine);
            assert!(
                t_drop.elapsed() < PAUSE_DEADLINE,
                "drop while paused took {:?}",
                t_drop.elapsed()
            );
        }
    }

    // Part B (Linux fixture): pause stops vCPUs and virtio devices; console input written while
    // paused stays buffered until resume; `save_isa_state` returns a non-empty blob; resume
    // delivers the buffered input, serves virtio-blk I/O, and powers off cleanly.
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "linux-pause");
    let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    let mut kernel = File::open(&image_path).expect("open Image");

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 2,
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
    .expect("Arm64Machine::start (linux pause/resume)");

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

    assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));
    machine.pause().expect("pause Linux guest");
    assert!(machine.is_paused());

    let paused_hvc = machine.console_output().total_written();
    let paused_ser = machine.serial_output().total_written();
    let paused_exits = machine.exit_counters();

    // Queue console input while paused: must remain buffered without reaching the guest.
    let cmd = b"echo RESUMED-$((7*8))\n";
    assert_eq!(machine.write_console_input(cmd), cmd.len());

    for sample in 0..4 {
        if sample > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            machine.console_output().total_written(),
            paused_hvc,
            "virtio console output moved while paused (sample {sample})"
        );
        assert_eq!(
            machine.serial_output().total_written(),
            paused_ser,
            "serial output moved while paused (sample {sample})"
        );
        assert_eq!(
            machine.exit_counters(),
            paused_exits,
            "exit counters moved while paused (sample {sample})"
        );
    }

    let blob = machine
        .save_isa_state()
        .expect("save_isa_state while Linux guest is paused");
    assert!(
        !blob.is_empty(),
        "saved Linux ISA state blob must be non-empty"
    );

    // Resume with no further input write: the queued command must execute and produce output.
    machine.resume();
    assert!(!machine.is_paused());
    assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));

    let resume_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    if !machine.wait_console(b"RESUMED-56", resume_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "queued console command did not run after resume \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }

    // Exercise the virtio block device after resume to confirm its worker thread resumed cleanly.
    write_all_console_input(
        &machine,
        b"echo 3 > /proc/sys/vm/drop_caches && dd if=/dev/vda bs=512 count=1 >/dev/null 2>&1 && echo BLK-AFTER-RESUME-$((3*7))\n",
        resume_deadline,
    );
    if !machine.wait_console(b"BLK-AFTER-RESUME-21", resume_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "virtio block read did not complete after resume \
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
            "shell poweroff -f after resume did not produce MachineExit::PowerOff \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }
    assert_eq!(machine.exit_counters().queue_notify_exits, 0);
    assert_eq!(machine.pause(), Err(Error::MachineEnded));
    eprintln!(
        "arm64 vivid Linux pause+resume+poweroff completed in {:?}",
        t0.elapsed()
    );
}

// ---------------------------------------------------------------------------
// Test 13: Refusals for running saves, config mismatches, and malformed blobs
// ---------------------------------------------------------------------------

#[test]
fn save_is_refused_unless_paused_and_restore_refuses_a_mismatched_or_malformed_state() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let guest = build_snapshot_round_trip_guest_image(16, Phase1Mode::GicPendingOnly);

    let base_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::from("foo=bar"),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(make_block(&guest.disk, true, 64)),
        output_capacity: 8192,
        agent_channel: None,
        extra: Default::default(),
    };

    let deadline = Instant::now() + TINY_DEADLINE;
    let mut machine = Arm64Machine::start(base_cfg(), &mut Cursor::new(&guest.image))
        .expect("start guest for refusal checks");
    while read_guest_u64(&machine, guest.pending_irq_armed_addr) == 0 {
        assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
        thread::sleep(Duration::from_millis(1));
    }

    // Running machine must refuse both save_state and save_ram with Error::NotPaused.
    assert_eq!(machine.save_state(), Err(Error::NotPaused));
    let mut scratch = Vec::new();
    assert_eq!(machine.save_ram(&mut scratch), Err(Error::NotPaused));
    assert!(scratch.is_empty());

    machine.pause().expect("pause guest");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);

    // Ended machine must also refuse save_state and save_ram with Error::NotPaused.
    assert_eq!(machine.save_state(), Err(Error::NotPaused));
    scratch.clear();
    assert_eq!(machine.save_ram(&mut scratch), Err(Error::NotPaused));
    drop(machine);

    let check_mismatch = |cfg: MachineConfig, blob: &[u8], expected_field: &'static str| {
        let mut reader = CountingReader::new(&ram);
        let err = match Arm64Machine::restore(cfg, blob, &mut reader) {
            Ok(_) => panic!("expected SnapshotConfigMismatch({expected_field}), got Ok"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            Error::SnapshotConfigMismatch {
                field: expected_field
            },
            "wrong error for differing {expected_field}"
        );
        assert_eq!(
            reader.bytes_read, 0,
            "restore read {} bytes from RAM despite {expected_field} mismatch",
            reader.bytes_read
        );
    };

    // Every differing MachineConfig field is refused before reading RAM.
    let mut cfg = base_cfg();
    cfg.ram_bytes = MIN_RAM_BYTES + RAM_ALIGN;
    check_mismatch(cfg, &state, "ram_bytes");

    let mut cfg = base_cfg();
    cfg.vcpus = 1;
    check_mismatch(cfg, &state, "vcpus");

    let mut cfg = base_cfg();
    cfg.console.output_capacity = 8192;
    check_mismatch(cfg, &state, "console.output_capacity");

    let mut cfg = base_cfg();
    cfg.console.input_capacity = 8192;
    check_mismatch(cfg, &state, "console.input_capacity");

    let mut cfg = base_cfg();
    cfg.console.input_queue_size = console::DEFAULT_INPUT_QUEUE_SIZE * 2;
    check_mismatch(cfg, &state, "console.input_queue_size");

    let mut cfg = base_cfg();
    cfg.root_disk = None;
    check_mismatch(cfg, &state, "root_disk");

    let bigger_disk = Arc::new(make_pattern_disk(32));
    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&bigger_disk, true, 64));
    check_mismatch(cfg, &state, "root_disk.sectors");

    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&guest.disk, false, 64));
    check_mismatch(cfg, &state, "root_disk.read_only");

    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&guest.disk, true, 32));
    check_mismatch(cfg, &state, "root_disk.queue_size");

    // Platform config tampering: vCPU count mismatch and arm64 VM config (ipa_bits) mismatch.
    let bounds = snapshot_section_bounds(&state);
    let (pc_start, pc_end) = bounds[1];
    assert_eq!(pc_end - pc_start, 29, "arm64 platform config is 29 bytes");

    let mut bad_pc_vcpus = state.clone();
    bad_pc_vcpus[pc_start + 25..pc_start + 29].copy_from_slice(&1u32.to_le_bytes());
    check_mismatch(base_cfg(), &bad_pc_vcpus, "platform_config.vcpus");

    let mut bad_pc_vm = state.clone();
    bad_pc_vm[pc_start + 8] = 36; // ipa_bits differs from Vivid's 40-bit layout
    check_mismatch(base_cfg(), &bad_pc_vm, "platform_config.vm");

    // Root disk attached when snapshot had none.
    let mut spin = Asm64::new();
    spin.emit(Asm64::b_rel(0));
    let spin_img = build_arm64_image(0, 0x1000, 0, spin.words(), &[]);
    let mut no_disk_m = Arm64Machine::start(
        MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(spin_img),
    )
    .expect("start no-disk machine");
    no_disk_m.pause().expect("pause no-disk machine");
    let no_disk_state = no_disk_m.save_state().expect("save no-disk state");
    assert_eq!(no_disk_m.stop(), MachineExit::Stopped);
    drop(no_disk_m);
    check_mismatch(base_cfg(), &no_disk_state, "root_disk");

    // Malformed state blobs refused by Arm64Machine::restore before reading RAM.
    // (Exhaustive per-byte truncation and nested-count checks live in `snapshot::tests`.)
    let check_restore_err = |blob: &[u8], expected: &dyn Fn(&Error) -> bool, label: &str| {
        let mut reader = CountingReader::new(&ram);
        let err = match Arm64Machine::restore(base_cfg(), blob, &mut reader) {
            Ok(_) => panic!("expected error for {label}, got Ok"),
            Err(err) => err,
        };
        assert!(expected(&err), "unexpected error for {label}: {err:?}");
        assert_eq!(
            reader.bytes_read, 0,
            "restore read {} bytes from RAM for {label}",
            reader.bytes_read
        );
    };

    for cut in [0usize, 4, 11, 16, 43, 44, state.len() / 2, state.len() - 1] {
        check_restore_err(
            &state[..cut],
            &|e| matches!(e, Error::SnapshotTruncated),
            &format!("truncation at {cut}"),
        );
    }

    let mut bad_magic = state.clone();
    bad_magic[0] ^= 0xff;
    check_restore_err(
        &bad_magic,
        &|e| matches!(e, Error::SnapshotBadMagic),
        "corrupted magic",
    );

    let mut x86_magic = state.clone();
    x86_magic[..8].copy_from_slice(b"RVVMDX64");
    check_restore_err(
        &x86_magic,
        &|e| matches!(e, Error::SnapshotBadMagic),
        "x86-64 magic on arm64",
    );

    for ver in [0u32, 1, 2, 3, 5, u32::MAX] {
        let mut bad_ver = state.clone();
        bad_ver[8..12].copy_from_slice(&ver.to_le_bytes());
        check_restore_err(
            &bad_ver,
            &|e| matches!(e, Error::SnapshotUnsupportedVersion(v) if *v == ver),
            &format!("bad version {ver}"),
        );
    }

    // Corrupted section length prefix (each of the 5 top-level sections).
    for (sec_idx, &(sec_start, _)) in bounds.iter().enumerate() {
        let mut bad_len = state.clone();
        bad_len[sec_start - 4..sec_start].copy_from_slice(&u32::MAX.to_le_bytes());
        check_restore_err(
            &bad_len,
            &|e| matches!(e, Error::SnapshotTruncated),
            &format!("corrupted section {sec_idx} length"),
        );
    }

    // Truncated RAM stream fails with Error::Io.
    let short_ram = &ram[..ram.len() / 2];
    let short_err = match Arm64Machine::restore(base_cfg(), &state, &mut Cursor::new(short_ram)) {
        Ok(_) => panic!("expected Error::Io for truncated RAM stream"),
        Err(err) => err,
    };
    assert!(
        matches!(short_err, Error::Io(_)),
        "expected Error::Io for truncated RAM, got {short_err:?}"
    );

    // Differing host-only fields (extra_cmdline and output_capacity) are accepted.
    let mut different_host_cfg = base_cfg();
    different_host_cfg.extra_cmdline = String::from("completely=different");
    different_host_cfg.output_capacity = 65536;
    let mut restored = Arm64Machine::restore(different_host_cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with differing extra_cmdline and output_capacity must succeed")
        .start()
        .expect("start restored machine");
    assert_eq!(restored.stop(), MachineExit::Stopped);

    eprintln!(
        "arm64 save/restore refusal checks completed in {:?}",
        t0.elapsed()
    );
}

// ---------------------------------------------------------------------------
// Test 14: Restore re-asserts a device interrupt the saved state still holds
// ---------------------------------------------------------------------------

#[test]
fn restore_raises_a_device_interrupt_the_saved_state_still_holds() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let guest = build_snapshot_round_trip_guest_image(16, Phase1Mode::DevicePendingOnly);
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 64 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(make_block(&guest.disk, true, 16)),
        output_capacity: 64 * 1024,
        agent_channel: None,
        extra: Default::default(),
    };

    let deadline = Instant::now() + TINY_DEADLINE;
    let mut orig = Arm64Machine::start(make_cfg(), &mut Cursor::new(&guest.image))
        .expect("start guest for device-pending-only cut");

    while read_guest_u64(&orig, guest.pending_irq_armed_addr) == 0
        || read_guest_u64(&orig, guest.ap_counter_addr) == 0
        || read_guest_u64(&orig, guest.bsp_counter_addr) == 0
    {
        assert_eq!(
            read_guest_u64(&orig, guest.error_addr),
            0,
            "guest reported error {:#x} while clearing GICD_ICPENDR1 \
             (0xdead_0004 = zero device InterruptStatus, 0xdead_0005 = GICD_ICPENDR1 did not clear GICD_ISPENDR1)",
            read_guest_u64(&orig, guest.error_addr)
        );
        assert!(
            Instant::now() < deadline,
            "guest did not reach device-pending-only state (armed={}, bsp={}, ap={}, err={:#x})",
            read_guest_u64(&orig, guest.pending_irq_armed_addr),
            read_guest_u64(&orig, guest.bsp_counter_addr),
            read_guest_u64(&orig, guest.ap_counter_addr),
            read_guest_u64(&orig, guest.error_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    orig.pause().expect("pause at device-pending-only state");
    assert_eq!(read_guest_u64(&orig, guest.blk_irq_count_addr), 0);
    assert_eq!(read_guest_u64(&orig, guest.con_irq_count_addr), 0);
    let state = orig.save_state().expect("save_state");
    let mut ram = Vec::with_capacity(MIN_RAM_BYTES as usize);
    orig.save_ram(&mut ram).expect("save_ram");

    // Control: resume the original machine (whose vGIC had GICD_ICPENDR1 cleared) and release
    // wait_go. The console IRQ delivers, proving IRQs are unmasked, while the block IRQ must not
    // deliver without restore re-asserting the device's held InterruptStatus.
    orig.resume();
    assert_eq!(orig.write_console_input(b"G"), 1);
    let ctrl_deadline = Instant::now() + TINY_DEADLINE;
    while read_guest_u64(&orig, guest.con_irq_count_addr) == 0 {
        assert_eq!(
            read_guest_u64(&orig, guest.error_addr),
            0,
            "guest reported error {:#x} during control check",
            read_guest_u64(&orig, guest.error_addr)
        );
        assert!(
            Instant::now() < ctrl_deadline,
            "control guest did not take console IRQ after unmasking"
        );
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(50));
    orig.pause().expect("pause control machine");
    assert_eq!(
        read_guest_u64(&orig, guest.blk_irq_count_addr),
        0,
        "control failed: cleared block SPI still delivered without restore"
    );
    assert_eq!(read_guest_u64(&orig, guest.blk_reads_done_addr), 0);
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    // Restoring from the saved state must pulse the block irqfd because the saved virtio-blk
    // transport holds InterruptStatus != 0, unblocking the guest before Phase 2 issues any new
    // block request.
    let mut restored = Arm64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram))
        .expect("restore with held device InterruptStatus")
        .start()
        .expect("start restored machine");
    assert_eq!(restored.write_console_input(b"G"), 1);

    let restore_deadline = Instant::now() + TINY_DEADLINE;
    while read_guest_u64(&restored, guest.blk_irq_count_addr) == 0
        || read_guest_u64(&restored, guest.con_irq_count_addr) == 0
        || read_guest_u64(&restored, guest.blk_reads_done_addr) == 0
    {
        assert_eq!(
            read_guest_u64(&restored, guest.error_addr),
            0,
            "restored guest reported error {:#x}",
            read_guest_u64(&restored, guest.error_addr)
        );
        assert!(
            Instant::now() < restore_deadline,
            "restored guest did not receive re-asserted block SPI before Phase 2 \
             (blk_irq={}, con_irq={}, blk_reads={}, err={:#x})",
            read_guest_u64(&restored, guest.blk_irq_count_addr),
            read_guest_u64(&restored, guest.con_irq_count_addr),
            read_guest_u64(&restored, guest.blk_reads_done_addr),
            read_guest_u64(&restored, guest.error_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    restored.pause().expect("pause restored machine");
    assert!(read_guest_u64(&restored, guest.blk_irq_count_addr) >= 1);
    assert!(read_guest_u64(&restored, guest.blk_reads_done_addr) >= 1);
    assert_eq!(read_guest_u64(&restored, guest.error_addr), 0);
    assert_eq!(restored.stop(), MachineExit::Stopped);

    eprintln!(
        "arm64 restore re-asserts held device interrupt completed in {:?}",
        t0.elapsed()
    );
}
