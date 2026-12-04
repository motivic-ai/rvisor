use crate::asm::{Asm64, IMAGE_HEADER_SIZE, build_arm64_image};
use crate::helpers::{
    GUEST_RAM_BYTES, LINUX_BOOT_DEADLINE, LINUX_CMD_DEADLINE, TINY_DEADLINE, TempDir, copy_rootfs,
    kvm_available, linux_config, locate_fixture, missing_watch_available, open_disk, tiny_config,
    wait_console_line_containing, wait_prompt_after, write_all_console_input,
};
use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_platform::dirty_page_bytes;
use rvisor_vivid::RamImage;
use rvisor_vivid::arm64::layout::{MIN_RAM_BYTES, RAM_BASE, UART_ADDR};
use rvisor_vivid::arm64::{
    Arm64Machine, ExtraDevices, FatalExit, MachineConfig, MachineExit, PreparedMachine,
};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Cursor, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

// ---------------------------------------------------------------------------
// Partial restore: RAM that is missing until a resolver supplies it
// ---------------------------------------------------------------------------

// Offsets into the RAM image, which starts at `RAM_BASE`.
const PARTIAL_UNIT: u64 = 256 * 1024;
const PARTIAL_TRIGGER_OFF: u64 = 0x0f00;
const PARTIAL_DONE_OFF: u64 = 0x0f08;
const PARTIAL_LUT_OFF: usize = 0x0f10;
const PARTIAL_READ_OFF: u64 = 0x20_0000;
const PARTIAL_READ_PAGES: u64 = 256; // four units
const PARTIAL_WRITE_OFF: u64 = 0x30_0000;
const PARTIAL_WRITE_PAGES: u64 = 128; // two units
const PARTIAL_FAIL_OFF: u64 = 0x40_0000;
const PARTIAL_SEED: u64 = 0x1122_3344_5566_7789;
const PARTIAL_STEP: u64 = 0x9e37_79b9_7f4a_7c15;
const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// A guest in two phases. The first writes a distinct value at the start of each of
/// `PARTIAL_READ_PAGES` 4 KiB pages from `PARTIAL_READ_OFF`, prints `R` and waits for the byte
/// at `PARTIAL_TRIGGER_OFF`. The second hashes those values (64-bit FNV-1a), writes values
/// derived from the hash across `PARTIAL_WRITE_PAGES` pages from `PARTIAL_WRITE_OFF`, prints
/// the hash as 16 hex digits and `!`, and waits for the byte at `PARTIAL_DONE_OFF`.
fn build_partial_pattern_guest_image() -> Vec<u8> {
    let base = RAM_BASE.raw();
    let mut code = Asm64::new();
    code.mov_u64(10, UART_ADDR.raw());
    code.mov_u64(9, 0x1000);

    code.mov_u64(1, base + PARTIAL_READ_OFF);
    code.mov_u64(2, PARTIAL_READ_PAGES);
    code.mov_u64(0, PARTIAL_SEED);
    code.mov_u64(3, PARTIAL_STEP);
    let fill = code.pos();
    code.add_x_reg(0, 0, 3);
    code.str_x(0, 1, 0);
    code.add_x_reg(1, 1, 9);
    code.sub_x_imm(2, 2, 1);
    code.cbnz_x_back(2, fill);

    code.emit_uart_str(10, 2, b"R");
    code.mov_u64(4, base + PARTIAL_TRIGGER_OFF);
    let wait = code.pos();
    code.ldrb(5, 4, 0);
    code.cbz_w_back(5, wait);

    code.mov_u64(0, FNV_BASIS);
    code.mov_u64(7, FNV_PRIME);
    code.mov_u64(1, base + PARTIAL_READ_OFF);
    code.mov_u64(2, PARTIAL_READ_PAGES);
    let hash = code.pos();
    code.ldr_x(6, 1, 0);
    code.eor_x_reg(0, 0, 6);
    code.mul_x(0, 0, 7);
    code.add_x_reg(1, 1, 9);
    code.sub_x_imm(2, 2, 1);
    code.cbnz_x_back(2, hash);
    code.mov_x(8, 0);

    code.mov_u64(1, base + PARTIAL_WRITE_OFF);
    code.mov_u64(2, PARTIAL_WRITE_PAGES);
    let derive = code.pos();
    code.eor_x_reg(0, 0, 2);
    code.str_x(0, 1, 0);
    code.add_x_reg(1, 1, 9);
    code.sub_x_imm(2, 2, 1);
    code.cbnz_x_back(2, derive);

    code.mov_u64(11, 0xf);
    code.mov_u64(12, base + PARTIAL_LUT_OFF as u64);
    for nibble in (0..16u16).rev() {
        code.movz_x(3, nibble * 4, 0);
        code.lsr_x_reg(2, 8, 3);
        code.and_x_reg(2, 2, 11);
        code.ldrb_reg(2, 12, 2);
        code.strb(2, 10, 0);
    }
    code.emit_uart_str(10, 2, b"!");

    code.mov_u64(4, base + PARTIAL_DONE_OFF);
    let done = code.pos();
    code.ldrb(5, 4, 0);
    code.cbz_w_back(5, done);
    code.emit(Asm64::b_rel(0));

    assert!(IMAGE_HEADER_SIZE + code.pos() * 4 <= PARTIAL_TRIGGER_OFF as usize);
    build_arm64_image(
        0,
        0x2_0000,
        0,
        code.words(),
        &[(PARTIAL_LUT_OFF, b"0123456789abcdef")],
    )
}

