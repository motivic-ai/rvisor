use std::fs::{self, File};
use std::io::{self, Write as _};
use std::time::Instant;

use rvisor_protocol::vivid_agent::Client;
use rvisor_protocol::{RuntimeExec, RuntimeExecResult};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
};

use crate::helpers::temp_dir;
use crate::tiny_guest::INITRD_MARKER;
use crate::x86_helpers::*;

fn initrd_init_elf() -> Vec<u8> {
    let base = 0x400000;
    let mut code = Asm64::new();
    code.push(INITRD_MARKER.as_bytes());
    code.push(b"\n");
    let len = code.pos() as u64;
    code.mov_rax_imm64(1); // write(1, marker, len)
    code.mov_rdi_rax();
    code.mov_rsi_imm64(base);
    code.mov_rdx_imm64(len);
    code.push(&[0x0f, 0x05]);
    let wait = code.pos();
    code.mov_rax_imm64(34); // pause()
    code.push(&[0x0f, 0x05]);
    code.jmp_back(wait);

    let segment = ElfPhdrSpec {
        p_offset: 4096,
        p_paddr: base,
        p_filesz: code.pos() as u64,
        p_memsz: code.pos() as u64,
    };
    let mut elf = build_elf64(base + len, &[segment], &[(4096, &code.0)]);
    elf[68..72].copy_from_slice(&5u32.to_le_bytes()); // PT_LOAD flags: read and execute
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

    let tmp = temp_dir("initrd");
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
    let mut machine = X86_64Machine::start(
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
        &mut File::open(kernel).expect("open vmlinux"),
    )
    .expect("boot with initial RAM disk");
    if !machine.wait_console(marker.as_bytes(), Instant::now() + BOOT_DEADLINE) {
        guest_failure(machine, &format!("guest did not print {marker}"));
    }
    assert_eq!(machine.stop(), MachineExit::Stopped);
}

#[test]
fn linux_boots_to_user_space_with_its_root_on_virtio_block() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // Boot 1: 256 MiB, 1 vCPU, wait for VIVID-FIXTURE-READY on the virtio console.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "boot");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

        let t0 = Instant::now();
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
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("X86_64Machine::start");

        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE);
        let elapsed = t0.elapsed();
        if !saw_ready {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest did not print VIVID-FIXTURE-READY on virtio console within \
                 {BOOT_DEADLINE:?} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }
        eprintln!("vivid 1-vCPU boot to VIVID-FIXTURE-READY: {elapsed:?}");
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
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(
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
        .expect("X86_64Machine::start (reboot)");

        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE);
        let exit = machine.wait_exit(Instant::now() + RESET_DEADLINE);
        if !saw_ready || exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "expected VIVID-FIXTURE-READY and MachineExit::Reset \
                 (saw_ready={saw_ready}, exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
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
        eprintln!("vivid 1-vCPU boot+reboot completed in {:?}", t0.elapsed());
    }
}

#[test]
fn every_configured_vcpu_comes_online_in_the_guest() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "smp4");
    let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

    let t0 = Instant::now();
    let mut machine = X86_64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 4,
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
    .expect("X86_64Machine::start (4 vCPUs)");

    // Linux's virtio_console registers hvc0 after SMP bring-up and drops the printk replay
    // because init_port_console calls hvc_alloc before adding the port to pdrvdata.consoles;
    // capture early boot on the 8250 (ttyS0) while keeping hvc0 as /dev/console.
    let saw_smp = machine.wait_serial(b"smp: Brought up 1 node, 4 CPUs", t0 + BOOT_DEADLINE);
    let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE);
    let exit = machine.wait_exit(Instant::now() + RESET_DEADLINE);
    // Without it the guest has no kvm-clock and calibrates against the PIT.
    let saw_kvm = machine.wait_serial(b"Hypervisor detected: KVM", Instant::now());
    if !saw_smp || !saw_ready || !saw_kvm || exit != Some(MachineExit::Reset) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let _ = machine.stop();
        panic!(
            "4-vCPU guest check failed (saw_smp={saw_smp}, saw_ready={saw_ready}, \
             saw_kvm={saw_kvm}, exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
        );
    }
    let counters = machine.exit_counters();
    assert_eq!(
        counters.queue_notify_exits, 0,
        "4-vCPU Linux boot must have zero QueueNotify vCPU exits (counters={counters:?})"
    );
    assert!(
        counters.mmio_exits > 0,
        "4-vCPU Linux boot must have non-zero MMIO exits (counters={counters:?})"
    );
    eprintln!(
        "vivid 4-vCPU boot+SMP+reboot completed in {:?}",
        t0.elapsed()
    );
}

