#![forbid(unsafe_code)]

//! Package F6 PTY and POSIX line discipline integration tests (`/dev/ptmx`, `/dev/pts/<n>`,
//! canonical/raw modes, `ISIG`/`TIOCSWINSZ`, `/dev/tty`, and audit regressions).

mod ipc_devfs_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGWINCH, SigInfo};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_fs::{
    ECHO, ECHONL, FIONREAD, ICANON, OPOST, OpenFlags, PollEvents, PtyIoctl, PtyIoctlResult,
    PtySignalEvent, PtySignalSink, S_IFCHR, S_IFMT, TIOCGPGRP, TIOCGPTN, TIOCSPGRP, TIOCSPTLCK,
    Termios, VERASE, VMIN, VTIME, Winsize, major, minor,
};
use rvisor_kernel_table::{Handle, held_lock_count};
use rvisor_kernel_task::TaskTables;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use ipc_devfs_common::{TestEnv, wait_until_blocked};

struct RecordingSignalSink {
    events: Mutex<Vec<PtySignalEvent>>,
    tasks: Arc<TaskTables>,
    target_task: Option<Handle<Task>>,
}

impl PtySignalSink for RecordingSignalSink {
    fn on_signal(&self, event: PtySignalEvent) {
        // CRITICAL: Verify zero kernel locks are held when PtySignalSink runs!
        assert_eq!(
            held_lock_count(),
            0,
            "PtySignalSink invoked while holding kernel locks!"
        );
        self.events.lock().unwrap().push(event);
        // Exercise acquiring LockLevel::ThreadGroupSignal (80) from inside the callback:
        // would panic immediately if `PipeOrSocket (120)` were still held!
        if let Some(t) = self.target_task {
            let reg = self.tasks.quiescence().register();
            let _ = self
                .tasks
                .queue_task_signal(t, event.signo, SigInfo::default(), &reg);
        }
    }
}

#[test]
fn pty_ptmx_lock_unlock_devpts_and_all_ioctls() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // Open /dev/ptmx -> allocates PTY 0, publishes /dev/pts/0, starts locked.
    let master0 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let ptn = env
        .vfs
        .ioctl(&env.thread, &env.fds, master0, TIOCGPTN, 0)
        .unwrap();
    assert_eq!(ptn, 0);
    assert_eq!(
        env.vfs
            .pty_ioctl(&env.thread, &env.fds, master0, PtyIoctl::TiocGPtn)
            .unwrap(),
        PtyIoctlResult::U32(0)
    );

    // /dev/pts/0 exists with S_IFCHR and major 136, minor 0.
    let st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/dev/pts/0")
        .unwrap();
    assert_eq!(st.mode & S_IFMT, S_IFCHR);
    assert_eq!(major(st.rdev), 136);
    assert_eq!(minor(st.rdev), 0);

    // Opening /dev/pts/0 while locked fails with EIO.
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0
        ),
        Err(Errno::EIO)
    );

    // Unlock via TIOCSPTLCK(0), then open /dev/pts/0 succeeds!
    env.vfs
        .ioctl(&env.thread, &env.fds, master0, TIOCSPTLCK, 0)
        .unwrap();
    let slave0 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Termios TCGETS / TCSETS / TCSETSW / TCSETSF + 36-byte Linux wire round-trip.
    let PtyIoctlResult::Termios(t_default) = env
        .vfs
        .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TcGets)
        .unwrap()
    else {
        panic!("expected Termios");
    };
    assert_eq!(
        Termios::from_linux_bytes(&t_default.to_linux_bytes()),
        t_default
    );
    assert_ne!(t_default.c_lflag & ICANON, 0);

    let mut t_mod = t_default;
    t_mod.c_cc[VERASE] = 0x08;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TcSetsW(t_mod))
        .unwrap();
    assert_eq!(
        env.vfs
            .pty_ioctl(&env.thread, &env.fds, master0, PtyIoctl::TcGets)
            .unwrap(),
        PtyIoctlResult::Termios(t_mod)
    );

    // TCSETSF flushes unread input.
    env.vfs
        .write(&env.thread, &env.fds, master0, b"stale\n")
        .unwrap();
    assert!(
        env.vfs
            .ioctl(&env.thread, &env.fds, slave0, FIONREAD, 0)
            .unwrap()
            > 0
    );
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TcSetsF(t_default))
        .unwrap();
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, slave0, FIONREAD, 0)
            .unwrap(),
        0
    );

    // Winsize TIOCGWINSZ / TIOCSWINSZ + 8-byte wire round-trip.
    let ws = Winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 960,
        ws_ypixel: 640,
    };
    assert_eq!(Winsize::from_linux_bytes(&ws.to_linux_bytes()), ws);
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, master0, PtyIoctl::TiocSWinsz(ws))
        .unwrap();
    assert_eq!(
        env.vfs
            .pty_ioctl(&env.thread, &env.fds, slave0, PtyIoctl::TiocGWinsz)
            .unwrap(),
        PtyIoctlResult::Winsize(ws)
    );

    // TIOCSPGRP / TIOCGPGRP via scalar ioctl.
    env.vfs
        .ioctl(&env.thread, &env.fds, slave0, TIOCSPGRP, 1234)
        .unwrap();
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, master0, TIOCGPGRP, 0)
            .unwrap(),
        1234
    );

    // Second PTY allocates index 1.
    let master1 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .ioctl(&env.thread, &env.fds, master1, TIOCGPTN, 0)
            .unwrap(),
        1
    );
    assert!(env.vfs.stat(&env.thread, env.fs_ctx, b"/dev/pts/1").is_ok());

    // Closing master0 unpublishes /dev/pts/0 immediately; closing slave0 frees index 0.
    env.vfs.close(&env.thread, &env.fds, master0).unwrap();
    assert_eq!(
        env.vfs.stat(&env.thread, env.fs_ctx, b"/dev/pts/0"),
        Err(Errno::ENOENT)
    );
    env.vfs.close(&env.thread, &env.fds, slave0).unwrap();
    env.vfs.close(&env.thread, &env.fds, master1).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}

