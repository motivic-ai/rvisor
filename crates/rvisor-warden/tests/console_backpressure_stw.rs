#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Console output pump tests (issues #1669, #1794): backpressure under an unread
//! warden stdout pipe (`Terminate`, `Fork`/`Stop` snapshots, concurrent writers
//! and signal-killed blocked writer), ordering/completeness across the 64 KiB
//! buffer boundary, drain-before-exit, `O_NONBLOCK` (`EAGAIN`), and `poll(POLLOUT)`.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, JobId, PlacementEpoch, SnapshotMode, SnapshotParts,
    WardenControlMessage, WardenSnapshot, WardenStartColdBoot, WardenTerminate,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).expect("create tempdir");
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn target_triple() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-musl"
    } else {
        "x86_64-unknown-linux-musl"
    }
}

const GUEST_SRC: &str = r#"
use std::ffi::{c_int, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;
const EINTR: i32 = 4;
const EAGAIN: i32 = 11;
const POLLOUT: i16 = 0x0004;
const EPOLL_CTL_ADD: c_int = 1;
const EPOLLOUT: u32 = 0x0004;
const EPOLLET: u32 = 1 << 31;
const SIGKILL: c_int = 9;
const WNOHANG: c_int = 1;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
struct EpollEvent {
    events: u32,
    data: u64,
}

unsafe extern "C" {
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
    fn epoll_create1(flags: c_int) -> c_int;
    fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, event: *mut EpollEvent) -> c_int;
    fn epoll_wait(epfd: c_int, events: *mut EpollEvent, maxevents: c_int, timeout: c_int) -> c_int;
    fn fork() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn _exit(status: c_int) -> !;
}

fn with_parked_signal<T>(f: impl FnOnce() -> T) -> T {
    let waiter_ready = Arc::new(AtomicBool::new(false));
    let parking = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let wr = Arc::clone(&waiter_ready);
    let pk = Arc::clone(&parking);
    let dn = Arc::clone(&done);
    let waiter = thread::spawn(move || {
        wr.store(true, Ordering::Release);
        while !pk.load(Ordering::Acquire) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(50));
        let dn2 = Arc::clone(&dn);
        let marker = thread::spawn(move || {
            while !dn2.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
        });
        let _ = marker.join();
    });
    while !waiter_ready.load(Ordering::Acquire) {
        thread::yield_now();
    }
    parking.store(true, Ordering::Release);
    let out = f();
    done.store(true, Ordering::Release);
    let _ = waiter.join();
    out
}

fn write_once_blocking(fd: c_int, buf: &[u8]) -> isize {
    loop {
        let n = unsafe { write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e == EINTR {
                continue;
            }
        }
        return n;
    }
}

