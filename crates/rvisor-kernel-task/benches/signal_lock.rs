#![forbid(unsafe_code)]

//! Reproducible benchmark settling the R6 signal-locking candidate (`object-model.md` D3.1):
//!
//! - **Option B (nested `LockLevel::ThreadGroupSignal` -> `LockLevel::SignalHandlers`):**
//!   per-thread-group signal lock (`LockColumn<ThreadGroup>`), with the shared
//!   `SignalHandlers` row lock (`LockColumn<SignalHandlers>`) nested inside
//!   (shared `read` on signal delivery/lookup, exclusive `write` on `sigaction`).
//! - **Option A (single container lock on `SignalHandlers`, Linux/gVisor style):**
//!   one exclusive lock per `SignalHandlers` row acquired through a lock-recheck-retry
//!   loop to handle `execve` swaps, serializing all `CLONE_SIGHAND` sharers on
//!   queue/dequeue/sigaction.
//!
//! Also measures the lock-free `has_deliverable_signal` syscall-exit fast path,
//! `WaitTable` inline-task + deferred-epoll notify/drain throughput, and
//! `set_blocked_mask` with and without a newly blocked bit.
//!
//! Run with:
//! `cargo bench -p rvisor-kernel-task --bench signal_lock`

use core::hint::black_box;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use rvisor_kernel_abi::signal::{KernelSigAction, SA_RESTART, SIGUSR1, SigInfo, SigSet};
use rvisor_kernel_core::kind::{SignalHandlers, ThreadGroup};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    AtomicColumn, AtomicHandle, DeferredList, GuardedColumn, Handle, LockColumn, QuiescenceDomain,
    Table, TableConfig, TableSet,
};
use rvisor_kernel_task::{SignalActionTable, TaskHandleSet, TaskTables, WakeKind};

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

/// Candidate Option A (Linux/gVisor style): single exclusive lock inside
/// `SignalHandlers`, reached via atomic pointer load + lock + recheck retry
/// loop (required because `execve` swaps a thread group's `SignalHandlers`).
struct OptionASignalLock {
    tg_table: Table<ThreadGroup>,
    tg_sh_ptr: AtomicColumn<ThreadGroup, AtomicHandle<SignalHandlers>>,
    tg_pending_bits: AtomicColumn<ThreadGroup, AtomicU64>,
    sh_table: Table<SignalHandlers>,
    sh_lock: LockColumn<SignalHandlers>,
    sh_actions: GuardedColumn<SignalHandlers, SignalActionTable>,
}

impl OptionASignalLock {
    fn new(quiescence: Arc<QuiescenceDomain>) -> Self {
        let ts = TableSet::new(quiescence);
        let cfg = TableConfig::small();
        let tg_table = ts.create_table::<ThreadGroup>(cfg);
        let tg_sh_ptr = tg_table
            .add_atomic_column::<AtomicHandle<SignalHandlers>>()
            .unwrap();
        let tg_pending_bits = tg_table.add_atomic_column::<AtomicU64>().unwrap();

        let sh_table = ts.create_table::<SignalHandlers>(cfg);
        let sh_lock = sh_table
            .add_padded_lock_column(LockLevel::SignalHandlers)
            .unwrap();
        let sh_actions = sh_table
            .add_guarded_column::<SignalActionTable>(sh_lock.domain())
            .unwrap();

        Self {
            tg_table,
            tg_sh_ptr,
            tg_pending_bits,
            sh_table,
            sh_lock,
            sh_actions,
        }
    }

    fn alloc_group(
        &self,
        thread: &rvisor_kernel_table::RegisteredThread,
        shared_sh: Option<Handle<SignalHandlers>>,
    ) -> (Handle<ThreadGroup>, Handle<SignalHandlers>) {
        let sh = match shared_sh {
            Some(h) => h,
            None => {
                let mut d = self.sh_table.alloc_draft(thread).unwrap();
                self.sh_actions.init(&mut d, SignalActionTable::default());
                d.publish()
            }
        };
        let d = self.tg_table.alloc_draft(thread).unwrap();
        self.tg_sh_ptr.init(&d, |p| p.store(sh, Ordering::Relaxed));
        self.tg_pending_bits
            .init(&d, |b| b.store(0, Ordering::Relaxed));
        (d.publish(), sh)
    }