#[test]
fn pty_canonical_raw_opost_isig_winch_hup_and_dev_tty() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // /dev/tty with no controlling TTY -> ENXIO.
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/tty",
            OpenFlags::RDWR,
            0
        ),
        Err(Errno::ENXIO)
    );

    let master = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Grab pty_id for /dev/tty ctty binding.
    let pty_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), master)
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
    env.vfs
        .set_controlling_tty(env.fs_ctx, Some(pty_id))
        .unwrap();
    let ctty_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/tty",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Canonical mode: VERASE (0x7f), ICRNL (\r -> \n), ECHO + ECHOE + OPOST|ONLCR.
    env.vfs
        .write(&env.thread, &env.fds, master, b"helx\x7flo\r")
        .unwrap();
    let mut sbuf = [0u8; 64];
    let sn = env
        .vfs
        .read(&env.thread, &env.fds, ctty_fd, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..sn], b"hello\n");

    let mut mbuf = [0u8; 64];
    let mn = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn], b"helx\x08 \x08lo\r\n");

    // VKILL (0x15 ^U) kills edit line; VEOF (0x04 ^D) flushes partial line then yields 0-byte EOF.
    env.vfs
        .write(&env.thread, &env.fds, master, b"trash\x15abc\x04\x04")
        .unwrap();
    let sn1 = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..sn1], b"abc");
    let sn2 = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(sn2, 0); // VEOF on empty line -> 0-byte EOF while PTY stays open!
    // Drain echo from master.
    let _ = env.vfs.read(&env.thread, &env.fds, master, &mut mbuf);

    // ECHONL without ECHO: echoes only \r\n on newline.
    let mut t_noecho = Termios::default();
    t_noecho.c_lflag &= !ECHO;
    t_noecho.c_lflag |= ECHONL;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(t_noecho))
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, master, b"secret\n")
        .unwrap();
    let sn3 = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..sn3], b"secret\n");
    let mn3 = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn3], b"\r\n");

    // OPOST | ONLCR on slave -> master output.
    env.vfs
        .write(&env.thread, &env.fds, slave, b"row1\nrow2\n")
        .unwrap();
    let mn4 = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn4], b"row1\r\nrow2\r\n");

    // Disable OPOST -> raw \n.
    let mut t_noopost = Termios::default();
    t_noopost.c_oflag &= !OPOST;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(t_noopost))
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, slave, b"raw\n")
        .unwrap();
    let mn5 = env
        .vfs
        .read(&env.thread, &env.fds, master, &mut mbuf)
        .unwrap();
    assert_eq!(&mbuf[..mn5], b"raw\n");

    // ISIG (Ctrl-C -> SIGINT, Ctrl-\ -> SIGQUIT, Ctrl-Z -> SIGTSTP) + TIOCSWINSZ -> SIGWINCH!
    env.vfs
        .pty_ioctl(
            &env.thread,
            &env.fds,
            slave,
            PtyIoctl::TcSets(Termios::default()),
        )
        .unwrap();
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TiocSPgrp(77))
        .unwrap();

    let sp_sig = env.spawn_task();
    let sink = Arc::new(RecordingSignalSink {
        events: Mutex::new(Vec::new()),
        tasks: Arc::clone(&env.tasks),
        target_task: Some(sp_sig.task),
    });
    env.vfs
        .pty_registry()
        .set_signal_sink(Some(Arc::clone(&sink) as Arc<dyn PtySignalSink>));

    env.vfs
        .write(&env.thread, &env.fds, master, b"partial\x03\x1c\x1a")
        .unwrap();
    env.vfs
        .pty_ioctl(
            &env.thread,
            &env.fds,
            master,
            PtyIoctl::TiocSWinsz(Winsize {
                ws_row: 50,
                ws_col: 100,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
        )
        .unwrap();

    let got_sigs: Vec<(i32, i32)> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|e| (e.pgrp, e.signo))
        .collect();
    assert_eq!(
        got_sigs,
        vec![(77, SIGINT), (77, SIGQUIT), (77, SIGTSTP), (77, SIGWINCH)]
    );
    // Input flushed on ISIG (NOFLSH unset).
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, slave, &mut sbuf),
        Err(Errno::EAGAIN)
    );

    // Raw mode (!ICANON) respecting VMIN = 3 with blocking slave reader.
    let mut t_raw = Termios::default();
    t_raw.make_raw();
    t_raw.c_cc[VMIN] = 3;
    t_raw.c_cc[VTIME] = 0;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(t_raw))
        .unwrap();

    let (raw_task, raw_owner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let raw_reader = thread::spawn(move || {
        let mut reg = domain.register();
        let mut b = [0u8; 8];
        let n = vfs
            .read_blocking(&fds, slave, &mut b, &raw_owner, &mut reg)
            .unwrap();
        b[..n].to_vec()
    });
    wait_until_blocked(&env.tasks, raw_task);
    // 2 bytes < VMIN(3): still blocked!
    env.vfs.write(&env.thread, &env.fds, master, b"ab").unwrap();
    thread::sleep(Duration::from_millis(10));
    assert!(env.tasks.waiters().is_in_interruptible_wait(raw_task));
    // 3rd byte satisfies VMIN(3): wakes immediately without newline!
    env.vfs.write(&env.thread, &env.fds, master, b"c").unwrap();
    assert_eq!(raw_reader.join().unwrap(), b"abc");

    // Master close -> emits SIGHUP, slave sees POLLHUP and EOF, slave write returns EIO!
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    assert!(
        sink.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.pgrp == 77 && e.signo == SIGHUP)
    );
    assert!(
        env.vfs
            .poll_readiness(&env.thread, &env.fds, slave)
            .unwrap()
            .contains(PollEvents::HUP)
    );
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, slave, &mut sbuf)
            .unwrap(),
        0
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, slave, b"x"),
        Err(Errno::EIO)
    );

    env.vfs.close(&env.thread, &env.fds, ctty_fd).unwrap();
    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.pty_registry().set_signal_sink(None);

    // Slave close -> master sees POLLHUP and EOF!
    let m2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .ioctl(&env.thread, &env.fds, m2, TIOCSPTLCK, 0)
        .unwrap();
    // Before any slave opens, master must NOT report POLLHUP!
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, m2)
            .unwrap()
            .contains(PollEvents::HUP)
    );
    let s2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs.write(&env.thread, &env.fds, s2, b"bye").unwrap();
    env.vfs.close(&env.thread, &env.fds, s2).unwrap();
    let pm = env.vfs.poll_readiness(&env.thread, &env.fds, m2).unwrap();
    assert!(pm.contains(PollEvents::IN) && pm.contains(PollEvents::HUP));
    let mn_bye = env.vfs.read(&env.thread, &env.fds, m2, &mut mbuf).unwrap();
    assert_eq!(&mbuf[..mn_bye], b"bye");
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, m2, &mut mbuf),
        Err(Errno::EIO)
    );
    env.vfs.close(&env.thread, &env.fds, m2).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}