fn write_all_fd(fd: c_int, mut buf: &[u8]) {
    while !buf.is_empty() {
        let n = unsafe { write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e == 4 || e == EAGAIN {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        buf = &buf[n as usize..];
    }
}

fn write_all_fd1(buf: &[u8]) {
    write_all_fd(1, buf);
}

fn set_nonblock(fd: c_int, enable: bool) {
    let flags = unsafe { fcntl(fd, F_GETFL, 0) };
    assert!(flags >= 0, "fcntl F_GETFL failed");
    let next = if enable {
        flags | O_NONBLOCK
    } else {
        flags & !O_NONBLOCK
    };
    let rc = unsafe { fcntl(fd, F_SETFL, next) };
    assert!(rc >= 0, "fcntl F_SETFL failed");
}

fn fill_nonblock_fd1() -> (usize, i32) {
    set_nonblock(1, true);
    let chunk = [b'N'; 4096];
    let mut total = 0usize;
    for _ in 0..1024 {
        let n = unsafe { write(1, chunk.as_ptr().cast(), chunk.len()) };
        if n > 0 {
            total += n as usize;
        } else {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return (total, err);
        }
    }
    (total, 0)
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "flood".into());
    match mode.as_str() {
        "flood" => {
            let chunk = [b'X'; 4096];
            for _ in 0..128 {
                write_all_fd1(&chunk);
            }
        }
        "threads" => {
            let writer2_started = Arc::new(AtomicBool::new(false));
            let writer2_done = Arc::new(AtomicBool::new(false));

            let w1 = thread::spawn(|| {
                let chunk = [b'A'; 4096];
                for _ in 0..128 {
                    write_all_fd1(&chunk);
                }
            });

            let w2_started_c = Arc::clone(&writer2_started);
            let w2_done_c = Arc::clone(&writer2_done);
            let ticks_during_block = Arc::new(AtomicU64::new(0));
            let ticks_c = Arc::clone(&ticks_during_block);
            let w2_done_at_end = Arc::new(AtomicBool::new(false));
            let w2_done_end_c = Arc::clone(&w2_done_at_end);
            let victim_blocked = Arc::new(AtomicBool::new(false));
            let victim_blocked_c = Arc::clone(&victim_blocked);
            let victim_killed_sig = Arc::new(AtomicU64::new(0));
            let victim_sig_c = Arc::clone(&victim_killed_sig);

            let nonwriter = thread::spawn(move || {
                thread::sleep(Duration::from_millis(80));
                let w2 = thread::spawn(move || {
                    w2_started_c.store(true, Ordering::Release);
                    write_all_fd1(b"SECOND_WRITER\n");
                    w2_done_c.store(true, Ordering::Release);
                });

                let pid = unsafe { fork() };
                if pid == 0 {
                    let msg = b"VICTIM_WRITER\n";
                    unsafe {
                        write(1, msg.as_ptr().cast(), msg.len());
                        _exit(0);
                    }
                }
                assert!(pid > 0, "fork victim writer failed");
                thread::sleep(Duration::from_millis(80));
                let mut status: c_int = 0;
                let pre = unsafe { waitpid(pid, &mut status, WNOHANG) };
                victim_blocked_c.store(pre == 0, Ordering::Release);
                let rc = unsafe { kill(pid, SIGKILL) };
                assert_eq!(rc, 0, "kill victim failed");
                let reaped = unsafe { waitpid(pid, &mut status, 0) };
                assert_eq!(reaped, pid, "waitpid victim failed");
                let sig = if (status & 0x7f) != 0 && (status & 0x7f) != 0x7f {
                    (status & 0x7f) as u64
                } else {
                    0
                };
                victim_sig_c.store(sig, Ordering::Release);

                let end = Instant::now() + Duration::from_millis(250);
                while Instant::now() < end {
                    ticks_c.fetch_add(1, Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(5));
                }
                w2_done_end_c.store(writer2_done.load(Ordering::Acquire), Ordering::Release);
                w2
            });

            let w2 = nonwriter.join().expect("nonwriter join");
            w1.join().expect("w1 join");
            w2.join().expect("w2 join");

            let summary = format!(
                "\nQ3 ticks={} w2_started={} w2_done_during_block={} victim_blocked={} victim_killed_sig={}\n",
                ticks_during_block.load(Ordering::Acquire),
                writer2_started.load(Ordering::Acquire),
                w2_done_at_end.load(Ordering::Acquire),
                victim_blocked.load(Ordering::Acquire),
                victim_killed_sig.load(Ordering::Acquire),
            );
            write_all_fd1(summary.as_bytes());
        }
        "interleave" => {
            const LINES_PER_WRITER: usize = 25_000;
            let t1 = thread::spawn(|| {
                for i in 0..LINES_PER_WRITER {
                    let line = format!("W1 {i:06} {:048}\n", i);
                    write_all_fd(1, line.as_bytes());
                }
            });
            let t2 = thread::spawn(|| {
                for i in 0..LINES_PER_WRITER {
                    let line = format!("W2 {i:06} {:048}\n", i);
                    write_all_fd(2, line.as_bytes());
                }
            });
            t1.join().expect("t1 join");
            t2.join().expect("t2 join");
        }
        "large_exit" => {
            let mut payload = Vec::with_capacity(256 * 1024 + 64);
            for i in 0..4096usize {
                let line = format!("BLK {i:04} {:054}\n", i);
                payload.extend_from_slice(line.as_bytes());
            }
            payload.extend_from_slice(b"END_OF_LARGE_WRITE_MARKER\n");
            write_all_fd1(&payload);
            unsafe { _exit(0) };
        }
        "nonblock" => {
            let (written, err) = fill_nonblock_fd1();
            set_nonblock(1, false);
            let msg = format!("\nNONBLOCK written={written} errno={err}\n");
            write_all_fd1(msg.as_bytes());
            if err != EAGAIN {
                unsafe { _exit(2) };
            }
        }
        "pollout" => {
            set_nonblock(1, true);
            let chunk = [b'N'; 4096];
            let mut written = 0usize;
            let mut err = 0i32;
            let mut pfd = PollFd {
                fd: 1,
                events: POLLOUT,
                revents: 0,
            };
            let mut first_ret = -1;
            let mut first_ms = 0u128;
            let mut first_revents = 0i16;
            for _ in 0..64 {
                for _ in 0..1024 {
                    let n = unsafe { write(1, chunk.as_ptr().cast(), chunk.len()) };
                    if n > 0 {
                        written += n as usize;
                    } else {
                        err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        break;
                    }
                }
                pfd.revents = 0;
                let t0 = Instant::now();
                first_ret = unsafe { poll(&mut pfd, 1, 150) };
                first_ms = t0.elapsed().as_millis();
                first_revents = pfd.revents;
                if first_ret == 0 {
                    break;
                }
            }

            let (second_ret, second_revents, second_ms) = with_parked_signal(|| {
                pfd.revents = 0;
                let t1 = Instant::now();
                let r = unsafe { poll(&mut pfd, 1, 5000) };
                (r, pfd.revents, t1.elapsed().as_millis())
            });

            let probe = b"\nPOLLOUT_OK\n";
            let write_after = unsafe { write(1, probe.as_ptr().cast(), probe.len()) };

            set_nonblock(1, false);
            let summary = format!(
                "POLLOUT written={written} err={err} first_ret={first_ret} first_ms={first_ms} first_revents={first_revents} second_ret={second_ret} second_ms={second_ms} second_revents={second_revents} write_after={write_after}\n"
            );
            write_all_fd1(summary.as_bytes());
        }
        "epollet" => {
            set_nonblock(1, true);
            let epfd = unsafe { epoll_create1(0) };
            assert!(epfd >= 0, "epoll_create1 failed");
            let mut reg = EpollEvent {
                events: EPOLLOUT | EPOLLET,
                data: 1,
            };
            let rc = unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, 1, &mut reg) };
            assert_eq!(rc, 0, "epoll_ctl ADD failed");

            let mut ev = EpollEvent { events: 0, data: 0 };
            let init_ret = unsafe { epoll_wait(epfd, &mut ev, 1, 1000) };

            let big = vec![b'E'; 131_072];
            let mut written = 0usize;
            let mut short_writes = 0usize;
            let mut saw_eagain = false;
            let mut first_ret = -1;
            let mut first_ms = 0u128;
            for _ in 0..64 {
                let n = unsafe { write(1, big.as_ptr().cast(), big.len()) };
                if n > 0 {
                    written += n as usize;
                    if (n as usize) < big.len() {
                        short_writes += 1;
                    }
                } else {
                    let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if e == EAGAIN {
                        saw_eagain = true;
                    }
                }
                ev = EpollEvent { events: 0, data: 0 };
                let t0 = Instant::now();
                first_ret = unsafe { epoll_wait(epfd, &mut ev, 1, 150) };
                first_ms = t0.elapsed().as_millis();
                if first_ret == 0 {
                    break;
                }
            }

            let (second_ret, second_events, second_ms) = with_parked_signal(|| {
                let mut ev2 = EpollEvent { events: 0, data: 0 };
                let t1 = Instant::now();
                let r = unsafe { epoll_wait(epfd, &mut ev2, 1, 5000) };
                let events = ev2.events;
                (r, events, t1.elapsed().as_millis())
            });

            let probe = b"\nEPOLLET_OK\n";
            let write_after = unsafe { write(1, probe.as_ptr().cast(), probe.len()) };

            set_nonblock(1, false);
            let summary = format!(
                "EPOLLET init_ret={init_ret} written={written} short_writes={short_writes} saw_eagain={saw_eagain} first_ret={first_ret} first_ms={first_ms} second_ret={second_ret} second_ms={second_ms} second_events={second_events} write_after={write_after}\n"
            );
            write_all_fd1(summary.as_bytes());
        }
        "stop_flush" => {
            let mut payload = Vec::with_capacity(224 * 1024 + 64);
            for i in 0..3584usize {
                let line = format!("STP {i:04} {:054}\n", i);
                payload.extend_from_slice(line.as_bytes());
            }
            let total = payload.len() + "STOP_FLUSH_DONE total=00000000\n".len();
            let footer = format!("STOP_FLUSH_DONE total={total:08}\n");
            payload.extend_from_slice(footer.as_bytes());
            assert_eq!(payload.len(), total);
            write_all_fd1(&payload);

            let _marker = thread::spawn(|| loop {
                thread::sleep(Duration::from_secs(60));
            });
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        "stop_tail" => {
            let filler = [b'T'; 4096];
            for _ in 0..20 {
                write_all_fd1(&filler);
            }
            thread::sleep(Duration::from_millis(500));
            let total = 20 * 4096 + "STOP_FLUSH_DONE total=00000000\n".len();
            write_all_fd1(format!("STOP_FLUSH_DONE total={total:08}\n").as_bytes());

            let _marker = thread::spawn(|| loop {
                thread::sleep(Duration::from_secs(60));
            });
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        "blocking_large" => {
            let prime = [b'P'; 4096];
            for _ in 0..48 {
                write_all_fd1(&prime);
            }
            let pad16k = [b'p'; 16_384];
            let buf60k = vec![b'B'; 60_000];
            let buf200k = vec![b'L'; 200_000];
            let mut r60 = [0isize; 3];
            for slot in &mut r60 {
                write_all_fd1(&pad16k);
                *slot = write_once_blocking(1, &buf60k);
            }
            write_all_fd1(&pad16k);
            let r200 = write_once_blocking(1, &buf200k);
            let summary = format!(
                "\nBLOCKING_LARGE r0={} r1={} r2={} r200={}\n",
                r60[0], r60[1], r60[2], r200
            );
            write_all_fd1(summary.as_bytes());
        }
        other => panic!("unknown mode: {other}"),
    }
}
"#;

fn guest_elf() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let tmp = TempDir::new("rvisor-build-console-bp-guest");
        let src = tmp.0.join("guest.rs");
        let out = tmp.0.join("guest");
        fs::write(&src, GUEST_SRC).expect("write guest.rs");
        let status = Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                target_triple(),
                "-C",
                "target-feature=+crt-static",
                "-C",
                "panic=abort",
                "-O",
                "-o",
            ])
            .arg(&out)
            .arg(&src)
            .stdin(Stdio::null())
            .status()
            .expect("invoke rustc for console backpressure guest");
        assert!(status.success(), "compiling guest failed: {status}");
        fs::read(&out).expect("read compiled guest")
    })
}

