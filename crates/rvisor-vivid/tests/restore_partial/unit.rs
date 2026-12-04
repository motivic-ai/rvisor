use core::sync::atomic::{AtomicBool, Ordering};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_platform::dirty_page_bytes;
use rvisor_vivid::x86_64::layout::MIN_RAM_BYTES;
use rvisor_vivid::x86_64::{MachineExit, X86_64Machine};
use rvisor_vivid::{Error, GuestAddress, RamImage, RamPiece};

use crate::helpers::*;

/// Restores a mixed guest image (part `map_piece`, part `fill` in `prepare`, rest missing and
/// resolved in 256 KiB units by both `fill` and `map_piece`) and checks the reply matches eager
/// `restore`, all resolver calls stay within missing ranges, and missing guest pages faulted.
#[test]
fn restore_partial_mixed_image_matches_eager_restore() {
    if !require_kvm() {
        return;
    }

    let tmp = TempDir::new("mixed");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    // Reference run via eager `restore`.
    let eager_reply = {
        let mut f = File::open(&img_path).expect("open ram.img for eager");
        let mut eager = StopOnDrop(
            X86_64Machine::restore(make_cfg(MIN_RAM_BYTES), &state, &mut f)
                .expect("eager restore")
                .start()
                .expect("start eager"),
        );
        assert!(
            eager.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "eager twin did not reply"
        );
        let reply = String::from_utf8(eager.0.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(eager.0.stop(), MachineExit::Stopped);
        reply
    };
    assert_eq!(eager_reply, expected_pattern_reply());

    // Layout:
    // - [0x00_0000, 0x24_0000): placed in `prepare` by `map_piece` (boot + code + Unit 0)
    // - [0x24_0000, 0x28_0000): placed in `prepare` by `fill` (Unit 1, split at unaligned byte)
    // - [0x28_0000, 0x30_0000): MISSING (Unit 2 resolved by `fill`, Unit 3 by `map_piece`)
    // - [0x30_0000, 0x34_0000): placed in `prepare` by `map_piece` (Unit 4)
    // - [0x34_0000, MIN_RAM_BYTES): MISSING (Unit 5 resolved by `fill`, rest by `map_piece`)
    let missing = [
        (0x28_0000u64, 2 * UNIT_BYTES),
        (0x34_0000u64, MIN_RAM_BYTES - 0x34_0000),
    ];
    let total_missing_units = (missing[0].1 + missing[1].1) / UNIT_BYTES;

    let calls = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img for partial"));
    let img_for_prepare = Arc::clone(&img_file);
    let calls_for_resolver = Arc::clone(&calls);

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_for_prepare.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            // Place Unit 1 with two unaligned `fill` calls inside `prepare`.
            let mut unit1 = vec![0u8; UNIT_BYTES as usize];
            img_for_prepare.read_exact_at(&mut unit1, 0x24_0000)?;
            handle
                .fill(0x24_0000, &unit1[..12345])
                .map_err(io::Error::other)?;
            handle
                .fill(0x24_0000 + 12345, &unit1[12345..])
                .map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img_for_prepare.as_fd(), 0x30_0000, UNIT_BYTES)
                .map_err(io::Error::other)?;

            let img_cb = Arc::clone(&img_for_prepare);
            let calls_cb = Arc::clone(&calls_for_resolver);
            Ok(move |image_offset: u64, len: u64| {
                calls_cb
                    .lock()
                    .expect("calls lock")
                    .push((image_offset, len));
                let unit_start = (image_offset / UNIT_BYTES) * UNIT_BYTES;
                let unit_len = UNIT_BYTES.min(MIN_RAM_BYTES - unit_start);
                if unit_start == 0x28_0000 || unit_start == 0x34_0000 {
                    let mut buf = vec![0u8; unit_len as usize];
                    img_cb.read_exact_at(&mut buf, unit_start)?;
                    handle.fill(unit_start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(unit_start, img_cb.as_fd(), unit_start, unit_len)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = StopOnDrop(prepared.start().expect("start partial"));
    assert!(
        partial.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "partial twin did not reply"
    );
    let partial_reply =
        String::from_utf8(partial.0.serial_output().snapshot()).expect("utf8 partial reply");
    assert_eq!(partial_reply, eager_reply);
    assert_eq!(partial.0.stop(), MachineExit::Stopped);
    drop(partial);

    let recorded = calls.lock().expect("calls lock");
    assert!(
        !recorded.is_empty(),
        "resolver was never called; missing pages must fault"
    );
    assert!(
        (recorded.len() as u64) <= total_missing_units,
        "resolver called {} times for {total_missing_units} missing units",
        recorded.len()
    );
    let mut hit_unit2 = false;
    let mut hit_unit3 = false;
    let mut hit_unit5 = false;
    for &(off, len) in recorded.iter() {
        assert_eq!(len, dirty_page_bytes());
        assert!(
            in_ranges(off, &missing),
            "resolver called for offset {off:#x} outside missing ranges"
        );
        if (0x28_0000..0x2c_0000).contains(&off) {
            hit_unit2 = true;
        } else if (0x2c_0000..0x30_0000).contains(&off) {
            hit_unit3 = true;
        } else if (0x34_0000..0x38_0000).contains(&off) {
            hit_unit5 = true;
        }
    }
    assert!(
        hit_unit2,
        "guest read of missing Unit 2 (fill) never faulted"
    );
    assert!(
        hit_unit3,
        "guest read of missing Unit 3 (map_piece) never faulted"
    );
    assert!(
        hit_unit5,
        "guest write of missing Unit 5 (fill) never faulted"
    );
}

/// Pausing and calling `save_ram` after a partial restore resolves every remaining missing range
/// and produces a RAM image byte-for-byte identical to an eager-restored twin driven through the
/// exact same steps.
#[test]
fn restore_partial_save_ram_matches_eager_twin_byte_for_byte() {
    if !require_kvm() {
        return;
    }

    let tmp = TempDir::new("save-after-partial");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    // Eager twin: restore, run to '!', pause, save RAM.
    let eager_saved = {
        let mut f = File::open(&img_path).expect("open ram.img");
        let mut eager = StopOnDrop(
            X86_64Machine::restore(make_cfg(MIN_RAM_BYTES), &state, &mut f)
                .expect("eager restore")
                .start()
                .expect("start eager"),
        );
        assert!(
            eager.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "eager twin did not reply"
        );
        eager.0.pause().expect("pause eager");
        let mut buf = Vec::with_capacity(MIN_RAM_BYTES as usize);
        eager.0.save_ram(&mut buf).expect("save_ram eager");
        assert_eq!(eager.0.stop(), MachineExit::Stopped);
        buf
    };

    let missing = [
        (0x28_0000u64, 2 * UNIT_BYTES),
        (0x34_0000u64, MIN_RAM_BYTES - 0x34_0000),
    ];
    let total_missing_units = (missing[0].1 + missing[1].1) / UNIT_BYTES;
    let calls = Arc::new(Mutex::new(Vec::<u64>::new()));
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));
    let img_p = Arc::clone(&img_file);
    let calls_p = Arc::clone(&calls);

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            let mut unit1 = vec![0u8; UNIT_BYTES as usize];
            img_p.read_exact_at(&mut unit1, 0x24_0000)?;
            handle.fill(0x24_0000, &unit1).map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img_p.as_fd(), 0x30_0000, UNIT_BYTES)
                .map_err(io::Error::other)?;

            let img_cb = Arc::clone(&img_p);
            let calls_cb = Arc::clone(&calls_p);
            Ok(move |image_offset: u64, _len: u64| {
                calls_cb.lock().expect("calls lock").push(image_offset);
                let unit_start = (image_offset / UNIT_BYTES) * UNIT_BYTES;
                let unit_len = UNIT_BYTES.min(MIN_RAM_BYTES - unit_start);
                if (unit_start / UNIT_BYTES).is_multiple_of(2) {
                    let mut buf = vec![0u8; unit_len as usize];
                    img_cb.read_exact_at(&mut buf, unit_start)?;
                    handle.fill(unit_start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(unit_start, img_cb.as_fd(), unit_start, unit_len)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = StopOnDrop(prepared.start().expect("start partial"));
    assert!(
        partial.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "partial twin did not reply"
    );
    partial.0.pause().expect("pause partial");
    let calls_before_save = calls.lock().expect("calls lock").len();
    assert!(
        calls_before_save >= 3,
        "guest should have faulted at least 3 units"
    );

    let mut partial_saved = Vec::with_capacity(MIN_RAM_BYTES as usize);
    partial
        .0
        .save_ram(&mut partial_saved)
        .expect("save_ram partial");
    assert_eq!(partial.0.stop(), MachineExit::Stopped);
    drop(partial);

    assert_eq!(partial_saved.len(), eager_saved.len());
    assert_eq!(partial_saved, eager_saved);

    let recorded = calls.lock().expect("calls lock");
    assert_eq!(
        recorded.len() as u64,
        total_missing_units,
        "save_ram should resolve every remaining missing unit once"
    );
    for &off in recorded.iter() {
        assert!(
            in_ranges(off, &missing),
            "resolver called for offset {off:#x} outside missing ranges"
        );
    }
}

/// Refuses empty, misaligned, out-of-image, and overlapping `missing` ranges before KVM is opened
/// or `prepare` runs, and after `prepare` returns refuses `fill` and `map_piece` outside `missing`
/// without altering RAM while allowing both anywhere inside `prepare`.
#[test]
fn restore_partial_refusals_before_kvm_and_after_prepare() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let ps_usize = ps as usize;
    let tmp = TempDir::new("refusals");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    let check_refused = |missing: &[(u64, u64)], expected: Error| {
        let called = Arc::new(AtomicBool::new(false));
        let called_c = Arc::clone(&called);
        let err =
            X86_64Machine::restore_partial(make_cfg(MIN_RAM_BYTES), &state, missing, move |_| {
                called_c.store(true, Ordering::SeqCst);
                Ok(|_, _| Ok(()))
            })
            .err();
        assert_eq!(err, Some(expected));
        assert!(
            !called.load(Ordering::SeqCst),
            "prepare must not run when missing validation fails"
        );
    };

    check_refused(&[(0, 0)], Error::RamPieceEmpty);
    check_refused(
        &[(1, ps)],
        Error::RamPieceNotAligned {
            field: "image_offset",
            value: 1,
            align: ps,
        },
    );
    check_refused(
        &[(0, ps + 1)],
        Error::RamPieceNotAligned {
            field: "len",
            value: ps + 1,
            align: ps,
        },
    );
    check_refused(
        &[(MIN_RAM_BYTES - ps, 2 * ps)],
        Error::RamPieceOutOfBounds {
            image_offset: MIN_RAM_BYTES - ps,
            len: 2 * ps,
            ram_bytes: MIN_RAM_BYTES,
        },
    );
    check_refused(
        &[(u64::MAX - ps + 1, ps)],
        Error::RamPieceOutOfBounds {
            image_offset: u64::MAX - ps + 1,
            len: ps,
            ram_bytes: MIN_RAM_BYTES,
        },
    );
    check_refused(
        &[(2 * ps, 2 * ps), (3 * ps, 2 * ps)],
        Error::RamPieceOverlap,
    );

    // Inside `prepare`: `fill` (even unaligned) and `map_piece` are allowed anywhere.
    // After `prepare`: both outside `missing` (and unaligned `fill` inside `missing`) are refused
    // and leave guest memory untouched.
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));
    let img_p = Arc::clone(&img_file);
    let captured_handle: Arc<Mutex<Option<RamImage>>> = Arc::new(Mutex::new(None));
    let captured_p = Arc::clone(&captured_handle);
    let missing = [(FAIL_ADDR, 4 * ps)];
    let sentinel = b"prepare-unaligned-sentinel";
    let sentinel_off = 0x20_0000u64 + 7;
    let mapped_off = 0x21_0000u64;

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, mapped_off)
                .map_err(io::Error::other)?;
            handle
                .map_piece(mapped_off, img_p.as_fd(), mapped_off, ps)
                .map_err(io::Error::other)?;
            handle
                .fill(sentinel_off, sentinel)
                .map_err(io::Error::other)?;
            *captured_p.lock().expect("handle lock") = Some(handle.clone());
            Ok(move |off: u64, len: u64| {
                handle
                    .fill(off, &vec![0u8; len as usize])
                    .map_err(io::Error::other)
            })
        })
    else {
        return;
    };

    let post_handle = captured_handle
        .lock()
        .expect("handle lock")
        .take()
        .expect("captured RamImage");

    assert_eq!(
        post_handle.fill(0x20_0000, &vec![0xeeu8; ps_usize]),
        Err(Error::RamPieceOutsideMissing {
            image_offset: 0x20_0000,
            len: ps,
        })
    );
    assert_eq!(
        post_handle.fill(FAIL_ADDR - ps, &vec![0xeeu8; 2 * ps_usize]),
        Err(Error::RamPieceOutsideMissing {
            image_offset: FAIL_ADDR - ps,
            len: 2 * ps,
        })
    );
    assert_eq!(
        post_handle.map_piece(mapped_off, img_file.as_fd(), 0, ps),
        Err(Error::RamPieceOutsideMissing {
            image_offset: mapped_off,
            len: ps,
        })
    );
    assert_eq!(
        post_handle.map_piece(FAIL_ADDR + 3 * ps, img_file.as_fd(), 0, 2 * ps),
        Err(Error::RamPieceOutsideMissing {
            image_offset: FAIL_ADDR + 3 * ps,
            len: 2 * ps,
        })
    );
    assert_eq!(
        post_handle.fill(FAIL_ADDR + 1, &vec![0xeeu8; ps_usize]),
        Err(Error::RamPieceNotAligned {
            field: "image_offset",
            value: FAIL_ADDR + 1,
            align: ps,
        })
    );
    assert_eq!(
        post_handle.fill(FAIL_ADDR, &[0xeeu8; 99]),
        Err(Error::RamPieceNotAligned {
            field: "len",
            value: 99,
            align: ps,
        })
    );

    // Verify none of the refused post-prepare calls changed guest RAM.
    let mut machine = StopOnDrop(prepared.start().expect("start refusal machine"));
    machine.0.pause().expect("pause refusal machine");
    let mut got_sentinel = vec![0u8; sentinel.len()];
    machine
        .0
        .read_guest_memory(GuestAddress(sentinel_off), &mut got_sentinel)
        .expect("read sentinel");
    assert_eq!(got_sentinel.as_slice(), sentinel);

    let mut expected_mapped = vec![0u8; ps_usize];
    img_file
        .read_exact_at(&mut expected_mapped, mapped_off)
        .expect("read expected mapped page");
    let mut got_mapped = vec![0u8; ps_usize];
    machine
        .0
        .read_guest_memory(GuestAddress(mapped_off), &mut got_mapped)
        .expect("read mapped page");
    assert_eq!(got_mapped, expected_mapped);
    assert_eq!(machine.0.stop(), MachineExit::Stopped);
}

