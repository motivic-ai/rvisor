use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};
use rvisor_vivid::agent_channel::{AgentChannel, AgentChannelConfig};
use rvisor_vivid::console::{RX_QUEUE, TX_QUEUE};
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS,
    STATUS_ACKNOWLEDGE, STATUS_DEVICE_NEEDS_RESET, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK,
};
use rvisor_vivid::queue::VIRTQ_DESC_F_WRITE;
use rvisor_vivid::x86_64::MachineExit;
use rvisor_vivid::{GuestAddress, GuestMemory, Interrupt, MmioTransport};

use crate::helpers::{
    IO_DEADLINE, MachineGuard, assert_bytes_eq, backpressure_64k_copies, boot_fixture,
    guest_create_tagged_64k, host_rx_pattern, kvm_available, locate_fixture, open_hvc1_raw_fd3,
    probe_unix_socket_capacity, read_exact_deadline, repeat_tagged_64k, sha256_hex,
    tagged_64k_pattern, wait_console_needle, write_all_console_input, write_all_deadline,
};

// ---------------------------------------------------------------------------
// Test 1: Both directions, Linux guest (binary-clean, all 256 byte values).
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_both_directions_linux_guest() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    let (_tmp, mut machine, sock) = boot_fixture(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "both-dirs",
    );
    let mut sock = sock.expect("agent channel socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);

    // Guest -> Host: multi-KiB binary pattern containing all 256 byte values.
    let expected_tx = tagged_64k_pattern();
    let tx_cmd = "(cat /tmp/tx64k >&3 && echo \"TX_BOTH\"\"_DONE\") &\n";
    write_all_console_input(machine.as_mut(), tx_cmd.as_bytes(), deadline, "guest tx");

    let mut received = vec![0u8; expected_tx.len()];
    read_exact_deadline(&mut sock, &mut received, deadline, "guest->host 64k");
    assert_bytes_eq(&received, &expected_tx, "guest->host 64k");
    wait_console_needle(machine.as_mut(), b"TX_BOTH_DONE", deadline, "guest tx done");

    // Host -> Guest: multi-KiB binary pattern containing all 256 byte values.
    let rx_payload = host_rx_pattern(65_600);
    let rx_sha = sha256_hex(&rx_payload);
    let rx_cmd = format!(
        "(echo \"RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        rx_payload.len()
    );
    write_all_console_input(machine.as_mut(), rx_cmd.as_bytes(), deadline, "guest rx");

    write_all_deadline(&mut sock, &rx_payload, deadline, "host->guest 64k");
    let expected_marker = format!("RX_SHA={rx_sha}");
    wait_console_needle(
        machine.as_mut(),
        expected_marker.as_bytes(),
        deadline,
        "host->guest sha256",
    );

    assert_eq!(machine.stop(), MachineExit::Stopped);
}