fn dump_warden_threads(pid: u32) -> String {
    let mut lines = Vec::new();
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = fs::read_dir(&task_dir) else {
        return format!("(cannot read {task_dir})");
    };
    let mut tids: Vec<u32> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .collect();
    tids.sort_unstable();
    for tid in tids {
        let base = format!("{task_dir}/{tid}");
        let comm = fs::read_to_string(format!("{base}/comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let wchan = fs::read_to_string(format!("{base}/wchan"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let syscall = fs::read_to_string(format!("{base}/syscall"))
            .unwrap_or_default()
            .trim()
            .to_string();
        lines.push(format!(
            "tid={tid} comm={comm} wchan={wchan} syscall={syscall}"
        ));
    }
    lines.join("\n")
}

fn wait_for_pipe_write(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if dump_warden_threads(pid).contains("pipe_write") {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    dump_warden_threads(pid).contains("pipe_write")
}

fn count_warden_tasks(pid: u32) -> usize {
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = fs::read_dir(&task_dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            fs::read_to_string(e.path().join("comm"))
                .map(|s| s.trim() == "warden-task")
                .unwrap_or(false)
        })
        .count()
}

fn wait_for_warden_tasks(pid: u32, min_count: usize, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if count_warden_tasks(pid) >= min_count {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    count_warden_tasks(pid) >= min_count
}

struct PipedWarden {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    conn: UnixStream,
    _tmp: TempDir,
}

impl PipedWarden {
    fn spawn_and_start(mode: &str, job_seq: u64) -> Self {
        let tmp = TempDir::new(&format!("rvisor-console-bp-{mode}"));
        let blob_dir = tmp.0.join("blobs");
        fs::create_dir_all(&blob_dir).unwrap();
        let store = LocalDirStore::open(&blob_dir).expect("open LocalDirStore");
        let (image, _) = store.put_data(guest_elf()).expect("put elf");
        let (spec_blob, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["/bin/bp".into(), mode.into()],
                env: Vec::new(),
                tty: false,
                options: Default::default(),
            })
            .expect("put spec");

        let sock = tmp.0.join("warden.sock");
        let journal = tmp.0.join("exit.journal");
        let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&sock)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--exit-journal")
            .arg(&journal)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        let stdout = child.stdout.take();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut conn = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("warden never bound control socket: {e}");
                }
            }
        };
        conn.set_read_timeout(Some(Duration::from_secs(12)))
            .unwrap();

        let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id: JobId::new(1, job_seq),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        });
        conn.write_all(&start.encode_frame(1).unwrap())
            .expect("send StartColdBoot");

        let mut this = Self {
            child: Some(child),
            stdout,
            conn,
            _tmp: tmp,
        };
        assert_eq!(
            this.recv_timeout(Duration::from_secs(10)),
            Some((1, WardenControlMessage::Ready))
        );
        this
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child alive").id()
    }

    fn send(&mut self, msg: &WardenControlMessage, corr: u64) {
        self.conn
            .write_all(&msg.encode_frame(corr).unwrap())
            .expect("send frame");
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Option<(u64, WardenControlMessage)> {
        self.conn.set_read_timeout(Some(timeout)).unwrap();
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        match self.conn.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::UnexpectedEof
                ) =>
            {
                return None;
            }
            Err(e) => panic!("read header: {e}"),
        }
        let h = FrameHeader::decode(&hdr).expect("decode header");
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        self.conn
            .read_exact(&mut frame[FrameHeader::WIRE_LEN..])
            .expect("read payload");
        let (h, msg) = WardenControlMessage::decode_frame(&frame).expect("decode frame");
        Some((h.correlation_id, msg))
    }

    fn wait_child_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        let child = self.child.as_mut()?;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.child = None;
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for PipedWarden {
    fn drop(&mut self) {
        drop(self.stdout.take());
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[test]
fn console_backpressure_terminate_with_grace_ends_sandbox() {
    let mut w = PipedWarden::spawn_and_start("flood", 16691);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    let t0 = Instant::now();
    w.send(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 200 }),
        2,
    );
    let msg = w.recv_timeout(Duration::from_secs(2));
    let elapsed = t0.elapsed();
    let threads = dump_warden_threads(pid);
    assert!(
        matches!(msg, Some((_, WardenControlMessage::Exited(_)))),
        "Terminate(grace_ms=200) did not end sandbox within 2s (got {msg:?}); threads:\n{threads}"
    );
    assert!(
        elapsed < Duration::from_millis(1200),
        "Terminate(grace_ms=200) took too long: {elapsed:?}"
    );
    assert!(
        w.wait_child_exit(Duration::from_secs(2)).is_some(),
        "warden process did not exit after Exited"
    );
}

