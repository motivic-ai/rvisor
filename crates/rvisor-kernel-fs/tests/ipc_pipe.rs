#![forbid(unsafe_code)]

//! Package F11 pipe integration tests (`pipe2`, `PIPE_BUF` atomicity, `F_SETPIPE_SZ`,
//! `O_NONBLOCK`, `EPIPE`, EOF/`POLLHUP`, blocking, and interruptible signal/stop wakeups).

mod ipc_devfs_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGUSR1, SigInfo};
use rvisor_kernel_fs::{
    DEFAULT_PIPE_CAPACITY, FD_CLOEXEC, FIONREAD, FdTable, O_CLOEXEC, O_NONBLOCK, PIPE_BUF,
    PollEvents, S_IFIFO, S_IFMT, SeekFrom,
};
use rvisor_kernel_task::TaskHandleSet;
use std::sync::{Arc, Barrier};
use std::thread;

use ipc_devfs_common::{TestEnv, wait_until_blocked};

#[test]
fn pipe_basic_nonblock_capacity_f_setpipe_sz_and_errors() {
    let env = TestEnv::new();

    // Invalid flags rejected with EINVAL.
    assert_eq!(
        env.vfs.create_pipe(&env.thread, &env.fds, 0xFFFF_FFFF),
        Err(Errno::EINVAL)
    );

    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK | O_CLOEXEC)
        .unwrap();
    assert_eq!(env.fds.get_fd_flags(rfd).unwrap(), FD_CLOEXEC);
    assert_eq!(env.fds.get_fd_flags(wfd).unwrap(), FD_CLOEXEC);
    assert_eq!(env.vfs.pipe_store().active_count(), 1);

    // Default capacity = 64 KiB.
    assert_eq!(
        env.vfs.pipe_get_size(&env.thread, &env.fds, rfd).unwrap(),
        DEFAULT_PIPE_CAPACITY
    );
    assert_eq!(
        env.vfs.pipe_get_size(&env.thread, &env.fds, wfd).unwrap(),
        DEFAULT_PIPE_CAPACITY
    );

    // Non-seekable & wrong-end read/write errors.
    assert_eq!(
        env.vfs
            .lseek(&env.thread, &env.fds, rfd, SeekFrom::Start(0)),
        Err(Errno::ESPIPE)
    );
    let mut tmp = [0u8; 8];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, wfd, &mut tmp),
        Err(Errno::EBADF)
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, rfd, b"nope"),
        Err(Errno::EBADF)
    );
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut tmp),
        Err(Errno::EAGAIN)
    );

    // fstat reports S_IFIFO.
    let st = env.vfs.fstat(&env.thread, &env.fds, rfd).unwrap();
    assert_eq!(st.mode & S_IFMT, S_IFIFO);

    // Write + FIONREAD + F_SETPIPE_SZ shrink/busy/grow.
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, wfd, b"hello pipe")
            .unwrap(),
        10
    );
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, rfd, FIONREAD, 0)
            .unwrap(),
        10
    );

    // Shrink to 4096 (PIPE_BUF) succeeds because only 10 bytes buffered.
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 4096)
            .unwrap(),
        4096
    );
    assert_eq!(
        env.vfs.pipe_get_size(&env.thread, &env.fds, rfd).unwrap(),
        4096
    );

    // Fill > 4096 after growing to 8192, then verify shrinking to 4096 fails with EBUSY.
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 8192)
            .unwrap(),
        8192
    );
    let big = vec![0x42u8; 5000];
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, &big).unwrap(),
        5000
    );
    assert_eq!(
        env.vfs.pipe_set_size(&env.thread, &env.fds, wfd, 4096),
        Err(Errno::EBUSY)
    );
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 16 * 1024 * 1024),
        Err(Errno::EINVAL)
    );

    // Drain and verify exact FIFO ordering.
    let mut out = vec![0u8; 5010];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut out).unwrap(),
        5010
    );
    assert_eq!(&out[..10], b"hello pipe");
    assert!(out[10..].iter().all(|&b| b == 0x42));

    // Close both ends -> zero leaked pipes.
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}

