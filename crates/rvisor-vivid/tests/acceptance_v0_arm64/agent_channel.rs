use crate::helpers::{
    GUEST_RAM_BYTES, LINUX_BOOT_DEADLINE, LINUX_CMD_DEADLINE, copy_rootfs, kvm_available,
    locate_fixture, wait_prompt_after, write_all_console_input,
};
use rvisor_vivid::arm64::{
    AgentChannelConfig, Arm64Machine, ConsoleConfig, MachineConfig, MachineExit,
};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use std::fs::File;
use std::io::{Read, Write};
use std::time::Instant;

// ---------------------------------------------------------------------------
// Agent channel: a second virtio console in a Linux guest
// ---------------------------------------------------------------------------

#[test]
fn linux_agent_channel_is_a_second_console_carrying_bytes_both_ways() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "agent-channel");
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
            agent_channel: Some(AgentChannelConfig::default()),
            extra: Default::default(),
        },
        &mut kernel,
    )
    .expect("Arm64Machine::start (agent channel)");
    let mut sock = machine.take_agent_channel().expect("agent channel socket");
    assert!(machine.take_agent_channel().is_none());
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );

    // The typed commands spell each marker with a break, so only their output matches.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"[ \"$(cat /sys/bus/virtio/devices/virtio2/device)\" = 0x0003 ] && \
          exec 3<>/dev/hvc1 && stty raw -echo <&3 && echo \"HVC1\"\"_OPEN\"\n",
        deadline,
    );
    wait_prompt_after(&mut machine, b"HVC1_OPEN", deadline, "opening /dev/hvc1");

    write_all_console_input(&machine, b"echo from-guest-$((6*7)) >&3\n", deadline);
    sock.set_read_timeout(Some(LINUX_CMD_DEADLINE))
        .expect("set_read_timeout");
    let mut got = [0u8; 14];
    if let Err(err) = sock.read_exact(&mut got) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!("guest to host read failed: {err} (exit={exit:?})\n--- hvc0 ---\n{hvc}");
    }
    assert_eq!(&got, b"from-guest-42\n");

    write_all_console_input(&machine, b"echo \"GOT\"\"=$(head -c 12 <&3)\"\n", deadline);
    sock.write_all(b"from-host-77")
        .expect("host to guest write");
    wait_prompt_after(&mut machine, b"GOT=from-host-77", deadline, "host to guest");

    assert_eq!(machine.stop(), MachineExit::Stopped);
    eprintln!("arm64 vivid agent channel completed in {:?}", t0.elapsed());
}
