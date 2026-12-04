use std::fs::{File, OpenOptions};
use std::io::{Seek as _, SeekFrom, Write as _};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};

use crate::x86_helpers::*;

fn output_tail(bytes: &[u8]) -> String {
    const MAX_TAIL: usize = 4096;
    let start = bytes.len().saturating_sub(MAX_TAIL);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

pub(crate) fn write_console_with_tail(
    machine: &mut X86_64Machine,
    bytes: &[u8],
    deadline: Instant,
    context: &str,
) {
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
                    "timed out queuing console input for {context} after {sent}/{} bytes \
                     (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}",
                    bytes.len()
                );
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

pub(crate) fn wait_console_line_containing(
    machine: &mut X86_64Machine,
    prefix: &str,
    suffix: &str,
    deadline: Instant,
    context: &str,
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
                "timed out waiting for {context} (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn wait_prompt_after(
    machine: &mut X86_64Machine,
    marker: &[u8],
    deadline: Instant,
    context: &str,
) {
    if !wait_console_after(machine, marker, b"# ", deadline) {
        let hvc = output_tail(&machine.console_output().snapshot());
        let ser = output_tail(&machine.serial_output().snapshot());
        let exit = machine.stop();
        panic!(
            "timed out waiting for shell prompt after {context} \
             (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
        );
    }
}

fn parse_uptime_cs(s: &str) -> u64 {
    let (sec, frac) = s
        .split_once('.')
        .unwrap_or_else(|| panic!("expected decimal uptime, got {s:?}"));
    let secs: u64 = sec
        .parse()
        .unwrap_or_else(|e| panic!("bad uptime seconds in {s:?}: {e}"));
    let cs: u64 = frac
        .parse()
        .unwrap_or_else(|e| panic!("bad uptime centiseconds in {s:?}: {e}"));
    assert!(frac.len() == 2, "expected 2 fractional digits in {s:?}");
    secs * 100 + cs
}

pub(crate) fn extract_field<'a>(line: &'a str, key: &str) -> &'a str {
    for part in line.split(':') {
        if let Some(val) = part.strip_prefix(key) {
            return val;
        }
    }
    panic!("missing field {key:?} in line {line:?}");
}

