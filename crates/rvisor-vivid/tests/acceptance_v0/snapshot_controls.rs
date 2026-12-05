use std::fs::File;
use std::io::Cursor;
use std::os::fd::AsFd as _;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Host as _, PlatformError};
use rvisor_kernel_platform::kvm::x86_64::{
    X86_64, X86_64BootState, X86_64VcpuConfig, X86_64VmConfig,
};
use rvisor_kernel_platform::{BackingRegistry, GuestRam, Kvm, LinuxHost, MachineArch as _, VmExit};
use rvisor_vivid::Error;
use rvisor_vivid::console;
use rvisor_vivid::pmem::PMEM_ALIGN;
use rvisor_vivid::x86_64::layout::{device_memory_start, virtio_mmio_addr};
use rvisor_vivid::x86_64::{
    ConsoleConfig, LazyMapped, MachineConfig, MachineExit, Mapped, MappedPrepare, X86_64Machine,
};

use crate::helpers::temp_dir;
use crate::snapshot_round_trip::build_snapshot_round_trip_guest_elf;
use crate::x86_helpers::*;

#[test]
fn mapped_device_limit_uses_the_built_and_saved_machine_views() {
    use sha2::Digest;

    if !kvm_available() {
        return;
    }
    let elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
    let config = |lens: &[u64], mut first_prepare: Option<MappedPrepare>| {
        let mut cfg = spinner_config();
        let device = |&len| {
            Mapped::Lazy(LazyMapped {
                len,
                missing: Some(vec![]),
                prepare: first_prepare.take(),
                resolve: Box::new(|_, _, _| unreachable!()),
            })
        };
        cfg.extra.mapped = lens.iter().map(device).collect();
        cfg
    };
    let saved = |lens: &[u64]| {
        let mut machine = X86_64Machine::start(config(lens, None), &mut Cursor::new(&elf)).unwrap();
        machine.pause().unwrap();
        let state = machine.save_state().unwrap();
        assert_eq!(machine.stop(), MachineExit::Stopped);
        state
    };
    // The state with EAX[7:0] of its view's CPUID.80000008H replaced, and the header's digest;
    // nothing when the view's extended range does not reach that leaf or lacks it.
    let with_bits = |state: &[u8], bits: u8| {
        let mut state = state.to_vec();
        let (view, end) = snapshot_section_bounds(&state)[4];
        let count = u32::from_le_bytes(state[view + 4..view + 8].try_into().unwrap()) as usize;
        let entries = state[view + 8..view + 8 + count * 28]
            .as_chunks_mut::<28>()
            .0;
        let word = |e: &[u8; 28], i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap());
        let reaches = entries
            .iter()
            .any(|e| word(e, 0) == 0x8000_0000 && word(e, 12) >= 0x8000_0008);
        let leaf = entries
            .iter_mut()
            .find(|e| word(e, 0) == 0x8000_0008)
            .filter(|_| reaches)?;
        leaf[12] = bits;
        let digest = sha2::Sha256::digest([&state[..8], &state[view..end]].concat());
        state[12..44].copy_from_slice(&digest);
        assert_eq!(X86_64::gpa_bits(&state[view..end]), Ok(bits));
        Some(state)
    };
    let restores = |state: &[u8], lens: &[u64]| {
        [
            X86_64Machine::restore_mapped(config(lens, None), state, &[]).err(),
            X86_64Machine::restore_partial(config(lens, None), state, &[(0, 0)], |_| {
                Ok(|_, _| Ok(()))
            })
            .err(),
        ]
    };

    let ram_only = saved(&[]);
    let (view, end) = snapshot_section_bounds(&ram_only)[4];
    let bits = X86_64::gpa_bits(&ram_only[view..end]).unwrap();
    let limit = 1u64 << bits;
    let start = device_memory_start(MIN_RAM_BYTES).unwrap().raw();
    eprintln!("built Vivid machine maps {bits} guest physical address bits");
    let refused = Some(Error::Device(
        "a mapped file does not fit in the guest's address space",
    ));

    // Built view: the last of two devices crosses the limit, or the only one does when
    // nothing fits above RAM. Either way the first device's prepare callback must never run.
    let first_prepare: MappedPrepare = Box::new(|_| panic!("reserved the first device"));
    let crossing = if start < limit {
        vec![PMEM_ALIGN, limit - start]
    } else {
        vec![PMEM_ALIGN]
    };
    assert_eq!(
        X86_64Machine::build(
            config(&crossing, Some(first_prepare)),
            &mut Cursor::new(&elf)
        )
        .err(),
        refused,
    );

    // Saved view too narrow for RAM alone, with no device.
    let Some(narrow) = with_bits(&ram_only, 24) else {
        eprintln!("the built view's width cannot be narrowed by its CPUID: saved cases not run");
        return;
    };
    let ram_refused = Some(Error::RamSizeOverflow {
        bytes: MIN_RAM_BYTES,
    });
    assert_eq!(
        X86_64Machine::restore(config(&[], None), &narrow, &mut Cursor::new(&[])).err(),
        ram_refused
    );
    assert_eq!(restores(&narrow, &[]), [ram_refused; 2]);

    // Saved views narrower than the built one, from a machine whose two devices fit.
    let lens = [PMEM_ALIGN, 1 << 32];
    if start + PMEM_ALIGN + (1 << 32) > limit {
        eprintln!(
            "{bits} bits leave no room for 2 MiB and 4 GiB devices: saved device cases not run"
        );
        return;
    }
    let seed = saved(&lens);
    // At 33 bits only the last device crosses; at 32 bits both are outside.
    assert!(start + PMEM_ALIGN <= 1 << 33 && start + PMEM_ALIGN + (1 << 32) > 1 << 33);
    for bits in [33, 32] {
        let state = with_bits(&seed, bits).unwrap();
        assert_eq!(restores(&state, &lens), [refused; 2]);
    }
}

