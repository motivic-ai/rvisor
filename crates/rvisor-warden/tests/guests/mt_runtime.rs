#![forbid(unsafe_code)]

//! Multi-threaded Rust `std` runtime guest workload for `rvisor-warden`.
//!
//! Exercises `std::thread::spawn`/`join`, `thread_local!` (including TLS
//! destructors), `Barrier`, `Mutex`, `Condvar`, `RwLock`, `mpsc`, concurrent
//! heap/`mmap`/`munmap`/demand-zero faults, concurrent TmpFs file I/O and
//! `std::io::pipe()`, thread churn, and `std::process::exit(0)` (`exit_group`)
//! from a worker thread.
//!
//! Usage: `mt-runtime [work_dir]`
//! Prints deterministic summary lines to stdout (independent of `work_dir`,
//! PIDs, or memory addresses) so native Linux output and `rvisor-warden` output
//! can be compared byte-for-byte.

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, RwLock, mpsc};
use std::thread;
use std::time::Duration;

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Phase 1: 8 threads, distinct `thread_local!` slots, `Barrier`, `RwLock`,
/// and a bounded `Mutex` + `Condvar` producer-consumer queue (2,000 items
/// across 4 producers + 4 consumers).
fn phase1_threads_sync() -> u64 {
    thread_local! {
        static TLS_VAL: Cell<u64> = const { Cell::new(0) };
    }

    const NUM_WORKERS: usize = 8;
    const PRODUCERS: usize = 4;
    const CONSUMERS: usize = 4;
    const ITEMS_PER_PRODUCER: usize = 500;
    const TOTAL_ITEMS: usize = PRODUCERS * ITEMS_PER_PRODUCER;
    const QUEUE_CAP: usize = 16;

    let barrier = Arc::new(Barrier::new(NUM_WORKERS));
    let tls_addrs = Arc::new(Mutex::new(HashSet::<usize>::new()));
    let rwlock = Arc::new(RwLock::new((0u64, 0u64)));

    struct QueueState {
        buf: VecDeque<u64>,
        done_producers: usize,
    }
    let queue = Arc::new((
        Mutex::new(QueueState {
            buf: VecDeque::with_capacity(QUEUE_CAP),
            done_producers: 0,
        }),
        Condvar::new(), // not_empty
        Condvar::new(), // not_full
    ));

    let produced_sum = Arc::new(AtomicU64::new(0));
    let consumed_sum = Arc::new(AtomicU64::new(0));
    let consumed_count = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::with_capacity(NUM_WORKERS);
    for id in 0..NUM_WORKERS {
        let barrier = Arc::clone(&barrier);
        let tls_addrs = Arc::clone(&tls_addrs);
        let rwlock = Arc::clone(&rwlock);
        let queue = Arc::clone(&queue);
        let produced_sum = Arc::clone(&produced_sum);
        let consumed_sum = Arc::clone(&consumed_sum);
        let consumed_count = Arc::clone(&consumed_count);

        handles.push(thread::spawn(move || {
            // 1a. Verify thread-local storage is distinct and preserved across a barrier.
            let expected = mix64((id as u64).wrapping_add(0x1001));
            let addr = TLS_VAL.with(|cell| {
                assert_eq!(cell.get(), 0, "fresh TLS must be zero-initialized");
                cell.set(expected);
                std::ptr::from_ref(cell) as usize
            });
            tls_addrs.lock().unwrap().insert(addr);
            barrier.wait();
            TLS_VAL.with(|cell| {
                assert_eq!(
                    cell.get(),
                    expected,
                    "TLS clobbered across threads for worker {id}"
                );
            });

            // 1b. Exercise RwLock with concurrent writers and readers.
            for iter in 0..32u64 {
                if (id + iter as usize) % 4 == 0 {
                    let mut guard = rwlock.write().unwrap();
                    guard.0 = guard.0.wrapping_add(1);
                    guard.1 = guard.0.wrapping_mul(3);
                } else {
                    let guard = rwlock.read().unwrap();
                    assert_eq!(guard.1, guard.0.wrapping_mul(3), "RwLock invariant broken");
                }
            }
            barrier.wait();

            // 1c. Bounded Mutex + Condvar producer-consumer queue.
            let (lock, not_empty, not_full) = &*queue;
            if id < PRODUCERS {
                let mut local_sum = 0u64;
                for seq in 0..ITEMS_PER_PRODUCER {
                    let val = mix64(((id as u64) << 32) | (seq as u64));
                    let mut st = lock.lock().unwrap();
                    while st.buf.len() >= QUEUE_CAP {
                        st = not_full.wait(st).unwrap();
                    }
                    st.buf.push_back(val);
                    local_sum = local_sum.wrapping_add(val);
                    not_empty.notify_one();
                }
                produced_sum.fetch_add(local_sum, Ordering::Relaxed);
                let mut st = lock.lock().unwrap();
                st.done_producers += 1;
                if st.done_producers == PRODUCERS {
                    not_empty.notify_all();
                }
            } else {
                let mut local_sum = 0u64;
                let mut local_count = 0usize;
                loop {
                    let mut st = lock.lock().unwrap();
                    while st.buf.is_empty() && st.done_producers < PRODUCERS {
                        st = not_empty.wait(st).unwrap();
                    }
                    if let Some(val) = st.buf.pop_front() {
                        not_full.notify_one();
                        drop(st);
                        local_sum = local_sum.wrapping_add(val);
                        local_count += 1;
                    } else {
                        break;
                    }
                }
                consumed_sum.fetch_add(local_sum, Ordering::Relaxed);
                consumed_count.fetch_add(local_count, Ordering::Relaxed);
            }
        }));
    }

    for h in handles {
        h.join().expect("phase 1 worker panicked");
    }

    assert_eq!(
        tls_addrs.lock().unwrap().len(),
        NUM_WORKERS,
        "expected {NUM_WORKERS} distinct TLS addresses"
    );
    let rw_final = *rwlock.read().unwrap();
    assert_eq!(rw_final.0, 64, "expected 64 RwLock writes");
    assert_eq!(rw_final.1, 64 * 3);
    assert_eq!(consumed_count.load(Ordering::Acquire), TOTAL_ITEMS);
    let psum = produced_sum.load(Ordering::Acquire);
    let csum = consumed_sum.load(Ordering::Acquire);
    assert_eq!(psum, csum, "producer/consumer checksum mismatch");
    let _ = CONSUMERS;
    csum
}