#[test]
fn console_backpressure_fork_snapshot_does_not_stall() {
    let mut w = PipedWarden::spawn_and_start("flood", 16692);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    let t0 = Instant::now();
    w.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        10,
    );
    let msg = w.recv_timeout(Duration::from_secs(3));
    let elapsed = t0.elapsed();
    assert!(
        matches!(msg, Some((10, WardenControlMessage::SnapshotCommitted(_)))),
        "Fork snapshot failed/stalled under console backpressure after {elapsed:?}: {msg:?}\nthreads:\n{}",
        dump_warden_threads(pid)
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "Fork snapshot should finish well under STW timeout (5s), took {elapsed:?}"
    );
}

#[test]
fn console_backpressure_stop_snapshot_does_not_stall() {
    let mut w = PipedWarden::spawn_and_start("flood", 16693);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    let t0 = Instant::now();
    w.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        11,
    );
    let msg = w.recv_timeout(Duration::from_secs(3));
    let elapsed = t0.elapsed();
    assert!(
        matches!(msg, Some((11, WardenControlMessage::SnapshotCommitted(_)))),
        "Stop snapshot failed/stalled under console backpressure after {elapsed:?}: {msg:?}\nthreads:\n{}",
        dump_warden_threads(pid)
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "Stop snapshot should finish well under STW timeout (5s), took {elapsed:?}"
    );

    w.send(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        12,
    );
    let exit_msg = w.recv_timeout(Duration::from_secs(5));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec))) if rec.reason == ExitReason::Moved
        ),
        "Stop snapshot did not exit as Moved on Terminate(0): {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(2)).is_some());
}

