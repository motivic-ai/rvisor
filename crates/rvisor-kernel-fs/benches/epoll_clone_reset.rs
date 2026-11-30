#![forbid(unsafe_code)]

//! Benchmark settling Open Decision #5 (`docs/roadmap/kernel.md`, M3 S5b):
//! **Epoll clone reset: eager socket reset + wake vs lazy epoll rescan on `sandbox_epoch` bump.**
//!
//! Compares both mechanisms head-to-head in the same binary and invocation using
//! `rvisor-kernel-fs`'s real [`Vfs`], [`EpollRegistry`], [`FileOps`], and `rvisor-kernel-task`'s
//! real [`TaskTables`] / `WaitTable` (`advance_sandbox_epoch_past`, `sync_sandbox_epoch`,
//! `notify_clone_reset`, `DeferredList`):
//!
//! 1. **Clone restore / epoch-bump cost** (synchronous latency on the clone-restore critical path
//!    before the first guest instruction runs) at `N = 1, 100, 1_000, 10_000` watched sockets
//!    (plus a mixed case `N = 1_000, K = 10` resettable sockets + `990` non-resettable descriptors).
//! 2. **Wake-to-first-event latency** from clone trigger until parked `epoll_wait` waiter thread(s)
//!    wake and harvest `EPOLLERR | EPOLLHUP`, for `M = 1`, `M = 10`, and `M = 64` epoll fds
//!    watching `N` total sockets.
//! 3. **Steady-state `epoll_wait` hot-path overhead** (no clone occurred): full `vfs.epoll_wait`
//!    with eager vs lazy socket `poll_readiness`, plus isolated `sandbox_epoch` check cost.
//! 4. **Memory footprint** (`size_of` of per-socket and per-epoll state).
//!
//! Run with:
//! `cargo bench -p rvisor-kernel-fs --bench epoll_clone_reset`
//! (`-- --reps <n>` to change repetitions, default 5).

