#![forbid(unsafe_code)]

//! Package F1 `signalfd` lifecycle, cycle-breaking, and mask-update wakeup integration tests.

mod vfs_common;

use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{FdTable, FileKind, FileOpContext, FileOps, OpenFlags, PollEvents, Vfs};
use rvisor_kernel_table::{Handle, QuiescenceDomain};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use vfs_common::{setup_vfs, test_host};

#[test]
fn vfs_drop_breaks_task_tables_signalfd_cycle() {
    let _ = test_host();
    let domain = QuiescenceDomain::new();
    let tasks = Arc::new(rvisor_kernel_task::TaskTables::new(Arc::clone(&domain)).unwrap());
    assert_eq!(Arc::strong_count(&tasks), 1);

    {
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
        assert!(Arc::strong_count(&tasks) > 1);
        drop(vfs);
    }

    assert_eq!(
        Arc::strong_count(&tasks),
        1,
        "dropping Vfs must release all strong references to TaskTables (no SignalFdStore cycle)"
    );
}

fn wait_for_signalfd_sleeper(
    tasks: &rvisor_kernel_task::TaskTables,
    task: Handle<rvisor_kernel_core::kind::Task>,
) -> bool {
    let start = Instant::now();
    while !tasks.waiters().is_in_interruptible_wait(task) {
        if start.elapsed() >= Duration::from_secs(10) {
            return false;
        }
        thread::yield_now();
    }
    true
}

/// A thread asleep in `read` on a signalfd has a signal of its own pending that the
/// descriptor's mask does not include. Another thread, with nothing pending, widens the mask
/// to include it: the reader returns with the signal.
#[test]
fn signalfd_mask_update_wakes_a_reader_with_its_own_pending_signal() {
    use rvisor_kernel_abi::signal::{SIGUSR1, SIGUSR2, SigInfo, SigSet};
    use rvisor_kernel_task::TaskHandleSet;

    let (domain, vfs, _root_mem, thread, _ctx) = setup_vfs();
    let tasks = Arc::clone(vfs.tasks());
    let both = SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(SIGUSR2).0);
    let a = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let b = tasks
        .clone_thread(a.thread_group, both, &thread, TaskHandleSet::default())
        .unwrap();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .signalfd4(&thread, &fds, &a.owner, -1, SigSet::of(SIGUSR1), 0)
        .unwrap();
    tasks
        .queue_task_signal(b.task, SIGUSR2, SigInfo::default(), &thread)
        .unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn({
        let (domain, vfs, fds, tasks) = (
            Arc::clone(&domain),
            Arc::clone(&vfs),
            Arc::clone(&fds),
            Arc::clone(&tasks),
        );
        let owner = b.owner;
        move || {
            let mut reg = domain.register();
            let mut buf = [0u8; 128];
            let n = vfs.read_blocking(&fds, fd, &mut buf, &owner, &mut reg);
            let signo = u32::from_le_bytes(buf[..4].try_into().unwrap());
            let _ = tx.send((n, signo));
            let _ = tasks.exit_task(owner, 0, &reg);
        }
    });
    let asleep = wait_for_signalfd_sleeper(&tasks, b.task);
    let got = asleep.then(|| {
        vfs.signalfd4(&thread, &fds, &a.owner, fd as i32, both, 0)
            .unwrap();
        rx.recv_timeout(Duration::from_secs(5))
    });
    if !matches!(got, Some(Ok(_))) {
        let _ = tasks.queue_task_signal(b.task, SIGUSR1, SigInfo::default(), &thread);
        tasks.wake_task(b.task);
    }
    reader.join().unwrap();
    assert!(asleep, "reader never entered its wait");
    assert_eq!(got, Some(Ok((Ok(128), SIGUSR2 as u32))));
    vfs.close(&thread, &fds, fd).unwrap();
    let _ = tasks.exit_task(a.owner, 0, &thread);
}

mod signalfd_mask_update {
    use super::*;
    use rvisor_kernel_abi::signal::{KernelSigAction, SIGUSR1, SIGUSR2, SigInfo, SigSet};
    use rvisor_kernel_fs::{
        EPOLL_CTL_ADD, EPOLLET, EPOLLIN, EpollEvent, EpollWaitOutcome, PollFd, PollOutcome,
    };
    use rvisor_kernel_table::RegisteredThread;
    use rvisor_kernel_task::{ClockId, ForkOptions, SpawnedTask, TaskHandleSet};
    use std::sync::mpsc::{Receiver, Sender, channel};