#[test]
fn pipe_buf_atomicity_and_concurrent_atomic_writers() {
    let env = TestEnv::new();
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 8192)
            .unwrap(),
        8192
    );

    // Fill 4097 bytes -> leaves 4095 (< PIPE_BUF) free.
    let pre = vec![0x11u8; 4097];
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, &pre).unwrap(),
        4097
    );

    // Atomic write of exactly PIPE_BUF (4096) MUST fail with EAGAIN (0 bytes written).
    let atomic_chunk = vec![0x22u8; PIPE_BUF];
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, &atomic_chunk),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, rfd, FIONREAD, 0)
            .unwrap(),
        4097
    );

    // Non-atomic write (> PIPE_BUF) may partially fill the remaining 4095 bytes.
    let non_atomic = vec![0x33u8; PIPE_BUF + 100];
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, wfd, &non_atomic)
            .unwrap(),
        4095
    );
    // Now full -> EAGAIN.
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, wfd, b"x"),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, wfd).unwrap(),
        PollEvents::EMPTY
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, rfd).unwrap(),
        PollEvents::IN | PollEvents::RDNORM
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();

    // Multi-threaded atomic PIPE_BUF writers: 4 threads x 32 writes of 4096 identical tag bytes.
    let (rfd2, wfd2) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let writers = 4usize;
    let msgs_per_writer = 32usize;
    let barrier = Arc::new(Barrier::new(writers + 1));

    let mut handles = Vec::new();
    for id in 0..writers {
        let domain = Arc::clone(&env.domain);
        let tasks = Arc::clone(&env.tasks);
        let vfs = Arc::clone(&env.vfs);
        let fds = Arc::clone(&env.fds);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut reg = domain.register();
            let sp = tasks
                .spawn_init_process(&reg, TaskHandleSet::default())
                .unwrap();
            let msg = vec![(0xA0 + id) as u8; PIPE_BUF];
            bar.wait();
            for _ in 0..msgs_per_writer {
                let n = vfs
                    .write_blocking(&fds, wfd2, &msg, &sp.owner, &mut reg)
                    .unwrap();
                assert_eq!(n, PIPE_BUF);
            }
        }));
    }

    let mut reader_reg = env.domain.register();
    let reader_sp = env
        .tasks
        .spawn_init_process(&reader_reg, TaskHandleSet::default())
        .unwrap();
    barrier.wait();

    let total_msgs = writers * msgs_per_writer;
    let mut counts = [0usize; 4];
    let mut buf = vec![0u8; PIPE_BUF];
    for _ in 0..total_msgs {
        let mut got = 0usize;
        while got < PIPE_BUF {
            let n = env
                .vfs
                .read_blocking(
                    &env.fds,
                    rfd2,
                    &mut buf[got..],
                    &reader_sp.owner,
                    &mut reader_reg,
                )
                .unwrap();
            assert!(n > 0);
            got += n;
        }
        let tag = buf[0];
        assert!(
            buf.iter().all(|&b| b == tag),
            "PIPE_BUF write was interleaved!"
        );
        counts[(tag - 0xA0) as usize] += 1;
    }

    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(counts, [msgs_per_writer; 4]);

    env.vfs.close(&env.thread, &env.fds, rfd2).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd2).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}

#[test]
fn pipe_blocking_producer_consumer_eof_epipe_dup_and_poll_masks() {
    let env = TestEnv::new();
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();

    // Initial masks: empty open pipe.
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, rfd).unwrap(),
        PollEvents::EMPTY
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, wfd).unwrap(),
        PollEvents::OUT | PollEvents::WRNORM
    );

    // Transfer 256 KiB (4x default pipe capacity) across threads.
    let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected = payload.clone();

    let domain = Arc::clone(&env.domain);
    let tasks = Arc::clone(&env.tasks);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let wfd_dup = env.vfs.dup(&env.thread, &env.fds, wfd).unwrap();

    let producer = thread::spawn(move || {
        let mut reg = domain.register();
        let sp = tasks
            .spawn_init_process(&reg, TaskHandleSet::default())
            .unwrap();
        let n = vfs
            .write_blocking(&fds, wfd, &payload, &sp.owner, &mut reg)
            .unwrap();
        assert_eq!(n, payload.len());
        // Closing original wfd while wfd_dup stays open must NOT produce EOF yet.
        vfs.close(&reg, &fds, wfd).unwrap();
        // Send one final trailer byte through the dup'd write end, then close it.
        assert_eq!(
            vfs.write_blocking(&fds, wfd_dup, b"!", &sp.owner, &mut reg)
                .unwrap(),
            1
        );
        vfs.close(&reg, &fds, wfd_dup).unwrap();
    });

    let mut reader_reg = env.domain.register();
    let reader_sp = env
        .tasks
        .spawn_init_process(&reader_reg, TaskHandleSet::default())
        .unwrap();
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = env
            .vfs
            .read_blocking(&env.fds, rfd, &mut chunk, &reader_sp.owner, &mut reader_reg)
            .unwrap();
        if n == 0 {
            break;
        }
        received.extend_from_slice(&chunk[..n]);
    }
    producer.join().unwrap();

    assert_eq!(received.len(), expected.len() + 1);
    assert_eq!(&received[..expected.len()], expected.as_slice());
    assert_eq!(*received.last().unwrap(), b'!');

    // After all writers close and buffer drained -> POLLHUP on read end.
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, rfd).unwrap(),
        PollEvents::HUP
    );
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();

    // Reader close -> POLLERR and EPIPE on write end!
    let (r2, w2) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, w2).unwrap(),
        PollEvents::ERR | PollEvents::OUT | PollEvents::WRNORM
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, w2, b"boom"),
        Err(Errno::EPIPE)
    );
    assert_eq!(
        env.vfs
            .write_blocking(&env.fds, w2, b"boom", &reader_sp.owner, &mut reader_reg),
        Err(Errno::EPIPE)
    );
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}