#[test]
fn exec_through_the_agent_channel_returns_output_and_exit_status() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let manifest_path = rootfs_path.with_file_name("MANIFEST");
    let named = std::env::var_os("RVISOR_VIVID_FIXTURE");
    let manifest = match fs::read_to_string(&manifest_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound && named.is_none() => {
            eprintln!(
                "skipping Vivid guest-agent exec test: missing {}",
                manifest_path.display()
            );
            return;
        }
        result => result.expect("read fixture MANIFEST"),
    };
    if !manifest
        .lines()
        .any(|line| line.starts_with("vivid_agent_sha256="))
    {
        assert!(
            named.is_none(),
            "RVISOR_VIVID_FIXTURE is set, but {} has no guest agent",
            manifest_path.display()
        );
        eprintln!("skipping Vivid guest-agent exec test: fixture has no guest agent");
        return;
    }

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "agent-exec");
    let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

    let prepared = X86_64Machine::build(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init rvisor.agent=/dev/hvc1"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: Some(Default::default()),
            extra: Default::default(),
        },
        &mut kernel,
    )
    .expect("X86_64Machine::build");

    let socket = prepared
        .take_agent_channel()
        .expect("agent channel socket must be present");
    socket
        .set_read_timeout(Some(BOOT_DEADLINE))
        .expect("set agent read timeout");
    socket
        .set_write_timeout(Some(BOOT_DEADLINE))
        .expect("set agent write timeout");

    let t0 = Instant::now();
    let mut machine = prepared.start().expect("X86_64Machine::start");

    if !machine.wait_console(b"serving on /dev/hvc1", t0 + BOOT_DEADLINE) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "guest agent did not print 'serving on /dev/hvc1' within \
             {BOOT_DEADLINE:?} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
        );
    }

    let mut client = Client::hello(socket.try_clone().expect("clone agent socket"), socket)
        .expect("agent hello");

    let ok_res = client
        .exec(RuntimeExec {
            argv: vec![String::from("/bin/echo"), String::from("hello-vivid-agent")],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 10_000,
        })
        .expect("exec echo");
    assert_eq!(
        ok_res,
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout: b"hello-vivid-agent\n".to_vec(),
            stderr: Vec::new(),
        }
    );

    let err_res = client
        .exec(RuntimeExec {
            argv: vec![
                String::from("/bin/sh"),
                String::from("-c"),
                String::from("printf out-bytes; printf err-bytes >&2; exit 42"),
            ],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 10_000,
        })
        .expect("exec non-zero");
    assert_eq!(
        err_res,
        RuntimeExecResult::Exited {
            exit_code: 42,
            stdout: b"out-bytes".to_vec(),
            stderr: b"err-bytes".to_vec(),
        }
    );

    let env_res = client
        .exec(RuntimeExec {
            argv: vec![
                String::from("/bin/sh"),
                String::from("-c"),
                String::from("pwd; printf '%s' \"$VIVID_TEST_ENV\""),
            ],
            env: vec![(String::from("VIVID_TEST_ENV"), String::from("ok"))],
            workdir: Some(String::from("/bin")),
            timeout_ms: 10_000,
        })
        .expect("exec env and workdir");
    assert_eq!(
        env_res,
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout: b"/bin\nok".to_vec(),
            stderr: Vec::new(),
        }
    );

    assert_eq!(machine.stop(), MachineExit::Stopped);
}

#[test]
fn linux_console_input_runs_shell_commands_and_reboots() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "console-input");
    let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

    let t0 = Instant::now();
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
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut kernel,
    )
    .expect("X86_64Machine::start (console input)");

    let ready_deadline = t0 + BOOT_DEADLINE;
    if !machine.wait_console(b"VIVID-FIXTURE-READY", ready_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "guest did not print VIVID-FIXTURE-READY within {BOOT_DEADLINE:?} \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
        );
    }

    let cmd_deadline = Instant::now() + BOOT_DEADLINE;
    if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", cmd_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "guest shell prompt did not appear after VIVID-FIXTURE-READY \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
        );
    }

    write_all_console_input(&machine, b"echo vivid-$((6*7))\n", cmd_deadline);
    if !machine.wait_console(b"vivid-42", cmd_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "first shell command did not produce vivid-42 \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
        );
    }

    write_all_console_input(&machine, b"echo sum-$((100+234))\n", cmd_deadline);
    if !machine.wait_console(b"sum-334", cmd_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "second shell command did not produce sum-334 \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
        );
    }

    let reset_deadline = Instant::now() + RESET_DEADLINE;
    write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
    let exit = machine.wait_exit(reset_deadline);
    if exit != Some(MachineExit::Reset) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let _ = machine.stop();
        panic!(
            "shell reboot -f did not produce MachineExit::Reset \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
        );
    }

    let counters = machine.exit_counters();
    assert_eq!(
        counters.queue_notify_exits, 0,
        "Linux console input session must have zero QueueNotify vCPU exits (counters={counters:?})"
    );
    assert!(
        counters.mmio_exits > 0,
        "Linux console input session must have non-zero MMIO exits (counters={counters:?})"
    );
    assert_eq!(machine.write_console_input(b"after-reset\n"), 0);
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