/// Phase 2: 6 threads simultaneously allocate, write, verify, and drop large
/// `Vec<u8>` buffers (64 KiB – 512 KiB), driving concurrent `mmap`/`munmap`
/// and demand-zero faults in a shared address space.
fn phase2_concurrent_mmap() -> u64 {
    const THREADS: usize = 6;
    const ROUNDS: usize = 12;
    const SIZES: [usize; 4] = [64 * 1024, 128 * 1024, 256 * 1024, 512 * 1024];

    let barrier = Arc::new(Barrier::new(THREADS));
    let total_checksum = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::with_capacity(THREADS);

    for tid in 0..THREADS {
        let barrier = Arc::clone(&barrier);
        let total_checksum = Arc::clone(&total_checksum);
        handles.push(thread::spawn(move || {
            let mut local_sum = 0u64;
            for round in 0..ROUNDS {
                barrier.wait();
                let size = SIZES[(tid + round) % SIZES.len()];
                let mut buf = vec![0u8; size];
                let pages = size / 4096;
                // Write a unique deterministic marker into every 4 KiB page.
                for p in 0..pages {
                    let tag = ((tid as u8).wrapping_mul(31))
                        .wrapping_add((round as u8).wrapping_mul(17))
                        .wrapping_add(p as u8);
                    let base = p * 4096;
                    buf[base] = tag;
                    buf[base + 2047] = tag ^ 0x5a;
                    buf[base + 4095] = tag ^ 0xa5;
                }
                // Verify every page before dropping (unmapping).
                let mut round_hash = 0u64;
                for p in 0..pages {
                    let tag = ((tid as u8).wrapping_mul(31))
                        .wrapping_add((round as u8).wrapping_mul(17))
                        .wrapping_add(p as u8);
                    let base = p * 4096;
                    assert_eq!(
                        buf[base], tag,
                        "page head corruption tid={tid} round={round} p={p}"
                    );
                    assert_eq!(
                        buf[base + 2047],
                        tag ^ 0x5a,
                        "page mid corruption tid={tid} round={round} p={p}"
                    );
                    assert_eq!(
                        buf[base + 4095],
                        tag ^ 0xa5,
                        "page tail corruption tid={tid} round={round} p={p}"
                    );
                    round_hash = round_hash.wrapping_add(mix64(
                        ((tid as u64) << 24)
                            | ((round as u64) << 16)
                            | ((p as u64) << 8)
                            | (tag as u64),
                    ));
                }
                local_sum = local_sum.wrapping_add(round_hash);
                drop(buf);
            }
            total_checksum.fetch_add(local_sum, Ordering::Relaxed);
        }));
    }

    for h in handles {
        h.join().expect("phase 2 worker panicked");
    }
    total_checksum.load(Ordering::Acquire)
}