#[test]
fn saved_machine_view_digest_matches_host_probe() {
    if !kvm_available() {
        return;
    }
    let elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
    // Two vCPUs and twice the RAM of the one-vCPU machine the probe builds.
    let config = MachineConfig {
        ram_bytes: 2 * MIN_RAM_BYTES,
        ..spinner_config()
    };
    let mut machine = X86_64Machine::start(config, &mut Cursor::new(elf)).unwrap();
    machine.pause().unwrap();
    let state = machine.save_state().unwrap();
    assert_eq!(machine.stop(), MachineExit::Stopped);
    assert_eq!(&state[12..44], rvisor_vivid::monitor::probe_kvm().unwrap());
}

#[test]
fn restore_checks_machine_view_before_ram_and_restores_tsc_frequency() {
    use rvisor_kernel_platform::kvm::machine::MachineMismatch;
    use sha2::Digest;

    if query_irq_line(0).is_none() {
        return;
    }
    let elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
    let mut machine = X86_64Machine::start(spinner_config(), &mut Cursor::new(elf)).unwrap();
    machine.pause().unwrap();
    let state = machine.save_state().unwrap();
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).unwrap();
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let sections = snapshot_section_bounds(&state);
    let (view, view_end) = sections[4];
    let first_leaf = view + 8;
    let word = |buf: &[u8], i: usize| u32::from_le_bytes(buf[i..i + 4].try_into().unwrap());
    let eax = first_leaf + 12;
    let mut changed = state.clone();
    changed[eax] ^= 1;
    let expected = Error::SnapshotMachineMismatch(MachineMismatch::Cpuid {
        leaf: word(&state, first_leaf),
        subleaf: word(&state, first_leaf + 4),
        register: "EAX",
        saved: word(&changed, eax),
        host: word(&state, eax),
    });
    // The piece passes planning, but mmap would refuse the write-only descriptor.
    let dir = temp_dir("restore-before-ram");
    let file = File::create(dir.path().join("ram")).unwrap();
    let page = rvisor_kernel_platform::dirty_page_bytes();
    file.set_len(page).unwrap();
    let pieces = [rvisor_vivid::ram_image::RamPiece {
        image_offset: 0,
        file: file.as_fd(),
        file_offset: 0,
        len: page,
    }];
    let assert_refused = |state: &[u8], expected| {
        let mut reader = Cursor::new(&ram);
        let streaming = X86_64Machine::restore(spinner_config(), state, &mut reader).err();
        let mapped = X86_64Machine::restore_mapped(spinner_config(), state, &pieces).err();
        let mut prepared = false;
        let partial = X86_64Machine::restore_partial(spinner_config(), state, &[], |_| {
            prepared = true;
            Ok(|_, _| Ok(()))
        })
        .err();
        assert_eq!([streaming, mapped, partial], [Some(expected); 3]);
        assert_eq!(reader.position(), 0);
        assert!(!prepared);
    };
    assert_refused(
        &changed,
        Error::SnapshotMalformed("machine view digest mismatch"),
    );
    let digest = sha2::Sha256::digest([&state[..8], &changed[view..view_end]].concat());
    changed[12..44].copy_from_slice(&digest);
    assert_refused(&changed, expected);

    let tsc_end = sections[2].1;
    let saved_khz = word(&state, tsc_end - 4);
    for rate in [0, u32::MAX] {
        let mut changed = state.clone();
        changed[tsc_end - 4..tsc_end].copy_from_slice(&rate.to_le_bytes());
        assert_refused(&changed, Error::Platform(PlatformError::InvalidArgument));
    }

    // The last vCPU's final (index, value) pair precedes the TSC frequency section.
    let last_msr = tsc_end - 8 - 12;
    let mut changed = state.clone();
    changed[last_msr] ^= 1;
    assert_refused(&changed, Error::Platform(PlatformError::InvalidArgument));

    let mut restored = X86_64Machine::restore(spinner_config(), &state, &mut Cursor::new(&ram))
        .unwrap()
        .start()
        .unwrap();
    restored.pause().unwrap();
    let isa = restored.save_isa_state().unwrap();
    let restored_khz = word(&isa, isa.len() - 4);
    eprintln!("guest TSC frequency: saved {saved_khz} kHz, restored {restored_khz} kHz");
    assert_ne!(saved_khz, 0);
    assert_eq!(restored_khz, saved_khz);
    assert_eq!(restored.stop(), MachineExit::Stopped);
}

