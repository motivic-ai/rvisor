use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_vivid::Error;
use rvisor_vivid::agent_channel::AgentChannelConfig;
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::x86_64::{MachineConfig, MachineExit, X86_64Machine};

use crate::helpers::{
    ChildGuard, GUEST_RAM_BYTES, IO_DEADLINE, MIN_RAM_BYTES, MachineGuard, assert_bytes_eq,
    backpressure_64k_copies, boot_fixture, boot_fixture_with_disks, console_config,
    guest_create_tagged_64k, host_rx_pattern, kvm_available, locate_fixture, minimal_hlt_elf,
    open_hvc1_raw_fd3, read_exact_deadline, repeat_tagged_64k, sha256_hex, tagged_64k_pattern,
    wait_console_needle, write_all_console_input, write_all_deadline,
};

// ---------------------------------------------------------------------------
// Test 4a: Clean ends (embedder close during guest write; stop during blocked read).
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_ends_cleanly_on_peer_close_and_machine_stop() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    // Case A: machine stops while embedder is blocked in a read -> returns EOF within deadline.
    {
        let (_tmp, mut machine, sock) = boot_fixture(
            &vmlinux,
            &rootfs,
            Some(AgentChannelConfig::default()),
            "end-stop",
        );
        let mut sock = sock.expect("agent socket");
        let mut sock_for_write = sock.try_clone().expect("clone agent socket");
        let deadline = Instant::now() + IO_DEADLINE;
        open_hvc1_raw_fd3(machine.as_mut(), deadline);

        let reader = thread::spawn(move || {
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .expect("set_read_timeout");
            let mut buf = [0u8; 64];
            sock.read(&mut buf)
        });
        thread::sleep(Duration::from_millis(150));

        // Stop without dropping the machine, so that the end of file below comes from the stop.
        assert_eq!(machine.as_mut().stop(), MachineExit::Stopped);
        let res = reader.join().expect("reader thread joined");
        assert_eq!(
            res.expect("read must return Ok(0) on stop"),
            0,
            "blocked embedder read must return EOF on machine stop"
        );
        assert!(
            sock_for_write.write(b"after-stop").is_err(),
            "embedder write must fail after machine stop"
        );
    }

    // Case B: embedder closes while guest writes > socket buffer -> guest does not hang and hvc0
    // keeps answering.
    {
        let (_tmp, mut machine, sock) = boot_fixture(
            &vmlinux,
            &rootfs,
            Some(AgentChannelConfig::default()),
            "end-close",
        );
        let sock = sock.expect("agent socket");
        let deadline = Instant::now() + IO_DEADLINE;
        open_hvc1_raw_fd3(machine.as_mut(), deadline);
        guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);
        let copies = backpressure_64k_copies();

        let tx_cmd = format!(
            "(echo \"CLOSE_TX\"\"_START\"; i=0; while [ $i -lt {copies} ]; do cat /tmp/tx64k; i=$((i+1)); done >&3; echo \"GUEST_TX\"\"_UNBLOCKED\") &\n"
        );
        write_all_console_input(
            machine.as_mut(),
            tx_cmd.as_bytes(),
            deadline,
            "tx before close",
        );
        wait_console_needle(
            machine.as_mut(),
            b"CLOSE_TX_START",
            deadline,
            "tx before close start",
        );
        thread::sleep(Duration::from_millis(250));

        // Drop the embedder's end while guest is blocked writing.
        drop(sock);

        wait_console_needle(
            machine.as_mut(),
            b"GUEST_TX_UNBLOCKED",
            deadline,
            "guest unblocked after embedder close",
        );
        write_all_console_input(
            machine.as_mut(),
            b"echo \"HVC0_STILL\"\"_ALIVE\"\n",
            deadline,
            "hvc0 after peer close",
        );
        wait_console_needle(
            machine.as_mut(),
            b"HVC0_STILL_ALIVE",
            deadline,
            "hvc0 after peer close",
        );
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }
}