#[test]
fn console_backpressure_stop_snapshot_with_long_grace_terminate_ends_as_moved() {
    let mut w = PipedWarden::spawn_and_start("flood", 16699);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    w.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        13,
    );
    let msg = w.recv_timeout(Duration::from_secs(3));
    assert!(
        matches!(msg, Some((13, WardenControlMessage::SnapshotCommitted(_)))),
        "Stop snapshot failed/stalled under console backpressure: {msg:?}\nthreads:\n{}",
        dump_warden_threads(pid)
    );

    let t0 = Instant::now();
    w.send(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 10_000 }),
        14,
    );
    let exit_msg = w.recv_timeout(Duration::from_secs(5));
    let elapsed = t0.elapsed();
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec))) if rec.reason == ExitReason::Moved
        ),
        "Stop snapshot with Terminate(10_000) did not exit as Moved within 5s (elapsed={elapsed:?}): {exit_msg:?}\nthreads:\n{}",
        dump_warden_threads(pid)
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "Stop snapshot with Terminate(10_000) took too long: {elapsed:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(2)).is_some());
}

#[test]
fn console_backpressure_stop_snapshot_slow_reader_loses_no_bytes() {
    let mut w = PipedWarden::spawn_and_start("stop_flush", 16700);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut all = Vec::with_capacity(256 * 1024);
        let mut chunk = [0u8; 4096];
        loop {
            match out.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    all.extend_from_slice(&chunk[..n]);
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("read stdout: {e}"),
            }
        }
        all
    });

    assert!(
        wait_for_warden_tasks(pid, 1, Duration::from_secs(5)),
        "stop_flush guest never completed its last write; threads:\n{}",
        dump_warden_threads(pid)
    );

    w.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        15,
    );
    let msg = w.recv_timeout(Duration::from_secs(5));
    assert!(
        matches!(msg, Some((15, WardenControlMessage::SnapshotCommitted(_)))),
        "Stop snapshot failed: {msg:?}"
    );

    w.send(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        16,
    );
    let exit_msg = w.recv_timeout(Duration::from_secs(5));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec))) if rec.reason == ExitReason::Moved
        ),
        "Stop snapshot did not exit as Moved: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(2)).is_some());

    let raw = reader.join().expect("reader join");
    let text = std::str::from_utf8(&raw).expect("valid utf8");
    let footer = text
        .lines()
        .find(|l| l.starts_with("STOP_FLUSH_DONE "))
        .unwrap_or_else(|| {
            panic!(
                "missing STOP_FLUSH_DONE footer (got {} bytes); tail={:?}",
                raw.len(),
                &text[text.len().saturating_sub(200)..]
            )
        });
    let expected_total: usize = footer
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("total="))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        raw.len(),
        expected_total,
        "Stop snapshot with slow reader lost buffered bytes"
    );
}

/// Nothing reads the pipe until the warden has acted on `Terminate { grace_ms: 0 }`, and
/// the guest wrote its last line after the drain thread had blocked, so that line is
/// still in the warden's buffer when the terminate is applied.
#[test]
fn console_backpressure_stop_snapshot_terminate_zero_delivers_buffered_tail() {
    let mut w = PipedWarden::spawn_and_start("stop_tail", 16704);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );
    assert!(
        wait_for_warden_tasks(pid, 1, Duration::from_secs(5)),
        "stop_tail guest never completed its last write; threads:\n{}",
        dump_warden_threads(pid)
    );

    w.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        19,
    );
    let msg = w.recv_timeout(Duration::from_secs(5));
    assert!(
        matches!(msg, Some((19, WardenControlMessage::SnapshotCommitted(_)))),
        "Stop snapshot failed: {msg:?}"
    );
    w.send(
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        20,
    );
    // Commands are handled in order: the refusal of this request for a stale epoch
    // arrives after the warden has acted on the terminate.
    w.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(2),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        21,
    );
    let refused = w.recv_timeout(Duration::from_secs(2));
    assert!(
        matches!(refused, Some((21, WardenControlMessage::Error { .. }))),
        "expected the stale-epoch snapshot to be refused after Terminate(0): {refused:?}"
    );

    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut all = Vec::new();
        out.read_to_end(&mut all).expect("read stdout");
        all
    });
    let exit_msg = w.recv_timeout(Duration::from_secs(5));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec))) if rec.reason == ExitReason::Moved
        ),
        "Stop snapshot did not exit as Moved: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(2)).is_some());

    let raw = reader.join().expect("reader join");
    let footer = format!("STOP_FLUSH_DONE total={:08}\n", raw.len());
    assert!(
        raw.ends_with(footer.as_bytes()),
        "Terminate(0) after a committed Stop lost buffered output: got {} bytes, tail={:?}",
        raw.len(),
        String::from_utf8_lossy(&raw[raw.len().saturating_sub(64)..])
    );
}

