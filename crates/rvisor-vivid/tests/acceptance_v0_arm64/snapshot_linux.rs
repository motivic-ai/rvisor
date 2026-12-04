use crate::asm::{Asm64, build_arm64_image};
use crate::helpers::{
    CountingReader, GUEST_RAM_BYTES, LINUX_BOOT_DEADLINE, LINUX_CMD_DEADLINE, TempDir,
    extract_field, kvm_available, locate_fixture, snapshot_section_bounds, tiny_config,
    wait_console_line_containing, wait_prompt_after, write_all_console_input,
};
use rvisor_kernel_platform::dirty_page_bytes;
use rvisor_vivid::arm64::{Arm64Machine, ConsoleConfig, MachineConfig, MachineExit};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::{Error, RamPiece, console};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Cursor, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Test 12: Linux snapshot/restore keeps memory, fd offset, disk, and clock
// ---------------------------------------------------------------------------

fn parse_uptime_cs(s: &str, line: &str) -> u64 {
    let (sec, frac) = s
        .split_once('.')
        .unwrap_or_else(|| panic!("expected decimal uptime {s:?} in line {line:?}"));
    assert!(
        frac.len() == 2,
        "expected 2 fractional digits in uptime {s:?} in line {line:?}"
    );
    let secs: u64 = sec
        .parse()
        .unwrap_or_else(|e| panic!("bad uptime seconds {s:?} in line {line:?}: {e}"));
    let cs: u64 = frac
        .parse()
        .unwrap_or_else(|e| panic!("bad uptime centiseconds {s:?} in line {line:?}: {e}"));
    secs.checked_mul(100)
        .and_then(|v| v.checked_add(cs))
        .unwrap_or_else(|| panic!("uptime out of range {s:?} in line {line:?}"))
}

fn dur_ceil_cs(d: Duration) -> u64 {
    u64::try_from(d.as_nanos().div_ceil(10_000_000)).expect("duration centiseconds overflow")
}

