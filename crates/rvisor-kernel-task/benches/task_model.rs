#![forbid(unsafe_code)]

//! Reproducible benchmark settling G1 Decision 2 (`docs/roadmap/kernel.md`):
//! **Task model: host OS thread per guest thread vs green threads on a fixed
//! worker pool**.
//!
//! Measures both models in the SAME invocation on the SAME machine across
//! `N = 1, 64, 1_000, 10_000` parked guest tasks (reporting actual `N` and any
//! host/runtime cap hit by 1:1 OS threads, including
//! `QuiescenceDomain::MAX_REGISTERED_THREADS = 256`):
//!
//! 1. **Memory (RSS / PSS / VmSize):** clean per-config child process reading
//!    `/proc/self/smaps_rollup` (`Rss`, `Pss`, `Private_Dirty`) and
//!    `/proc/self/status` (`VmRSS`, `VmSize`, `Threads`) before/after spawning
//!    and parking `N` tasks:
//!    - `table_only`: `TaskTables` + `WaitTable` rows only (baseline shared by both models)
//!    - `green_pool`: `TaskTables` + `WaitTable` + `N` parked green-task state machines + `P = 4` worker OS threads
//!    - `os_thread_64k`: `TaskTables` + `WaitTable` + `N` parked OS threads (64 KiB stack)
//!    - `os_thread_default`: `TaskTables` + `WaitTable` + `N` parked OS threads (default Rust 2 MiB stack)
//! 2. **Wake latency (p50 / p95 / p99 ns):** waking a parked guest task through
//!    `WaitTable::notify` / `WaitTable::notify_with_inline_observer`:
//!    - `os_thread`: `WaitTable::notify` -> `TaskWaiterTable` condvar -> host OS thread wakes from `wait_with_ticket`
//!    - `green_idle_pool`: `WaitTable::notify_with_inline_observer` -> worker pool queue -> sleeping worker wakes from pool condvar + `resume_owner`
//!    - `green_warm_pool`: `WaitTable::notify_with_inline_observer` -> worker pool queue -> already-running worker pops + `resume_owner` (no host futex)
//! 3. **Quiescence & per-syscall overhead (ns/op):**
//!    - Hot-path syscall offline/online + `quiesce()` cycle
//!    - `QuiescenceDomain::advance()` scan cost with `N` registered offline OS threads (`1, 64, 255`) vs `P = 4` green-pool workers (constant across `N = 1..10_000`)
//!    - Per-thread `QuiescenceDomain::register` + drop cost (paid on OS-thread spawn/exit; zero for green tasks)
//! 4. **Stop-the-world pause time (p50 / p95 / p99 us):**
//!    - `StopTheWorldCoordinator::stop_the_world_with_caller` across `N = 1, 64, 255` parked OS threads (capped by `QuiescenceDomain::MAX_REGISTERED_THREADS = 256`)
//!    - Green-thread STW across `N = 1, 64, 255, 1_000, 10_000` parked green tasks on `P = 4` worker threads (`QuiescenceDomain::request_park_all` + `wait_all_parked` + `alive_tasks()` + `ownership_state()` + `try_claim_task()` verification)
//!
//! Run with:
//! `cargo bench -p rvisor-kernel-task --bench task_model`

use core::hint::black_box;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::collections::{HashMap, VecDeque};
use std::process::Command;
use std::sync::{Arc, Barrier, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_core::kind::{Task, WaitEntry, WaitQueue};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_table::{
    DeferredList, Handle, MAX_REGISTERED_THREADS, OwnershipState, ParkedOwner, QuiescenceDomain,
};
use rvisor_kernel_task::{
    StopTheWorldCoordinator, TaskHandleSet, TaskTables, WaitKind, WaitResult, WakeKind,
};

const GREEN_WORKERS: usize = 4;
const OS_MIN_STACK_BYTES: usize = 64 * 1024;
const MEMORY_COUNTS: &[usize] = &[1, 64, 1_000, 10_000];
const WAKE_WARMUP: usize = 200;
const WAKE_SAMPLES: usize = 2_000;
const STW_WARMUP: usize = 5;
const STW_SAMPLES: usize = 30;
const QUIESCE_ITERS: usize = 200_000;
const ADVANCE_ITERS: usize = 50_000;
const REGISTER_ITERS: usize = 50_000;

#[repr(C, align(4096))]
#[derive(Copy, Clone)]
struct AlignedPage([u8; 4096]);

struct BenchHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Vec<AlignedPage>>>,
    start: Instant,
}

impl BenchHost {
    fn init() {
        static HOST: OnceLock<&'static BenchHost> = OnceLock::new();
        let _ = HOST.get_or_init(|| {
            let h: &'static BenchHost = Box::leak(Box::new(BenchHost {
                next_id: AtomicU64::new(1),
                regions: Mutex::new(HashMap::new()),
                start: Instant::now(),
            }));
            let _ = init_host(h);
            h
        });
    }
}

impl Host for BenchHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let pages = len.div_ceil(4096).max(1);
        let mut backing = vec![AlignedPage([0; 4096]); pages];
        let base = backing.as_mut_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: pages * 4096,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Err(HostError::Unsupported)
    }

    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        _: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn write_console(&self, _: &[u8]) {}
}

// ============================================================================
// Procfs memory sampling (/proc/self/smaps_rollup + /proc/self/status)
// ============================================================================

#[derive(Copy, Clone, Debug, Default)]
struct ProcMemSample {
    rss_kib: u64,
    pss_kib: u64,
    private_dirty_kib: u64,
    vm_rss_kib: u64,
    vm_size_kib: u64,
    threads: u64,
}

fn parse_proc_kib(content: &str, key: &str) -> u64 {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let trimmed = rest.trim();
            if let Some(num) = trimmed.split_whitespace().next()
                && let Ok(v) = num.parse::<u64>()
            {
                return v;
            }
        }
    }
    0
}