#[test]
fn console_backpressure_stop_snapshot_without_terminate_ends_as_moved() {
    let mut w = PipedWarden::spawn_and_start("flood", 16701);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    w.send(
        &WardenControlMessage::Snapshot(WardenSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Move,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        17,
    );
    let msg = w.recv_timeout(Duration::from_secs(3));
    assert!(
        matches!(msg, Some((17, WardenControlMessage::SnapshotCommitted(_)))),
        "Move snapshot failed/stalled under console backpressure: {msg:?}"
    );

    let hold_start = Instant::now();
    let exit_msg = w.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec))) if rec.reason == ExitReason::Moved
        ),
        "Move snapshot without Terminate did not exit as Moved after hold + drain limit: {exit_msg:?}\nthreads:\n{}",
        dump_warden_threads(pid)
    );
    assert!(w.wait_child_exit(Duration::from_secs(2)).is_some());
    assert!(
        hold_start.elapsed() < Duration::from_secs(10),
        "no-Terminate stop took longer than hold + drain limit allow: {:?}",
        hold_start.elapsed()
    );
}

#[test]
fn console_backpressure_second_thread_and_second_writer() {
    let mut w = PipedWarden::spawn_and_start("threads", 16694);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    // Keep stdout unread past the guest's 80ms + 80ms + 250ms observation window
    // so w2 stays blocked and the forked victim writer is killed while unread.
    thread::sleep(Duration::from_millis(600));

    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });

    let exit_msg = w.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(exit_msg, Some((_, WardenControlMessage::Exited(_)))),
        "guest did not exit after draining stdout: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(5)).is_some());

    let raw = reader.join().expect("drain stdout");
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.contains("SECOND_WRITER\n"),
        "missing SECOND_WRITER output after drain"
    );
    let summary = text
        .lines()
        .find(|l| l.starts_with("Q3 "))
        .unwrap_or_else(|| {
            panic!(
                "missing Q3 summary line; tail={:?}",
                &text[text.len().saturating_sub(200)..]
            )
        });

    let ticks: u64 = summary
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("ticks="))
        .unwrap()
        .parse()
        .unwrap();
    let victim_killed_sig: u64 = summary
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("victim_killed_sig="))
        .unwrap()
        .parse()
        .unwrap();

    assert!(
        ticks >= 10,
        "non-writing thread stalled while writer1 blocked: {summary}"
    );
    assert!(
        summary.contains("w2_started=true"),
        "second writer never started: {summary}"
    );
    assert!(
        summary.contains("w2_done_during_block=false"),
        "expected second writer to block behind full buffer while stdout is unread: {summary}"
    );
    assert!(
        summary.contains("victim_blocked=true"),
        "expected forked second writer to block on full buffer before signal: {summary}"
    );
    assert_eq!(
        victim_killed_sig, 9,
        "expected blocked second writer to be interruptibly killed by SIGKILL: {summary}"
    );
}

#[test]
fn console_output_order_and_completeness_across_buffer_boundary() {
    let mut w = PipedWarden::spawn_and_start("interleave", 16695);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );
    // Let the guest writers finish filling the pump buffer and park before draining.
    thread::sleep(Duration::from_millis(50));
    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut all = Vec::with_capacity(3 * 1024 * 1024);
        let mut chunk = [0u8; 4096];
        let mut since_pause = 0usize;
        loop {
            match out.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    all.extend_from_slice(&chunk[..n]);
                    since_pause += n;
                    if since_pause >= 64 * 1024 {
                        since_pause = 0;
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("read stdout: {e}"),
            }
        }
        all
    });

    let exit_msg = w.recv_timeout(Duration::from_secs(20));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec)))
                if rec.reason == ExitReason::Exited && rec.exit_code == 0
        ),
        "interleave guest did not exit cleanly: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(5)).is_some());

    let raw = reader.join().expect("reader join");
    const LINES_PER_WRITER: usize = 25_000;
    const LINE_LEN: usize = 59;
    assert_eq!(
        raw.len(),
        LINES_PER_WRITER * 2 * LINE_LEN,
        "unexpected byte count from interleaved fd 1 / fd 2 writers"
    );

    let text = std::str::from_utf8(&raw).expect("valid utf8 output");
    let mut next_w1 = 0usize;
    let mut next_w2 = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let mut parts = line.split(' ');
        let tag = parts
            .next()
            .unwrap_or_else(|| panic!("bad line {idx}: {line:?}"));
        let seq: usize = parts
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("bad seq on line {idx}: {line:?}"));
        let pad = parts
            .next()
            .unwrap_or_else(|| panic!("bad pad on line {idx}: {line:?}"));
        assert!(
            parts.next().is_none(),
            "extra tokens on line {idx}: {line:?}"
        );
        assert_eq!(
            pad,
            format!("{seq:048}"),
            "corrupted payload on line {idx}: {line:?}"
        );
        match tag {
            "W1" => {
                assert_eq!(seq, next_w1, "out-of-order W1 at line {idx}");
                next_w1 += 1;
            }
            "W2" => {
                assert_eq!(seq, next_w2, "out-of-order W2 at line {idx}");
                next_w2 += 1;
            }
            other => panic!("unexpected tag {other:?} at line {idx}: {line:?}"),
        }
    }
    assert_eq!(next_w1, LINES_PER_WRITER);
    assert_eq!(next_w2, LINES_PER_WRITER);
}