// ---------------------------------------------------------------------------
// Test 4b: 20 start-and-stop cycles in an isolated child with zero leaks.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_20_start_stop_cycles_no_thread_or_fd_leak() {
    const HELPER_ENV: &str = "RVISOR_VIVID_AGENT_LEAK_HELPER";
    const DEADLINE_SECS: u64 = 60;

    if std::env::var_os(HELPER_ENV).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let child = Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "lifecycle::agent_channel_20_start_stop_cycles_no_thread_or_fd_leak",
                "--test-threads=1",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated leak-check helper");
        let mut guard = ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
        let status = loop {
            if let Some(st) = guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                guard.0 = None;
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "isolated leak-check helper timed out after {DEADLINE_SECS}s"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "isolated leak-check helper failed: {status}"
        );
        return;
    }

    if !kvm_available() {
        return;
    }

    let elf = minimal_hlt_elf();
    let count_dir = |path: &str| -> usize {
        fs::read_dir(path)
            .expect("read_dir")
            .filter_map(Result::ok)
            .count()
    };

    let run_cycle = |take_socket: bool| {
        let cfg = MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: None,
            output_capacity: 0,
            agent_channel: Some(AgentChannelConfig::default()),
            extra: Default::default(),
        };
        let mut machine =
            X86_64Machine::start(cfg, &mut Cursor::new(&elf)).expect("start cycle machine");
        let maybe_sock = if take_socket {
            let s = machine.take_agent_channel().expect("take socket");
            Some(s)
        } else {
            None
        };
        assert_eq!(machine.stop(), MachineExit::Stopped);
        if let Some(mut s) = maybe_sock {
            s.set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set_read_timeout");
            let mut b = [0u8; 8];
            assert_eq!(s.read(&mut b).expect("eof after stop"), 0);
        }
        drop(machine);
    };

    // Warmup cycle so one-time process init is settled before counting threads and fds.
    run_cycle(true);

    let tasks_before = count_dir("/proc/self/task");
    let fds_before = count_dir("/proc/self/fd");
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);

    for i in 0..20usize {
        assert!(
            Instant::now() < deadline,
            "20-cycle loop exceeded deadline at iter {i}"
        );
        run_cycle(i % 2 == 0);
    }

    let tasks_after = count_dir("/proc/self/task");
    let fds_after = count_dir("/proc/self/fd");
    assert_eq!(
        tasks_after, tasks_before,
        "thread leak across 20 agent-channel cycles: before={tasks_before}, after={tasks_after}"
    );
    assert_eq!(
        fds_after, fds_before,
        "fd leak across 20 agent-channel cycles: before={fds_before}, after={fds_after}"
    );
}

// ---------------------------------------------------------------------------
// Test 5: Pause and resume keep bytes in both directions without loss/dup.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_pause_resume_preserves_bytes_in_both_directions() {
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
        "pause-resume",
    );
    let mut sock = sock.expect("agent socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);

    let copies = backpressure_64k_copies();
    let expected_tx = repeat_tagged_64k(copies);
    let rx_payload = host_rx_pattern(524_800);
    let rx_sha = sha256_hex(&rx_payload);

    // Start guest TX (> socket buffer so TX holds an in-flight chain across pause) and guest RX.
    let cmd = format!(
        "(echo \"PAUSE_IO\"\"_START\"; i=0; while [ $i -lt {copies} ]; do cat /tmp/tx64k; i=$((i+1)); done >&3 && echo \"PAUSE_TX\"\"_DONE\") &\n\
         (echo \"PAUSE_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        rx_payload.len()
    );
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "start pause io");
    wait_console_needle(
        machine.as_mut(),
        b"PAUSE_IO_START",
        deadline,
        "pause io start",
    );

    // Send first quarter host->guest and wait briefly so guest TX fills the socket and holds an
    // in-flight TX chain before the first pause.
    let q1 = rx_payload.len() / 4;
    let q2 = rx_payload.len() / 2;
    write_all_deadline(&mut sock, &rx_payload[..q1], deadline, "pause rx q1");
    thread::sleep(Duration::from_millis(250));

    // Pause #1 with guest TX backpressured in flight and RX mid-stream.
    machine.as_mut().pause().expect("pause #1");
    // Queue second quarter into the host socket while paused.
    write_all_deadline(&mut sock, &rx_payload[q1..q2], deadline, "pause rx q2");
    thread::sleep(Duration::from_millis(80));
    machine.as_mut().resume();

    // Spawn writer for the second half while reading the first half of TX, then pause #2 mid-stream.
    let mut sock_writer = sock.try_clone().expect("clone sock");
    let rx_tail = rx_payload[q2..].to_vec();
    let writer = thread::spawn(move || {
        write_all_deadline(&mut sock_writer, &rx_tail, deadline, "pause rx tail");
    });

    let mut received = vec![0u8; expected_tx.len()];
    let half = expected_tx.len() / 2;
    read_exact_deadline(
        &mut sock,
        &mut received[..half],
        deadline,
        "pause tx half 1",
    );

    machine.as_mut().pause().expect("pause #2");
    thread::sleep(Duration::from_millis(80));
    machine.as_mut().resume();

    read_exact_deadline(
        &mut sock,
        &mut received[half..],
        deadline,
        "pause tx half 2",
    );
    writer.join().expect("pause writer thread");

    assert_bytes_eq(&received, &expected_tx, "guest->host bytes across pause");
    wait_console_needle(
        machine.as_mut(),
        b"PAUSE_TX_DONE",
        deadline,
        "pause tx done",
    );
    let expected_rx_marker = format!("PAUSE_RX_SHA={rx_sha}");
    wait_console_needle(
        machine.as_mut(),
        expected_rx_marker.as_bytes(),
        deadline,
        "pause rx sha256",
    );

    assert_eq!(machine.stop(), MachineExit::Stopped);
}