#[test]
fn restore_into_a_differently_configured_machine_is_refused() {
    let Some(con_irq_line) = query_irq_line(0) else {
        return;
    };
    let Some(blk_irq_line) = query_irq_line(1) else {
        return;
    };
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
    let guest =
        build_snapshot_round_trip_guest_elf(con_base, con_irq_line, blk_base, blk_irq_line, 16);

    let deadline = Instant::now() + FAULT_DEADLINE;
    let mut machine = X86_64Machine::start(
        MachineConfig {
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
        },
        &mut Cursor::new(guest.elf.clone()),
    )
    .expect("start guest for config-mismatch snapshot");

    while read_guest_u64(&machine, guest.pending_irq_armed_addr) == 0 {
        assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
        thread::sleep(Duration::from_millis(1));
    }
    machine.pause().expect("pause guest");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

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

    let check_refused = |cfg: MachineConfig, blob: &[u8], expected_field: &'static str| {
        let mut reader = CountingReader::new(&ram);
        let err = match X86_64Machine::restore(cfg, blob, &mut reader) {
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
            "restore read {0} bytes from RAM despite {expected_field} mismatch",
            reader.bytes_read
        );
    };

    // 1. RAM size differs.
    let mut cfg = base_cfg();
    cfg.ram_bytes = MIN_RAM_BYTES + 2 * 1024 * 1024;
    check_refused(cfg, &state, "ram_bytes");

    // 2. vCPU count differs.
    let mut cfg = base_cfg();
    cfg.vcpus = 1;
    check_refused(cfg, &state, "vcpus");

    // 3. Console output ring capacity differs.
    let mut cfg = base_cfg();
    cfg.console.output_capacity = 8192;
    check_refused(cfg, &state, "console.output_capacity");

    // 4. Console input ring capacity differs.
    let mut cfg = base_cfg();
    cfg.console.input_capacity = 8192;
    check_refused(cfg, &state, "console.input_capacity");

    // 4b. Console receive queue size differs.
    let mut cfg = base_cfg();
    cfg.console.input_queue_size = console::DEFAULT_INPUT_QUEUE_SIZE * 2;
    check_refused(cfg, &state, "console.input_queue_size");

    // 5. Root disk missing when snapshot had one.
    let mut cfg = base_cfg();
    cfg.root_disk = None;
    check_refused(cfg, &state, "root_disk");

    // 6. Root disk sector count differs.
    let bigger_disk = Arc::new(make_pattern_disk(32));
    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&bigger_disk, true, 64));
    check_refused(cfg, &state, "root_disk.sectors");

    // 7. Root disk read-only flag differs.
    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&guest.disk, false, 64));
    check_refused(cfg, &state, "root_disk.read_only");

    // 8. Root disk queue size differs.
    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&guest.disk, true, 32));
    check_refused(cfg, &state, "root_disk.queue_size");

    // 9. Platform config vCPU count tampered to disagree with machine config.
    let bounds = snapshot_section_bounds(&state);
    let (pc_start, pc_end) = bounds[1];
    assert_eq!(pc_end - pc_start, 13);
    let mut bad_pc_state = state.clone();
    bad_pc_state[pc_start + 8..pc_start + 12].copy_from_slice(&1u32.to_le_bytes());
    check_refused(base_cfg(), &bad_pc_state, "platform_config.vcpus");

    // 10. Root disk attached when snapshot had none.
    let spin_elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
    let mut no_disk_m = X86_64Machine::start(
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
        &mut Cursor::new(spin_elf),
    )
    .expect("start no-disk machine");
    no_disk_m.pause().expect("pause no-disk machine");
    let no_disk_state = no_disk_m.save_state().expect("save no-disk state");
    assert_eq!(no_disk_m.stop(), MachineExit::Stopped);
    drop(no_disk_m);
    check_refused(base_cfg(), &no_disk_state, "root_disk");

    // 11. Non-guest host configuration (`extra_cmdline` and `output_capacity`) may differ.
    let mut different_host_cfg = base_cfg();
    different_host_cfg.extra_cmdline = String::from("completely=different");
    different_host_cfg.output_capacity = 65536;
    let mut restored = X86_64Machine::restore(different_host_cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with differing extra_cmdline and output_capacity must succeed")
        .start()
        .expect("start restored machine");
    assert_eq!(restored.stop(), MachineExit::Stopped);
}