fn expected_partial_reply() -> String {
    let (mut val, mut hash) = (PARTIAL_SEED, FNV_BASIS);
    for _ in 0..PARTIAL_READ_PAGES {
        val = val.wrapping_add(PARTIAL_STEP);
        hash = (hash ^ val).wrapping_mul(FNV_PRIME);
    }
    format!("{hash:016x}!")
}

/// A guest that prints `R`, waits for the byte at `PARTIAL_TRIGGER_OFF`, reads the page at
/// `PARTIAL_FAIL_OFF` and prints `!`.
fn build_partial_fail_touch_guest_image() -> Vec<u8> {
    let base = RAM_BASE.raw();
    let mut code = Asm64::new();
    code.mov_u64(10, UART_ADDR.raw());
    code.emit_uart_str(10, 2, b"R");
    code.mov_u64(4, base + PARTIAL_TRIGGER_OFF);
    let wait = code.pos();
    code.ldrb(5, 4, 0);
    code.cbz_w_back(5, wait);
    code.mov_u64(1, base + PARTIAL_FAIL_OFF);
    code.ldr_x(0, 1, 0);
    code.emit_uart_str(10, 2, b"!");
    code.emit(Asm64::b_rel(0));
    build_arm64_image(0, 0x2_0000, 0, code.words(), &[])
}

fn partial_cfg() -> MachineConfig {
    MachineConfig {
        output_capacity: 4096,
        ..tiny_config(1)
    }
}

/// Boots `image`, waits for `R`, and saves the machine: the state is returned and the RAM
/// image is written to `ram_path` with the trigger byte set, so that a machine restored from
/// it goes straight on to the second phase.
fn partial_boot_and_save(image: &[u8], ram_path: &Path) -> Vec<u8> {
    let mut orig = Arm64Machine::start(partial_cfg(), &mut Cursor::new(image))
        .expect("Arm64Machine::start (partial restore setup)");
    assert!(
        orig.wait_serial(b"R", Instant::now() + TINY_DEADLINE),
        "the setup guest did not print R"
    );
    orig.pause().expect("pause the setup guest");
    let state = orig.save_state().expect("save_state");
    let mut ram = Vec::new();
    orig.save_ram(&mut ram).expect("save_ram");
    assert_eq!(orig.stop(), MachineExit::Stopped);
    assert_eq!(ram.len() as u64, MIN_RAM_BYTES);
    ram[PARTIAL_TRIGGER_OFF as usize] = 1;
    fs::write(ram_path, &ram).expect("write ram.img");
    state
}