    /// Lock-recheck-retry loop required by Option A whenever `execve` can swap
    /// the thread group's `SignalHandlers` handle concurrently.
    #[inline]
    fn with_locked_sighand<R>(
        &self,
        tg: Handle<ThreadGroup>,
        f: impl FnOnce(&mut SignalActionTable, &AtomicU64) -> R,
    ) -> R {
        let sh_cell = self.tg_sh_ptr.get_guarded(&self.tg_table, tg).unwrap();
        let pend_cell = self
            .tg_pending_bits
            .get_guarded(&self.tg_table, tg)
            .unwrap();
        loop {
            let sh = sh_cell.load(Ordering::Acquire);
            let Some(mut guard) = self.sh_lock.write(&self.sh_table, sh) else {
                continue;
            };
            if sh_cell.load(Ordering::Acquire) != sh {
                drop(guard);
                continue;
            }
            let actions = guard.write(&self.sh_actions);
            return f(actions, pend_cell);
        }
    }

    #[inline]
    fn queue_signal(&self, tg: Handle<ThreadGroup>, signo: i32) {
        let bit = SigSet::of(signo).0;
        self.with_locked_sighand(tg, |actions, pend| {
            if actions.get(signo).handler != rvisor_kernel_abi::signal::SIG_IGN {
                pend.fetch_or(bit, Ordering::Release);
            }
        });
    }

    #[inline]
    fn dequeue_signal(&self, tg: Handle<ThreadGroup>, signo: i32) -> u64 {
        let bit = SigSet::of(signo).0;
        self.with_locked_sighand(tg, |actions, pend| {
            let h = actions.get(signo).handler;
            pend.fetch_and(!bit, Ordering::Release);
            h
        })
    }

    #[inline]
    fn queue_and_deliver(&self, tg: Handle<ThreadGroup>, signo: i32) -> u64 {
        self.queue_signal(tg, signo);
        self.dequeue_signal(tg, signo)
    }

    #[inline]
    fn sigaction(&self, tg: Handle<ThreadGroup>, signo: i32, act: KernelSigAction) -> u64 {
        self.with_locked_sighand(tg, |actions, _| {
            let prev = actions.get(signo).handler;
            actions.set(signo, act);
            prev
        })
    }
}