fn sample_proc_mem() -> ProcMemSample {
    let mut s = ProcMemSample::default();
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        s.vm_rss_kib = parse_proc_kib(&status, "VmRSS:");
        s.vm_size_kib = parse_proc_kib(&status, "VmSize:");
        s.threads = parse_proc_kib(&status, "Threads:");
    }
    if let Ok(rollup) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        s.rss_kib = parse_proc_kib(&rollup, "Rss:");
        s.pss_kib = parse_proc_kib(&rollup, "Pss:");
        s.private_dirty_kib = parse_proc_kib(&rollup, "Private_Dirty:");
    } else {
        s.rss_kib = s.vm_rss_kib;
        s.pss_kib = s.vm_rss_kib;
    }
    s
}

// ============================================================================
// Green-thread state machine & fixed worker pool prototype
// ============================================================================

/// Minimal state-machine representation of a parked guest task in a
/// green-thread runtime.
///
/// The guest task's registers, FP state, `RestartRecord`, and signal masks
/// already live in `TaskTables` columnar storage; the green-thread runtime
/// only stores the `ParkedOwner<Task>` token, its wait-queue registration,
/// and lightweight scheduling metadata while parked.
#[allow(dead_code)]
struct GreenTaskState {
    handle: Handle<Task>,
    parked_owner: Mutex<Option<ParkedOwner<Task>>>,
    wait_queue: Handle<WaitQueue>,
    wait_entry: Handle<WaitEntry>,
    queued: AtomicBool,
    wake_count: AtomicU64,
}

struct GreenPoolQueue {
    ready: VecDeque<usize>,
    shutdown: bool,
}

struct GreenWorkerPool {
    state: Mutex<GreenPoolQueue>,
    cv: Condvar,
}

impl GreenWorkerPool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GreenPoolQueue {
                ready: VecDeque::with_capacity(128),
                shutdown: false,
            }),
            cv: Condvar::new(),
        })
    }

    #[inline]
    fn enqueue_and_notify(&self, task_idx: usize) {
        let mut st = self.state.lock().unwrap();
        st.ready.push_back(task_idx);
        self.cv.notify_one();
    }

    #[inline]
    fn enqueue_no_futex(&self, task_idx: usize) {
        let mut st = self.state.lock().unwrap();
        st.ready.push_back(task_idx);
    }

    fn wake_all_for_stw(&self) {
        let _st = self.state.lock().unwrap();
        self.cv.notify_all();
    }

    fn shutdown(&self) {
        let mut st = self.state.lock().unwrap();
        st.shutdown = true;
        self.cv.notify_all();
    }
}

// ============================================================================
// Helpers: percentiles & statistics
// ============================================================================

#[derive(Copy, Clone, Debug)]
struct LatencyStats {
    p50_ns: f64,
    p95_ns: f64,
    p99_ns: f64,
    min_ns: f64,
    max_ns: f64,
}

fn summarize_ns(samples: &mut [u64]) -> LatencyStats {
    samples.sort_unstable();
    let n = samples.len();
    let pct = |p: usize| -> f64 {
        let idx = ((n.saturating_sub(1)) * p) / 100;
        samples[idx] as f64
    };
    LatencyStats {
        p50_ns: pct(50),
        p95_ns: pct(95),
        p99_ns: pct(99),
        min_ns: samples[0] as f64,
        max_ns: samples[n - 1] as f64,
    }
}

fn median_f64(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[vals.len() / 2]
}

// ============================================================================
// BENCH 1: Memory (RSS / PSS / VmSize) via clean child processes
// ============================================================================

fn spawn_n_tasks_in_tables(
    tasks: &TaskTables,
    thread: &rvisor_kernel_table::RegisteredThread,
    n: usize,
) -> Vec<(Handle<Task>, rvisor_kernel_table::PrivateOwner<Task>)> {
    let init = tasks
        .spawn_init_process(thread, TaskHandleSet::default())
        .expect("spawn_init_process");
    let tg = init.thread_group;
    let mut out = Vec::with_capacity(n);
    out.push((init.task, init.owner));
    for _ in 1..n {
        let spawned = tasks
            .clone_thread(tg, SigSet::EMPTY, thread, TaskHandleSet::default())
            .expect("clone_thread");
        out.push((spawned.task, spawned.owner));
    }
    out
}