#[cfg(target_os = "linux")]
mod live {
    use core::hint::black_box;
    use core::mem::size_of;
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_core::init_host;
    use rvisor_kernel_core::kind::{Task, WaitQueue};
    use rvisor_kernel_fs::{
        EPOLL_CTL_ADD, EPOLLERR, EPOLLHUP, EPOLLIN, EpollEvent, EpollWaitOutcome, FdTable,
        FileKind, FileOpContext, FileOps, MAX_FD_LIMIT, OpenFlags, PollEvents, Vfs,
    };
    use rvisor_kernel_platform::LinuxHost;
    use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread};
    use rvisor_kernel_task::{ClockId, TaskHandleSet, TaskTables};

    const KIND_EAGER_SOCK: FileKind = FileKind(FileKind::CUSTOM_BASE);
    const KIND_LAZY_SOCK: FileKind = FileKind(FileKind::CUSTOM_BASE + 1);
    const MAX_EVENTS: usize = 64;
    const STEADY_WAIT_ITERS: usize = 30_000;
    const EPOCH_CHECK_ITERS: usize = 10_000_000;

    // -----------------------------------------------------------------------
    // Socket-like FileOps: Alternative A (Eager reset + wake)
    // -----------------------------------------------------------------------

    struct EagerSocket {
        wq: Handle<WaitQueue>,
        events: AtomicU32,
        reset_on_clone: bool,
    }

    struct EagerSocketStore {
        sockets: Vec<EagerSocket>,
        resettable_indices: Vec<usize>,
    }

    impl EagerSocketStore {
        fn new(vfs: &Vfs, thread: &RegisteredThread, total: usize, resettable: usize) -> Arc<Self> {
            let mut sockets = Vec::with_capacity(total);
            let mut resettable_indices = Vec::with_capacity(resettable);
            for i in 0..total {
                let wq = vfs.wait_table().create_queue(thread).expect("create_queue");
                let is_reset = i < resettable;
                if is_reset {
                    resettable_indices.push(i);
                }
                sockets.push(EagerSocket {
                    wq,
                    events: AtomicU32::new(0),
                    reset_on_clone: is_reset,
                });
            }
            Arc::new(Self {
                sockets,
                resettable_indices,
            })
        }

        /// Alternative A clone-restore path: iterate all active TCP-like sockets, flip
        /// readiness to `EPOLLERR | EPOLLHUP`, notify each socket's `WaitQueue`, and
        /// drain all deferred `EpollWake` actions outside locks.
        fn eager_clone_reset(&self, vfs: &Vfs, thread: &RegisteredThread) -> usize {
            let mut deferred = DeferredList::new();
            let wt = vfs.wait_table();
            let reset_bits = EPOLLERR | EPOLLHUP;
            for &idx in &self.resettable_indices {
                let sock = &self.sockets[idx];
                debug_assert!(sock.reset_on_clone);
                sock.events.store(reset_bits, Ordering::Release);
                let _ = wt.notify_clone_reset(sock.wq, reset_bits, thread, &mut deferred);
            }
            vfs.epoll_registry().drain_deferred(thread, &mut deferred)
        }

        fn set_ready(&self, idx: usize, vfs: &Vfs, thread: &RegisteredThread, bits: u32) {
            let sock = &self.sockets[idx];
            sock.events.store(bits, Ordering::Release);
            let mut deferred = DeferredList::new();
            let _ = vfs
                .wait_table()
                .notify(sock.wq, bits, thread, &mut deferred);
            if !deferred.is_empty() {
                vfs.epoll_registry().drain_deferred(thread, &mut deferred);
            }
        }
    }

    impl FileOps for EagerSocketStore {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EAGAIN)
        }

        fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EAGAIN)
        }

        #[inline]
        fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
            let sock = &self.sockets[ctx.backend_id as usize];
            PollEvents(sock.events.load(Ordering::Acquire))
        }

        fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
            vec![self.sockets[ctx.backend_id as usize].wq]
        }

        fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
            true
        }
    }

    // -----------------------------------------------------------------------
    // Socket-like FileOps: Alternative B (Lazy rescan on sandbox_epoch bump)
    // -----------------------------------------------------------------------

    struct LazySocket {
        wq: Handle<WaitQueue>,
        events: AtomicU32,
        created_epoch: AtomicU64,
        reset_on_clone: bool,
    }

    struct LazySocketStore {
        tasks: Arc<TaskTables>,
        sockets: Vec<LazySocket>,
    }

    impl LazySocketStore {
        fn new(vfs: &Vfs, thread: &RegisteredThread, total: usize, resettable: usize) -> Arc<Self> {
            let tasks = Arc::clone(vfs.tasks());
            let epoch = tasks.sandbox_epoch();
            let mut sockets = Vec::with_capacity(total);
            for i in 0..total {
                let wq = vfs.wait_table().create_queue(thread).expect("create_queue");
                sockets.push(LazySocket {
                    wq,
                    events: AtomicU32::new(0),
                    created_epoch: AtomicU64::new(epoch),
                    reset_on_clone: i < resettable,
                });
            }
            Arc::new(Self { tasks, sockets })
        }

        fn set_ready(&self, idx: usize, vfs: &Vfs, thread: &RegisteredThread, bits: u32) {
            let sock = &self.sockets[idx];
            sock.events.store(bits, Ordering::Release);
            let mut deferred = DeferredList::new();
            let _ = vfs
                .wait_table()
                .notify(sock.wq, bits, thread, &mut deferred);
            if !deferred.is_empty() {
                vfs.epoll_registry().drain_deferred(thread, &mut deferred);
            }
        }
    }

    impl FileOps for LazySocketStore {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EAGAIN)
        }

        fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EAGAIN)
        }

        #[inline]
        fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
            let sock = &self.sockets[ctx.backend_id as usize];
            let base = sock.events.load(Ordering::Acquire);
            if sock.reset_on_clone
                && self.tasks.sandbox_epoch() != sock.created_epoch.load(Ordering::Relaxed)
            {
                PollEvents(base | EPOLLERR | EPOLLHUP)
            } else {
                PollEvents(base)
            }
        }

        fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
            vec![self.sockets[ctx.backend_id as usize].wq]
        }

        fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
            true
        }
    }

    // -----------------------------------------------------------------------
    // Harness helpers
    // -----------------------------------------------------------------------

    struct SandboxHarness {
        domain: Arc<QuiescenceDomain>,
        tasks: Arc<TaskTables>,
        vfs: Arc<Vfs>,
        fds: Arc<FdTable>,
        thread: RegisteredThread,
        epfds: Vec<u32>,
        per_ep_resettable: Vec<usize>,
    }

    enum StoreHandle {
        Eager(Arc<EagerSocketStore>),
        Lazy(Arc<LazySocketStore>),
    }

    fn build_harness(
        n_sockets: usize,
        n_resettable: usize,
        m_epolls: usize,
        lazy: bool,
    ) -> (SandboxHarness, StoreHandle) {
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("TaskTables"));
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("Vfs");
        let thread = domain.register();
        let fds = FdTable::new(MAX_FD_LIMIT);

        let (kind, store) = if lazy {
            let s = LazySocketStore::new(&vfs, &thread, n_sockets, n_resettable);
            vfs.register_file_ops(KIND_LAZY_SOCK, Arc::clone(&s) as Arc<dyn FileOps>);
            (KIND_LAZY_SOCK, StoreHandle::Lazy(s))
        } else {
            let s = EagerSocketStore::new(&vfs, &thread, n_sockets, n_resettable);
            vfs.register_file_ops(KIND_EAGER_SOCK, Arc::clone(&s) as Arc<dyn FileOps>);
            (KIND_EAGER_SOCK, StoreHandle::Eager(s))
        };

        let mut epfds = Vec::with_capacity(m_epolls);
        for _ in 0..m_epolls {
            let ep = vfs.epoll_create1(&thread, &fds, 0).expect("epoll_create1");
            epfds.push(ep);
        }

        let mut per_ep_resettable = vec![0usize; m_epolls];
        for i in 0..n_sockets {
            let fd = vfs
                .create_anon_fd(&thread, &fds, kind, OpenFlags::RDWR, i as u64, 0)
                .expect("create_anon_fd");
            let ep_idx = i % m_epolls;
            if i < n_resettable {
                per_ep_resettable[ep_idx] += 1;
            }
            vfs.epoll_ctl(
                &thread,
                &fds,
                epfds[ep_idx],
                EPOLL_CTL_ADD,
                fd,
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: i as u64,
                }),
            )
            .expect("epoll_ctl ADD");
        }

        (
            SandboxHarness {
                domain,
                tasks,
                vfs,
                fds,
                thread,
                epfds,
                per_ep_resettable,
            },
            store,
        )
    }

    fn wait_until_blocked(tasks: &TaskTables, task: Handle<Task>) {
        for i in 0..200_000 {
            if tasks.waiters().is_in_interruptible_wait(task) {
                return;
            }
            if i < 200 {
                thread::yield_now();
            } else {
                thread::sleep(Duration::from_micros(50));
            }
        }
        panic!("task {task:?} did not enter interruptible wait in time");
    }

    fn stats_us(mut v: Vec<f64>) -> (f64, f64, f64) {
        v.sort_by(|a, b| a.total_cmp(b));
        (v[v.len() / 2], v[0], v[v.len() - 1])
    }

    // -----------------------------------------------------------------------
    // Suite 1: Synchronous clone-restore critical path (STW before first guest insn)
    // -----------------------------------------------------------------------

    fn run_suite1_restore_cost(reps: usize) {
        println!(
            "\n=== Suite 1: Clone-restore synchronous critical path (median [min..max] us) ==="
        );
        println!(
            "{:<22} | {:>26} | {:>26} | {:>26}",
            "config (N, K, M)",
            "Alt A: eager reset+wake",
            "Alt B: lazy epoch (STW)",
            "Alt B: lazy + O(M) wake"
        );
        println!("{}", "-".repeat(109));

        let configs: &[(&str, usize, usize, usize)] = &[
            ("N=1, K=1, M=1", 1, 1, 1),
            ("N=100, K=100, M=1", 100, 100, 1),
            ("N=1000, K=1000, M=1", 1_000, 1_000, 1),
            ("N=1000, K=1000, M=10", 1_000, 1_000, 10),
            ("N=1000, K=10, M=1", 1_000, 10, 1),
            ("N=10000, K=10000, M=1", 10_000, 10_000, 1),
            ("N=10000, K=10000, M=10", 10_000, 10_000, 10),
        ];

        for &(label, n, k, m) in configs {
            let mut eager_us = Vec::with_capacity(reps);
            let mut lazy_stw_us = Vec::with_capacity(reps);
            let mut lazy_wake_us = Vec::with_capacity(reps);

            for rep in 0..reps {
                let run_eager = || {
                    let (h, store) = build_harness(n, k, m, false);
                    let StoreHandle::Eager(store) = store else {
                        unreachable!()
                    };
                    let t0 = Instant::now();
                    let drained = store.eager_clone_reset(&h.vfs, &h.thread);
                    let dt = t0.elapsed().as_nanos() as f64 / 1_000.0;
                    assert_eq!(drained, k);
                    dt
                };

                let run_lazy_stw = || {
                    let (h, _store) = build_harness(n, k, m, true);
                    let old_epoch = h.tasks.sandbox_epoch();
                    // Verify Resume path (`sync_sandbox_epoch`) is a no-op at same epoch.
                    let synced = h.tasks.sync_sandbox_epoch(old_epoch);
                    assert_eq!(synced, old_epoch);
                    let t0 = Instant::now();
                    let new_epoch = h
                        .tasks
                        .advance_sandbox_epoch_past(old_epoch)
                        .expect("advance_sandbox_epoch_past");
                    let dt = t0.elapsed().as_nanos() as f64 / 1_000.0;
                    assert!(new_epoch > old_epoch);
                    black_box(new_epoch);
                    dt
                };

                let run_lazy_wake = || {
                    let (h, _store) = build_harness(n, k, m, true);
                    let mut dummy_tasks = Vec::with_capacity(m);
                    for _ in 0..m {
                        let sp = h
                            .tasks
                            .spawn_init_process(&h.thread, TaskHandleSet::default())
                            .expect("spawn");
                        dummy_tasks.push(sp);
                    }
                    let old_epoch = h.tasks.sandbox_epoch();
                    let t0 = Instant::now();
                    let new_epoch = h
                        .tasks
                        .advance_sandbox_epoch_past(old_epoch)
                        .expect("advance_sandbox_epoch_past");
                    for sp in &dummy_tasks {
                        let _ = h.tasks.wake_task(sp.task);
                    }
                    let dt = t0.elapsed().as_nanos() as f64 / 1_000.0;
                    black_box(new_epoch);
                    dt
                };

                if rep % 2 == 0 {
                    eager_us.push(run_eager());
                    lazy_stw_us.push(run_lazy_stw());
                    lazy_wake_us.push(run_lazy_wake());
                } else {
                    lazy_stw_us.push(run_lazy_stw());
                    lazy_wake_us.push(run_lazy_wake());
                    eager_us.push(run_eager());
                }
            }

            let (em, elo, ehi) = stats_us(eager_us);
            let (lm, llo, lhi) = stats_us(lazy_stw_us);
            let (wm, wlo, whi) = stats_us(lazy_wake_us);
            println!(
                "{:<22} | {:>8.2} [{:>6.2}..{:>7.2}] | {:>8.3} [{:>6.3}..{:>7.3}] | {:>8.2} [{:>6.2}..{:>7.2}]",
                label, em, elo, ehi, lm, llo, lhi, wm, wlo, whi
            );
        }
    }

    // -----------------------------------------------------------------------
    // Suite 2: Wake-to-first-event latency with real parked epoll_wait threads
    // -----------------------------------------------------------------------

    struct WakeSample {
        trigger_us: f64,
        first_event_us: f64,
        all_events_us: f64,
    }

    fn measure_parked_wake(
        n_sockets: usize,
        n_resettable: usize,
        m_epolls: usize,
        lazy: bool,
    ) -> WakeSample {
        let (h, store) = build_harness(n_sockets, n_resettable, m_epolls, lazy);

        // Spawn M tasks, one parked on each epoll fd.
        let mut spawned = Vec::with_capacity(m_epolls);
        for _ in 0..m_epolls {
            spawned.push(
                h.tasks
                    .spawn_init_process(&h.thread, TaskHandleSet::default())
                    .expect("spawn waiter task"),
            );
        }

        let task_handles: Vec<Handle<Task>> = spawned.iter().map(|s| s.task).collect();
        let mut join_handles = Vec::with_capacity(m_epolls);

        for (ep_idx, sp) in spawned.into_iter().enumerate() {
            let vfs = Arc::clone(&h.vfs);
            let fds = Arc::clone(&h.fds);
            let domain = Arc::clone(&h.domain);
            let epfd = h.epfds[ep_idx];
            let expected = h.per_ep_resettable[ep_idx].min(MAX_EVENTS);
            assert!(
                expected > 0,
                "every epoll fd in Suite 2 must have >= 1 resettable socket"
            );

            join_handles.push(thread::spawn(move || {
                let mut reg = domain.register();
                let mut out = [EpollEvent::default(); MAX_EVENTS];
                let outcome = vfs
                    .epoll_wait(&fds, epfd, &mut out, None, &sp.owner, &mut reg)
                    .expect("epoll_wait");
                let t_done = Instant::now();
                let EpollWaitOutcome::Ready(count) = outcome else {
                    panic!("expected Ready, got {outcome:?}");
                };
                if lazy {
                    assert_eq!(count, expected, "lazy rescan should deliver full batch");
                } else {
                    assert!(
                        (1..=expected).contains(&count),
                        "eager wake expected 1..={expected} events, got {count}"
                    );
                }
                for ev in &out[..count] {
                    assert_eq!(
                        ev.events & (EPOLLERR | EPOLLHUP),
                        EPOLLERR | EPOLLHUP,
                        "expected EPOLLERR|EPOLLHUP, got {:#x}",
                        ev.events
                    );
                }
                t_done
            }));
        }

        // Wait until all M waiter threads are genuinely parked in WaitKind::Interruptible.
        for &task in &task_handles {
            wait_until_blocked(&h.tasks, task);
        }

        let t0 = Instant::now();
        match &store {
            StoreHandle::Eager(s) => {
                let drained = s.eager_clone_reset(&h.vfs, &h.thread);
                assert_eq!(drained, n_resettable);
            }
            StoreHandle::Lazy(_) => {
                let old_epoch = h.tasks.sandbox_epoch();
                let _ = h
                    .tasks
                    .advance_sandbox_epoch_past(old_epoch)
                    .expect("advance_sandbox_epoch_past");
                for &task in &task_handles {
                    let _ = h.tasks.wake_task(task);
                }
            }
        }
        let trigger_us = t0.elapsed().as_nanos() as f64 / 1_000.0;

        let mut min_us = f64::INFINITY;
        let mut max_us = 0.0f64;
        for jh in join_handles {
            let t_done = jh.join().expect("waiter thread panicked");
            let us = t_done.saturating_duration_since(t0).as_nanos() as f64 / 1_000.0;
            if us < min_us {
                min_us = us;
            }
            if us > max_us {
                max_us = us;
            }
        }

        WakeSample {
            trigger_us,
            first_event_us: min_us,
            all_events_us: max_us,
        }
    }

    fn run_suite2_wake_latency(reps: usize) {
        println!(
            "\n=== Suite 2: Parked epoll_wait wake-to-first-event latency (maxevents={MAX_EVENTS}, median [min..max] us) ==="
        );
        println!(
            "{:<22} | {:>14} | {:>24} | {:>24} | {:>24}",
            "config (N, K, M)",
            "alt",
            "trigger return (us)",
            "first waiter (us)",
            "all waiters (us)"
        );
        println!("{}", "-".repeat(118));

        let configs: &[(&str, usize, usize, usize)] = &[
            ("N=1, K=1, M=1", 1, 1, 1),
            ("N=100, K=100, M=1", 100, 100, 1),
            ("N=1000, K=1000, M=1", 1_000, 1_000, 1),
            ("N=1000, K=10, M=1", 1_000, 10, 1),
            ("N=1000, K=1000, M=10", 1_000, 1_000, 10),
            ("N=1000, K=1000, M=64", 1_000, 1_000, 64),
            ("N=10000, K=10000, M=1", 10_000, 10_000, 1),
            ("N=10000, K=10000, M=10", 10_000, 10_000, 10),
            ("N=10000, K=10000, M=64", 10_000, 10_000, 64),
        ];

        for &(label, n, k, m) in configs {
            let mut eager_samples = Vec::with_capacity(reps);
            let mut lazy_samples = Vec::with_capacity(reps);

            for rep in 0..reps {
                if rep % 2 == 0 {
                    eager_samples.push(measure_parked_wake(n, k, m, false));
                    lazy_samples.push(measure_parked_wake(n, k, m, true));
                } else {
                    lazy_samples.push(measure_parked_wake(n, k, m, true));
                    eager_samples.push(measure_parked_wake(n, k, m, false));
                }
            }

            for (alt_name, samples) in [("A (eager)", &eager_samples), ("B (lazy)", &lazy_samples)]
            {
                let (tm, tlo, thi) = stats_us(samples.iter().map(|s| s.trigger_us).collect());
                let (fm, flo, fhi) = stats_us(samples.iter().map(|s| s.first_event_us).collect());
                let (am, alo, ahi) = stats_us(samples.iter().map(|s| s.all_events_us).collect());
                println!(
                    "{:<22} | {:>14} | {:>7.1} [{:>6.1}..{:>7.1}] | {:>7.1} [{:>6.1}..{:>7.1}] | {:>7.1} [{:>6.1}..{:>7.1}]",
                    label, alt_name, tm, tlo, thi, fm, flo, fhi, am, alo, ahi
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Suite 3: Steady-state epoll_wait hot-path overhead (no clone occurred)
    // -----------------------------------------------------------------------

    fn run_suite3_steady_state(reps: usize) {
        println!(
            "\n=== Suite 3: Steady-state epoll_wait hot-path overhead (no clone, median [min..max] ns/op) ==="
        );

        let mut eager_1ready_ns = Vec::with_capacity(reps);
        let mut lazy_1ready_ns = Vec::with_capacity(reps);
        let mut empty_wait_ns = Vec::with_capacity(reps);
        let mut check_with_epoch_ns = Vec::with_capacity(reps);
        let mut check_no_epoch_ns = Vec::with_capacity(reps);

        for rep in 0..reps {
            let measure_1ready = |lazy: bool| {
                let (mut h, store) = build_harness(1_000, 1_000, 1, lazy);
                match &store {
                    StoreHandle::Eager(s) => s.set_ready(0, &h.vfs, &h.thread, EPOLLIN),
                    StoreHandle::Lazy(s) => s.set_ready(0, &h.vfs, &h.thread, EPOLLIN),
                }
                let sp = h
                    .tasks
                    .spawn_init_process(&h.thread, TaskHandleSet::default())
                    .expect("spawn");
                let mut out = [EpollEvent::default(); MAX_EVENTS];
                let zero_dl = Some(h.tasks.clock_rebase().deadline_after(ClockId::Monotonic, 0));
                // Warmup
                for _ in 0..1_000 {
                    let res = h
                        .vfs
                        .epoll_wait(
                            &h.fds,
                            h.epfds[0],
                            &mut out,
                            zero_dl,
                            &sp.owner,
                            &mut h.thread,
                        )
                        .expect("epoll_wait");
                    assert_eq!(res, EpollWaitOutcome::Ready(1));
                }
                let t0 = Instant::now();
                for _ in 0..STEADY_WAIT_ITERS {
                    let res = h
                        .vfs
                        .epoll_wait(
                            &h.fds,
                            h.epfds[0],
                            &mut out,
                            zero_dl,
                            &sp.owner,
                            &mut h.thread,
                        )
                        .expect("epoll_wait");
                    black_box(res);
                }
                t0.elapsed().as_nanos() as f64 / STEADY_WAIT_ITERS as f64
            };

            let measure_empty = || {
                let (mut h, _store) = build_harness(1_000, 1_000, 1, true);
                let sp = h
                    .tasks
                    .spawn_init_process(&h.thread, TaskHandleSet::default())
                    .expect("spawn");
                let mut out = [EpollEvent::default(); MAX_EVENTS];
                let zero_dl = Some(h.tasks.clock_rebase().deadline_after(ClockId::Monotonic, 0));
                for _ in 0..1_000 {
                    let res = h
                        .vfs
                        .epoll_wait(
                            &h.fds,
                            h.epfds[0],
                            &mut out,
                            zero_dl,
                            &sp.owner,
                            &mut h.thread,
                        )
                        .expect("epoll_wait");
                    assert_eq!(res, EpollWaitOutcome::TimedOut);
                }
                let t0 = Instant::now();
                for _ in 0..STEADY_WAIT_ITERS {
                    let res = h
                        .vfs
                        .epoll_wait(
                            &h.fds,
                            h.epfds[0],
                            &mut out,
                            zero_dl,
                            &sp.owner,
                            &mut h.thread,
                        )
                        .expect("epoll_wait");
                    black_box(res);
                }
                t0.elapsed().as_nanos() as f64 / STEADY_WAIT_ITERS as f64
            };

            let measure_epoch_micro = |with_check: bool| {
                let domain = QuiescenceDomain::new();
                let tasks = Arc::new(TaskTables::new(domain).expect("TaskTables"));
                let wt = tasks.wait_table();
                let last_epoch = AtomicU64::new(wt.sandbox_epoch());
                let t0 = Instant::now();
                let mut mismatches = 0u64;
                if with_check {
                    for _ in 0..EPOCH_CHECK_ITERS {
                        let cur = wt.sandbox_epoch();
                        if last_epoch.load(Ordering::Acquire) != cur {
                            mismatches += 1;
                        }
                        black_box(cur);
                    }
                } else {
                    for _ in 0..EPOCH_CHECK_ITERS {
                        if black_box(false) {
                            mismatches += 1;
                        }
                        black_box(1u64);
                    }
                }
                assert_eq!(mismatches, 0);
                t0.elapsed().as_nanos() as f64 / EPOCH_CHECK_ITERS as f64
            };

            if rep % 2 == 0 {
                eager_1ready_ns.push(measure_1ready(false));
                lazy_1ready_ns.push(measure_1ready(true));
                empty_wait_ns.push(measure_empty());
                check_with_epoch_ns.push(measure_epoch_micro(true));
                check_no_epoch_ns.push(measure_epoch_micro(false));
            } else {
                lazy_1ready_ns.push(measure_1ready(true));
                eager_1ready_ns.push(measure_1ready(false));
                empty_wait_ns.push(measure_empty());
                check_no_epoch_ns.push(measure_epoch_micro(false));
                check_with_epoch_ns.push(measure_epoch_micro(true));
            }
        }

        let print_ns = |name: &str, v: Vec<f64>| {
            let (m, lo, hi) = stats_us(v);
            println!("{name:<42} | {m:>9.2} ns | spread [{lo:.2}..{hi:.2}]");
        };

        print_ns("epoll_wait 1-ready (N=1000, Alt A sock)", eager_1ready_ns);
        print_ns("epoll_wait 1-ready (N=1000, Alt B sock)", lazy_1ready_ns);
        print_ns("epoll_wait 0-ready timeout=0 (N=1000)", empty_wait_ns);
        print_ns(
            "isolated epoch check (WaitTable + Atomic)",
            check_with_epoch_ns,
        );
        print_ns("isolated no-check baseline (black_box)", check_no_epoch_ns);
    }

    // -----------------------------------------------------------------------
    // Suite 4: Memory footprint summary
    // -----------------------------------------------------------------------

    fn run_suite4_memory() {
        println!("\n=== Suite 4: Memory footprint (exact Rust type sizes) ===");
        println!(
            "Per-socket state: EagerSocket = {} B, LazySocket = {} B (+{} B created_epoch: AtomicU64)",
            size_of::<EagerSocket>(),
            size_of::<LazySocket>(),
            size_of::<LazySocket>().saturating_sub(size_of::<EagerSocket>())
        );
        println!(
            "Per-epoll state:  last_sandbox_epoch: AtomicU64 = {} B",
            size_of::<AtomicU64>()
        );
        println!(
            "Sandbox-wide:     WaitTable::sandbox_epoch: CachePadded<AtomicU64> = 64 B (x86_64) / 128 B (arm64)"
        );
    }

    pub fn main() {
        let host: &'static LinuxHost = Box::leak(Box::new(LinuxHost::new()));
        init_host(host).expect("init_host");

        let mut reps = 5usize;
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--reps") {
            reps = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(reps);
        }

        println!(
            "epoll_clone_reset benchmark (Open Decision #5: eager reset+wake vs lazy epoch rescan, {reps} reps)"
        );
        run_suite1_restore_cost(reps);
        run_suite2_wake_latency(reps);
        run_suite3_steady_state(reps);
        run_suite4_memory();
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    live::main();
}