#[test]
fn console_exit_right_after_large_write_loses_nothing() {
    let mut w = PipedWarden::spawn_and_start("large_exit", 16696);
    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        // Delay briefly so the guest finishes writing and calls `_exit(0)` while
        // the final buffered bytes are still queued in the pump.
        thread::sleep(Duration::from_millis(40));
        let mut all = Vec::with_capacity(256 * 1024 + 64);
        let mut chunk = [0u8; 4096];
        loop {
            match out.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    all.extend_from_slice(&chunk[..n]);
                    if all.len() % (16 * 1024) < n {
                        thread::sleep(Duration::from_millis(2));
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("read stdout: {e}"),
            }
        }
        all
    });

    let exit_msg = w.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec)))
                if rec.reason == ExitReason::Exited && rec.exit_code == 0
        ),
        "large_exit guest did not exit cleanly: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(5)).is_some());

    let raw = reader.join().expect("reader join");
    let expected_len = 4096 * 64 + b"END_OF_LARGE_WRITE_MARKER\n".len();
    assert_eq!(
        raw.len(),
        expected_len,
        "lost bytes on exit right after large write"
    );
    assert!(
        raw.ends_with(b"END_OF_LARGE_WRITE_MARKER\n"),
        "missing trailer marker on exit right after large write"
    );
}

#[test]
fn console_nonblock_write_returns_eagain_when_full() {
    let mut w = PipedWarden::spawn_and_start("nonblock", 16697);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );
    thread::sleep(Duration::from_millis(100));

    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });

    let exit_msg = w.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec)))
                if rec.reason == ExitReason::Exited && rec.exit_code == 0
        ),
        "nonblock guest failed: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(5)).is_some());

    let raw = reader.join().expect("reader join");
    let text = String::from_utf8_lossy(&raw);
    let summary = text
        .lines()
        .find(|l| l.starts_with("NONBLOCK "))
        .unwrap_or_else(|| {
            panic!(
                "missing NONBLOCK line; tail={:?}",
                &text[text.len().saturating_sub(200)..]
            )
        });
    assert!(
        summary.contains("errno=11"),
        "expected EAGAIN (11) on full O_NONBLOCK console write: {summary}"
    );
    let written: usize = summary
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("written="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        written > 0 && written <= 512 * 1024,
        "unexpected bytes written before EAGAIN: {summary}"
    );
}

#[test]
fn console_poll_out_blocks_while_full_and_wakes_on_drain() {
    let mut w = PipedWarden::spawn_and_start("pollout", 16698);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );
    assert!(
        wait_for_warden_tasks(pid, 2, Duration::from_secs(5)),
        "pollout guest never signalled parked in second poll; threads:\n{}",
        dump_warden_threads(pid)
    );

    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });

    let exit_msg = w.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec)))
                if rec.reason == ExitReason::Exited && rec.exit_code == 0
        ),
        "pollout guest failed: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(5)).is_some());

    let raw = reader.join().expect("reader join");
    let text = String::from_utf8_lossy(&raw);
    let summary = text
        .lines()
        .find(|l| l.starts_with("POLLOUT "))
        .unwrap_or_else(|| {
            panic!(
                "missing POLLOUT line; tail={:?}",
                &text[text.len().saturating_sub(200)..]
            )
        });
    let field = |name: &str| -> i64 {
        summary
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix(name))
            .unwrap_or_else(|| panic!("missing {name} in {summary}"))
            .parse()
            .unwrap()
    };
    assert_eq!(field("err="), 11, "fill did not hit EAGAIN: {summary}");
    assert_eq!(
        field("first_ret="),
        0,
        "poll(POLLOUT) should time out while buffer is full: {summary}"
    );
    assert!(
        field("first_ms=") >= 100,
        "first poll(POLLOUT) returned too early: {summary}"
    );
    assert_eq!(
        field("second_ret="),
        1,
        "second poll(POLLOUT) did not wake when reader drained: {summary}"
    );
    assert!(
        field("second_ms=") < 2000,
        "second poll(POLLOUT) waited for timeout instead of waking on drain: {summary}"
    );
    assert!(
        (field("second_revents=") & 0x0004) != 0,
        "second poll did not report POLLOUT: {summary}"
    );
    assert_eq!(
        field("write_after="),
        b"\nPOLLOUT_OK\n".len() as i64,
        "write after POLLOUT wake failed: {summary}"
    );
}