#[test]
fn restore_refuses_a_machine_that_has_run_and_survives_corrupt_state() {
    // The RSS bound below is process-wide, so the body runs alone in a child of this binary.
    const HELPER_ENV: &str = "RVISOR_VIVID_CORRUPT_STATE_HELPER";
    const HELPER_DEADLINE: Duration = Duration::from_secs(120);
    if std::env::var_os(HELPER_ENV).is_none() {
        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "snapshot_controls::restore_refuses_a_machine_that_has_run_and_survives_corrupt_state",
                "--test-threads=1",
                "--nocapture",
            ])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn isolated helper");
        let mut guard = ChildGuard(Some(child));
        let deadline = Instant::now() + HELPER_DEADLINE;
        let status = loop {
            let child = guard.0.as_mut().expect("child");
            if let Some(status) = child.try_wait().expect("try_wait") {
                guard.0 = None;
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "isolated corrupt-state helper timed out"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "isolated corrupt-state helper: {status}");
        return;
    }

    let Some(con_irq_line) = query_irq_line(0) else {
        return;
    };
    let Some(blk_irq_line) = query_irq_line(1) else {
        return;
    };

    // Part 1: restoring into a KVM machine whose vCPUs have already run is refused.
    {
        let kvm = Kvm::open().expect("open /dev/kvm");
        let used = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("build used machine");
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let reg = host.alloc_backing(2 * 1024 * 1024).expect("alloc backing");
        let ram = Arc::new(GuestRam::map(&registry, reg.id).expect("map ram"));
        let _ = host.release_region(reg.id);
        used.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        ram.write(0x2000, &[0xe6, 0x80])
            .expect("write out 0x80, al");
        X86_64::set_boot_state(
            &used,
            &X86_64BootState {
                rip: 0x2000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");
        let exit = used.vcpus[0].run().expect("run vcpu once");
        assert!(matches!(exit, VmExit::Pio { port: 0x80, .. }));
        assert!(used.vcpus[0].has_run());
        assert_eq!(used.vcpus[0].settle().expect("settle"), None);

        let mut isa = Vec::new();
        X86_64::save(&used, &mut isa).expect("save ISA state from settled used machine");
        assert_eq!(
            X86_64::restore(&used, &isa),
            Err(PlatformError::InvalidArgument),
            "restore into a machine whose vCPU has already run must be refused"
        );

        // Same ISA blob restores cleanly into a fresh unrun machine.
        let fresh = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
            .expect("build fresh machine");
        X86_64::restore(&fresh, &isa).expect("restore into fresh unrun machine must succeed");
    }

    // Part 2: build a real active 2-vCPU snapshot with console + block + 8250 state.
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
    let guest =
        build_snapshot_round_trip_guest_elf(con_base, con_irq_line, blk_base, blk_irq_line, 16);

    let deadline = Instant::now() + FAULT_DEADLINE;
    let mut machine = X86_64Machine::start(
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
            root_disk: Some(make_block(&guest.disk, true, 16)),
            output_capacity: 8192,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(guest.elf),
    )
    .expect("start guest for corrupt-state tests");

    while read_guest_u64(&machine, guest.pending_irq_armed_addr) == 0 {
        assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(machine.write_console_input(b"G"), 1);
    while read_guest_u64(&machine, guest.blk_reads_done_addr) < 2 {
        assert!(
            Instant::now() < deadline,
            "guest did not complete 2 block reads"
        );
        thread::sleep(Duration::from_millis(1));
    }
    machine.pause().expect("pause guest");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(make_block(&guest.disk, true, 16)),
        output_capacity: 8192,
        agent_channel: None,
        extra: Default::default(),
    };

    // 2a. Every truncation length 0..state.len() is refused without panic.
    for cut in 0..state.len() {
        let mut reader = CountingReader::new(&ram);
        let res = X86_64Machine::restore(make_cfg(), &state[..cut], &mut reader);
        assert!(
            matches!(res, Err(Error::SnapshotTruncated)),
            "truncation at {cut}/{} was not refused with SnapshotTruncated",
            state.len()
        );
        assert_eq!(reader.bytes_read, 0);
    }

    // 2b. Unknown versions, bad magic, trailing byte, and truncated RAM stream are refused.
    for ver in [0u32, 1, 2, 3, 5, 99, u32::MAX] {
        let mut bad_ver = state.clone();
        bad_ver[8..12].copy_from_slice(&ver.to_le_bytes());
        assert!(matches!(
            X86_64Machine::restore(make_cfg(), &bad_ver, &mut Cursor::new(&ram)),
            Err(Error::SnapshotUnsupportedVersion(v)) if v == ver
        ));
    }
    let mut bad_magic = state.clone();
    bad_magic[0] ^= 0xff;
    assert!(matches!(
        X86_64Machine::restore(make_cfg(), &bad_magic, &mut Cursor::new(&ram)),
        Err(Error::SnapshotBadMagic)
    ));
    let mut trailing = state.clone();
    trailing.push(0);
    assert!(matches!(
        X86_64Machine::restore(make_cfg(), &trailing, &mut Cursor::new(&ram)),
        Err(Error::SnapshotMalformed(_))
    ));
    assert!(matches!(
        X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram[..ram.len() / 2])),
        Err(Error::Io(_))
    ));

    // Warm allocator caches with one clean restore/run/drop before sampling RSS.
    {
        let mut warm = X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram))
            .expect("warm restore")
            .start()
            .expect("warm start");
        let _ = warm.wait_exit(Instant::now() + Duration::from_millis(5));
        let _ = warm.stop();
    }
    let rss_before = read_self_rss_bytes();

    // 2c. Every single-byte change across the entire device-state section, tried with 3 values.
    let bounds = snapshot_section_bounds(&state);
    let (dev_start, dev_end) = bounds[3];
    assert!(dev_end > dev_start);

    let mut refused_count = 0usize;
    let mut accepted_count = 0usize;
    for pos in dev_start..dev_end {
        let orig = state[pos];
        for mutated in [orig ^ 0x01, orig ^ 0x80, orig ^ 0xff] {
            let mut tampered = state.clone();
            tampered[pos] = mutated;
            match X86_64Machine::restore(make_cfg(), &tampered, &mut Cursor::new(&ram)) {
                Err(_) => {
                    refused_count += 1;
                }
                Ok(prepared) => {
                    accepted_count += 1;
                    let mut m = prepared.start().expect("start accepted mutated machine");
                    let _ = m.wait_exit(Instant::now() + Duration::from_millis(6));
                    let _ = m.stop();
                    assert!(
                        m.console_output().snapshot().len() <= m.console_output().capacity(),
                        "console output exceeded cap for byte {pos} -> {mutated:#04x}"
                    );
                    assert!(
                        m.serial_output().snapshot().len() <= m.serial_output().capacity(),
                        "serial output exceeded cap for byte {pos} -> {mutated:#04x}"
                    );
                }
            }
        }
    }
    assert!(
        refused_count > 0,
        "expected most single-byte mutations to be refused"
    );
    assert!(
        accepted_count > 0,
        "expected some benign single-byte mutations (e.g. 8250 SCR/DLL) to restore and run"
    );

    let rss_after = read_self_rss_bytes();
    let rss_growth = rss_after.saturating_sub(rss_before);
    assert!(
        rss_growth < 64 * 1024 * 1024,
        "monitor RSS grew by {} bytes across {} corrupt-state restores",
        rss_growth,
        (dev_end - dev_start) * 3
    );
}