/// Run `trials` timed trials and return `(median_ns, min_ns, max_ns)`.
fn measure_trials(trials: usize, mut f: impl FnMut() -> f64) -> (f64, f64, f64) {
    let mut samples = Vec::with_capacity(trials);
    for _ in 0..trials {
        samples.push(f());
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let med = samples[samples.len() / 2];
    (med, samples[0], *samples.last().unwrap())
}

fn bench_signal_shared_or_disjoint(
    threads: usize,
    shared_sighand: bool,
    sigaction_every: usize,
    iters_per_thread: usize,
    trials: usize,
) -> ((f64, f64, f64), (f64, f64, f64)) {
    let act_a = KernelSigAction {
        handler: 0x40_1000,
        flags: SA_RESTART,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let act_b = KernelSigAction {
        handler: 0x40_2000,
        flags: SA_RESTART,
        restorer: 0,
        mask: SigSet::EMPTY,
    };

    // --- Option B: Nested ThreadGroupSignal -> SignalHandlers (real TaskTables) ---
    let opt_b = measure_trials(trials, || {
        let domain = QuiescenceDomain::new();
        let main_reg = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let root = tasks
            .spawn_init_process(&main_reg, TaskHandleSet::default())
            .unwrap();
        tasks
            .sigaction(root.thread_group, SIGUSR1, Some(act_a), &main_reg)
            .unwrap();

        let mut spawned = vec![root];
        for _ in 1..threads {
            let child = tasks
                .clone_process(
                    spawned[0].thread_group,
                    shared_sighand,
                    SigSet::EMPTY,
                    &main_reg,
                    TaskHandleSet::default(),
                )
                .unwrap();
            spawned.push(child);
        }

        let bar = Arc::new(Barrier::new(threads + 1));
        let mut workers = Vec::with_capacity(threads);
        for s in spawned {
            let tasks = Arc::clone(&tasks);
            let domain = Arc::clone(&domain);
            let bar = Arc::clone(&bar);
            workers.push(thread::spawn(move || {
                let mut reg = domain.register();
                let tg = s.thread_group;
                let task = s.task;
                let owner = s.owner;
                bar.wait();
                let mut acc = 0u64;
                for i in 0..iters_per_thread {
                    if sigaction_every > 0 && (i % sigaction_every) == 0 {
                        let act = if (i & 1) == 0 { act_a } else { act_b };
                        let prev = tasks.sigaction(tg, SIGUSR1, Some(act), &reg).unwrap();
                        acc ^= prev.handler;
                    } else {
                        let _ = tasks.queue_task_signal(task, SIGUSR1, SigInfo::default(), &reg);
                        if let Some(d) = tasks.dequeue_deliverable_signal(&owner, &reg) {
                            acc ^= d.action.handler;
                        }
                    }
                    if (i & 255) == 0 {
                        reg.quiesce();
                    }
                }
                black_box(acc);
                let _ = tasks.exit_task(owner, 0, &reg);
            }));
        }

        bar.wait();
        let t0 = Instant::now();
        for w in workers {
            w.join().unwrap();
        }
        let elapsed_ns = t0.elapsed().as_nanos() as f64;
        elapsed_ns / ((threads * iters_per_thread) as f64)
    });

    // --- Option A: Single container lock on SignalHandlers (retry loop) ---
    let opt_a = measure_trials(trials, || {
        let domain = QuiescenceDomain::new();
        let main_reg = domain.register();
        let tbl = Arc::new(OptionASignalLock::new(Arc::clone(&domain)));
        let (tg0, sh0) = tbl.alloc_group(&main_reg, None);
        tbl.sigaction(tg0, SIGUSR1, act_a);
        let mut tgs = vec![tg0];
        for _ in 1..threads {
            let (tg, _) = tbl.alloc_group(&main_reg, if shared_sighand { Some(sh0) } else { None });
            if !shared_sighand {
                tbl.sigaction(tg, SIGUSR1, act_a);
            }
            tgs.push(tg);
        }

        let bar = Arc::new(Barrier::new(threads + 1));
        let mut workers = Vec::with_capacity(threads);
        for tg in tgs {
            let tbl = Arc::clone(&tbl);
            let domain = Arc::clone(&domain);
            let bar = Arc::clone(&bar);
            workers.push(thread::spawn(move || {
                let mut reg = domain.register();
                bar.wait();
                let mut acc = 0u64;
                for i in 0..iters_per_thread {
                    if sigaction_every > 0 && (i % sigaction_every) == 0 {
                        let act = if (i & 1) == 0 { act_a } else { act_b };
                        acc ^= tbl.sigaction(tg, SIGUSR1, act);
                    } else {
                        acc ^= tbl.queue_and_deliver(tg, SIGUSR1);
                    }
                    if (i & 255) == 0 {
                        reg.quiesce();
                    }
                }
                black_box(acc);
            }));
        }

        bar.wait();
        let t0 = Instant::now();
        for w in workers {
            w.join().unwrap();
        }
        let elapsed_ns = t0.elapsed().as_nanos() as f64;
        elapsed_ns / ((threads * iters_per_thread) as f64)
    });

    (opt_b, opt_a)
}

fn bench_fast_path_no_signal(threads: usize, iters: usize, trials: usize) -> (f64, f64, f64) {
    measure_trials(trials, || {
        let domain = QuiescenceDomain::new();
        let main_reg = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let root = tasks
            .spawn_init_process(&main_reg, TaskHandleSet::default())
            .unwrap();
        let mut spawned = vec![root];
        for _ in 1..threads {
            spawned.push(
                tasks
                    .clone_process(
                        spawned[0].thread_group,
                        true,
                        SigSet::EMPTY,
                        &main_reg,
                        TaskHandleSet::default(),
                    )
                    .unwrap(),
            );
        }

        let bar = Arc::new(Barrier::new(threads + 1));
        let mut workers = Vec::with_capacity(threads);
        for s in spawned {
            let tasks = Arc::clone(&tasks);
            let domain = Arc::clone(&domain);
            let bar = Arc::clone(&bar);
            workers.push(thread::spawn(move || {
                let reg = domain.register();
                let owner = s.owner;
                bar.wait();
                let mut hits = 0usize;
                for _ in 0..iters {
                    if tasks.has_deliverable_signal(&owner, &reg) {
                        hits += 1;
                    }
                }
                black_box(hits);
                let _ = tasks.exit_task(owner, 0, &reg);
            }));
        }

        bar.wait();
        let t0 = Instant::now();
        for w in workers {
            w.join().unwrap();
        }
        (t0.elapsed().as_nanos() as f64) / ((threads * iters) as f64)
    })
}

fn bench_wait_table_notify_drain(iters: usize, trials: usize) -> (f64, f64, f64) {
    measure_trials(trials, || {
        let domain = QuiescenceDomain::new();
        let mut reg = domain.register();
        let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
        let wt = tasks.wait_table();
        let q = wt.create_queue(&reg).unwrap();
        let _ep = wt
            .attach(q, WakeKind::Epoll { target: 1, key: 2 }, 1, 0, &reg)
            .unwrap();
        let mut deferred = DeferredList::new();

        let t0 = Instant::now();
        let mut count = 0usize;
        for i in 0..iters {
            let _ = wt.notify(q, 1, &reg, &mut deferred).unwrap();
            count += tasks.drain_deferred_list(&mut deferred, &reg, |a| {
                black_box(a);
            });
            if (i & 255) == 0 {
                reg.quiesce();
            }
        }
        black_box(count);
        (t0.elapsed().as_nanos() as f64) / (iters as f64)
    })
}

fn bench_set_blocked_mask(masks: [SigSet; 2], iters: usize, trials: usize) -> (f64, f64, f64) {
    measure_trials(trials, || {
        let domain = QuiescenceDomain::new();
        let reg = domain.register();
        let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
        let mut owner = tasks
            .spawn_init_process(&reg, TaskHandleSet::default())
            .unwrap()
            .owner;

        let t0 = Instant::now();
        for i in 0..iters {
            tasks.set_blocked_mask(&mut owner, black_box(masks[i & 1]));
        }
        let ns = (t0.elapsed().as_nanos() as f64) / (iters as f64);
        let _ = tasks.exit_task(owner, 0, &reg);
        ns
    })
}

fn main() {
    BenchHost::init();
    let cpus = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let mut thread_counts = vec![1usize];
    for t in [4usize, 8, 16] {
        if t <= cpus {
            thread_counts.push(t);
        }
    }

    println!("rvisor-kernel-task R4/R6 Benchmarks");
    println!(
        "Host OS/arch: {} / {}, available_parallelism={cpus}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("Trials per config: 5 (reporting median [min..max] ns/op wall-time per total ops)\n");

    println!(
        "=== BENCH 1: Lock-Free Syscall-Exit Signal Check (has_deliverable_signal, 0 pending) ==="
    );
    println!(
        "{:<8} | {:>12} {:>22} | {:>12}",
        "Threads", "Median (ns)", "[Min .. Max]", "M ops/s"
    );
    for &t in &thread_counts {
        let (med, min, max) = bench_fast_path_no_signal(t, 200_000, 5);
        println!(
            "{:<8} | {:>12.2} [{:>8.2} .. {:>8.2}] | {:>12.2}",
            t,
            med,
            min,
            max,
            1_000.0 / med
        );
    }

    println!("\n=== BENCH 2: Shared CLONE_SIGHAND (100% delivery, 0% sigaction) ===");
    println!(
        "{:<8} | {:>24} | {:>24} | {:>8}",
        "Threads", "Option B Nested (ns)", "Option A Single (ns)", "A/B"
    );
    for &t in &thread_counts {
        let ((b_med, b_min, b_max), (a_med, a_min, a_max)) =
            bench_signal_shared_or_disjoint(t, true, 0, 20_000, 5);
        println!(
            "{:<8} | {:>6.1} [{:>5.1}..{:>5.1}] | {:>6.1} [{:>5.1}..{:>5.1}] | {:>7.2}x",
            t,
            b_med,
            b_min,
            b_max,
            a_med,
            a_min,
            a_max,
            a_med / b_med
        );
    }

    println!("\n=== BENCH 3: Shared CLONE_SIGHAND (99% delivery, 1% sigaction) ===");
    println!(
        "{:<8} | {:>24} | {:>24} | {:>8}",
        "Threads", "Option B Nested (ns)", "Option A Single (ns)", "A/B"
    );
    for &t in &thread_counts {
        let ((b_med, b_min, b_max), (a_med, a_min, a_max)) =
            bench_signal_shared_or_disjoint(t, true, 100, 20_000, 5);
        println!(
            "{:<8} | {:>6.1} [{:>5.1}..{:>5.1}] | {:>6.1} [{:>5.1}..{:>5.1}] | {:>7.2}x",
            t,
            b_med,
            b_min,
            b_max,
            a_med,
            a_min,
            a_max,
            a_med / b_med
        );
    }

    println!(
        "\n=== BENCH 4: Disjoint ThreadGroups (independent SignalHandlers, 99% deliv / 1% sigaction) ==="
    );
    println!(
        "{:<8} | {:>24} | {:>24} | {:>8}",
        "Threads", "Option B Nested (ns)", "Option A Single (ns)", "A/B"
    );
    for &t in &thread_counts {
        let ((b_med, b_min, b_max), (a_med, a_min, a_max)) =
            bench_signal_shared_or_disjoint(t, false, 100, 20_000, 5);
        println!(
            "{:<8} | {:>6.1} [{:>5.1}..{:>5.1}] | {:>6.1} [{:>5.1}..{:>5.1}] | {:>7.2}x",
            t,
            b_med,
            b_min,
            b_max,
            a_med,
            a_min,
            a_max,
            a_med / b_med
        );
    }

    println!("\n=== BENCH 5: WaitTable Notify (1 deferred Epoll entry) + Drain (1T) ===");
    let (w_med, w_min, w_max) = bench_wait_table_notify_drain(100_000, 5);
    println!(
        "1T notify+drain: median {:.2} ns/op [{:.2} .. {:.2}] ({:.2} M ops/s)",
        w_med,
        w_min,
        w_max,
        1_000.0 / w_med
    );

    println!("\n=== BENCH 6: set_blocked_mask (1T, 0 pending, two masks alternating) ===");
    for (name, masks) in [
        (
            "same mask twice (no bit newly blocked)",
            [SigSet::of(SIGUSR1); 2],
        ),
        (
            "block, unblock (every other call newly blocks)",
            [SigSet::of(SIGUSR1), SigSet::EMPTY],
        ),
    ] {
        let (med, min, max) = bench_set_blocked_mask(masks, 2_000_000, 5);
        println!("{name:<48} | median {med:.2} ns/op [{min:.2} .. {max:.2}]");
    }
}