/// Phase 3: 4 threads concurrently create/write/read/unlink files under
/// `work_dir` AND exchange messages over OS pipes (`std::io::pipe`) and
/// `std::sync::mpsc`.
fn phase3_vfs_pipes_mpsc(work_dir: &Path) -> (u64, u64, u64) {
    const THREADS: usize = 4;
    const FILES_PER_THREAD: usize = 12;

    let (mpsc_tx, mpsc_rx) = mpsc::channel::<u64>();
    let barrier = Arc::new(Barrier::new(THREADS));
    let vfs_sum = Arc::new(AtomicU64::new(0));
    let pipe_sum = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::with_capacity(THREADS);
    for tid in 0..THREADS {
        let dir = work_dir.to_path_buf();
        let barrier = Arc::clone(&barrier);
        let tx = mpsc_tx.clone();
        let vfs_sum = Arc::clone(&vfs_sum);
        let pipe_sum = Arc::clone(&pipe_sum);

        handles.push(thread::spawn(move || {
            barrier.wait();

            // 3a. Concurrent TmpFs file create/write/read/verify/unlink.
            let mut local_vfs = 0u64;
            for fidx in 0..FILES_PER_THREAD {
                let path = dir.join(format!("mt-t{tid}-f{fidx}.bin"));
                let len = 1024 * (1 + ((tid + fidx) % 8));
                let mut payload = Vec::with_capacity(len);
                let mut expected_hash = 0u64;
                for i in 0..len {
                    let b = ((tid * 37 + fidx * 13 + i) & 0xff) as u8;
                    payload.push(b);
                    expected_hash =
                        expected_hash.wrapping_add((b as u64).wrapping_mul(i as u64 + 1));
                }

                {
                    let mut file = File::options()
                        .create_new(true)
                        .read(true)
                        .write(true)
                        .open(&path)
                        .expect("create temp file");
                    file.write_all(&payload).expect("write temp file");
                    file.seek(SeekFrom::Start(0)).expect("seek temp file");
                    let mut readback = Vec::new();
                    file.read_to_end(&mut readback).expect("read temp file");
                    assert_eq!(readback, payload, "file content mismatch for {path:?}");
                }
                fs::remove_file(&path).expect("unlink temp file");
                assert!(!path.exists(), "file still exists after unlink: {path:?}");
                local_vfs = local_vfs.wrapping_add(mix64(expected_hash ^ (len as u64)));
            }
            vfs_sum.fetch_add(local_vfs, Ordering::Relaxed);

            // 3b. OS pipe pair between this worker and a paired helper thread.
            let (mut reader, mut writer) = io::pipe().expect("io::pipe");
            let writer_thread = thread::spawn(move || {
                let mut buf = [0u8; 256];
                for chunk in 0..32u64 {
                    for (i, byte) in buf.iter_mut().enumerate() {
                        *byte = (((tid as u64) * 53 + chunk * 19 + i as u64) & 0xff) as u8;
                    }
                    writer.write_all(&buf).expect("pipe write");
                }
            });
            let mut got = Vec::new();
            reader.read_to_end(&mut got).expect("pipe read");
            writer_thread.join().expect("pipe writer panicked");
            assert_eq!(got.len(), 32 * 256);
            let mut local_pipe = 0u64;
            for (i, &b) in got.iter().enumerate() {
                local_pipe = local_pipe.wrapping_add((b as u64).wrapping_mul(i as u64 + 3));
            }
            pipe_sum.fetch_add(mix64(local_pipe), Ordering::Relaxed);

            // 3c. mpsc channel messages back to main thread.
            for seq in 0..64u64 {
                tx.send(mix64(((tid as u64) << 16) | seq))
                    .expect("mpsc send");
            }
        }));
    }
    drop(mpsc_tx);

    let mut mpsc_total = 0u64;
    let mut mpsc_count = 0usize;
    for msg in mpsc_rx {
        mpsc_total = mpsc_total.wrapping_add(msg);
        mpsc_count += 1;
    }
    assert_eq!(mpsc_count, THREADS * 64);

    for h in handles {
        h.join().expect("phase 3 worker panicked");
    }

    (
        vfs_sum.load(Ordering::Acquire),
        pipe_sum.load(Ordering::Acquire),
        mpsc_total,
    )
}