// ---------------------------------------------------------------------------
// Test 2: Backpressure in both directions (no drops, blocks until drained).
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_backpressure_both_directions() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    let (_tmp, mut machine, sock) = boot_fixture(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "backpressure",
    );
    let mut sock = sock.expect("agent channel socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);

    let copies = backpressure_64k_copies();
    let expected_tx = repeat_tagged_64k(copies);

    // Direction 1: Guest -> Host backpressure (> host Unix socket buffer).
    let tx_cmd = format!(
        "(echo \"BP_TX\"\"_START\"; i=0; while [ $i -lt {copies} ]; do cat /tmp/tx64k >&3; i=$((i+1)); echo \"BP_TX\"\"_I\"; done; echo \"BP_TX\"\"_DONE\") &\n"
    );
    write_all_console_input(machine.as_mut(), tx_cmd.as_bytes(), deadline, "bp tx start");
    wait_console_needle(machine.as_mut(), b"BP_TX_START", deadline, "bp tx start");

    // Wait while NOT reading from `sock`. The guest reports each copy it has written: it must
    // stop short of the last one and then make no further progress, rather than drop bytes and
    // reach BP_TX_DONE.
    let copies_written = |machine: &MachineGuard| {
        let snap = machine.as_ref().console_output().snapshot();
        assert!(
            !snap
                .windows(b"BP_TX_DONE".len())
                .any(|w| w == b"BP_TX_DONE"),
            "guest write must block under backpressure before embedder reads"
        );
        snap.windows(b"BP_TX_I".len())
            .filter(|w| *w == b"BP_TX_I")
            .count()
    };
    thread::sleep(Duration::from_millis(400));
    let written_then = copies_written(&machine);
    thread::sleep(Duration::from_millis(300));
    let written_later = copies_written(&machine);
    assert!(written_then < copies, "guest wrote every copy unread");
    assert_eq!(
        written_later, written_then,
        "guest kept writing while the embedder was not reading"
    );

    let mut received = vec![0u8; expected_tx.len()];
    read_exact_deadline(&mut sock, &mut received, deadline, "bp guest->host");
    assert_eq!(
        sha256_hex(&received),
        sha256_hex(&expected_tx),
        "bp guest->host sha256 mismatch"
    );
    assert_bytes_eq(&received, &expected_tx, "bp guest->host");
    wait_console_needle(machine.as_mut(), b"BP_TX_DONE", deadline, "bp tx done");

    // Direction 2: Host -> Guest backpressure (> socket buffer + guest RX ring).
    let rx_payload = host_rx_pattern(expected_tx.len() + 256 * 1024);
    let rx_sha = sha256_hex(&rx_payload);
    let write_done = Arc::new(AtomicBool::new(false));
    let write_done_bg = Arc::clone(&write_done);
    let mut sock_writer = sock.try_clone().expect("clone agent socket");
    let rx_payload_bg = rx_payload.clone();
    let writer = thread::spawn(move || {
        write_all_deadline(&mut sock_writer, &rx_payload_bg, deadline, "bp host->guest");
        write_done_bg.store(true, Ordering::Release);
    });

    // Give the writer time to fill the socket and RX ring while the guest is not reading hvc1.
    thread::sleep(Duration::from_millis(300));
    assert!(
        !write_done.load(Ordering::Acquire),
        "host write must block under backpressure before guest reads /dev/hvc1"
    );

    let rx_cmd = format!(
        "echo \"BP_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)\n",
        rx_payload.len()
    );
    write_all_console_input(machine.as_mut(), rx_cmd.as_bytes(), deadline, "bp guest rx");
    let expected_rx_marker = format!("BP_RX_SHA={rx_sha}");
    wait_console_needle(
        machine.as_mut(),
        expected_rx_marker.as_bytes(),
        deadline,
        "bp host->guest sha256",
    );
    writer.join().expect("host writer thread");
    assert!(write_done.load(Ordering::Acquire));

    assert_eq!(machine.stop(), MachineExit::Stopped);
}

// ---------------------------------------------------------------------------
// Test 3: hvc0 is untouched with channel present, and disabled has no hvc1.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_hvc0_untouched_and_disabled_has_no_hvc1() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    // With agent channel enabled: hvc0 works and /dev/hvc1 opens cleanly.
    {
        let (_tmp, mut machine, sock) = boot_fixture(
            &vmlinux,
            &rootfs,
            Some(AgentChannelConfig::default()),
            "hvc0-with",
        );
        assert!(sock.is_some());
        assert_eq!(
            machine
                .as_ref()
                .cmdline()
                .matches("virtio_mmio.device=")
                .count(),
            3,
            "expected 3 virtio-mmio devices (console, root disk, agent channel)"
        );
        let deadline = Instant::now() + IO_DEADLINE;
        let cmd = "echo HVC0_WORKS_$((6*7)) && (: < /dev/hvc1) && ls /sys/bus/virtio/devices/virtio2 >/dev/null && echo \"HAS_HVC1\"\"_OK\"\n";
        write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "check hvc1");
        wait_console_needle(machine.as_mut(), b"HVC0_WORKS_42", deadline, "hvc0 works");
        wait_console_needle(machine.as_mut(), b"HAS_HVC1_OK", deadline, "has hvc1");
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }

    // Without agent channel: hvc0 works, there is no second virtio console device in sysfs, and
    // opening `/dev/hvc1` fails (Linux's `hvc_driver` pre-populates `/dev/hvc0..7` in devtmpfs
    // without `TTY_DRIVER_DYNAMIC_DEV`, so the node exists but open returns ENODEV).
    {
        let (_tmp, mut machine, sock) = boot_fixture(&vmlinux, &rootfs, None, "hvc0-without");
        assert!(sock.is_none());
        assert_eq!(
            machine
                .as_ref()
                .cmdline()
                .matches("virtio_mmio.device=")
                .count(),
            2,
            "expected 2 virtio-mmio devices without agent channel"
        );
        let deadline = Instant::now() + IO_DEADLINE;
        let cmd = "echo \"HVC0_PLAIN\"\"_OK\" && \
                   ((: < /dev/hvc1) 2>/dev/null && echo \"UNEXPECTED\"\"_OPEN\" || echo \"NO_HVC1\"\"_OPEN_OK\") && \
                   (ls /sys/bus/virtio/devices/virtio2 2>/dev/null && echo \"UNEXPECTED\"\"_V2\" || echo \"NO_V2\"\"_OK\")\n";
        write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "check no hvc1");
        wait_console_needle(machine.as_mut(), b"HVC0_PLAIN_OK", deadline, "hvc0 plain");
        wait_console_needle(
            machine.as_mut(),
            b"NO_HVC1_OPEN_OK",
            deadline,
            "no hvc1 open",
        );
        wait_console_needle(machine.as_mut(), b"NO_V2_OK", deadline, "no virtio2");
        let snap = machine.as_ref().console_output().snapshot();
        assert!(
            !snap
                .windows(b"UNEXPECTED_OPEN".len())
                .any(|w| w == b"UNEXPECTED_OPEN"),
            "opening /dev/hvc1 must fail when agent channel is disabled"
        );
        assert!(
            !snap
                .windows(b"UNEXPECTED_V2".len())
                .any(|w| w == b"UNEXPECTED_V2"),
            "virtio2 must not exist when agent channel is disabled"
        );
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }
}