#[test]
fn pipe_interruptible_signal_and_stop_wakeup_zero_leaked_entries() {
    let env = TestEnv::new();
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let pipe_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), rfd)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };
    let pipe = env.vfs.pipe_store().get(pipe_id).unwrap();

    // 1. Signal interruption -> Errno::EINTR.
    let (task1, owner1) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let reader1 = thread::spawn(move || {
        let mut reg = domain.register();
        let mut buf = [0u8; 16];
        vfs.read_blocking(&fds, rfd, &mut buf, &owner1, &mut reg)
    });
    wait_until_blocked(&env.tasks, task1);
    assert_eq!(
        env.tasks.wait_table().queue_len(pipe.read_wait_queue()),
        Some(1)
    );

    env.tasks
        .queue_task_signal(task1, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(reader1.join().unwrap(), Err(Errno::EINTR));
    assert_eq!(
        env.tasks.wait_table().queue_len(pipe.read_wait_queue()),
        Some(0)
    );

    // 2. Stop-the-world / task-stop interruption -> Errno::ERESTARTNOINTR (restartable!).
    let (task2, owner2) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let reader2 = thread::spawn(move || {
        let mut reg = domain.register();
        let mut buf = [0u8; 16];
        vfs.read_blocking(&fds, rfd, &mut buf, &owner2, &mut reg)
    });
    wait_until_blocked(&env.tasks, task2);
    env.tasks.request_task_stop(task2);
    assert_eq!(reader2.join().unwrap(), Err(Errno::ERESTARTNOINTR));
    assert_eq!(
        env.tasks.wait_table().queue_len(pipe.read_wait_queue()),
        Some(0)
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
}
#[test]
fn pipe_setpipe_sz_wakes_blocked_atomic_writer_and_emfile_rollback() {
    let env = TestEnv::new();

    // 1. EMFILE rollback on create_pipe leaves zero open FDs and zero leaked pipes!
    let tiny_fds = FdTable::new(1);
    assert_eq!(
        env.vfs.create_pipe(&env.thread, &tiny_fds, 0),
        Err(Errno::EMFILE)
    );
    assert_eq!(tiny_fds.open_count(), 0);
    assert_eq!(env.vfs.pipe_store().active_count(), 0);

    // 2. Growing pipe capacity via F_SETPIPE_SZ wakes an atomic PIPE_BUF writer blocked
    // on a partially-filled 4096-byte pipe!
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, wfd, 4096)
            .unwrap(),
        4096
    );
    // Write 1000 bytes -> 3096 bytes free (< PIPE_BUF), NOT full, yet atomic 4096-byte write blocks!
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, wfd, &[0x55u8; 1000])
            .unwrap(),
        1000
    );

    let (wtask, wowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let writer = thread::spawn(move || {
        let mut reg = domain.register();
        vfs.write_blocking(&fds, wfd, &[0x66u8; PIPE_BUF], &wowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, wtask);

    // Growing capacity 4096 -> 8192 frees 4096+ bytes and wakes the blocked writer!
    assert_eq!(
        env.vfs
            .pipe_set_size(&env.thread, &env.fds, rfd, 8192)
            .unwrap(),
        8192
    );
    assert_eq!(writer.join().unwrap(), PIPE_BUF);
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, rfd, FIONREAD, 0)
            .unwrap(),
        1000 + PIPE_BUF as u64
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    assert_eq!(env.vfs.pipe_store().active_count(), 0);
}