/// Phase 4: Spawn and join 32 short-lived threads in 8 waves of 4, exercising
/// TLS destructors, `clear_child_tid` futex wake, `clone` + `exit` recycling,
/// and stack reuse.
fn phase4_thread_churn() -> (usize, u64) {
    const WAVES: usize = 8;
    const PER_WAVE: usize = 4;

    struct TlsDropGuard {
        counter: Arc<AtomicUsize>,
        value: u64,
    }
    impl Drop for TlsDropGuard {
        fn drop(&mut self) {
            if self.value != 0 {
                self.counter.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    thread_local! {
        static DROP_GUARD: std::cell::RefCell<Option<TlsDropGuard>> = const { std::cell::RefCell::new(None) };
    }

    let drops = Arc::new(AtomicUsize::new(0));
    let mut sum = 0u64;

    for wave in 0..WAVES {
        let mut handles = Vec::with_capacity(PER_WAVE);
        for slot in 0..PER_WAVE {
            let drops = Arc::clone(&drops);
            handles.push(thread::spawn(move || {
                let id = (wave * PER_WAVE + slot + 1) as u64;
                DROP_GUARD.with(|g| {
                    *g.borrow_mut() = Some(TlsDropGuard {
                        counter: drops,
                        value: id,
                    });
                });
                mix64(id)
            }));
        }
        for h in handles {
            sum = sum.wrapping_add(h.join().expect("phase 4 worker panicked"));
        }
    }

    let drop_count = drops.load(Ordering::Acquire);
    assert_eq!(drop_count, WAVES * PER_WAVE, "TLS destructors missed");
    (drop_count, sum)
}

/// Phase 5: Spawn background workers that stay blocked while a dedicated
/// worker calls `std::process::exit(0)` (`exit_group(0)`), verifying clean
/// whole-group teardown from a non-leader thread.
fn phase5_worker_exit_group() -> ! {
    const SLEEPERS: usize = 3;
    let ready = Arc::new(Barrier::new(SLEEPERS + 2)); // sleepers + exiter + main
    let park = Arc::new((Mutex::new(false), Condvar::new()));

    for _ in 0..SLEEPERS {
        let ready = Arc::clone(&ready);
        let park = Arc::clone(&park);
        thread::spawn(move || {
            ready.wait();
            let (lock, cv) = &*park;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cv.wait(guard).unwrap();
            }
        });
    }

    let ready_exiter = Arc::clone(&ready);
    thread::spawn(move || {
        ready_exiter.wait();
        // Let sleepers enter futex wait before firing exit_group(0).
        thread::sleep(Duration::from_millis(5));
        println!("phase5=worker_exit_group");
        let _ = io::stdout().flush();
        std::process::exit(0);
    });

    ready.wait();
    // Main thread blocks until exit_group terminates the thread group.
    let (lock, cv) = &*park;
    let mut guard = lock.lock().unwrap();
    while !*guard {
        guard = cv.wait(guard).unwrap();
    }
    unreachable!("exit_group should have terminated the thread group")
}

/// Hold mode for external signal delivery tests: keeps 2 worker threads
/// actively allocating/writing memory and 2 worker threads + main blocked on a
/// `Condvar` until the host delivers `SIGTERM` or `SIGKILL`.
fn hold_for_signal() -> ! {
    let ready = Arc::new(Barrier::new(5));
    let park = Arc::new((Mutex::new(false), Condvar::new()));

    for _ in 0..2 {
        let ready = Arc::clone(&ready);
        let park = Arc::clone(&park);
        thread::spawn(move || {
            ready.wait();
            let (lock, cv) = &*park;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cv.wait(guard).unwrap();
            }
        });
    }

    for tid in 0..2u8 {
        let ready = Arc::clone(&ready);
        thread::spawn(move || {
            ready.wait();
            let mut round = 0u8;
            loop {
                let mut buf = vec![tid.wrapping_add(round); 64 * 1024];
                std::hint::black_box(&mut buf);
                round = round.wrapping_add(1);
                thread::sleep(Duration::from_millis(1));
            }
        });
    }

    ready.wait();
    println!("hold=ready");
    let _ = io::stdout().flush();

    let (lock, cv) = &*park;
    let mut guard = lock.lock().unwrap();
    while !*guard {
        guard = cv.wait(guard).unwrap();
    }
    unreachable!("signal should have terminated the thread group")
}

fn main() {
    let arg1 = std::env::args().nth(1);
    if arg1.as_deref() == Some("--hold") {
        hold_for_signal();
    }
    let work_dir = arg1
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));

    let p1 = phase1_threads_sync();
    println!("phase1=ok checksum={p1:#018x}");

    let p2 = phase2_concurrent_mmap();
    println!("phase2=ok checksum={p2:#018x}");

    let (vfs_c, pipe_c, mpsc_c) = phase3_vfs_pipes_mpsc(&work_dir);
    println!("phase3=ok vfs={vfs_c:#018x} pipe={pipe_c:#018x} mpsc={mpsc_c:#018x}");

    let (drops, p4) = phase4_thread_churn();
    println!("phase4=ok drops={drops} checksum={p4:#018x}");

    let _ = io::stdout().flush();
    phase5_worker_exit_group();
}