// ---------------------------------------------------------------------------
// Test 6: Save and restore with agent channel, in-flight refusal, and the snapshot without a channel.
// ---------------------------------------------------------------------------

#[test]
fn save_and_restore_with_and_without_agent_channel() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    let (tmp_orig, mut orig, sock_orig) = boot_fixture(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "save-restore",
    );
    let mut sock_orig = sock_orig.expect("orig agent socket");
    let deadline = Instant::now() + IO_DEADLINE;
    open_hvc1_raw_fd3(orig.as_mut(), deadline);

    // Pre-save traffic in both directions so virtqueues have non-zero indices.
    let pre_tx = b"pre-save-guest-to-host-0123456789";
    let pre_cmd = format!(
        "(busybox printf '{}' >&3 && echo \"PRE_TX\"\"_OK\") &\n",
        String::from_utf8_lossy(pre_tx)
    );
    write_all_console_input(orig.as_mut(), pre_cmd.as_bytes(), deadline, "pre tx");
    let mut got_pre = vec![0u8; pre_tx.len()];
    read_exact_deadline(&mut sock_orig, &mut got_pre, deadline, "pre tx read");
    assert_bytes_eq(&got_pre, pre_tx, "pre-save tx");
    wait_console_needle(orig.as_mut(), b"PRE_TX_OK", deadline, "pre tx ok");

    let pre_rx = b"pre-save-host-to-guest-abcdef";
    let pre_rx_sha = sha256_hex(pre_rx);
    let pre_rx_cmd = format!(
        "(echo \"PRE_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        pre_rx.len()
    );
    write_all_console_input(orig.as_mut(), pre_rx_cmd.as_bytes(), deadline, "pre rx");
    write_all_deadline(&mut sock_orig, pre_rx, deadline, "pre rx write");
    let pre_rx_marker = format!("PRE_RX_SHA={pre_rx_sha}");
    wait_console_needle(
        orig.as_mut(),
        pre_rx_marker.as_bytes(),
        deadline,
        "pre rx sha",
    );

    // Prepare 64 KiB payload before saving so both the restored VM and the in-flight refusal check
    // can reuse it.
    guest_create_tagged_64k(orig.as_mut(), "/tmp/tx64k", deadline);
    let sync_cmd = "sync && echo \"PRE_SYNC\"\"_OK\"\n";
    write_all_console_input(orig.as_mut(), sync_cmd.as_bytes(), deadline, "pre sync");
    wait_console_needle(orig.as_mut(), b"PRE_SYNC_OK", deadline, "pre sync");

    // Pause quiescent machine and save state + RAM.
    orig.as_mut().pause().expect("pause before save");
    let state = orig.as_ref().save_state().expect("save_state with agent");
    let mut ram = Vec::new();
    orig.as_ref().save_ram(&mut ram).expect("save_ram");

    // Copy the quiescent rootfs snapshot for the restored VM.
    let restored_rootfs_path = tmp_orig.path().join("rootfs-restored.ext4");
    fs::copy(tmp_orig.path().join("rootfs.ext4"), &restored_rootfs_path)
        .expect("copy rootfs for restored vm");

    // Verify save refusal when a TX chain is in flight under backpressure.
    orig.as_mut().resume();
    let copies = backpressure_64k_copies();
    let inflight_cmd = format!(
        "(echo \"INFLIGHT\"\"_START\"; dd if=/dev/zero bs=65536 count={copies} >&3 2>/dev/null; echo \"INFLIGHT\"\"_DONE\") &\n"
    );
    write_all_console_input(
        orig.as_mut(),
        inflight_cmd.as_bytes(),
        deadline,
        "inflight tx",
    );
    wait_console_needle(
        orig.as_mut(),
        b"INFLIGHT_START",
        deadline,
        "inflight tx start",
    );
    thread::sleep(Duration::from_millis(300));
    orig.as_mut().pause().expect("pause with inflight tx");
    let err = orig
        .as_ref()
        .save_state()
        .expect_err("save_state must refuse when agent channel holds an in-flight TX chain");
    assert!(
        matches!(err, Error::SnapshotMalformed(_)),
        "expected SnapshotMalformed for in-flight TX, got {err:?}"
    );
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(sock_orig);

    // Config-mismatch checks on restore.
    let open_restored_block = || {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&restored_rootfs_path)
            .expect("open restored rootfs");
        let b = FileBlockBackend::new(f).expect("FileBlockBackend::new");
        Block::new(Box::new(b) as Box<dyn BlockBackend>, false, 256).expect("Block::new")
    };
    let mismatch_none = X86_64Machine::restore(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: Some(open_restored_block()),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &state,
        &mut Cursor::new(&ram),
    )
    .err()
    .expect("restoring agent-channel snapshot without agent channel must fail");
    assert_eq!(
        mismatch_none,
        Error::SnapshotConfigMismatch {
            field: "agent_channel"
        }
    );

    let mismatch_q = X86_64Machine::restore(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: Some(open_restored_block()),
            output_capacity: 0,
            agent_channel: Some(AgentChannelConfig {
                input_queue_size: 32,
            }),
            extra: Default::default(),
        },
        &state,
        &mut Cursor::new(&ram),
    )
    .err()
    .expect("restoring with mismatched input_queue_size must fail");
    assert_eq!(
        mismatch_q,
        Error::SnapshotConfigMismatch {
            field: "agent_channel.input_queue_size"
        }
    );

    // Restore with matching config and exchange bytes in both directions on the fresh socket.
    let prepared = X86_64Machine::restore(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: Some(open_restored_block()),
            output_capacity: 0,
            agent_channel: Some(AgentChannelConfig::default()),
            extra: Default::default(),
        },
        &state,
        &mut Cursor::new(&ram),
    )
    .expect("restore with agent channel");

    let mut fresh_sock = prepared
        .take_agent_channel()
        .expect("restored machine must hand out a fresh agent channel socket");
    let mut restored = MachineGuard::new(prepared.start().expect("start restored"));

    // Post-restore Guest -> Host (fd 3 is still open in raw mode inside guest memory).
    let expected_tx = tagged_64k_pattern();
    let post_tx_cmd = "(cat /tmp/tx64k >&3 && echo \"RESTORED_TX\"\"_OK\") &\n";
    write_all_console_input(
        restored.as_mut(),
        post_tx_cmd.as_bytes(),
        deadline,
        "restored tx",
    );
    let mut got_tx = vec![0u8; expected_tx.len()];
    read_exact_deadline(
        &mut fresh_sock,
        &mut got_tx,
        deadline,
        "restored guest->host",
    );
    assert_bytes_eq(&got_tx, &expected_tx, "restored guest->host");
    wait_console_needle(
        restored.as_mut(),
        b"RESTORED_TX_OK",
        deadline,
        "restored tx ok",
    );

    // Post-restore Host -> Guest.
    let post_rx = host_rx_pattern(65_600);
    let post_rx_sha = sha256_hex(&post_rx);
    let post_rx_cmd = format!(
        "(echo \"RESTORED_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        post_rx.len()
    );
    write_all_console_input(
        restored.as_mut(),
        post_rx_cmd.as_bytes(),
        deadline,
        "restored rx",
    );
    write_all_deadline(&mut fresh_sock, &post_rx, deadline, "restored host->guest");
    let post_rx_marker = format!("RESTORED_RX_SHA={post_rx_sha}");
    wait_console_needle(
        restored.as_mut(),
        post_rx_marker.as_bytes(),
        deadline,
        "restored rx sha",
    );
    assert_eq!(restored.stop(), MachineExit::Stopped);

    // Snapshot without an agent channel: header, config section bytes, and restore.
    {
        let elf = minimal_hlt_elf();
        let mut plain = MachineGuard::new(
            X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: console_config(),
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(&elf),
            )
            .expect("start plain machine"),
        );
        thread::sleep(Duration::from_millis(20));
        plain.as_mut().pause().expect("pause plain");
        let plain_state = plain.as_ref().save_state().expect("save plain state");
        let mut plain_ram = Vec::new();
        plain
            .as_ref()
            .save_ram(&mut plain_ram)
            .expect("save plain ram");
        assert_eq!(plain.stop(), MachineExit::Stopped);

        // Verify version and 32-byte canonical config section.
        assert_eq!(&plain_state[0..8], b"RVVMDX64");
        assert_eq!(
            u32::from_le_bytes(plain_state[8..12].try_into().expect("ver")),
            4
        );
        let cfg_len = u32::from_le_bytes(plain_state[44..48].try_into().expect("cfg_len")) as usize;
        let mut expected_cfg = Vec::with_capacity(32);
        expected_cfg.extend_from_slice(&MIN_RAM_BYTES.to_le_bytes());
        expected_cfg.push(1u8);
        expected_cfg.extend_from_slice(&(64u64 * 1024).to_le_bytes());
        expected_cfg.extend_from_slice(&4096u64.to_le_bytes());
        expected_cfg.extend_from_slice(&console::DEFAULT_INPUT_QUEUE_SIZE.to_le_bytes());
        expected_cfg.push(0u8); // has_root_disk = false
        expected_cfg.push(0u8); // has_agent_channel = false
        expected_cfg.push(0u8); // extra_disks = 0
        expected_cfg.push(0u8); // mapped = 0
        expected_cfg.push(0u8); // has_net = false
        assert_eq!(cfg_len, expected_cfg.len());
        assert_eq!(&plain_state[48..48 + cfg_len], expected_cfg.as_slice());

        // Restoring the snapshot without agent channel succeeds and has no agent channel.
        let prep = X86_64Machine::restore(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: console_config(),
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &plain_state,
            &mut Cursor::new(&plain_ram),
        )
        .expect("restore plain");
        assert!(prep.take_agent_channel().is_none());
        let mut restored_plain = MachineGuard::new(prep.start().expect("start restored plain"));
        assert_eq!(restored_plain.stop(), MachineExit::Stopped);
    }
}