// ---------------------------------------------------------------------------
// Test 7: Unit test of AgentChannel against hand-built virtqueues.
// ---------------------------------------------------------------------------

struct DummyIrq(AtomicUsize);

impl Interrupt for DummyIrq {
    fn signal_used_queue(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    fn signal_config_change(&self) {}
}

fn make_test_mem() -> GuestMemory {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let reg = host.alloc_backing(256 * 1024).expect("alloc_backing");
    let ram = GuestRam::map(&registry, reg.id).expect("GuestRam::map");
    let _ = host.release_region(reg.id);
    GuestMemory::new(vec![(GuestAddress(0x1000_0000), Arc::new(ram))]).expect("GuestMemory::new")
}

fn mmio_write_u32(t: &mut MmioTransport, offset: u64, val: u32, mem: &GuestMemory, irq: &DummyIrq) {
    t.write(offset, &val.to_le_bytes(), mem, irq);
}

fn mmio_read_u32(t: &mut MmioTransport, offset: u64) -> u32 {
    let mut b = [0u8; 4];
    t.read(offset, &mut b);
    u32::from_le_bytes(b)
}

fn setup_agent_transport(mem: &GuestMemory, irq: &DummyIrq) -> (MmioTransport, UnixStream) {
    const RAM_BASE: u64 = 0x1000_0000;
    let (dev, peer) = AgentChannel::pair(16).expect("AgentChannel::pair");
    let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, mem, irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        mem,
        irq,
    );
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, mem, irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 1, mem, irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        mem,
        irq,
    );
    for (q_idx, desc, avail, used) in [
        (
            RX_QUEUE as u32,
            RAM_BASE + 0x1000,
            RAM_BASE + 0x2000,
            RAM_BASE + 0x3000,
        ),
        (
            TX_QUEUE as u32,
            RAM_BASE + 0x4000,
            RAM_BASE + 0x5000,
            RAM_BASE + 0x6000,
        ),
    ] {
        mmio_write_u32(&mut t, REG_QUEUE_SEL, q_idx, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_NUM, 16, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32, mem, irq);
        mmio_write_u32(
            &mut t,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
            mem,
            irq,
        );
        mmio_write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_READY, 1, mem, irq);
    }
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        mem,
        irq,
    );
    assert!(t.is_active());
    (t, peer)
}

fn write_desc(mem: &GuestMemory, table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    raw[12..14].copy_from_slice(&flags.to_le_bytes());
    raw[14..16].copy_from_slice(&next.to_le_bytes());
    mem.write(GuestAddress(table + u64::from(idx) * 16), &raw)
        .expect("write desc");
}

fn push_avail(mem: &GuestMemory, avail: u64, q_size: u16, head: u16, next_avail: &mut u16) {
    let slot = *next_avail % q_size;
    mem.write(
        GuestAddress(avail + 4 + u64::from(slot) * 2),
        &head.to_le_bytes(),
    )
    .expect("write avail ring");
    *next_avail = next_avail.wrapping_add(1);
    mem.write(GuestAddress(avail + 2), &next_avail.to_le_bytes())
        .expect("write avail idx");
}

fn read_used_idx(mem: &GuestMemory, used: u64) -> u16 {
    let mut b = [0u8; 2];
    mem.read(GuestAddress(used + 2), &mut b)
        .expect("read used idx");
    u16::from_le_bytes(b)
}