fn run_rss_child(mode: &str, target_n: usize) {
    BenchHost::init();
    let before = sample_proc_mem();

    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
    let main_thread = quiescence.register();
    let queue = tasks
        .wait_table()
        .create_queue(&main_thread)
        .expect("create_queue");

    let mut actual_n = target_n;
    let mut error_note = String::from("none");

    match mode {
        "table_only" => {
            let spawned = spawn_n_tasks_in_tables(&tasks, &main_thread, target_n);
            let mut entries = Vec::with_capacity(target_n);
            for (h, _) in &spawned {
                let e = tasks
                    .wait_table()
                    .attach(queue, WakeKind::Task { task: *h }, 0, 0, &main_thread)
                    .expect("attach");
                entries.push(e);
            }
            let after = sample_proc_mem();
            print_rss_child_result(mode, target_n, actual_n, before, after, &error_note);
            black_box((spawned, entries));
        }
        "green_pool" => {
            let spawned = spawn_n_tasks_in_tables(&tasks, &main_thread, target_n);
            let mut green_tasks = Vec::with_capacity(target_n);
            for (h, owner) in spawned {
                let entry = tasks
                    .wait_table()
                    .attach(queue, WakeKind::Task { task: h }, 0, 0, &main_thread)
                    .expect("attach");
                let parked = tasks.park_owner(owner);
                green_tasks.push(GreenTaskState {
                    handle: h,
                    parked_owner: Mutex::new(Some(parked)),
                    wait_queue: queue,
                    wait_entry: entry,
                    queued: AtomicBool::new(false),
                    wake_count: AtomicU64::new(0),
                });
            }

            let pool = GreenWorkerPool::new();
            let ready_count = Arc::new(AtomicUsize::new(0));
            let mut workers = Vec::with_capacity(GREEN_WORKERS);
            for _ in 0..GREEN_WORKERS {
                let q = Arc::clone(&quiescence);
                let p = Arc::clone(&pool);
                let rc = Arc::clone(&ready_count);
                workers.push(
                    thread::Builder::new()
                        .name("green-worker".into())
                        .spawn(move || {
                            let mut reg = q.register();
                            let _offline = reg.go_offline();
                            rc.fetch_add(1, Ordering::Release);
                            let mut st = p.state.lock().unwrap();
                            while !st.shutdown {
                                st = p.cv.wait(st).unwrap();
                            }
                        })
                        .expect("spawn green worker"),
                );
            }
            while ready_count.load(Ordering::Acquire) < GREEN_WORKERS {
                thread::yield_now();
            }

            let after = sample_proc_mem();
            print_rss_child_result(mode, target_n, actual_n, before, after, &error_note);

            pool.shutdown();
            for w in workers {
                w.join().unwrap();
            }
            black_box(green_tasks);
        }
        "os_thread_64k" | "os_thread_default" => {
            let stack_size = if mode == "os_thread_64k" {
                Some(OS_MIN_STACK_BYTES)
            } else {
                None
            };
            let spawned = spawn_n_tasks_in_tables(&tasks, &main_thread, target_n);
            let mut entries = Vec::with_capacity(target_n);
            for (h, _) in &spawned {
                let e = tasks
                    .wait_table()
                    .attach(queue, WakeKind::Task { task: *h }, 0, 0, &main_thread)
                    .expect("attach");
                entries.push(e);
            }

            // Can register each OS thread with QuiescenceDomain only up to
            // MAX_REGISTERED_THREADS - 1 (leaving 1 slot for main_thread).
            let register_in_quiescence = target_n < MAX_REGISTERED_THREADS;
            if !register_in_quiescence {
                error_note = format!(
                    "QuiescenceDomain capped at MAX_REGISTERED_THREADS={MAX_REGISTERED_THREADS}; threads parked on condvar without RegisteredThread"
                );
            }

            let shutdown = Arc::new((Mutex::new(false), Condvar::new()));
            let parked_count = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::with_capacity(target_n);

            for (_task_h, owner) in spawned {
                let mut builder = thread::Builder::new().name("guest-os".into());
                if let Some(sz) = stack_size {
                    builder = builder.stack_size(sz);
                }
                let q = Arc::clone(&quiescence);
                let sd = Arc::clone(&shutdown);
                let pc = Arc::clone(&parked_count);
                let spawn_res = builder.spawn(move || {
                    // Touch a minimal realistic syscall frame on the thread stack.
                    let mut frame = [0u8; 512];
                    frame[0] = 1;
                    frame[511] = 2;
                    black_box(&frame);

                    let _reg_and_offline = if register_in_quiescence {
                        let mut reg = q.register();
                        // Go offline while parked; hold RegisteredThread for lifetime.
                        reg.while_offline(|| {
                            pc.fetch_add(1, Ordering::Release);
                            let (lock, cv) = &*sd;
                            let mut done = lock.lock().unwrap();
                            while !*done {
                                done = cv.wait(done).unwrap();
                            }
                        });
                        Some(reg)
                    } else {
                        pc.fetch_add(1, Ordering::Release);
                        let (lock, cv) = &*sd;
                        let mut done = lock.lock().unwrap();
                        while !*done {
                            done = cv.wait(done).unwrap();
                        }
                        None
                    };
                    black_box(owner);
                });

                match spawn_res {
                    Ok(jh) => handles.push(jh),
                    Err(e) => {
                        actual_n = handles.len();
                        error_note = format!("spawn failed at thread {}: {}", actual_n, e);
                        break;
                    }
                }
            }

            while parked_count.load(Ordering::Acquire) < actual_n {
                thread::yield_now();
            }

            let after = sample_proc_mem();
            print_rss_child_result(mode, target_n, actual_n, before, after, &error_note);

            {
                let (lock, cv) = &*shutdown;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
            for jh in handles {
                let _ = jh.join();
            }
            black_box(entries);
        }
        other => panic!("unknown rss child mode: {other}"),
    }
}

fn print_rss_child_result(
    mode: &str,
    target_n: usize,
    actual_n: usize,
    before: ProcMemSample,
    after: ProcMemSample,
    note: &str,
) {
    let delta_rss = after.rss_kib.saturating_sub(before.rss_kib);
    let delta_pss = after.pss_kib.saturating_sub(before.pss_kib);
    let delta_dirty = after
        .private_dirty_kib
        .saturating_sub(before.private_dirty_kib);
    let delta_vm = after.vm_size_kib.saturating_sub(before.vm_size_kib);
    println!(
        "RSS_CHILD|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        mode, target_n, actual_n, delta_rss, delta_pss, delta_dirty, delta_vm, after.threads, note
    );
}

#[derive(Debug)]
struct RssRecord {
    mode: String,
    target_n: usize,
    actual_n: usize,
    delta_rss_kib: u64,
    delta_pss_kib: u64,
    delta_dirty_kib: u64,
    delta_vm_kib: u64,
    threads: u64,
    note: String,
}

fn invoke_rss_child(mode: &str, target_n: usize) -> RssRecord {
    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .arg("--rss-child")
        .arg(mode)
        .arg(target_n.to_string())
        .output()
        .expect("spawn rss child");
    assert!(
        out.status.success(),
        "rss child ({mode}, {target_n}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find(|l| l.starts_with("RSS_CHILD|"))
        .expect("missing RSS_CHILD line");
    let parts: Vec<&str> = line.splitn(10, '|').collect();
    assert_eq!(parts.len(), 10, "unexpected RSS_CHILD format: {line}");
    RssRecord {
        mode: parts[1].to_string(),
        target_n: parts[2].parse().unwrap(),
        actual_n: parts[3].parse().unwrap(),
        delta_rss_kib: parts[4].parse().unwrap(),
        delta_pss_kib: parts[5].parse().unwrap(),
        delta_dirty_kib: parts[6].parse().unwrap(),
        delta_vm_kib: parts[7].parse().unwrap(),
        threads: parts[8].parse().unwrap(),
        note: parts[9].to_string(),
    }
}

fn bench_memory() {
    println!(
        "=== BENCH 1: Memory per Parked Guest Task (clean child process, /proc/self/smaps_rollup) ==="
    );
    println!(
        "{:<18} | {:>7} | {:>7} | {:>11} | {:>11} | {:>11} | {:>10} | {:>7} | Notes",
        "Mode", "Target", "Actual", "dRSS (KiB)", "dPSS (KiB)", "PSS/task", "dVm (MiB)", "Threads"
    );
    println!("{}", "-".repeat(118));

    let modes = [
        "table_only",
        "green_pool",
        "os_thread_64k",
        "os_thread_default",
    ];
    for &n in MEMORY_COUNTS {
        for mode in modes {
            let r = invoke_rss_child(mode, n);
            let pss_per_task = if r.actual_n > 0 {
                r.delta_pss_kib as f64 / r.actual_n as f64
            } else {
                0.0
            };
            let dvm_mib = r.delta_vm_kib as f64 / 1024.0;
            println!(
                "{:<18} | {:>7} | {:>7} | {:>11} | {:>11} | {:>8.2} KiB | {:>10.1} | {:>7} | {}",
                r.mode,
                r.target_n,
                r.actual_n,
                r.delta_rss_kib,
                r.delta_pss_kib,
                pss_per_task,
                dvm_mib,
                r.threads,
                r.note
            );
            let _ = r.delta_dirty_kib;
        }
        println!("{}", "-".repeat(118));
    }
    println!();
}

// ============================================================================
// BENCH 2: Wake Latency via WaitTable (OS thread vs Green pool idle & warm)
// ============================================================================

fn bench_wake_os_thread(bg_parked: usize) -> LatencyStats {
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let waker_reg = quiescence.register();

    let total_tasks = bg_parked + 1;
    let spawned = spawn_n_tasks_in_tables(&tasks, &waker_reg, total_tasks);
    let mut iter = spawned.into_iter();
    let (target_handle, target_owner) = iter.next().unwrap();

    // Park `bg_parked` background OS threads on their own queue (realistic parked load).
    let bg_queue = tasks.wait_table().create_queue(&waker_reg).unwrap();
    let bg_shutdown = Arc::new(AtomicBool::new(false));
    let bg_ready = Arc::new(AtomicUsize::new(0));
    let mut bg_threads = Vec::with_capacity(bg_parked);

    for (h, owner) in iter {
        let t = Arc::clone(&tasks);
        let q = Arc::clone(&quiescence);
        let sd = Arc::clone(&bg_shutdown);
        let br = Arc::clone(&bg_ready);
        let entry = tasks
            .wait_table()
            .attach(bg_queue, WakeKind::Task { task: h }, 0, 0, &waker_reg)
            .unwrap();
        bg_threads.push(
            thread::Builder::new()
                .stack_size(OS_MIN_STACK_BYTES)
                .spawn(move || {
                    let mut reg = q.register();
                    let ticket = t.prepare_wait(h);
                    br.fetch_add(1, Ordering::Release);
                    while !sd.load(Ordering::Acquire) {
                        let _ = t.wait_with_ticket(
                            &owner,
                            &mut reg,
                            ticket,
                            WaitKind::Interruptible,
                            None,
                        );
                    }
                    let _ = t.wait_table().detach(bg_queue, entry, &reg);
                    black_box(owner);
                })
                .unwrap(),
        );
    }
    while bg_ready.load(Ordering::Acquire) < bg_parked {
        thread::yield_now();
    }

    let target_queue = tasks.wait_table().create_queue(&waker_reg).unwrap();
    let target_entry = tasks
        .wait_table()
        .attach(
            target_queue,
            WakeKind::Task {
                task: target_handle,
            },
            0,
            0,
            &waker_reg,
        )
        .unwrap();

    let wake_seq = Arc::new(AtomicU64::new(0));
    let ack_seq = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let waiter_ready = Arc::new(AtomicBool::new(false));

    let t_clone = Arc::clone(&tasks);
    let q_clone = Arc::clone(&quiescence);
    let ws = Arc::clone(&wake_seq);
    let asq = Arc::clone(&ack_seq);
    let dn = Arc::clone(&done);
    let wr = Arc::clone(&waiter_ready);

    let waiter = thread::Builder::new()
        .stack_size(OS_MIN_STACK_BYTES)
        .spawn(move || {
            let mut reg = q_clone.register();
            let mut seen = 0u64;
            wr.store(true, Ordering::Release);
            loop {
                let ticket = t_clone.prepare_wait(target_handle);
                let cur = ws.load(Ordering::Acquire);
                if cur != seen {
                    seen = cur;
                    asq.store(seen, Ordering::Release);
                    if dn.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
                if dn.load(Ordering::Acquire) {
                    break;
                }
                let res = t_clone.wait_with_ticket(
                    &target_owner,
                    &mut reg,
                    ticket,
                    WaitKind::Interruptible,
                    None,
                );
                black_box(res);
                let cur = ws.load(Ordering::Acquire);
                if cur != seen {
                    seen = cur;
                    asq.store(seen, Ordering::Release);
                }
                if dn.load(Ordering::Acquire) {
                    break;
                }
            }
            black_box(target_owner);
        })
        .unwrap();

    while !waiter_ready.load(Ordering::Acquire) {
        thread::yield_now();
    }

    let mut deferred = DeferredList::new();
    let mut samples = Vec::with_capacity(WAKE_SAMPLES);

    for i in 1..=(WAKE_WARMUP + WAKE_SAMPLES) as u64 {
        // Wait until the waiter has actually entered `in_interruptible_wait`
        // (i.e. parked on its condvar) so every sample measures a true wake.
        while !tasks.waiters().is_in_interruptible_wait(target_handle) {
            core::hint::spin_loop();
        }
        // Small settle so the waiter reaches futex wait inside Condvar::wait.
        thread::yield_now();

        let t0 = Instant::now();
        wake_seq.store(i, Ordering::Release);
        let _ = tasks
            .wait_table()
            .notify(target_queue, 1, &waker_reg, &mut deferred)
            .unwrap();
        while ack_seq.load(Ordering::Acquire) != i {
            core::hint::spin_loop();
        }
        let elapsed = t0.elapsed().as_nanos() as u64;
        if i as usize > WAKE_WARMUP {
            samples.push(elapsed);
        }
    }

    done.store(true, Ordering::Release);
    wake_seq.fetch_add(1, Ordering::Release);
    let _ = tasks
        .wait_table()
        .notify(target_queue, 1, &waker_reg, &mut deferred);
    waiter.join().unwrap();
    let _ = tasks
        .wait_table()
        .detach(target_queue, target_entry, &waker_reg);

    bg_shutdown.store(true, Ordering::Release);
    let _ = tasks
        .wait_table()
        .notify(bg_queue, 1, &waker_reg, &mut deferred);
    for th in bg_threads {
        th.join().unwrap();
    }

    summarize_ns(&mut samples)
}

fn bench_wake_green_pool(bg_parked: usize, warm_pool: bool) -> LatencyStats {
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let waker_reg = quiescence.register();

    let total_tasks = bg_parked + 1;
    let spawned = spawn_n_tasks_in_tables(&tasks, &waker_reg, total_tasks);
    let bg_queue = tasks.wait_table().create_queue(&waker_reg).unwrap();
    let target_queue = tasks.wait_table().create_queue(&waker_reg).unwrap();

    let mut green_tasks = Vec::with_capacity(total_tasks);
    let mut handle_to_idx = HashMap::with_capacity(total_tasks);
    for (idx, (h, owner)) in spawned.into_iter().enumerate() {
        let q = if idx == 0 { target_queue } else { bg_queue };
        let entry = tasks
            .wait_table()
            .attach(q, WakeKind::Task { task: h }, 0, 0, &waker_reg)
            .unwrap();
        let parked = tasks.park_owner(owner);
        handle_to_idx.insert(h.index, idx);
        green_tasks.push(GreenTaskState {
            handle: h,
            parked_owner: Mutex::new(Some(parked)),
            wait_queue: q,
            wait_entry: entry,
            queued: AtomicBool::new(false),
            wake_count: AtomicU64::new(0),
        });
    }
    let green_tasks = Arc::new(green_tasks);
    let handle_to_idx = Arc::new(handle_to_idx);

    let pool = GreenWorkerPool::new();
    let wake_seq = Arc::new(AtomicU64::new(0));
    let ack_seq = Arc::new(AtomicU64::new(0));
    let workers_ready = Arc::new(AtomicUsize::new(0));
    let sleeping_workers = Arc::new(AtomicUsize::new(0));

    let mut workers = Vec::with_capacity(GREEN_WORKERS);
    for worker_id in 0..GREEN_WORKERS {
        let q = Arc::clone(&quiescence);
        let t = Arc::clone(&tasks);
        let gt = Arc::clone(&green_tasks);
        let p = Arc::clone(&pool);
        let ws = Arc::clone(&wake_seq);
        let asq = Arc::clone(&ack_seq);
        let wr = Arc::clone(&workers_ready);
        let sw = Arc::clone(&sleeping_workers);

        workers.push(
            thread::Builder::new()
                .name(format!("green-w-{worker_id}"))
                .spawn(move || {
                    let mut reg = q.register();
                    wr.fetch_add(1, Ordering::Release);
                    loop {
                        let task_idx = if warm_pool && worker_id == 0 {
                            // Keep worker 0 spinning hot (active/warm pool case:
                            // another worker or same worker already on CPU).
                            loop {
                                let mut st = p.state.lock().unwrap();
                                if let Some(idx) = st.ready.pop_front() {
                                    break Some(idx);
                                }
                                if st.shutdown {
                                    break None;
                                }
                                drop(st);
                                core::hint::spin_loop();
                            }
                        } else {
                            let _offline = reg.go_offline();
                            let mut st = p.state.lock().unwrap();
                            sw.fetch_add(1, Ordering::Release);
                            let res = loop {
                                if let Some(idx) = st.ready.pop_front() {
                                    break Some(idx);
                                }
                                if st.shutdown {
                                    break None;
                                }
                                st = p.cv.wait(st).unwrap();
                            };
                            sw.fetch_sub(1, Ordering::Release);
                            res
                        };

                        let Some(idx) = task_idx else {
                            break;
                        };
                        let slot = &gt[idx];
                        let parked = slot
                            .parked_owner
                            .lock()
                            .unwrap()
                            .take()
                            .expect("parked owner present");
                        let owner = t.resume_owner(parked);
                        let cur = ws.load(Ordering::Acquire);
                        slot.wake_count.fetch_add(1, Ordering::Relaxed);
                        // Signal wake-to-run completion immediately upon resuming
                        // task ownership (symmetric with os_thread waking from wait_with_ticket).
                        asq.store(cur, Ordering::Release);
                        // Re-park the green task for the next sample.
                        let reparked = t.park_owner(owner);
                        *slot.parked_owner.lock().unwrap() = Some(reparked);
                        slot.queued.store(false, Ordering::Release);
                    }
                })
                .unwrap(),
        );
    }

    while workers_ready.load(Ordering::Acquire) < GREEN_WORKERS {
        thread::yield_now();
    }

    let mut deferred = DeferredList::new();
    let mut samples = Vec::with_capacity(WAKE_SAMPLES);

    for i in 1..=(WAKE_WARMUP + WAKE_SAMPLES) as u64 {
        // Ensure the previous iteration finished re-parking the target task.
        while green_tasks[0].queued.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        if !warm_pool {
            // Ensure all workers are parked on the pool condvar for the cold-wake case.
            while sleeping_workers.load(Ordering::Acquire) < GREEN_WORKERS {
                core::hint::spin_loop();
            }
            thread::yield_now();
        }

        let t0 = Instant::now();
        wake_seq.store(i, Ordering::Release);
        let _ = tasks
            .wait_table()
            .notify_with_inline_observer(target_queue, 1, &waker_reg, &mut deferred, |woken_task| {
                if let Some(&idx) = handle_to_idx.get(&woken_task.index)
                    && !green_tasks[idx].queued.swap(true, Ordering::AcqRel)
                {
                    if warm_pool {
                        pool.enqueue_no_futex(idx);
                    } else {
                        pool.enqueue_and_notify(idx);
                    }
                }
            })
            .unwrap();
        while ack_seq.load(Ordering::Acquire) != i {
            core::hint::spin_loop();
        }
        let elapsed = t0.elapsed().as_nanos() as u64;
        if i as usize > WAKE_WARMUP {
            samples.push(elapsed);
        }
    }

    pool.shutdown();
    for w in workers {
        w.join().unwrap();
    }
    summarize_ns(&mut samples)
}

fn bench_wake_latency() {
    println!(
        "=== BENCH 2: Round-Trip Wake Latency via WaitTable ({WAKE_SAMPLES} samples, {WAKE_WARMUP} warmup) ==="
    );
    println!(
        "{:<24} | {:>8} | {:>10} | {:>10} | {:>10} | {:>10} | {:>10}",
        "Model", "N_parked", "p50 (ns)", "p95 (ns)", "p99 (ns)", "min (ns)", "max (ns)"
    );
    println!("{}", "-".repeat(98));

    let print_row = |label: &str, n: usize, s: LatencyStats| {
        println!(
            "{:<24} | {:>8} | {:>10.0} | {:>10.0} | {:>10.0} | {:>10.0} | {:>10.0}",
            label, n, s.p50_ns, s.p95_ns, s.p99_ns, s.min_ns, s.max_ns
        );
    };

    for &n in &[1usize, 64] {
        let bg = n - 1;
        print_row("os_thread (WaitTable)", n, bench_wake_os_thread(bg));
        print_row(
            "green_pool (idle/futex)",
            n,
            bench_wake_green_pool(bg, false),
        );
        print_row(
            "green_pool (warm/nofutex)",
            n,
            bench_wake_green_pool(bg, true),
        );
        println!("{}", "-".repeat(98));
    }

    for &n in &[1_000usize, 10_000] {
        let bg = n - 1;
        print_row(
            "green_pool (idle/futex)",
            n,
            bench_wake_green_pool(bg, false),
        );
        print_row(
            "green_pool (warm/nofutex)",
            n,
            bench_wake_green_pool(bg, true),
        );
        println!("{}", "-".repeat(98));
    }
    println!(
        "Note: os_thread WaitTable wake at N=1,000 / 10,000 is blocked by QuiescenceDomain::MAX_REGISTERED_THREADS={MAX_REGISTERED_THREADS}."
    );
    println!();
}

// ============================================================================
// BENCH 3: Quiescence & Per-Syscall Overhead
// ============================================================================

fn bench_quiescence_with_registered(offline_threads: usize) -> (f64, f64) {
    let quiescence = QuiescenceDomain::new();
    let shutdown = Arc::new((Mutex::new(false), Condvar::new()));
    let ready = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(offline_threads);

    for _ in 0..offline_threads {
        let q = Arc::clone(&quiescence);
        let sd = Arc::clone(&shutdown);
        let r = Arc::clone(&ready);
        handles.push(
            thread::Builder::new()
                .stack_size(OS_MIN_STACK_BYTES)
                .spawn(move || {
                    let mut reg = q.register();
                    reg.while_offline(|| {
                        r.fetch_add(1, Ordering::Release);
                        let (lock, cv) = &*sd;
                        let mut done = lock.lock().unwrap();
                        while !*done {
                            done = cv.wait(done).unwrap();
                        }
                    });
                })
                .unwrap(),
        );
    }
    while ready.load(Ordering::Acquire) < offline_threads {
        thread::yield_now();
    }

    let mut active = quiescence.register();

    // (a) Per-syscall offline/online + quiesce cycle (5 trials, report median).
    let mut cycle_trials = [0.0f64; 5];
    for trial in &mut cycle_trials {
        let t0 = Instant::now();
        for _ in 0..QUIESCE_ITERS {
            active.while_offline(|| {
                black_box(0u64);
            });
            active.quiesce();
        }
        *trial = t0.elapsed().as_nanos() as f64 / QUIESCE_ITERS as f64;
    }

    // (b) Epoch advance scan cost (`QuiescenceDomain::advance()`, scanning `high_water_slots`).
    let mut adv_trials = [0.0f64; 5];
    for trial in &mut adv_trials {
        let t0 = Instant::now();
        for _ in 0..ADVANCE_ITERS {
            black_box(quiescence.advance());
        }
        *trial = t0.elapsed().as_nanos() as f64 / ADVANCE_ITERS as f64;
    }

    drop(active);
    {
        let (lock, cv) = &*shutdown;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    for h in handles {
        h.join().unwrap();
    }

    (median_f64(&mut cycle_trials), median_f64(&mut adv_trials))
}

fn bench_quiescence_register_drop() -> f64 {
    let quiescence = QuiescenceDomain::new();
    let mut trials = [0.0f64; 5];
    for trial in &mut trials {
        let t0 = Instant::now();
        for _ in 0..REGISTER_ITERS {
            let reg = quiescence.register();
            black_box(reg.slot_id());
            drop(reg);
        }
        *trial = t0.elapsed().as_nanos() as f64 / REGISTER_ITERS as f64;
    }
    median_f64(&mut trials)
}

fn bench_quiescence() {
    println!("=== BENCH 3: Quiescence / Per-Syscall Overhead (median of 5 trials) ===");
    println!(
        "{:<34} | {:>10} | {:>16} | {:>18}",
        "Configuration", "RegThreads", "SyscallCycle(ns)", "advance() scan(ns)"
    );
    println!("{}", "-".repeat(88));

    // Green-thread worker pool always registers only P = GREEN_WORKERS threads
    // (1 active + 3 offline), regardless of N = 1..10_000 parked green tasks.
    let (g_cycle, g_adv) = bench_quiescence_with_registered(GREEN_WORKERS - 1);
    println!(
        "{:<34} | {:>10} | {:>16.2} | {:>18.2}",
        format!("green_pool (P={GREEN_WORKERS}, any N=1..10k)"),
        GREEN_WORKERS,
        g_cycle,
        g_adv
    );

    // 1:1 OS threads register every live guest thread (up to MAX_REGISTERED_THREADS = 256).
    for &n in &[1usize, 64, MAX_REGISTERED_THREADS - 1] {
        let (o_cycle, o_adv) = bench_quiescence_with_registered(n - 1);
        println!(
            "{:<34} | {:>10} | {:>16.2} | {:>18.2}",
            format!("os_thread (N={n} registered)"),
            n,
            o_cycle,
            o_adv
        );
    }
    println!(
        "{:<34} | {:>10} | {:>16} | {:>18}",
        "os_thread (N=1,000 / 10,000)", "CAPPED", "N/A (cap=256)", "N/A (cap=256)"
    );
    let reg_ns = bench_quiescence_register_drop();
    println!(
        "QuiescenceDomain::register()+drop (paid per OS thread spawn/exit; 0 for green tasks): {:.2} ns/op",
        reg_ns
    );
    println!();
}

// ============================================================================
// BENCH 4: Stop-The-World Pause Time (OS threads vs Green pool)
// ============================================================================

fn bench_stw_os_threads(n: usize) -> LatencyStats {
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let coord = StopTheWorldCoordinator::new();
    let caller = quiescence.register();

    let spawned = spawn_n_tasks_in_tables(&tasks, &caller, n);
    let queue = tasks.wait_table().create_queue(&caller).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(n);

    for (task_h, mut owner) in spawned {
        let t = Arc::clone(&tasks);
        let q = Arc::clone(&quiescence);
        let dn = Arc::clone(&done);
        let rd = Arc::clone(&ready);
        let entry = tasks
            .wait_table()
            .attach(queue, WakeKind::Task { task: task_h }, 0, 0, &caller)
            .unwrap();
        handles.push(
            thread::Builder::new()
                .stack_size(OS_MIN_STACK_BYTES)
                .spawn(move || {
                    let mut reg = q.register();
                    rd.fetch_add(1, Ordering::Release);
                    loop {
                        let (o, _) = t.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                        if dn.load(Ordering::Acquire) {
                            break;
                        }
                        let ticket = t.prepare_wait(task_h);
                        if dn.load(Ordering::Acquire) {
                            break;
                        }
                        if t.wait_with_ticket(
                            &owner,
                            &mut reg,
                            ticket,
                            WaitKind::Interruptible,
                            None,
                        ) == WaitResult::InterruptedByStop
                        {
                            let (o, _) = t.park_if_stop_requested(owner, &mut reg);
                            owner = o;
                        }
                    }
                    let _ = t.wait_table().detach(queue, entry, &reg);
                    black_box(owner);
                })
                .unwrap(),
        );
    }

    while ready.load(Ordering::Acquire) < n {
        thread::yield_now();
    }
    // Let every OS thread enter WaitKind::Interruptible before first STW.
    while tasks
        .alive_tasks()
        .iter()
        .any(|&h| !tasks.waiters().is_in_interruptible_wait(h))
    {
        thread::yield_now();
    }

    let mut samples = Vec::with_capacity(STW_SAMPLES);
    for i in 0..(STW_WARMUP + STW_SAMPLES) {
        let t0 = Instant::now();
        let guard = coord
            .stop_the_world_with_caller(
                &tasks,
                &quiescence,
                Some(&caller),
                Duration::from_secs(10),
                |_task| {},
            )
            .expect("stop_the_world_with_caller");
        assert_eq!(guard.parked_count(), n);
        let elapsed = t0.elapsed().as_nanos() as u64;
        guard.resume();

        if i >= STW_WARMUP {
            samples.push(elapsed);
        }

        // Wait for tasks to settle back into Interruptible wait before next trial.
        while tasks
            .alive_tasks()
            .iter()
            .any(|&h| !tasks.waiters().is_in_interruptible_wait(h))
        {
            thread::yield_now();
        }
    }

    done.store(true, Ordering::Release);
    let mut deferred = DeferredList::new();
    let _ = tasks.wait_table().notify(queue, 1, &caller, &mut deferred);
    for h in handles {
        h.join().unwrap();
    }
    summarize_ns(&mut samples)
}

fn bench_stw_green_pool(n: usize) -> LatencyStats {
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let caller = quiescence.register();

    let spawned = spawn_n_tasks_in_tables(&tasks, &caller, n);
    let queue = tasks.wait_table().create_queue(&caller).unwrap();
    let mut green_tasks = Vec::with_capacity(n);
    for (h, owner) in spawned {
        let entry = tasks
            .wait_table()
            .attach(queue, WakeKind::Task { task: h }, 0, 0, &caller)
            .unwrap();
        // Parked green tasks already hold ParkedOwner<Task> (OwnershipState::Parked).
        let parked = tasks.park_owner(owner);
        green_tasks.push(GreenTaskState {
            handle: h,
            parked_owner: Mutex::new(Some(parked)),
            wait_queue: queue,
            wait_entry: entry,
            queued: AtomicBool::new(false),
            wake_count: AtomicU64::new(0),
        });
    }

    let pool = GreenWorkerPool::new();
    let start_barrier = Arc::new(Barrier::new(GREEN_WORKERS + 1));
    let idle_workers = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::with_capacity(GREEN_WORKERS);

    for _ in 0..GREEN_WORKERS {
        let q = Arc::clone(&quiescence);
        let p = Arc::clone(&pool);
        let b = Arc::clone(&start_barrier);
        let iw = Arc::clone(&idle_workers);
        workers.push(
            thread::Builder::new()
                .name("green-stw-w".into())
                .spawn(move || {
                    let mut reg = q.register();
                    b.wait();
                    loop {
                        if reg.park_if_requested(|| {}) {
                            continue;
                        }
                        let st = p.state.lock().unwrap();
                        if st.shutdown {
                            break;
                        }
                        if !reg.is_park_requested() {
                            let _offline = reg.go_offline();
                            iw.fetch_add(1, Ordering::Release);
                            let _st = p.cv.wait(st).unwrap();
                            iw.fetch_sub(1, Ordering::Release);
                        }
                    }
                })
                .unwrap(),
        );
    }

    start_barrier.wait();

    let mut samples = Vec::with_capacity(STW_SAMPLES);
    for i in 0..(STW_WARMUP + STW_SAMPLES) {
        // Wait until all P workers are genuinely parked idle in pool.cv.wait()
        // so every trial measures a real STW wake + park of all P workers.
        while idle_workers.load(Ordering::Acquire) < GREEN_WORKERS {
            thread::yield_now();
        }

        let t0 = Instant::now();
        // Green-thread STW:
        // 1. Park the P worker OS threads via QuiescenceDomain.
        quiescence.request_park_all();
        pool.wake_all_for_stw();
        let ok = quiescence.wait_all_parked(Some(&caller), Duration::from_secs(10));
        assert!(ok, "green worker pool failed to park for STW");
        // 2. Verify all N alive tasks are Parked and claimable for snapshot
        //    (same scan StopTheWorldCoordinator performs on alive_tasks()).
        let alive = tasks.alive_tasks();
        assert_eq!(alive.len(), n);
        for &h in &alive {
            assert_eq!(tasks.ownership_state(h), Some(OwnershipState::Parked));
        }
        // Prove first task can be claimed while stopped.
        let c0 = tasks.try_claim_task(alive[0]);
        assert!(c0.is_some());
        drop(c0);
        let elapsed = t0.elapsed().as_nanos() as u64;

        quiescence.unpark_all();
        if i >= STW_WARMUP {
            samples.push(elapsed);
        }
    }

    pool.shutdown();
    for w in workers {
        w.join().unwrap();
    }
    black_box(green_tasks);
    summarize_ns(&mut samples)
}

fn bench_stw() {
    println!(
        "=== BENCH 4: Stop-The-World Pause Time ({STW_SAMPLES} samples, {STW_WARMUP} warmup) ==="
    );
    println!(
        "{:<30} | {:>8} | {:>10} | {:>10} | {:>10} | {:>10} | {:>10}",
        "Model", "N_parked", "p50 (us)", "p95 (us)", "p99 (us)", "min (us)", "max (us)"
    );
    println!("{}", "-".repeat(104));

    let print_row = |label: &str, n: usize, s: LatencyStats| {
        println!(
            "{:<30} | {:>8} | {:>10.1} | {:>10.1} | {:>10.1} | {:>10.1} | {:>10.1}",
            label,
            n,
            s.p50_ns / 1_000.0,
            s.p95_ns / 1_000.0,
            s.p99_ns / 1_000.0,
            s.min_ns / 1_000.0,
            s.max_ns / 1_000.0
        );
    };

    for &n in &[1usize, 64, MAX_REGISTERED_THREADS - 1] {
        print_row("os_thread (STWCoordinator)", n, bench_stw_os_threads(n));
        print_row(
            &format!("green_pool (P={GREEN_WORKERS})"),
            n,
            bench_stw_green_pool(n),
        );
        println!("{}", "-".repeat(104));
    }

    for &n in &[1_000usize, 10_000] {
        println!(
            "{:<30} | {:>8} | {:>10} | {:>10} | {:>10} | {:>10} | {:>10}",
            "os_thread (STWCoordinator)", n, "CAPPED", "CAPPED", "CAPPED", "CAPPED", "CAPPED"
        );
        print_row(
            &format!("green_pool (P={GREEN_WORKERS})"),
            n,
            bench_stw_green_pool(n),
        );
        println!("{}", "-".repeat(104));
    }
    println!(
        "Note: os_thread STWCoordinator caps at N={} (QuiescenceDomain::MAX_REGISTERED_THREADS={MAX_REGISTERED_THREADS}, minus 1 caller slot).",
        MAX_REGISTERED_THREADS - 1
    );
    println!();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "--rss-child" {
        let mode = &args[2];
        let target_n: usize = args[3].parse().expect("valid target_n");
        run_rss_child(mode, target_n);
        return;
    }

    BenchHost::init();
    let avail = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let loadavg = std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_else(|_| "unknown".into())
        .trim()
        .to_string();

    println!("rvisor-kernel-task G1 Decision 2 Benchmark: Host OS Thread vs Green Threads");
    println!(
        "Host OS/arch: {} / {}, available_parallelism={}, loadavg=[{}]",
        std::env::consts::OS,
        std::env::consts::ARCH,
        avail,
        loadavg
    );
    println!(
        "Green worker pool size: P={}, OS minimal stack: {} KiB, QuiescenceDomain::MAX_REGISTERED_THREADS={}",
        GREEN_WORKERS,
        OS_MIN_STACK_BYTES / 1024,
        MAX_REGISTERED_THREADS
    );
    println!();

    bench_memory();
    bench_wake_latency();
    bench_quiescence();
    bench_stw();
}