#[test]
fn console_epoll_et_out_wakes_after_short_write_without_eagain() {
    let mut w = PipedWarden::spawn_and_start("epollet", 16702);
    let pid = w.pid();
    assert!(
        wait_for_warden_tasks(pid, 2, Duration::from_secs(5)),
        "epollet guest never signalled parked in second epoll_wait; threads:\n{}",
        dump_warden_threads(pid)
    );
    let saw_pipe_write = dump_warden_threads(pid).contains("pipe_write");

    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });

    let exit_msg = w.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec)))
                if rec.reason == ExitReason::Exited && rec.exit_code == 0
        ),
        "epollet guest failed: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(5)).is_some());

    let raw = reader.join().expect("reader join");
    let text = String::from_utf8_lossy(&raw);
    let summary = text
        .lines()
        .find(|l| l.starts_with("EPOLLET "))
        .unwrap_or_else(|| {
            panic!(
                "missing EPOLLET line; tail={:?}",
                &text[text.len().saturating_sub(200)..]
            )
        });
    let field = |name: &str| -> i64 {
        summary
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix(name))
            .unwrap_or_else(|| panic!("missing {name} in {summary}"))
            .parse()
            .unwrap()
    };
    assert_eq!(
        field("init_ret="),
        1,
        "initial EPOLLET wait failed: {summary}"
    );
    assert!(
        summary.contains("saw_eagain=false"),
        "expected short writes without EAGAIN: {summary}"
    );
    assert!(
        field("short_writes=") >= 1,
        "expected at least one short write: {summary}"
    );
    assert_eq!(
        field("first_ret="),
        0,
        "epoll_wait(EPOLLOUT|EPOLLET) should time out while buffer is full: {summary}"
    );
    assert!(
        field("first_ms=") >= 100,
        "first epoll_wait returned too early: {summary}"
    );
    assert_eq!(
        field("second_ret="),
        1,
        "second epoll_wait(EPOLLOUT|EPOLLET) did not wake when reader drained: {summary}"
    );
    assert!(
        field("second_ms=") < 2000,
        "second epoll_wait waited for timeout instead of waking on drain: {summary}"
    );
    assert!(
        (field("second_events=") & 0x0004) != 0,
        "second epoll_wait did not report EPOLLOUT: {summary}"
    );
    assert_eq!(
        field("write_after="),
        b"\nEPOLLET_OK\n".len() as i64,
        "write after EPOLLET wake failed: {summary}"
    );
    assert!(
        saw_pipe_write,
        "expected stdout pump blocked in pipe_write when epoll_wait timed out: {summary}"
    );
}

#[test]
fn console_blocking_large_write_waits_for_full_count() {
    let mut w = PipedWarden::spawn_and_start("blocking_large", 16703);
    let pid = w.pid();
    assert!(
        wait_for_pipe_write(pid, Duration::from_secs(5)),
        "stdout pump never blocked in pipe_write; threads:\n{}",
        dump_warden_threads(pid)
    );

    let mut out = w.stdout.take().expect("stdout pipe");
    let reader = thread::spawn(move || {
        let mut all = Vec::with_capacity(512 * 1024);
        let mut chunk = [0u8; 4096];
        loop {
            match out.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    all.extend_from_slice(&chunk[..n]);
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("read stdout: {e}"),
            }
        }
        all
    });

    let exit_msg = w.recv_timeout(Duration::from_secs(15));
    assert!(
        matches!(
            exit_msg,
            Some((_, WardenControlMessage::Exited(rec)))
                if rec.reason == ExitReason::Exited && rec.exit_code == 0
        ),
        "blocking_large guest failed: {exit_msg:?}"
    );
    assert!(w.wait_child_exit(Duration::from_secs(5)).is_some());

    let raw = reader.join().expect("reader join");
    let text = String::from_utf8_lossy(&raw);
    let summary = text
        .lines()
        .find(|l| l.starts_with("BLOCKING_LARGE "))
        .unwrap_or_else(|| {
            panic!(
                "missing BLOCKING_LARGE line; tail={:?}",
                &text[text.len().saturating_sub(200)..]
            )
        });
    let field = |name: &str| -> i64 {
        summary
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix(name))
            .unwrap_or_else(|| panic!("missing {name} in {summary}"))
            .parse()
            .unwrap()
    };
    assert_eq!(
        field("r0="),
        60_000,
        "blocking 60000B write #0 short: {summary}"
    );
    assert_eq!(
        field("r1="),
        60_000,
        "blocking 60000B write #1 short: {summary}"
    );
    assert_eq!(
        field("r2="),
        60_000,
        "blocking 60000B write #2 short: {summary}"
    );
    assert_eq!(
        field("r200="),
        65_536,
        "blocking 200000B write should accept buffer cap (65536): {summary}"
    );
    let expected_len =
        48 * 4096 + 3 * (16_384 + 60_000) + 16_384 + 65_536 + format!("\n{summary}\n").len();
    assert_eq!(raw.len(), expected_len, "unexpected byte count: {summary}");
}