fn count_proc_tasks() -> usize {
    fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .filter_map(Result::ok)
        .count()
}

fn has_uffd_watcher_thread() -> bool {
    fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .filter_map(Result::ok)
        .any(|entry| {
            fs::read_to_string(entry.path().join("comm"))
                .map(|s| s.trim() == "rvisor-uffd")
                .unwrap_or(false)
        })
}

fn wait_for_task_count(target: usize, timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        let count = count_proc_tasks();
        if count == target || Instant::now() >= deadline {
            return count;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// With an empty `missing` list, `restore_partial` behaves as `restore_mapped` does (same guest
/// reply) and creates no `userfaultfd` watcher thread (verified by thread count in an isolated
/// child process).
#[test]
fn restore_partial_empty_missing_matches_mapped_and_spawns_no_watcher() {
    const ENV_KEY: &str = "RVISOR_RESTORE_PARTIAL_NO_WATCHER_CHILD";
    if std::env::var_os(ENV_KEY).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(ENV_KEY, "1")
            .args([
                "--exact",
                "unit::restore_partial_empty_missing_matches_mapped_and_spawns_no_watcher",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated thread-count child");
        let mut guard = ChildGuard(Some(child));

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                Some(status) => {
                    guard.0 = None;
                    assert!(status.success(), "thread-count child failed: {status}");
                    return;
                }
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                None => panic!("thread-count child timed out"),
            }
        }
    }

    if !require_kvm() {
        return;
    }

    let tasks_before = count_proc_tasks();
    let tmp = TempDir::new("empty-missing");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    let img_file = File::open(&img_path).expect("open ram.img");
    let (mapped_reply, mapped_prepared_tasks, mapped_running_tasks) = {
        let piece = [RamPiece {
            image_offset: 0,
            file: img_file.as_fd(),
            file_offset: 0,
            len: MIN_RAM_BYTES,
        }];
        let prepared = X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &piece)
            .expect("restore_mapped");
        let prepared_tasks = count_proc_tasks();
        let mut mapped = StopOnDrop(prepared.start().expect("start mapped"));
        assert!(
            mapped.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "mapped twin did not reply"
        );
        let running_tasks = count_proc_tasks();
        let reply = String::from_utf8(mapped.0.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(mapped.0.stop(), MachineExit::Stopped);
        (reply, prepared_tasks, running_tasks)
    };

    // Wait for all previous machine threads to finish exiting /proc/self/task.
    assert_eq!(
        wait_for_task_count(tasks_before, Duration::from_secs(5)),
        tasks_before,
        "previous machine threads did not exit"
    );
    assert!(!has_uffd_watcher_thread());

    let img_arc = Arc::new(img_file);
    let img_p = Arc::clone(&img_arc);
    let prepared =
        X86_64Machine::restore_partial(make_cfg(MIN_RAM_BYTES), &state, &[], move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, MIN_RAM_BYTES)
                .map_err(io::Error::other)?;
            Ok(|_, _| Ok(()))
        })
        .expect("restore_partial with empty missing");

    assert_eq!(
        count_proc_tasks(),
        tasks_before,
        "restore_partial with empty missing must not spawn a watcher thread"
    );
    assert_eq!(count_proc_tasks(), mapped_prepared_tasks);
    assert!(!has_uffd_watcher_thread());

    let mut partial = StopOnDrop(prepared.start().expect("start empty-missing partial"));
    assert!(
        partial.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "empty-missing partial did not reply"
    );
    assert_eq!(
        count_proc_tasks(),
        mapped_running_tasks,
        "running empty-missing machine must have the same thread count as restore_mapped"
    );
    assert!(!has_uffd_watcher_thread());
    let partial_reply =
        String::from_utf8(partial.0.serial_output().snapshot()).expect("utf8 reply");
    assert_eq!(partial_reply, mapped_reply);
    assert_eq!(partial.0.stop(), MachineExit::Stopped);
    drop(partial);

    assert_eq!(
        wait_for_task_count(tasks_before, Duration::from_secs(5)),
        tasks_before,
        "threads leaked after empty-missing partial machine drop"
    );
}