#[test]
fn snapshot_and_restore_keep_guest_memory_and_an_open_file_offset() {
    const DOWNTIME: Duration = Duration::from_secs(2);
    const MAX_RESTORE_OVERHEAD_CS: u64 = 150;

    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "linux-snapshot");
    let disk_path = tmp.path().join("rootfs.ext4");
    let ram_path = tmp.path().join("ram.bin");

    let make_cfg = |disk_file: File| {
        let backend = FileBlockBackend::new(disk_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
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
        }
    };

    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let t0 = Instant::now();
    let mut machine = X86_64Machine::start(make_cfg(rootfs_file), &mut kernel)
        .expect("X86_64Machine::start (linux snapshot)");

    let ready_deadline = t0 + BOOT_DEADLINE;
    if !machine.wait_console(b"VIVID-FIXTURE-READY", ready_deadline) {
        let hvc = output_tail(&machine.console_output().snapshot());
        let ser = output_tail(&machine.serial_output().snapshot());
        let exit = machine.stop();
        panic!(
            "guest did not print VIVID-FIXTURE-READY within {BOOT_DEADLINE:?} \
             (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
        );
    }
    let cmd_deadline = Instant::now() + BOOT_DEADLINE;
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", cmd_deadline, "boot");

    // Store a value in shell memory, open a 36-byte file on fd 3, read its first 12 bytes
    // via a child `dd` so offset 12 lives in the kernel open file description, and capture
    // the pre-snapshot uptime. A guest without `kvm-clock` runs on `tsc-early` until Linux has
    // refined the TSC frequency, about a second into boot; the guest waits that one state out.
    // Any other name is where it stays, and the assertion on `cs0` reports it.
    write_console_with_tail(
        &mut machine,
        b"MEM_VAL=vivid_mem_7391_keep\n\
          echo -n PART1-ALPHA_PART2-BRAVO_PART3-CHARLI > /tmp/fd3.txt\n\
          exec 3</tmp/fd3.txt\n\
          P1=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          N=0\n\
          while [ $N -lt 10 ] \
          && read -r CS < /sys/devices/system/clocksource/clocksource0/current_clocksource \
          && [ \"$CS\" = tsc-early ]; do sleep 1; N=$((N+1)); done\n\
          read -r UP0 _ < /proc/uptime\n\
          CS0=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
          echo \"PR\"\"EP:P1=$P1:UP0=$UP0:CS0=$CS0:END\"\n",
        cmd_deadline,
        "initial shell setup",
    );
    let prep_line = wait_console_line_containing(
        &mut machine,
        "PREP:",
        ":END",
        cmd_deadline,
        "initial shell setup marker",
    );
    wait_prompt_after(&mut machine, prep_line.as_bytes(), cmd_deadline, "PREP");
    assert_eq!(extract_field(&prep_line, "P1="), "PART1-ALPHA_");
    let up0_cs = parse_uptime_cs(extract_field(&prep_line, "UP0="));
    let cs0 = extract_field(&prep_line, "CS0=").to_owned();
    assert!(
        cs0 == "tsc" || cs0 == "kvm-clock",
        "unexpected clocksource before the first save: {cs0:?}"
    );

    let save_and_restore = |mut m: X86_64Machine, tag: &str| -> X86_64Machine {
        m.pause().unwrap_or_else(|e| panic!("pause ({tag}): {e:?}"));
        let state = m
            .save_state()
            .unwrap_or_else(|e| panic!("save_state ({tag}): {e:?}"));
        let mut ram_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&ram_path)
            .expect("create ram snapshot file");
        m.save_ram(&mut ram_file)
            .unwrap_or_else(|e| panic!("save_ram ({tag}): {e:?}"));
        ram_file.flush().expect("flush ram snapshot file");
        assert_eq!(
            ram_file.metadata().expect("ram metadata").len(),
            GUEST_RAM_BYTES,
            "saved RAM file size mismatch ({tag})"
        );
        assert_eq!(m.stop(), MachineExit::Stopped);
        drop(m);

        thread::sleep(DOWNTIME);

        ram_file
            .seek(SeekFrom::Start(0))
            .expect("rewind ram snapshot file");
        let disk_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk_path)
            .expect("reopen rootfs copy");
        X86_64Machine::restore(make_cfg(disk_file), &state, &mut ram_file)
            .unwrap_or_else(|e| panic!("restore ({tag}): {e:?}"))
            .start()
            .unwrap_or_else(|e| panic!("start restored ({tag}): {e:?}"))
    };

    // First save and restore cycle.
    let mut machine = save_and_restore(machine, "restore-1");

    let r1_deadline = Instant::now() + BOOT_DEADLINE;
    write_console_with_tail(
        &mut machine,
        b"read -r U1I _ < /proc/uptime\n\
          P2=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          echo disk-check-1 > /persist_snap1.txt && sync\n\
          D1=$(cat /persist_snap1.txt)\n\
          read -r U1A _ < /proc/uptime\n\
          sleep 1\n\
          read -r U1B _ < /proc/uptime\n\
          MEM_VAL2=second_round_8426\n\
          echo \"CH\"\"K1:V=$MEM_VAL:F=$P2:U1I=$U1I:U1A=$U1A:U1B=$U1B:D1=$D1:END\"\n",
        r1_deadline,
        "restore 1 checks",
    );
    let chk1 = wait_console_line_containing(
        &mut machine,
        "CHK1:",
        ":END",
        r1_deadline,
        "first restore check marker",
    );
    wait_prompt_after(&mut machine, chk1.as_bytes(), r1_deadline, "CHK1");
    assert_eq!(extract_field(&chk1, "V="), "vivid_mem_7391_keep");
    assert_eq!(extract_field(&chk1, "F="), "PART2-BRAVO_");
    let u1i_cs = parse_uptime_cs(extract_field(&chk1, "U1I="));
    let u1a_cs = parse_uptime_cs(extract_field(&chk1, "U1A="));
    let u1b_cs = parse_uptime_cs(extract_field(&chk1, "U1B="));
    assert_eq!(extract_field(&chk1, "D1="), "disk-check-1");
    assert!(
        u1i_cs >= up0_cs,
        "uptime went backwards across restore 1: {u1i_cs} < {up0_cs}"
    );
    assert!(
        u1i_cs - up0_cs < MAX_RESTORE_OVERHEAD_CS,
        "uptime jumped by downtime across restore 1: up0={up0_cs} u1i={u1i_cs}"
    );
    assert!(
        u1a_cs >= u1i_cs,
        "uptime went backwards after restore 1: {u1a_cs} < {u1i_cs}"
    );
    assert!(
        u1b_cs >= u1a_cs + 80 && u1b_cs <= u1a_cs + 300,
        "sleep 1 after restore 1 had unexpected delta: u1a={u1a_cs} u1b={u1b_cs}"
    );

    // Second save and restore cycle on the already-restored machine.
    let mut machine = save_and_restore(machine, "restore-2");

    let r2_deadline = Instant::now() + BOOT_DEADLINE;
    write_console_with_tail(
        &mut machine,
        b"read -r U2I _ < /proc/uptime\n\
          P3=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          echo disk-check-2 > /persist_snap2.txt && sync\n\
          D1=$(cat /persist_snap1.txt)\n\
          D2=$(cat /persist_snap2.txt)\n\
          read -r U2A _ < /proc/uptime\n\
          sleep 1\n\
          read -r U2B _ < /proc/uptime\n\
          CS2=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
          W=$(dmesg | grep -ciE 'marking .*unstable|soft lockup|hard lockup|rcu_.*stall|(^|[^a-z])BUG:|Call Trace:')\n\
          echo \"CH\"\"K2:V=$MEM_VAL:V2=$MEM_VAL2:F=$P3:U2I=$U2I:U2A=$U2A:U2B=$U2B:D1=$D1:D2=$D2:CS2=$CS2:W=$W:END\"\n",
        r2_deadline,
        "restore 2 checks",
    );
    let chk2 = wait_console_line_containing(
        &mut machine,
        "CHK2:",
        ":END",
        r2_deadline,
        "second restore check marker",
    );
    wait_prompt_after(&mut machine, chk2.as_bytes(), r2_deadline, "CHK2");
    assert_eq!(extract_field(&chk2, "V="), "vivid_mem_7391_keep");
    assert_eq!(extract_field(&chk2, "V2="), "second_round_8426");
    assert_eq!(extract_field(&chk2, "F="), "PART3-CHARLI");
    let u2i_cs = parse_uptime_cs(extract_field(&chk2, "U2I="));
    let u2a_cs = parse_uptime_cs(extract_field(&chk2, "U2A="));
    let u2b_cs = parse_uptime_cs(extract_field(&chk2, "U2B="));
    assert_eq!(extract_field(&chk2, "D1="), "disk-check-1");
    assert_eq!(extract_field(&chk2, "D2="), "disk-check-2");
    let cs2 = extract_field(&chk2, "CS2=");
    assert_eq!(cs2, cs0, "clocksource changed across the restores: {chk2}");
    assert_eq!(
        extract_field(&chk2, "W="),
        "0",
        "kernel logged clock/lockup/BUG warning across restore: {chk2}"
    );
    assert!(
        u2i_cs >= u1b_cs,
        "uptime went backwards across restore 2: {u2i_cs} < {u1b_cs}"
    );
    assert!(
        u2i_cs - u1b_cs < MAX_RESTORE_OVERHEAD_CS,
        "uptime jumped by downtime across restore 2: u1b={u1b_cs} u2i={u2i_cs}"
    );
    assert!(
        u2a_cs >= u2i_cs,
        "uptime went backwards after restore 2: {u2a_cs} < {u2i_cs}"
    );
    assert!(
        u2b_cs >= u2a_cs + 80 && u2b_cs <= u2a_cs + 300,
        "sleep 1 after restore 2 had unexpected delta: u2a={u2a_cs} u2b={u2b_cs}"
    );

    let reset_deadline = Instant::now() + RESET_DEADLINE;
    write_console_with_tail(&mut machine, b"reboot -f\n", reset_deadline, "reboot -f");
    let exit = machine.wait_exit(reset_deadline);
    if exit != Some(MachineExit::Reset) {
        let hvc = output_tail(&machine.console_output().snapshot());
        let ser = output_tail(&machine.serial_output().snapshot());
        let _ = machine.stop();
        panic!(
            "restored guest reboot -f did not produce MachineExit::Reset \
             (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
        );
    }

    let counters = machine.exit_counters();
    assert_eq!(
        counters.queue_notify_exits, 0,
        "restored Linux session must have zero QueueNotify vCPU exits (counters={counters:?})"
    );
    assert!(
        counters.mmio_exits > 0,
        "restored Linux session must have non-zero MMIO exits (counters={counters:?})"
    );
}