// ---------------------------------------------------------------------------
// Test 6b: Extra disks come after the channel, which stays the third device.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_keeps_its_slot_ahead_of_extra_disks() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    // Console, root disk, channel and three disks: six devices, every virtio interrupt line
    // the x86-64 machine has. Each disk has its own size for the guest to report.
    let (tmp, mut machine, sock) = boot_fixture_with_disks(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "extra-disks",
        |dir| {
            (1..=3u64)
                .map(|i| {
                    let file = File::create_new(dir.join(format!("extra-{i}.img")))
                        .expect("create extra disk");
                    file.set_len(i * 1024 * 512).expect("size extra disk");
                    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
                    Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256)
                        .expect("Block::new")
                })
                .collect()
        },
    );
    let mut sock = sock.expect("agent channel socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    let cmd = "echo \"SLOTS\"\"=$(cat /sys/bus/virtio/devices/virtio2/device)\
        :$(cat /sys/block/vdb/size):$(cat /sys/block/vdc/size):$(cat /sys/block/vdd/size)\" \
        && echo agent-ping >&3\n";
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "slots");
    wait_console_needle(
        machine.as_mut(),
        b"SLOTS=0x0003:1024:2048:3072",
        deadline,
        "the channel is virtio2 and the disks follow",
    );
    let mut ping = [0u8; 11];
    read_exact_deadline(&mut sock, &mut ping, deadline, "guest->host ping");
    assert_bytes_eq(&ping, b"agent-ping\n", "guest->host ping");

    let cmd = "read -r LINE <&3; echo \"GOT\"\"=$LINE\"\n";
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "guest read");
    write_all_deadline(&mut sock, b"host-ping\n", deadline, "host->guest ping");
    wait_console_needle(
        machine.as_mut(),
        b"GOT=host-ping",
        deadline,
        "host->guest ping",
    );

    // The last disk is the sixth device, on the last interrupt line.
    let cmd = "echo last-$((6*7)) | dd of=/dev/vdd bs=512 seek=3 2>/dev/null; sync; \
        echo \"VDD\"\"=$?\"\n";
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "write vdd");
    wait_console_needle(machine.as_mut(), b"VDD=0", deadline, "write vdd");
    assert_eq!(machine.stop(), MachineExit::Stopped);

    let image = fs::read(tmp.path().join("extra-3.img")).expect("read the last disk");
    assert_bytes_eq(
        &image[3 * 512..3 * 512 + 8],
        b"last-42\n",
        "sector 3 of the last disk",
    );
}