/// When `prepare` returns an error, a clone it kept places nothing afterwards.
#[test]
fn restore_partial_failed_prepare_closes_the_handle() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("failed-prepare");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = File::open(&img_path).expect("open ram.img");

    let kept = Arc::new(Mutex::new(None::<RamImage>));
    let kept_p = Arc::clone(&kept);
    let err = X86_64Machine::restore_partial(
        make_cfg(MIN_RAM_BYTES),
        &state,
        &[(FAIL_ADDR, ps)],
        move |handle| -> io::Result<NoResolver> {
            handle.fill(1, &[1]).map_err(io::Error::other)?;
            *kept_p.lock().expect("kept lock") = Some(handle);
            Err(io::Error::new(io::ErrorKind::NotFound, "prepare fails"))
        },
    )
    .err()
    .expect("restore_partial must fail when prepare does");
    assert_eq!(err, Error::Io(io::ErrorKind::NotFound));

    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");
    assert_closed(&handle, &img, "failed prepare");
}

/// When `prepare` panics, the panic reaches the caller and a clone it kept places nothing
/// afterwards.
#[test]
fn restore_partial_panicking_prepare_closes_the_handle() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("panicking-prepare");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = File::open(&img_path).expect("open ram.img");

    let kept = Arc::new(Mutex::new(None::<RamImage>));
    let kept_p = Arc::clone(&kept);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        X86_64Machine::restore_partial(
            make_cfg(MIN_RAM_BYTES),
            &state,
            &[(FAIL_ADDR, ps)],
            move |handle| -> io::Result<NoResolver> {
                *kept_p.lock().expect("kept lock") = Some(handle);
                panic!("prepare panics, as this test intends");
            },
        )
        .is_ok()
    }));
    assert!(
        unwound.is_err(),
        "the panic in prepare must reach the caller"
    );

    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");
    assert_closed(&handle, &img, "panicking prepare");
}