    fn both() -> SigSet {
        SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(SIGUSR2).0)
    }

    fn watch(
        vfs: &Vfs,
        reg: &RegisteredThread,
        fds: &FdTable,
        fd: u32,
        task: &SpawnedTask,
        events: u32,
    ) -> u32 {
        let ep = vfs.epoll_create1(reg, fds, 0).unwrap();
        vfs.epoll_ctl_for_task(
            reg,
            fds,
            &task.owner,
            ep,
            EPOLL_CTL_ADD,
            fd,
            Some(EpollEvent { events, data: 1 }),
        )
        .unwrap();
        ep
    }

    fn wait(
        vfs: &Vfs,
        reg: &mut RegisteredThread,
        fds: &FdTable,
        ep: u32,
        task: &SpawnedTask,
    ) -> EpollWaitOutcome {
        let deadline = vfs
            .tasks()
            .clock_rebase()
            .deadline_after(ClockId::Monotonic, 0);
        let mut out = [EpollEvent::default()];
        vfs.epoll_wait(fds, ep, &mut out, Some(deadline), &task.owner, reg)
            .unwrap()
    }

    fn descriptor(vfs: &Vfs, reg: &RegisteredThread) -> (SpawnedTask, Arc<FdTable>, u32) {
        let tasks = vfs.tasks();
        let mut parent = tasks
            .spawn_init_process(reg, TaskHandleSet::default())
            .unwrap();
        tasks.set_blocked_mask(&mut parent.owner, both());
        let fds = FdTable::with_default_limit();
        let fd = vfs
            .signalfd4(reg, &fds, &parent.owner, -1, SigSet::of(SIGUSR1), 0)
            .unwrap();
        (parent, fds, fd)
    }

    #[test]
    fn parent_mask_update_leaves_child_edge_consumed() {
        let (_domain, vfs, _root, mut reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let child = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &reg)
            .unwrap();
        let inherited = vfs.clone_fd_table(&reg, &fds).unwrap();
        let ep = watch(&vfs, &reg, &inherited, fd, &child, EPOLLIN | EPOLLET);
        tasks
            .queue_group_signal(child.thread_group, SIGUSR1, SigInfo::default(), &reg)
            .unwrap();
        let initial = wait(&vfs, &mut reg, &inherited, ep, &child);
        let consumed = wait(&vfs, &mut reg, &inherited, ep, &child);
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, both(), 0)
            .unwrap();
        let after_parent = wait(&vfs, &mut reg, &inherited, ep, &child);
        vfs.signalfd4(&reg, &inherited, &child.owner, fd as i32, both(), 0)
            .unwrap();
        let after_child = wait(&vfs, &mut reg, &inherited, ep, &child);
        vfs.close(&reg, &inherited, ep).unwrap();
        vfs.close(&reg, &inherited, fd).unwrap();
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(child.owner, 0, &reg);
        tasks.exit_task(parent.owner, 0, &reg);
        use EpollWaitOutcome::{Ready, TimedOut};
        assert_eq!(
            [initial, consumed, after_parent, after_child],
            [Ready(1), TimedOut, TimedOut, Ready(1)]
        );
    }

    #[test]
    fn inherited_poll_rechecks_its_own_pending_signal_until_deadline() {
        use rvisor_kernel_fs::{PollFd, PollOutcome};
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let a = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &reg)
            .unwrap();
        for matches in [true, false] {
            vfs.signalfd4(&reg, &fds, &a.owner, fd as i32, SigSet::of(SIGUSR1), 0)
                .unwrap();
            let b = tasks
                .clone_thread(a.thread_group, both(), &reg, TaskHandleSet::default())
                .unwrap();
            tasks
                .queue_task_signal(b.task, SIGUSR2, SigInfo::default(), &reg)
                .unwrap();
            let task = b.task;
            let (tx, rx) = std::sync::mpsc::channel();
            let poller = thread::spawn({
                let (domain, vfs, fds) = (domain.clone(), vfs.clone(), fds.clone());
                move || {
                    let mut reg = domain.register();
                    let clock = vfs.tasks().clock_rebase();
                    let ns = if matches {
                        10_000_000_000
                    } else {
                        1_500_000_000
                    };
                    let deadline = clock.deadline_after(ClockId::Monotonic, ns);
                    let mut poll = [PollFd {
                        fd: fd as i32,
                        events: EPOLLIN as u16,
                        revents: 0,
                    }];
                    let outcome = vfs.poll_fds(&fds, &mut poll, Some(deadline), &b.owner, &mut reg);
                    let _ = tx.send((outcome, poll[0].revents, clock.is_expired(deadline)));
                    vfs.tasks().exit_task(b.owner, 0, &reg);
                }
            });
            let asleep = wait_for_signalfd_sleeper(tasks, task);
            let mask = if matches { both() } else { SigSet::of(SIGUSR1) };
            vfs.signalfd4(&reg, &fds, &a.owner, fd as i32, mask, 0)
                .unwrap();
            let got = rx.recv_timeout(Duration::from_secs(5));
            if got.is_err() {
                tasks.request_task_stop(task);
            }
            poller.join().unwrap();
            assert!(asleep);
            let expected = if matches {
                (Ok(PollOutcome::Ready(1)), EPOLLIN as u16, false)
            } else {
                (Ok(PollOutcome::TimedOut), 0, true)
            };
            assert_eq!(got, Ok(expected));
        }
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(a.owner, 0, &reg);
        tasks.exit_task(parent.owner, 0, &reg);
    }

    type Record = (Result<usize, Errno>, u32);

    fn reader(
        domain: &Arc<QuiescenceDomain>,
        vfs: &Arc<Vfs>,
        fds: &Arc<FdTable>,
        fd: u32,
        child: SpawnedTask,
    ) -> (thread::JoinHandle<()>, std::sync::mpsc::Receiver<Record>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (domain, vfs, fds) = (domain.clone(), vfs.clone(), fds.clone());
        let handle = thread::spawn(move || {
            let mut reg = domain.register();
            let mut buf = [0; 128];
            let n = vfs.read_blocking(&fds, fd, &mut buf, &child.owner, &mut reg);
            let _ = tx.send((n, u32::from_le_bytes(buf[..4].try_into().unwrap())));
            vfs.tasks().exit_task(child.owner, 0, &reg);
        });
        (handle, rx)
    }

    #[test]
    fn mask_update_wakes_a_reader_that_shares_the_handler_table() {
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let shared = ForkOptions {
            share_sighand: true,
            ..ForkOptions::default()
        };
        let child = tasks.fork_process(&parent.owner, shared, &reg).unwrap();
        let task = child.task;
        tasks
            .queue_task_signal(task, SIGUSR2, SigInfo::default(), &reg)
            .unwrap();
        let (reader, rx) = reader(&domain, &vfs, &fds, fd, child);
        let asleep = wait_for_signalfd_sleeper(tasks, task);
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, both(), 0)
            .unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5));
        if got.is_err() {
            tasks.request_task_stop(task);
        }
        reader.join().unwrap();
        assert!(asleep);
        assert_eq!(got, Ok((Ok(128), SIGUSR2 as u32)));
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(parent.owner, 0, &reg);
    }

    /// Linux leaves a forked child asleep through its parent's mask updates, so a mask that
    /// was wider for a moment does not decide which signal the child reads.
    #[test]
    fn mask_update_in_another_process_leaves_a_reader_asleep() {
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let child = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &reg)
            .unwrap();
        let task = child.task;
        tasks
            .queue_task_signal(task, SIGUSR2, SigInfo::default(), &reg)
            .unwrap();
        let (reader, rx) = reader(&domain, &vfs, &fds, fd, child);
        let asleep = wait_for_signalfd_sleeper(tasks, task);
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, both(), 0)
            .unwrap();
        let early = rx.recv_timeout(Duration::from_millis(200));
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, SigSet::of(SIGUSR1), 0)
            .unwrap();
        let _ = tasks.queue_task_signal(task, SIGUSR1, SigInfo::default(), &reg);
        let got = early.or_else(|_| rx.recv_timeout(Duration::from_secs(5)));
        if got.is_err() {
            tasks.request_task_stop(task);
        }
        reader.join().unwrap();
        assert!(asleep);
        assert_eq!(got, Ok((Ok(128), SIGUSR1 as u32)));
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(parent.owner, 0, &reg);
    }

    #[test]
    fn repeated_mask_updates_do_not_carry_a_poll_past_its_deadline() {
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let b = tasks
            .clone_thread(parent.thread_group, both(), &reg, TaskHandleSet::default())
            .unwrap();
        let task = b.task;
        let (tx, rx) = std::sync::mpsc::channel();
        let poller = thread::spawn({
            let (domain, vfs, fds) = (domain.clone(), vfs.clone(), fds.clone());
            move || {
                let mut reg = domain.register();
                let clock = vfs.tasks().clock_rebase();
                let deadline = clock.deadline_after(ClockId::Monotonic, 150_000_000);
                let mut poll = [PollFd {
                    fd: fd as i32,
                    events: EPOLLIN as u16,
                    revents: 0,
                }; 1024];
                let outcome = vfs.poll_fds(&fds, &mut poll, Some(deadline), &b.owner, &mut reg);
                let _ = tx.send(outcome);
                vfs.tasks().exit_task(b.owner, 0, &reg);
            }
        });
        let asleep = wait_for_signalfd_sleeper(tasks, task);
        let start = Instant::now();
        let got = loop {
            vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, SigSet::of(SIGUSR1), 0)
                .unwrap();
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty)
                    if start.elapsed() < Duration::from_secs(3) => {}
                got => break got,
            }
        };
        if got.is_err() {
            tasks.request_task_stop(task);
        }
        poller.join().unwrap();
        assert!(asleep);
        assert_eq!(got, Ok(Ok(PollOutcome::TimedOut)));
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(parent.owner, 0, &reg);
    }

    struct Gate {
        visits: AtomicUsize,
        scanning: Sender<()>,
        resume: Mutex<Receiver<()>>,
    }

    impl FileOps for Gate {
        fn read(&self, _: &FileOpContext<'_>, _: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn write(&self, _: &FileOpContext<'_>, _: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn poll_readiness(&self, _: &FileOpContext<'_>) -> PollEvents {
            if self.visits.fetch_add(1, Ordering::Relaxed) == 1 {
                self.scanning.send(()).unwrap();
                let resume = self.resume.lock().unwrap();
                resume.recv_timeout(Duration::from_secs(4)).unwrap();
            }
            PollEvents::EMPTY
        }
    }

    /// Polls the signalfd (for `events`) and a second descriptor. `signal` is queued while the
    /// first rescan is past the signalfd, and that scan ends only after the deadline.
    fn poll_scan_straddles_deadline(signal: i32, caught: bool, events: u16) -> (PollOutcome, u16) {
        let (domain, vfs, _root, mut reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (mut task, fds, fd) = descriptor(&vfs, &reg);
        if caught {
            tasks.set_blocked_mask(&mut task.owner, SigSet(both().0 & !SigSet::of(signal).0));
            let handler = KernelSigAction {
                handler: 0x401000,
                ..Default::default()
            };
            tasks
                .sigaction(task.thread_group, signal, Some(handler), &reg)
                .unwrap();
        }
        let (begin, scanning) = channel();
        let (resume, paused) = channel();
        let kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 1);
        vfs.register_file_ops(
            kind,
            Arc::new(Gate {
                visits: AtomicUsize::new(0),
                scanning: begin,
                resume: Mutex::new(paused),
            }),
        );
        let gate = vfs
            .create_anon_fd(&reg, &fds, kind, OpenFlags::RDWR, 0, 0)
            .unwrap();
        let mut slots = [fd, gate].map(|fd| PollFd {
            fd: fd as i32,
            events,
            revents: 0,
        });
        let deadline = tasks
            .clock_rebase()
            .deadline_after(ClockId::Monotonic, 400_000_000);
        let producer = thread::spawn({
            let (tasks, target) = (tasks.clone(), task.task);
            move || {
                let reg = domain.register();
                scanning.recv_timeout(Duration::from_secs(4)).unwrap();
                tasks
                    .queue_task_signal(target, signal, SigInfo::default(), &reg)
                    .unwrap();
                let left = tasks.clock_rebase().remaining_nanos(deadline);
                thread::sleep(Duration::from_nanos(left) + Duration::from_millis(10));
                resume.send(()).unwrap();
                left
            }
        });
        let outcome = vfs
            .poll_fds(&fds, &mut slots, Some(deadline), &task.owner, &mut reg)
            .unwrap();
        assert!(producer.join().unwrap() > 0, "queued after the deadline");
        vfs.close(&reg, &fds, gate).unwrap();
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(task.owner, 0, &reg);
        (outcome, slots[0].revents)
    }

    #[test]
    fn poll_reports_a_descriptor_that_became_ready_before_the_deadline() {
        assert_eq!(
            poll_scan_straddles_deadline(SIGUSR1, false, EPOLLIN as u16),
            (PollOutcome::Ready(1), EPOLLIN as u16)
        );
    }

    #[test]
    fn poll_is_interrupted_by_a_signal_caught_before_the_deadline() {
        assert_eq!(
            poll_scan_straddles_deadline(SIGUSR2, true, EPOLLIN as u16),
            (PollOutcome::InterruptedBySignal, 0)
        );
    }

    #[test]
    fn poll_is_interrupted_by_a_caught_signal_that_also_woke_it_before_the_deadline() {
        assert_eq!(
            poll_scan_straddles_deadline(SIGUSR1, true, 0),
            (PollOutcome::InterruptedBySignal, 0)
        );
    }
}