#[test]
fn snapshot_and_restore_keep_guest_memory_and_an_open_file_offset() {
    const DOWNTIME: Duration = Duration::from_secs(4);
    const RESTORE_CLOCK_MARGIN_CS: u64 = 50;
    const SLEEP_CLOCK_MARGIN_CS: u64 = 50;
    const SLEEP_MIN_CS: u64 = 80;
    const SLEEP_MIN_WALL: Duration = Duration::from_millis(800);
    const SLEEP_MAX_WALL: Duration = Duration::from_secs(5);
    const _: () = assert!(RESTORE_CLOCK_MARGIN_CS * 4 < DOWNTIME.as_secs() * 100);

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let tmp = TempDir::new("linux-snapshot");
    let rootfs_copy = tmp.path().join("rootfs.ext4");
    fs::copy(&rootfs_path, &rootfs_copy).expect("copy rootfs.ext4");
    let ram_path = tmp.path().join("ram.bin");

    let open_block = |path: &Path| {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("open rootfs copy");
        let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new")
    };

    let save_and_restore_paused = |mut m: Arm64Machine,
                                   tag: &str,
                                   extra_cmdline: &str,
                                   output_capacity: usize,
                                   pre_start: Instant|
     -> (Arm64Machine, Duration, Duration, Instant) {
        let state = m
            .save_state()
            .unwrap_or_else(|e| panic!("save_state ({tag}): {e:?}"));
        let pre_run = pre_start.elapsed();
        let off_start = Instant::now();
        {
            let ram_file =
                File::create(&ram_path).unwrap_or_else(|e| panic!("create ram.bin ({tag}): {e}"));
            let mut writer = BufWriter::new(ram_file);
            m.save_ram(&mut writer)
                .unwrap_or_else(|e| panic!("save_ram ({tag}): {e:?}"));
            writer
                .flush()
                .unwrap_or_else(|e| panic!("flush ram.bin ({tag}): {e}"));
        }
        assert_eq!(
            fs::metadata(&ram_path)
                .unwrap_or_else(|e| panic!("ram.bin metadata ({tag}): {e}"))
                .len(),
            GUEST_RAM_BYTES,
            "saved RAM file size mismatch ({tag})"
        );
        assert_eq!(m.stop(), MachineExit::Stopped);
        drop(m);

        thread::sleep(DOWNTIME);

        let mut ram_reader = BufReader::new(
            File::open(&ram_path).unwrap_or_else(|e| panic!("open ram.bin ({tag}): {e}")),
        );
        let prepared = Arm64Machine::restore(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::from(extra_cmdline),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(open_block(&rootfs_copy)),
                output_capacity,
                agent_channel: None,
                extra: Default::default(),
            },
            &state,
            &mut ram_reader,
        )
        .unwrap_or_else(|e| panic!("Arm64Machine::restore ({tag}): {e:?}"));
        let off_wall = off_start.elapsed();
        let post_start = Instant::now();
        let restored = prepared
            .start()
            .unwrap_or_else(|e| panic!("start restored Linux guest ({tag}): {e:?}"));
        (restored, pre_run, off_wall, post_start)
    };

    let t0 = Instant::now();
    let mut kernel = File::open(&image_path).expect("open Image");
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
            root_disk: Some(open_block(&rootfs_copy)),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut kernel,
    )
    .expect("Arm64Machine::start (linux snapshot)");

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
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", cmd_deadline, "boot");

    write_all_console_input(
        &machine,
        b"MEM_VAL=vivid-mem-918273\n\
          ORIG_PID=$$\n\
          printf 'PART1-ALPHA_PART2-BRAVO_PART3-CHARLI' > /tmp/fd3.txt\n\
          exec 3</tmp/fd3.txt\n\
          P1=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          CS0=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
          echo \"PR\"\"EP:PID=$ORIG_PID:V=$MEM_VAL:P1=$P1:CS0=$CS0:END\"\n",
        cmd_deadline,
    );
    let prep = wait_console_line_containing(
        &mut machine,
        "PREP:",
        ":END",
        cmd_deadline,
        "initial shell setup",
    );
    wait_prompt_after(&mut machine, prep.as_bytes(), cmd_deadline, "PREP");
    let orig_pid = extract_field(&prep, "PID=").to_owned();
    assert!(
        !orig_pid.is_empty() && orig_pid.bytes().all(|b| b.is_ascii_digit()),
        "expected numeric PID in {prep:?}"
    );
    assert_eq!(
        extract_field(&prep, "V="),
        "vivid-mem-918273",
        "initial MEM_VAL mismatch in {prep:?}"
    );
    assert_eq!(
        extract_field(&prep, "P1="),
        "PART1-ALPHA_",
        "initial fd 3 part 1 mismatch in {prep:?}"
    );
    let cs0 = extract_field(&prep, "CS0=").to_owned();
    assert_eq!(
        cs0, "arch_sys_counter",
        "unexpected clocksource before save 1 in {prep:?}"
    );

    let pre1_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    let pre1_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U0\"\"R:UP=$UP:END\"\n",
        pre1_deadline,
    );
    let u0_line = wait_console_line_containing(
        &mut machine,
        "U0R:",
        ":END",
        pre1_deadline,
        "pre-save-1 uptime",
    );
    wait_prompt_after(&mut machine, u0_line.as_bytes(), pre1_deadline, "U0R");
    machine.pause().expect("pause Linux guest (cycle 1)");
    let up0_cs = parse_uptime_cs(extract_field(&u0_line, "UP="), &u0_line);
    assert!(
        up0_cs > 0,
        "expected positive uptime before save 1 in {u0_line:?}"
    );

    let (mut machine, pre1_run, off1_wall, post1_start) = save_and_restore_paused(
        machine,
        "cycle-1",
        "host-only=ignored-on-restore-1",
        128 * 1024,
        pre1_start,
    );
    assert!(
        off1_wall >= DOWNTIME,
        "cycle 1 off wall time {off1_wall:?} was shorter than DOWNTIME {DOWNTIME:?}"
    );

    let r1_deadline = post1_start + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U1\"\"I:UP=$UP:END\"\n",
        r1_deadline,
    );
    let u1i_line = wait_console_line_containing(
        &mut machine,
        "U1I:",
        ":END",
        r1_deadline,
        "post-restore-1 uptime",
    );
    let post1_run = post1_start.elapsed();
    wait_prompt_after(&mut machine, u1i_line.as_bytes(), r1_deadline, "U1I");
    let u1i_cs = parse_uptime_cs(extract_field(&u1i_line, "UP="), &u1i_line);
    let run1_wall = pre1_run + post1_run;
    let run1_bound_cs = dur_ceil_cs(run1_wall) + RESTORE_CLOCK_MARGIN_CS;
    assert!(
        run1_bound_cs < dur_ceil_cs(off1_wall),
        "cycle 1 is inconclusive: the guest ran for {run1_wall:?} around an absence of \
         {off1_wall:?}, so bound={run1_bound_cs} cs could hide a jump by the absence"
    );
    assert!(
        u1i_cs >= up0_cs,
        "uptime went backwards across restore 1: u1i={u1i_cs} < up0={up0_cs} \
         (pre={u0_line:?}, post={u1i_line:?})"
    );
    assert!(
        u1i_cs - up0_cs <= run1_bound_cs,
        "uptime jumped across restore 1: delta={} cs > bound={run1_bound_cs} cs \
         (up0={up0_cs}, u1i={u1i_cs}, run_wall={run1_wall:?}, off_wall={off1_wall:?}, \
         pre={u0_line:?}, post={u1i_line:?})",
        u1i_cs - up0_cs
    );

    write_all_console_input(
        &machine,
        b"P2=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          echo disk-check-1 > /persist_snap1.txt && sync\n\
          echo 3 > /proc/sys/vm/drop_caches && DC1=ok || DC1=fail\n\
          D1=$(cat /persist_snap1.txt)\n\
          dd if=/dev/vda bs=512 count=1 >/dev/null 2>&1 && BLK1=ok || BLK1=fail\n\
          dmesg > /tmp/dmesg1.log\n\
          DMOK1=$(grep -c 'Linux version' /tmp/dmesg1.log)\n\
          W1=$(grep -ciE 'marking .*unstable|soft lockup|hard lockup|rcu_.*stall|(^|[^a-z])BUG:|Call Trace:' /tmp/dmesg1.log)\n\
          MEM_VAL2=second-round-8426\n\
          echo \"CH\"\"K1:PID=$$:V=$MEM_VAL:F=$P2:D1=$D1:DC=$DC1:BLK=$BLK1:DMOK=$DMOK1:W=$W1:END\"\n",
        r1_deadline,
    );
    let chk1 = wait_console_line_containing(
        &mut machine,
        "CHK1:",
        ":END",
        r1_deadline,
        "restore 1 checks",
    );
    wait_prompt_after(&mut machine, chk1.as_bytes(), r1_deadline, "CHK1");
    assert_eq!(
        extract_field(&chk1, "PID="),
        orig_pid,
        "shell PID changed across restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "V="),
        "vivid-mem-918273",
        "MEM_VAL lost across restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "F="),
        "PART2-BRAVO_",
        "fd 3 part 2 mismatch across restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "D1="),
        "disk-check-1",
        "disk write 1 mismatch after restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "DC="),
        "ok",
        "dropping the page cache failed after restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "BLK="),
        "ok",
        "virtio-blk read failed after restore 1 in {chk1:?}"
    );
    let dmok1: u64 = extract_field(&chk1, "DMOK=")
        .parse()
        .unwrap_or_else(|e| panic!("bad DMOK in {chk1:?}: {e}"));
    assert!(
        dmok1 > 0,
        "dmesg did not contain Linux version after restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "W="),
        "0",
        "kernel logged clock/lockup/BUG warning after restore 1 in {chk1:?}"
    );

    let s1_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UA _ < /proc/uptime; sleep 1; read -r UB _ < /proc/uptime; echo \"S1\"\"T:A=$UA:B=$UB:END\"\n",
        r1_deadline,
    );
    let s1_line = wait_console_line_containing(
        &mut machine,
        "S1T:",
        ":END",
        r1_deadline,
        "restore 1 sleep 1",
    );
    let s1_wall = s1_start.elapsed();
    wait_prompt_after(&mut machine, s1_line.as_bytes(), r1_deadline, "S1T");
    let u1a_cs = parse_uptime_cs(extract_field(&s1_line, "A="), &s1_line);
    let u1b_cs = parse_uptime_cs(extract_field(&s1_line, "B="), &s1_line);
    let s1_bound_cs = dur_ceil_cs(s1_wall) + SLEEP_CLOCK_MARGIN_CS;
    assert!(
        s1_wall >= SLEEP_MIN_WALL && s1_wall <= SLEEP_MAX_WALL,
        "sleep 1 after restore 1 took {s1_wall:?} on the host, outside \
         [{SLEEP_MIN_WALL:?}, {SLEEP_MAX_WALL:?}]: the guest's clock runs fast or slow \
         (line={s1_line:?})"
    );
    assert!(
        u1a_cs >= u1i_cs,
        "uptime went backwards after restore 1: u1a={u1a_cs} < u1i={u1i_cs} \
         (post={u1i_line:?}, sleep={s1_line:?})"
    );
    assert!(
        u1b_cs >= u1a_cs + SLEEP_MIN_CS && u1b_cs <= u1a_cs + s1_bound_cs,
        "sleep 1 after restore 1 out of bounds: u1a={u1a_cs}, u1b={u1b_cs}, \
         delta={} cs, min={SLEEP_MIN_CS} cs, max={s1_bound_cs} cs, host_wall={s1_wall:?} (line={s1_line:?})",
        u1b_cs.saturating_sub(u1a_cs)
    );

    let pre2_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    let pre2_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U1\"\"R:UP=$UP:END\"\n",
        pre2_deadline,
    );
    let u1r_line = wait_console_line_containing(
        &mut machine,
        "U1R:",
        ":END",
        pre2_deadline,
        "pre-save-2 uptime",
    );
    wait_prompt_after(&mut machine, u1r_line.as_bytes(), pre2_deadline, "U1R");
    machine.pause().expect("pause Linux guest (cycle 2)");
    let up1_cs = parse_uptime_cs(extract_field(&u1r_line, "UP="), &u1r_line);
    assert!(
        up1_cs >= u1b_cs,
        "uptime went backwards before save 2: up1={up1_cs} < u1b={u1b_cs} \
         (sleep={s1_line:?}, pre2={u1r_line:?})"
    );

    let (mut machine, pre2_run, off2_wall, post2_start) = save_and_restore_paused(
        machine,
        "cycle-2",
        "host-only=ignored-on-restore-2",
        64 * 1024,
        pre2_start,
    );
    assert!(
        off2_wall >= DOWNTIME,
        "cycle 2 off wall time {off2_wall:?} was shorter than DOWNTIME {DOWNTIME:?}"
    );

    let r2_deadline = post2_start + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U2\"\"I:UP=$UP:END\"\n",
        r2_deadline,
    );
    let u2i_line = wait_console_line_containing(
        &mut machine,
        "U2I:",
        ":END",
        r2_deadline,
        "post-restore-2 uptime",
    );
    let post2_run = post2_start.elapsed();
    wait_prompt_after(&mut machine, u2i_line.as_bytes(), r2_deadline, "U2I");
    let u2i_cs = parse_uptime_cs(extract_field(&u2i_line, "UP="), &u2i_line);
    let run2_wall = pre2_run + post2_run;
    let run2_bound_cs = dur_ceil_cs(run2_wall) + RESTORE_CLOCK_MARGIN_CS;
    assert!(
        run2_bound_cs < dur_ceil_cs(off2_wall),
        "cycle 2 is inconclusive: the guest ran for {run2_wall:?} around an absence of \
         {off2_wall:?}, so bound={run2_bound_cs} cs could hide a jump by the absence"
    );
    assert!(
        u2i_cs >= up1_cs,
        "uptime went backwards across restore 2: u2i={u2i_cs} < up1={up1_cs} \
         (pre={u1r_line:?}, post={u2i_line:?})"
    );
    assert!(
        u2i_cs - up1_cs <= run2_bound_cs,
        "uptime jumped across restore 2: delta={} cs > bound={run2_bound_cs} cs \
         (up1={up1_cs}, u2i={u2i_cs}, run_wall={run2_wall:?}, off_wall={off2_wall:?}, \
         pre={u1r_line:?}, post={u2i_line:?})",
        u2i_cs - up1_cs
    );

    write_all_console_input(
        &machine,
        b"P3=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          exec 3<&-\n\
          echo disk-check-2 > /persist_snap2.txt && sync\n\
          echo 3 > /proc/sys/vm/drop_caches && DC2=ok || DC2=fail\n\
          D1=$(cat /persist_snap1.txt)\n\
          D2=$(cat /persist_snap2.txt)\n\
          dd if=/dev/vda bs=512 count=1 >/dev/null 2>&1 && BLK2=ok || BLK2=fail\n\
          CS2=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
          dmesg > /tmp/dmesg2.log\n\
          DMOK2=$(grep -c 'Linux version' /tmp/dmesg2.log)\n\
          W2=$(grep -ciE 'marking .*unstable|soft lockup|hard lockup|rcu_.*stall|(^|[^a-z])BUG:|Call Trace:' /tmp/dmesg2.log)\n\
          echo \"CH\"\"K2:PID=$$:V=$MEM_VAL:V2=$MEM_VAL2:F=$P3:D1=$D1:D2=$D2:DC=$DC2:BLK=$BLK2:CS2=$CS2:DMOK=$DMOK2:W=$W2:END\"\n",
        r2_deadline,
    );
    let chk2 = wait_console_line_containing(
        &mut machine,
        "CHK2:",
        ":END",
        r2_deadline,
        "restore 2 checks",
    );
    wait_prompt_after(&mut machine, chk2.as_bytes(), r2_deadline, "CHK2");
    assert_eq!(
        extract_field(&chk2, "PID="),
        orig_pid,
        "shell PID changed across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "V="),
        "vivid-mem-918273",
        "MEM_VAL lost across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "V2="),
        "second-round-8426",
        "MEM_VAL2 lost across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "F="),
        "PART3-CHARLI",
        "fd 3 part 3 mismatch across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "D1="),
        "disk-check-1",
        "disk write 1 mismatch after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "D2="),
        "disk-check-2",
        "disk write 2 mismatch after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "DC="),
        "ok",
        "dropping the page cache failed after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "BLK="),
        "ok",
        "virtio-blk read failed after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "CS2="),
        cs0,
        "clocksource changed across restores in {chk2:?}"
    );
    let dmok2: u64 = extract_field(&chk2, "DMOK=")
        .parse()
        .unwrap_or_else(|e| panic!("bad DMOK in {chk2:?}: {e}"));
    assert!(
        dmok2 > 0,
        "dmesg did not contain Linux version after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "W="),
        "0",
        "kernel logged clock/lockup/BUG warning after restore 2 in {chk2:?}"
    );

    let s2_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UA _ < /proc/uptime; sleep 1; read -r UB _ < /proc/uptime; echo \"S2\"\"T:A=$UA:B=$UB:END\"\n",
        r2_deadline,
    );
    let s2_line = wait_console_line_containing(
        &mut machine,
        "S2T:",
        ":END",
        r2_deadline,
        "restore 2 sleep 1",
    );
    let s2_wall = s2_start.elapsed();
    wait_prompt_after(&mut machine, s2_line.as_bytes(), r2_deadline, "S2T");
    let u2a_cs = parse_uptime_cs(extract_field(&s2_line, "A="), &s2_line);
    let u2b_cs = parse_uptime_cs(extract_field(&s2_line, "B="), &s2_line);
    let s2_bound_cs = dur_ceil_cs(s2_wall) + SLEEP_CLOCK_MARGIN_CS;
    assert!(
        s2_wall >= SLEEP_MIN_WALL && s2_wall <= SLEEP_MAX_WALL,
        "sleep 1 after restore 2 took {s2_wall:?} on the host, outside \
         [{SLEEP_MIN_WALL:?}, {SLEEP_MAX_WALL:?}]: the guest's clock runs fast or slow \
         (line={s2_line:?})"
    );
    assert!(
        u2a_cs >= u2i_cs,
        "uptime went backwards after restore 2: u2a={u2a_cs} < u2i={u2i_cs} \
         (post={u2i_line:?}, sleep={s2_line:?})"
    );
    assert!(
        u2b_cs >= u2a_cs + SLEEP_MIN_CS && u2b_cs <= u2a_cs + s2_bound_cs,
        "sleep 1 after restore 2 out of bounds: u2a={u2a_cs}, u2b={u2b_cs}, \
         delta={} cs, min={SLEEP_MIN_CS} cs, max={s2_bound_cs} cs, host_wall={s2_wall:?} (line={s2_line:?})",
        u2b_cs.saturating_sub(u2a_cs)
    );

    let exit_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, b"poweroff -f\n", exit_deadline);
    let exit = machine.wait_exit(exit_deadline);
    if exit != Some(MachineExit::PowerOff) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let _ = machine.stop();
        panic!(
            "restored Linux guest did not power off cleanly (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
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
    eprintln!(
        "arm64 vivid Linux 2x snapshot+restore+poweroff completed in {:?} \
         (c1: up0={up0_cs}cs u1i={u1i_cs}cs delta={}cs bound={run1_bound_cs}cs pre={pre1_run:?} post={post1_run:?} off={off1_wall:?}, \
         s1: u1a={u1a_cs}cs u1b={u1b_cs}cs delta={}cs bound={s1_bound_cs}cs wall={s1_wall:?}; \
         c2: up1={up1_cs}cs u2i={u2i_cs}cs delta={}cs bound={run2_bound_cs}cs pre={pre2_run:?} post={post2_run:?} off={off2_wall:?}, \
         s2: u2a={u2a_cs}cs u2b={u2b_cs}cs delta={}cs bound={s2_bound_cs}cs wall={s2_wall:?}; \
         counters={counters:?})",
        t0.elapsed(),
        u1i_cs - up0_cs,
        u1b_cs - u1a_cs,
        u2i_cs - up1_cs,
        u2b_cs - u2a_cs,
    );
}