/// With nothing declared missing, the handle places nothing once `prepare` has returned.
#[test]
fn restore_partial_with_nothing_missing_places_nothing_after_prepare() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("nothing-missing");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_pattern_guest_elf(), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));

    let kept = Arc::new(Mutex::new(None::<RamImage>));
    let kept_p = Arc::clone(&kept);
    let img_p = Arc::clone(&img);
    let prepared = X86_64Machine::restore_partial(
        make_cfg(MIN_RAM_BYTES),
        &state,
        &[],
        move |handle| -> io::Result<NoResolver> {
            handle
                .map_piece(0, img_p.as_fd(), 0, MIN_RAM_BYTES)
                .map_err(io::Error::other)?;
            *kept_p.lock().expect("kept lock") = Some(handle);
            Ok(|_, _| Err(io::Error::other("nothing is missing")))
        },
    )
    .expect("restore_partial with nothing missing");
    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");

    let junk_page = vec![0xeeu8; ps as usize];
    let refused = Err(Error::RamPieceOutsideMissing {
        image_offset: READ_BASE,
        len: ps,
    });
    assert_eq!(handle.fill(READ_BASE, &junk_page), refused);
    assert_eq!(handle.map_piece(READ_BASE, img.as_fd(), 0, ps), refused);

    let mut machine = StopOnDrop(prepared.start().expect("start"));
    assert_eq!(handle.fill(READ_BASE, &junk_page), refused);
    assert!(
        machine.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "guest did not reply"
    );
    let reply = String::from_utf8(machine.0.serial_output().snapshot()).expect("utf8 reply");
    assert_eq!(reply, expected_pattern_reply());
    assert_eq!(machine.0.stop(), MachineExit::Stopped);
    drop(machine);
    assert_closed(&handle, &img, "nothing missing");
}