#[test]
fn agent_channel_virtqueue_unit_edge_cases() {
    const RAM_BASE: u64 = 0x1000_0000;
    const RX_DESC: u64 = RAM_BASE + 0x1000;
    const RX_AVAIL: u64 = RAM_BASE + 0x2000;
    const RX_USED: u64 = RAM_BASE + 0x3000;
    const TX_DESC: u64 = RAM_BASE + 0x4000;
    const TX_AVAIL: u64 = RAM_BASE + 0x5000;
    const TX_USED: u64 = RAM_BASE + 0x6000;
    const DATA_BUF: u64 = RAM_BASE + 0x1_0000;

    // 1. Writable descriptor on TX queue (should be readable) faults the device.
    {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, mut peer) = setup_agent_transport(&mem, &irq);
        let mut tx_avail = 0u16;
        write_desc(&mem, TX_DESC, 0, DATA_BUF, 16, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, TX_AVAIL, 16, 0, &mut tx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);

        assert!(!t.is_active());
        assert_ne!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );
        peer.set_nonblocking(true).expect("nonblocking");
        let mut b = [0u8; 8];
        assert_eq!(
            peer.read(&mut b).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    // 2. Readable descriptor on RX queue (should be writable) faults the device.
    {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, mut peer) = setup_agent_transport(&mem, &irq);
        peer.write_all(b"hello").expect("peer write");
        let mut rx_avail = 0u16;
        write_desc(&mem, RX_DESC, 0, DATA_BUF, 16, 0, 0);
        push_avail(&mem, RX_AVAIL, 16, 0, &mut rx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);

        assert!(!t.is_active());
        assert_ne!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );
    }

    // 3. Zero-length buffers on TX and RX fault cleanly without panicking.
    for is_tx in [true, false] {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, mut peer) = setup_agent_transport(&mem, &irq);
        if !is_tx {
            peer.write_all(b"x").expect("peer write");
        }
        let mut avail = 0u16;
        if is_tx {
            write_desc(&mem, TX_DESC, 0, DATA_BUF, 0, 0, 0);
            push_avail(&mem, TX_AVAIL, 16, 0, &mut avail);
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
        } else {
            write_desc(&mem, RX_DESC, 0, DATA_BUF, 0, VIRTQ_DESC_F_WRITE, 0);
            push_avail(&mem, RX_AVAIL, 16, 0, &mut avail);
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);
        }
        assert!(!t.is_active());
        assert_ne!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );
    }

    // 4. Peer closed while idle and while a TX chain is stalled under backpressure.
    {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, peer) = setup_agent_transport(&mem, &irq);

        // Fill the socket until TX stalls with a pending chain.
        let payload = vec![0x5au8; 4096];
        mem.write(GuestAddress(DATA_BUF), &payload)
            .expect("write payload");
        let max_chunks = (probe_unix_socket_capacity() / 4096) * 4 + 64;
        let mut tx_avail = 0u16;
        let mut stalled = false;
        for _ in 0..max_chunks {
            let used_before = read_used_idx(&mem, TX_USED);
            write_desc(&mem, TX_DESC, 0, DATA_BUF, 4096, 0, 0);
            push_avail(&mem, TX_AVAIL, 16, 0, &mut tx_avail);
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
            if read_used_idx(&mem, TX_USED) == used_before {
                stalled = true;
                break;
            }
        }
        assert!(stalled, "TX must stall when peer does not read");
        assert!(read_used_idx(&mem, TX_USED) < tx_avail);

        // Close the peer while the TX chain is stalled; host_event must complete and discard it.
        drop(peer);
        let _ = t.host_event(&mem, &irq);
        assert_eq!(read_used_idx(&mem, TX_USED), tx_avail);
        assert!(t.is_active());
        assert_eq!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );

        // Subsequent TX after peer close completes immediately without stalling or faulting.
        write_desc(&mem, TX_DESC, 0, DATA_BUF, 64, 0, 0);
        push_avail(&mem, TX_AVAIL, 16, 0, &mut tx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
        assert_eq!(read_used_idx(&mem, TX_USED), tx_avail);
        assert!(t.is_active());

        // Posting an RX buffer after peer close observes EOF without faulting or consuming buffer.
        let mut rx_avail = 0u16;
        write_desc(&mem, RX_DESC, 0, DATA_BUF, 64, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, RX_AVAIL, 16, 0, &mut rx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);
        assert_eq!(read_used_idx(&mem, RX_USED), 0);
        assert!(t.is_active());
    }
}
