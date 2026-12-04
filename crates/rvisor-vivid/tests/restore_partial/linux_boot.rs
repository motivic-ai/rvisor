use core::sync::atomic::{AtomicUsize, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};

use crate::helpers::*;

fn output_tail(bytes: &[u8]) -> String {
    const MAX_TAIL: usize = 4096;
    let start = bytes.len().saturating_sub(MAX_TAIL);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn write_console_all(machine: &mut X86_64Machine, bytes: &[u8], deadline: Instant, ctx: &str) {
    let mut sent = 0usize;
    while sent < bytes.len() {
        let n = machine.write_console_input(&bytes[sent..]);
        if n > 0 {
            sent += n;
        } else {
            if Instant::now() >= deadline {
                let hvc = output_tail(&machine.console_output().snapshot());
                let ser = output_tail(&machine.serial_output().snapshot());
                let exit = machine.stop();
                panic!(
                    "timed out queuing console input ({ctx}) after {sent}/{} bytes \
                     (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}",
                    bytes.len()
                );
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn wait_console_after(
    machine: &mut X86_64Machine,
    marker: &[u8],
    needle: &[u8],
    deadline: Instant,
    ctx: &str,
) {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        if let Some(pos) = snap.windows(marker.len()).position(|w| w == marker) {
            let tail = &snap[pos + marker.len()..];
            if tail.windows(needle.len()).any(|w| w == needle) {
                return;
            }
        }
        if Instant::now() >= deadline {
            let hvc = output_tail(&snap);
            let ser = output_tail(&machine.serial_output().snapshot());
            let exit = machine.stop();
            panic!(
                "timed out waiting for prompt after {ctx} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_console_line(
    machine: &mut X86_64Machine,
    prefix: &str,
    suffix: &str,
    deadline: Instant,
    ctx: &str,
) -> String {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        let text = String::from_utf8_lossy(&snap);
        for raw_line in text.split('\n') {
            let line = raw_line.trim_end_matches('\r');
            if let Some(start) = line.find(prefix) {
                let rest = &line[start..];
                if let Some(end) = rest.find(suffix) {
                    return rest[..end + suffix.len()].to_owned();
                }
            }
        }
        if Instant::now() >= deadline {
            let hvc = output_tail(&snap);
            let ser = output_tail(&machine.serial_output().snapshot());
            let exit = machine.stop();
            panic!(
                "timed out waiting for {ctx} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn linux_restore_config(disk_file: File, vcpus: u8, cmdline: &str) -> MachineConfig {
    let backend = FileBlockBackend::new(disk_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    MachineConfig {
        ram_bytes: GUEST_RAM_BYTES,
        vcpus,
        initrd: None,
        extra_cmdline: cmdline.into(),
        console: ConsoleConfig {
            output_capacity: 64 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(block),
        output_capacity: 0,
        agent_channel: None,
        extra: Default::default(),
    }
}

/// KVM's system-time setter maps the page at once at Linux 6.1 and 7.0 and defers it to the
/// vCPU's next run at 5.15. Below 6.1 the test checks a subset, whatever that kernel does.
fn kvm_maps_system_time_at_restore() -> bool {
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse::<u32>().unwrap_or(0));
    (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0)) >= (6, 1)
}

fn check_restore_touched_ranges(vcpus: u8, no_kvmclock: bool) {
    if !require_kvm() {
        return;
    }
    let Some((kernel, rootfs)) = locate_fixture() else {
        return;
    };
    let tmp = TempDir::new("touched-ranges");
    let disk = tmp.path().join("rootfs.ext4");
    fs::copy(rootfs, &disk).unwrap();
    let config = || {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .unwrap();
        let mut cfg = linux_restore_config(
            file,
            vcpus,
            if no_kvmclock {
                "init=/sbin/vivid-init no-kvmclock"
            } else {
                "init=/sbin/vivid-init"
            },
        );
        cfg.agent_channel = Some(Default::default());
        cfg
    };
    let mut machine =
        StopOnDrop(X86_64Machine::start(config(), &mut File::open(kernel).unwrap()).unwrap());
    wait_console_after(
        &mut machine.0,
        b"VIVID-FIXTURE-READY",
        b"# ",
        Instant::now() + BOOT_DEADLINE,
        "boot",
    );
    machine.0.pause().unwrap();
    let state = machine.0.save_state().unwrap();
    let ram = tmp.path().join("ram");
    machine
        .0
        .save_ram(&mut File::create(&ram).unwrap())
        .unwrap();
    drop(machine);

    let ranges = X86_64Machine::restore_touched_ranges(&state).unwrap();
    if no_kvmclock {
        assert!(ranges.is_empty(), "{ranges:x?}");
    }
    for place in [false, true] {
        let resident = if place { &ranges[..] } else { &[] };
        let mut missing = Vec::new();
        let mut cursor = 0;
        for &(off, len) in resident {
            if cursor < off {
                missing.push((cursor, off - cursor));
            }
            cursor = off + len;
        }
        if cursor < GUEST_RAM_BYTES {
            missing.push((cursor, GUEST_RAM_BYTES - cursor));
        }
        let file = File::open(&ram).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let cb = Arc::clone(&calls);
        let Some(prepared) = restore_partial_or_skip(config(), &state, &missing, |handle| {
            for &(off, len) in resident {
                handle
                    .map_piece(off, file.as_fd(), off, len)
                    .map_err(io::Error::other)?;
            }
            Ok(move |off, len| {
                cb.lock().unwrap().push((off, len));
                handle
                    .map_piece(off, file.as_fd(), off, len)
                    .map_err(io::Error::other)
            })
        }) else {
            return;
        };
        if !place {
            // The resolver supplied only what it was asked for, so the calls are the pages touched.
            let mut touched = calls.lock().unwrap().clone();
            touched.sort_unstable();
            touched.dedup();
            let mut merged: Vec<(u64, u64)> = Vec::new();
            for (off, len) in touched {
                match merged.last_mut() {
                    Some((start, size)) if *start + *size == off => *size += len,
                    _ => merged.push((off, len)),
                }
            }
            if kvm_maps_system_time_at_restore() {
                assert_eq!(merged, ranges, "a restore with every page missing");
            } else {
                eprintln!("this kernel may defer the system-time page: touched {merged:x?}");
                for (off, len) in merged {
                    assert!(
                        ranges.iter().any(|&(o, l)| o <= off && off + len <= o + l),
                        "restore touched {off:#x}+{len:#x} outside {ranges:x?}"
                    );
                }
            }
            continue;
        }
        assert!(calls.lock().unwrap().is_empty(), "resident restore faulted");
        let mut restored = StopOnDrop(prepared.start().unwrap());
        let deadline = Instant::now() + BOOT_DEADLINE;
        write_console_all(
            &mut restored.0,
            b"echo 'RE''PLY:'$(uname -s)':END'\n",
            deadline,
            "restore reply",
        );
        assert_eq!(
            wait_console_line(&mut restored.0, "REPLY:", ":END", deadline, "restore reply"),
            "REPLY:Linux:END"
        );
    }
}

#[test]
fn restore_partial_touched_ranges_linux_one_vcpu() {
    check_restore_touched_ranges(1, false);
}

#[test]
fn restore_partial_touched_ranges_linux_two_vcpus() {
    check_restore_touched_ranges(2, false);
}

#[test]
fn restore_partial_touched_ranges_linux_without_kvmclock() {
    check_restore_touched_ranges(1, true);
    check_restore_touched_ranges(2, true);
}

/// Boots the Linux guest fixture, writes a file in guest memory, saves, restores with the entire
/// RAM image missing and resolved in 256 KiB units via `map_piece`, then runs two commands and
/// reads back the file written before the save.
#[test]
fn restore_partial_whole_image_missing_linux_guest() {
    if !require_kvm() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let tmp = TempDir::new("linux-whole-missing");
    let disk_path = tmp.path().join("rootfs.ext4");
    fs::copy(&rootfs_path, &disk_path).expect("copy rootfs.ext4");
    let ram_path = tmp.path().join("ram.img");

    let make_linux_cfg = |disk_file| linux_restore_config(disk_file, 1, "init=/sbin/vivid-init");

    let disk0 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("open rootfs copy");
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let mut orig = StopOnDrop(
        X86_64Machine::start(make_linux_cfg(disk0), &mut kernel).expect("start Linux guest"),
    );

    let boot_deadline = Instant::now() + BOOT_DEADLINE;
    assert!(
        orig.0.wait_console(b"VIVID-FIXTURE-READY", boot_deadline),
        "Linux guest did not reach VIVID-FIXTURE-READY"
    );
    wait_console_after(
        &mut orig.0,
        b"VIVID-FIXTURE-READY",
        b"# ",
        boot_deadline,
        "boot",
    );

    let prep_deadline = Instant::now() + BOOT_DEADLINE;
    write_console_all(
        &mut orig.0,
        b"echo vivid-partial-secret-4291 > /tmp/before_save.txt\n\
          echo \"WR\"\"OTE:OK:END\"\n",
        prep_deadline,
        "write file before save",
    );
    let wrote_line = wait_console_line(&mut orig.0, "WROTE:", ":END", prep_deadline, "WROTE");
    wait_console_after(
        &mut orig.0,
        wrote_line.as_bytes(),
        b"# ",
        prep_deadline,
        "WROTE",
    );

    orig.0.pause().expect("pause Linux guest");
    let state = orig.0.save_state().expect("save_state Linux");
    {
        let mut f = File::create(&ram_path).expect("create ram.img");
        orig.0.save_ram(&mut f).expect("save_ram Linux");
        f.flush().expect("flush ram.img");
    }
    assert_eq!(orig.0.stop(), MachineExit::Stopped);
    drop(orig);

    let disk1 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("reopen rootfs copy");
    let ram_file = Arc::new(File::open(&ram_path).expect("open ram.img"));
    let ram_cb = Arc::clone(&ram_file);
    let fault_count = Arc::new(AtomicUsize::new(0));
    let fault_count_cb = Arc::clone(&fault_count);
    let missing = [(0u64, GUEST_RAM_BYTES)];

    let Some(prepared) =
        restore_partial_or_skip(make_linux_cfg(disk1), &state, &missing, move |handle| {
            Ok(move |image_offset: u64, _len: u64| {
                fault_count_cb.fetch_add(1, Ordering::Relaxed);
                let unit_start = (image_offset / UNIT_BYTES) * UNIT_BYTES;
                let unit_len = UNIT_BYTES.min(GUEST_RAM_BYTES - unit_start);
                handle
                    .map_piece(unit_start, ram_cb.as_fd(), unit_start, unit_len)
                    .map_err(io::Error::other)
            })
        })
    else {
        return;
    };

    let mut restored = StopOnDrop(prepared.start().expect("start restored Linux"));
    let cmd_deadline = Instant::now() + BOOT_DEADLINE;

    write_console_all(
        &mut restored.0,
        b"echo \"CM\"\"D1:$(uname -s):END\"\n",
        cmd_deadline,
        "first command after partial restore",
    );
    let cmd1 = wait_console_line(&mut restored.0, "CMD1:", ":END", cmd_deadline, "CMD1");
    assert_eq!(cmd1, "CMD1:Linux:END");
    wait_console_after(
        &mut restored.0,
        cmd1.as_bytes(),
        b"# ",
        cmd_deadline,
        "CMD1",
    );

    write_console_all(
        &mut restored.0,
        b"echo \"CM\"\"D2:$(cat /tmp/before_save.txt):END\"\n",
        cmd_deadline,
        "second command reading pre-save file",
    );
    let cmd2 = wait_console_line(&mut restored.0, "CMD2:", ":END", cmd_deadline, "CMD2");
    assert_eq!(cmd2, "CMD2:vivid-partial-secret-4291:END");
    wait_console_after(
        &mut restored.0,
        cmd2.as_bytes(),
        b"# ",
        cmd_deadline,
        "CMD2",
    );

    assert_eq!(restored.0.stop(), MachineExit::Stopped);
    drop(restored);

    let faults = fault_count.load(Ordering::Relaxed);
    assert!(
        faults > 0,
        "whole-missing Linux restore must resolve faults"
    );
    assert!(
        (faults as u64) <= GUEST_RAM_BYTES / UNIT_BYTES,
        "too many resolver calls: {faults}"
    );
}