#[test]
fn restore_checks_machine_view_before_ram() {
    use rvisor_kernel_platform::kvm::machine::MachineMismatch;
    use sha2::Digest;

    if !kvm_available() {
        return;
    }
    let image = build_arm64_image(0, 0x1000, 0, &[Asm64::b_rel(0)], &[]);
    let mut machine = Arm64Machine::start(tiny_config(2), &mut Cursor::new(image)).unwrap();
    machine.pause().unwrap();
    let state = machine.save_state().unwrap();
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).unwrap();
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let (start, end) = snapshot_section_bounds(&state)[4];
    let view = &state[start..end];
    let id_count = u32::from_le_bytes(view[32..36].try_into().unwrap()) as usize;
    let count_offset = 36 + id_count * 8;
    let first = count_offset + 4;
    assert_ne!(
        u32::from_le_bytes(view[count_offset..first].try_into().unwrap()),
        0
    );
    let id = u64::from_le_bytes(view[first..first + 8].try_into().unwrap());
    let host = u64::from_le_bytes(view[first + 8..first + 16].try_into().unwrap());
    let mut changed = state.clone();
    changed[start + first + 8] ^= 1;
    let digest = sha2::Sha256::digest([&state[..8], &changed[start..end]].concat());
    changed[12..44].copy_from_slice(&digest);
    let expected = Error::SnapshotMachineMismatch(MachineMismatch::Register {
        id,
        saved: host ^ 1,
        host,
    });

    let mut reader = CountingReader::new(&ram);
    assert_eq!(
        Arm64Machine::restore(tiny_config(2), &changed, &mut reader).err(),
        Some(expected)
    );
    assert_eq!(reader.bytes_read, 0);

    // The piece passes planning, but mmap would refuse the write-only descriptor.
    let dir = TempDir::new("restore-before-ram");
    let file = File::create(dir.path().join("ram")).unwrap();
    let page = dirty_page_bytes();
    file.set_len(page).unwrap();
    let pieces = [RamPiece {
        image_offset: 0,
        file: file.as_fd(),
        file_offset: 0,
        len: page,
    }];
    assert_eq!(
        Arm64Machine::restore_mapped(tiny_config(2), &changed, &pieces).err(),
        Some(expected)
    );

    let mut prepared = false;
    let partial = Arm64Machine::restore_partial(tiny_config(2), &changed, &[], |_| {
        prepared = true;
        Ok(|_, _| Ok(()))
    });
    assert_eq!(partial.err(), Some(expected));
    assert!(!prepared);

    let mut restored = Arm64Machine::restore(tiny_config(2), &state, &mut Cursor::new(ram))
        .unwrap()
        .start()
        .unwrap();
    assert_eq!(restored.stop(), MachineExit::Stopped);
}