#[test]
fn audit_2_pty_devpts_index_recycling_no_aba_unlink_stress() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // 4 worker threads x 50 iterations each racing open_ptmx, open(/dev/pts/<n>), and
    // simultaneous master+slave close across a barrier to expose any ABA unlink window.
    let workers = 4usize;
    let iters = 50usize;
    let mut handles = Vec::new();
    for _ in 0..workers {
        let domain = Arc::clone(&env.domain);
        let vfs = Arc::clone(&env.vfs);
        let fds = Arc::clone(&env.fds);
        let fs_ctx = env.fs_ctx;
        handles.push(thread::spawn(move || {
            let reg = domain.register();
            for _ in 0..iters {
                let master = vfs
                    .open(&reg, fs_ctx, &fds, b"/dev/ptmx", OpenFlags::RDWR, 0)
                    .unwrap();
                let idx = vfs.ioctl(&reg, &fds, master, TIOCGPTN, 0).unwrap();
                vfs.ioctl(&reg, &fds, master, TIOCSPTLCK, 0).unwrap();

                let path = format!("/dev/pts/{idx}");
                // MUST NEVER fail with ENOENT due to stale unpublish_pts_node from a previous PTY!
                let slave = vfs
                    .open(&reg, fs_ctx, &fds, path.as_bytes(), OpenFlags::RDWR, 0)
                    .unwrap_or_else(|e| {
                        panic!("recycled /dev/pts/{idx} vanished under concurrent close: {e:?}")
                    });

                // Race master close and slave close concurrently on two threads!
                let bar = Arc::new(Barrier::new(2));
                let bar_s = Arc::clone(&bar);
                let dom_s = Arc::clone(&domain);
                let vfs_s = Arc::clone(&vfs);
                let fds_s = Arc::clone(&fds);
                let slave_closer = thread::spawn(move || {
                    let sreg = dom_s.register();
                    bar_s.wait();
                    vfs_s.close(&sreg, &fds_s, slave).unwrap();
                });

                bar.wait();
                vfs.close(&reg, &fds, master).unwrap();
                slave_closer.join().unwrap();
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}

#[test]
fn audit_3_pty_raw_vmin_gt_dst_len_wakes_reader() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let master = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Raw mode with VMIN = 10, blocking reader with dst.len() = 4 (< VMIN!).
    let mut raw = Termios::default();
    raw.make_raw();
    raw.c_cc[VMIN] = 10;
    raw.c_cc[VTIME] = 0;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave, PtyIoctl::TcSets(raw))
        .unwrap();

    let (rtask, rowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let reader = thread::spawn(move || {
        let mut reg = domain.register();
        let mut dst = [0u8; 4];
        let n = vfs
            .read_blocking(&fds, slave, &mut dst, &rowner, &mut reg)
            .unwrap();
        dst[..n].to_vec()
    });
    wait_until_blocked(&env.tasks, rtask);

    // Master writes 3 bytes -> still < dst.len() (4), reader remains blocked and poll_readiness
    // does NOT falsely report POLLIN (3 < VMIN=10).
    env.vfs
        .write(&env.thread, &env.fds, master, b"123")
        .unwrap();
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, slave)
            .unwrap()
            .contains(PollEvents::IN)
    );
    thread::sleep(Duration::from_millis(10));
    assert!(env.tasks.waiters().is_in_interruptible_wait(rtask));

    // Master writes 4th byte -> satisfies vmin.min(dst.len()) = 4 -> reader MUST wake and return Ok(4)!
    env.vfs.write(&env.thread, &env.fds, master, b"4").unwrap();
    assert_eq!(reader.join().unwrap(), b"1234");

    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
}
#[test]
fn audit_5_pty_raw_nonblock_vmin_zero_returns_eagain() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let master = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave_nb = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let slave_blk = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let mut raw = Termios::default();
    raw.make_raw();
    raw.c_cc[VMIN] = 0;
    raw.c_cc[VTIME] = 0;
    env.vfs
        .pty_ioctl(&env.thread, &env.fds, slave_nb, PtyIoctl::TcSets(raw))
        .unwrap();

    let mut buf = [0u8; 8];
    // Linux `n_tty_read`: O_NONBLOCK with empty buffer + master open returns EAGAIN even when VMIN == 0!
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, slave_nb, &mut buf),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        env.vfs
            .read_blocking(&env.fds, slave_nb, &mut buf, &sp.owner, &mut env.thread),
        Err(Errno::EAGAIN)
    );

    // Blocking FD with VMIN == 0, VTIME == 0 returns Ok(0) immediately!
    assert_eq!(
        env.vfs
            .read_blocking(&env.fds, slave_blk, &mut buf, &sp.owner, &mut env.thread)
            .unwrap(),
        0
    );

    // Once master closes, O_NONBLOCK slave read returns Ok(0) (EOF).
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, slave_nb, &mut buf)
            .unwrap(),
        0
    );

    env.vfs.close(&env.thread, &env.fds, slave_nb).unwrap();
    env.vfs.close(&env.thread, &env.fds, slave_blk).unwrap();
}