fn restore_partial_or_skip<P, R>(
    config: MachineConfig,
    state: &[u8],
    missing: &[(u64, u64)],
    prepare: P,
) -> Option<PreparedMachine>
where
    P: FnOnce(RamImage) -> io::Result<R>,
    R: FnMut(u64, u64) -> io::Result<()> + Send + 'static,
{
    if !missing_watch_available() {
        return None;
    }
    Some(Arm64Machine::restore_partial(config, state, missing, prepare).expect("restore_partial"))
}

fn in_ranges(offset: u64, ranges: &[(u64, u64)]) -> bool {
    ranges
        .iter()
        .any(|&(start, len)| offset >= start && offset < start + len)
}

// What the two pattern-guest tests leave missing: two of the four units the guest reads, and
// everything from the second unit it writes to the end of RAM.
const PARTIAL_MISSING: [(u64, u64); 2] = [
    (0x28_0000, 2 * PARTIAL_UNIT),
    (0x34_0000, MIN_RAM_BYTES - 0x34_0000),
];
const PARTIAL_MISSING_UNITS: u64 = 2 + (MIN_RAM_BYTES - 0x34_0000) / PARTIAL_UNIT;

/// A machine restored with part of its RAM missing answers as an eagerly restored twin does.
/// Part of the image is mapped and part copied before the start; the rest is supplied in
/// 256 KiB units, by a copy or by mapping the file, where the guest first touches it.
#[test]
fn restore_partial_mixed_image_matches_eager_restore() {
    if !kvm_available() {
        return;
    }

    let tmp = TempDir::new("partial-mixed");
    let img_path = tmp.path().join("ram.img");
    let state = partial_boot_and_save(&build_partial_pattern_guest_image(), &img_path);

    let eager_reply = {
        let mut ram = File::open(&img_path).expect("open ram.img");
        let mut eager = Arm64Machine::restore(partial_cfg(), &state, &mut ram)
            .expect("restore the eager twin")
            .start()
            .expect("start the eager twin");
        assert!(
            eager.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
            "the eager twin did not reply"
        );
        let reply = String::from_utf8(eager.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(eager.stop(), MachineExit::Stopped);
        reply
    };
    assert_eq!(eager_reply, expected_partial_reply());

    // [0, 0x24_0000): mapped before the start (the code and the first unit the guest reads).
    // [0x24_0000, 0x28_0000): copied before the start, in two calls split at an odd byte.
    // [0x28_0000, 0x30_0000): missing; the first unit is supplied by a copy, the second mapped.
    // [0x30_0000, 0x34_0000): mapped before the start (the first unit the guest writes).
    // [0x34_0000, end): missing; the first unit is supplied by a copy, the rest mapped.
    let calls = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let calls_cb = Arc::clone(&calls);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));
    let Some(prepared) =
        restore_partial_or_skip(partial_cfg(), &state, &PARTIAL_MISSING, move |handle| {
            handle
                .map_piece(0, img.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            let mut unit = vec![0u8; PARTIAL_UNIT as usize];
            img.read_exact_at(&mut unit, 0x24_0000)?;
            handle
                .fill(0x24_0000, &unit[..12345])
                .map_err(io::Error::other)?;
            handle
                .fill(0x24_0000 + 12345, &unit[12345..])
                .map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img.as_fd(), 0x30_0000, PARTIAL_UNIT)
                .map_err(io::Error::other)?;

            Ok(move |image_offset: u64, len: u64| {
                calls_cb.lock().expect("calls").push((image_offset, len));
                let start = image_offset - image_offset % PARTIAL_UNIT;
                if start == 0x28_0000 || start == 0x34_0000 {
                    let mut buf = vec![0u8; PARTIAL_UNIT as usize];
                    img.read_exact_at(&mut buf, start)?;
                    handle.fill(start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(start, img.as_fd(), start, PARTIAL_UNIT)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = prepared.start().expect("start the partial twin");
    assert!(
        partial.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
        "the partial twin did not reply"
    );
    let partial_reply = String::from_utf8(partial.serial_output().snapshot()).expect("utf8 reply");
    assert_eq!(partial_reply, eager_reply);
    assert_eq!(partial.stop(), MachineExit::Stopped);
    drop(partial);

    let calls = calls.lock().expect("calls");
    assert!(
        (calls.len() as u64) <= PARTIAL_MISSING_UNITS,
        "the resolver was called {} times for {PARTIAL_MISSING_UNITS} missing units",
        calls.len()
    );
    for &(offset, len) in calls.iter() {
        assert_eq!(len, dirty_page_bytes());
        assert!(
            in_ranges(offset, &PARTIAL_MISSING),
            "the resolver was called for {offset:#x}, which was not missing"
        );
    }
    let asked_in = |unit: u64| calls.iter().any(|&(o, _)| o - o % PARTIAL_UNIT == unit);
    assert!(asked_in(0x28_0000), "the guest's read of a copied unit");
    assert!(asked_in(0x2c_0000), "the guest's read of a mapped unit");
    assert!(asked_in(0x34_0000), "the guest's write to a copied unit");
}

/// A save of the RAM after a partial restore supplies every unit still missing, once, and is
/// byte for byte the save of an eagerly restored twin taken through the same steps.
#[test]
fn restore_partial_save_ram_matches_eager_twin_byte_for_byte() {
    if !kvm_available() {
        return;
    }

    let tmp = TempDir::new("partial-save");
    let img_path = tmp.path().join("ram.img");
    let state = partial_boot_and_save(&build_partial_pattern_guest_image(), &img_path);

    let eager_saved = {
        let mut ram = File::open(&img_path).expect("open ram.img");
        let mut eager = Arm64Machine::restore(partial_cfg(), &state, &mut ram)
            .expect("restore the eager twin")
            .start()
            .expect("start the eager twin");
        assert!(
            eager.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
            "the eager twin did not reply"
        );
        eager.pause().expect("pause the eager twin");
        let mut saved = Vec::with_capacity(MIN_RAM_BYTES as usize);
        eager.save_ram(&mut saved).expect("save_ram (eager)");
        assert_eq!(eager.stop(), MachineExit::Stopped);
        saved
    };

    let calls = Arc::new(Mutex::new(Vec::<u64>::new()));
    let calls_cb = Arc::clone(&calls);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));
    let Some(prepared) =
        restore_partial_or_skip(partial_cfg(), &state, &PARTIAL_MISSING, move |handle| {
            handle
                .map_piece(0, img.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            let mut unit = vec![0u8; PARTIAL_UNIT as usize];
            img.read_exact_at(&mut unit, 0x24_0000)?;
            handle.fill(0x24_0000, &unit).map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img.as_fd(), 0x30_0000, PARTIAL_UNIT)
                .map_err(io::Error::other)?;

            Ok(move |image_offset: u64, _len: u64| {
                calls_cb.lock().expect("calls").push(image_offset);
                let start = image_offset - image_offset % PARTIAL_UNIT;
                if (start / PARTIAL_UNIT).is_multiple_of(2) {
                    let mut buf = vec![0u8; PARTIAL_UNIT as usize];
                    img.read_exact_at(&mut buf, start)?;
                    handle.fill(start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(start, img.as_fd(), start, PARTIAL_UNIT)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = prepared.start().expect("start the partial twin");
    assert!(
        partial.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
        "the partial twin did not reply"
    );
    partial.pause().expect("pause the partial twin");
    let before_calls = calls.lock().expect("calls").clone();
    let before_count = before_calls.len();
    let before_units: BTreeSet<u64> = before_calls.iter().map(|&o| o - o % PARTIAL_UNIT).collect();
    for unit in [0x28_0000u64, 0x2c_0000, 0x34_0000] {
        assert!(
            before_units.contains(&unit),
            "the guest should have fetched touched missing unit {unit:#x} before save_ram \
             (got {before_units:#x?})"
        );
    }
    assert!(
        (before_units.len() as u64) < PARTIAL_MISSING_UNITS,
        "at least one missing unit must remain unfetched when save_ram begins \
         (got {} of {PARTIAL_MISSING_UNITS}: {before_units:#x?})",
        before_units.len()
    );
    let mut partial_saved = Vec::with_capacity(MIN_RAM_BYTES as usize);
    partial
        .save_ram(&mut partial_saved)
        .expect("save_ram (partial)");
    assert_eq!(partial.stop(), MachineExit::Stopped);
    drop(partial);

    assert_eq!(partial_saved.len(), eager_saved.len());
    assert!(
        partial_saved == eager_saved,
        "the two saves differ, first at {:#x}",
        partial_saved
            .iter()
            .zip(&eager_saved)
            .position(|(a, b)| a != b)
            .unwrap_or(0)
    );

    let calls = calls.lock().expect("calls");
    assert_eq!(
        calls.len() as u64,
        PARTIAL_MISSING_UNITS,
        "the save supplies every unit still missing, once"
    );
    for &offset in calls.iter() {
        assert!(
            in_ranges(offset, &PARTIAL_MISSING),
            "the resolver was called for {offset:#x}, which was not missing"
        );
    }
    let after_units: BTreeSet<u64> = calls[before_count..]
        .iter()
        .map(|&o| o - o % PARTIAL_UNIT)
        .collect();
    assert!(
        !after_units.is_empty(),
        "save_ram should have fetched at least one remaining missing unit"
    );
    assert!(
        before_units.is_disjoint(&after_units),
        "save_ram re-fetched units already supplied before save_ram: \
         before={before_units:#x?}, after={after_units:#x?}"
    );
    let expected_units: BTreeSet<u64> = PARTIAL_MISSING
        .iter()
        .flat_map(|&(start, len)| (start..start + len).step_by(PARTIAL_UNIT as usize))
        .collect();
    let all_units: BTreeSet<u64> = before_units.union(&after_units).copied().collect();
    assert_eq!(
        all_units, expected_units,
        "before_units union after_units should cover every missing unit"
    );
}

/// A resolver that fails for a page the guest touches ends the machine with a platform error,
/// the guest does not go on, and stopping the machine does not hang.
#[test]
fn restore_partial_failing_resolver_ends_machine_without_hanging() {
    if !kvm_available() {
        return;
    }

    let page = dirty_page_bytes();
    let tmp = TempDir::new("partial-fails");
    let img_path = tmp.path().join("ram.img");
    let state = partial_boot_and_save(&build_partial_fail_touch_guest_image(), &img_path);

    let asked = Arc::new(Mutex::new(Vec::<u64>::new()));
    let asked_cb = Arc::clone(&asked);
    let img = File::open(&img_path).expect("open ram.img");
    let missing = [(PARTIAL_FAIL_OFF, page)];
    let Some(prepared) = restore_partial_or_skip(partial_cfg(), &state, &missing, move |handle| {
        let after = PARTIAL_FAIL_OFF + page;
        handle
            .map_piece(0, img.as_fd(), 0, PARTIAL_FAIL_OFF)
            .map_err(io::Error::other)?;
        handle
            .map_piece(after, img.as_fd(), after, MIN_RAM_BYTES - after)
            .map_err(io::Error::other)?;
        Ok(move |image_offset: u64, _len: u64| {
            asked_cb.lock().expect("asked").push(image_offset);
            Err(io::Error::other("the fetch of a missing page failed"))
        })
    }) else {
        return;
    };

    let mut machine = prepared.start().expect("start the guest");
    let exit = machine
        .wait_exit(Instant::now() + TINY_DEADLINE)
        .expect("the machine ends when the resolver fails");
    assert!(
        matches!(
            exit,
            MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::Platform(_),
            }
        ),
        "{exit:?}"
    );
    assert!(
        !machine.serial_output().snapshot().contains(&b'!'),
        "the guest went on past the page that was refused"
    );
    assert_eq!(*asked.lock().expect("asked"), vec![PARTIAL_FAIL_OFF]);

    let t0 = Instant::now();
    assert_eq!(machine.stop(), exit);
    drop(machine);
    assert!(t0.elapsed() < TINY_DEADLINE, "stopping took too long");
}

/// A Linux guest restored with all of its RAM missing runs a command and still has the file it
/// wrote before the save; its memory arrives in 256 KiB units as it is touched.
#[test]
fn restore_partial_whole_image_missing_linux_guest() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "partial-linux");
    let root_path = tmp.path().join("rootfs.ext4");
    let ram_path = tmp.path().join("ram.img");

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        linux_config(rootfs_file, None, ExtraDevices::default()),
        &mut kernel,
    )
    .expect("Arm64Machine::start (partial restore, Linux)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"echo vivid-partial-secret-4291 > /tmp/before_save.txt\n\
          echo \"WR\"\"OTE:OK:END\"\n",
        deadline,
    );
    let wrote = wait_console_line_containing(&mut machine, "WROTE:", ":END", deadline, "WROTE");
    wait_prompt_after(&mut machine, wrote.as_bytes(), deadline, "WROTE");

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    {
        let mut ram = BufWriter::new(File::create(&ram_path).expect("create ram.img"));
        machine.save_ram(&mut ram).expect("save_ram");
        ram.flush().expect("flush ram.img");
    }
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let ram = File::open(&ram_path).expect("open ram.img");
    let supplied = Arc::new(AtomicUsize::new(0));
    let supplied_cb = Arc::clone(&supplied);
    let missing = [(0, GUEST_RAM_BYTES)];
    let config = linux_config(open_disk(&root_path, true), None, ExtraDevices::default());
    let Some(prepared) = restore_partial_or_skip(config, &state, &missing, move |handle| {
        Ok(move |image_offset: u64, _len: u64| {
            supplied_cb.fetch_add(1, Ordering::Relaxed);
            let start = image_offset - image_offset % PARTIAL_UNIT;
            handle
                .map_piece(start, ram.as_fd(), start, PARTIAL_UNIT)
                .map_err(io::Error::other)
        })
    }) else {
        return;
    };

    let mut machine = prepared.start().expect("start the restored guest");
    let deadline = Instant::now() + LINUX_BOOT_DEADLINE;
    write_all_console_input(&machine, b"echo \"CM\"\"D1:$(uname -s):END\"\n", deadline);
    let cmd1 = wait_console_line_containing(&mut machine, "CMD1:", ":END", deadline, "CMD1");
    assert_eq!(cmd1, "CMD1:Linux:END");
    wait_prompt_after(&mut machine, cmd1.as_bytes(), deadline, "CMD1");
    write_all_console_input(
        &machine,
        b"echo \"CM\"\"D2:$(cat /tmp/before_save.txt):END\"\n",
        deadline,
    );
    let cmd2 = wait_console_line_containing(&mut machine, "CMD2:", ":END", deadline, "CMD2");
    assert_eq!(cmd2, "CMD2:vivid-partial-secret-4291:END");
    wait_prompt_after(&mut machine, cmd2.as_bytes(), deadline, "CMD2");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let supplied = supplied.load(Ordering::Relaxed) as u64;
    assert!(supplied > 0, "the resolver was never called");
    assert!(
        supplied <= GUEST_RAM_BYTES / PARTIAL_UNIT,
        "the resolver was called {supplied} times"
    );
}
