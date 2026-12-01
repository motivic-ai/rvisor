//! musl-static guest for `pty_live_snapshot.rs`.
//!
//! Subcommands:
//! - `read_line`: prints `READY\n`, reads one canonical line from stdin, prints `GOT:<line>\n`.
//! - `raw_winsize`: sets raw termios + 37x111 winsize, installs SIGWINCH handler, prints `READY\n`,
//!   waits for byte `'c'` on stdin, prints `CHECK:<lflag>:<row>x<col>:<winch>\n`, waits for SIGWINCH,
//!   prints `AFTER_RESIZE:<row>x<col>:<winch>\n`.
//! - `ctrl_c`: forks a foreground process group child (`setpgid` + `tcsetpgrp`), child prints
//!   `READY:<pid>\n` and pauses; parent waits for child and prints `CHILD_SIGINT:<pid>\n` when
//!   child dies from SIGINT.
//! - `guest_pty_pair`: allocates and closes pty 0, then opens a second pty (`N == 1`), buffers bytes
//!   in both directions with a child whose controlling terminal is `/dev/pts/N`, prints `READY:<N>\n`,
//!   waits for `'g'` on stdin, verifies both directions drain and `/dev/tty` works, prints `PTY_OK:<N>\n`.
//! - `roundtrip_ready`: checks fd 0 is a tty (`TCGETS`), prints `ready\n`, then pauses.

use std::ffi::{CString, c_char, c_int, c_ulong, c_void};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::time::Duration;

unsafe extern "C" {
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn fork() -> c_int;
    fn setsid() -> c_int;
    fn setpgid(pid: c_int, pgid: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn pause() -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn getpid() -> c_int;
}

const O_RDWR: c_int = 2;
const O_NOCTTY: c_int = 0o400;
const O_NONBLOCK: c_int = 0o4000;

const TCGETS: c_ulong = 0x5401;
const TCSETS: c_ulong = 0x5402;
const TIOCSCTTY: c_ulong = 0x540E;
const TIOCSPGRP: c_ulong = 0x5410;
const TIOCGWINSZ: c_ulong = 0x5413;
const TIOCSWINSZ: c_ulong = 0x5414;
const TIOCGPTN: c_ulong = 0x8004_5430;
const TIOCSPTLCK: c_ulong = 0x4004_5431;

const ISIG: u32 = 0x0001;
const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
const VTIME: usize = 5;
const VMIN: usize = 6;

const SIGINT: c_int = 2;
const SIGUSR1: c_int = 10;
const SIGTTOU: c_int = 22;
const SIGWINCH: c_int = 28;
const SIG_IGN: usize = 1;

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct Termios {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 19],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct Winsize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

static WINCH_COUNT: AtomicU32 = AtomicU32::new(0);
static USR1_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_winch(_sig: c_int) {
    WINCH_COUNT.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_usr1(_sig: c_int) {
    let fd = USR1_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = b'u';
        let _ = unsafe { write(fd, (&b as *const u8).cast(), 1) };
    }
}

fn setup_usr1_self_pipe() -> c_int {
    let mut p = [0; 2];
    if unsafe { pipe(p.as_mut_ptr()) } != 0 {
        fail(65, "usr1 pipe");
    }
    USR1_PIPE_WR.store(p[1], Ordering::SeqCst);
    unsafe { signal(SIGUSR1, on_usr1 as *const () as usize) };
    p[0]
}

fn write_all(fd: c_int, data: &[u8]) {
    let mut off = 0;
    while off < data.len() {
        let n = unsafe { write(fd, data[off..].as_ptr().cast(), data.len() - off) };
        if n <= 0 {
            std::process::exit(90);
        }
        off += n as usize;
    }
}

fn read_exact_fd(fd: c_int, dst: &mut [u8]) {
    let mut off = 0;
    while off < dst.len() {
        let n = unsafe { read(fd, dst[off..].as_mut_ptr().cast(), dst.len() - off) };
        if n < 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        if n == 0 {
            std::process::exit(91);
        }
        off += n as usize;
    }
}

fn fail(code: i32, msg: &str) -> ! {
    let s = format!("FAIL:{msg}\n");
    write_all(1, s.as_bytes());
    std::process::exit(code);
}

fn cmd_read_line() {
    write_all(1, b"READY\n");
    let mut buf = [0u8; 256];
    let n = unsafe { read(0, buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 {
        fail(10, "read_line eof/err");
    }
    let line = String::from_utf8_lossy(&buf[..n as usize]);
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let out = format!("GOT:{trimmed}\n");
    write_all(1, out.as_bytes());
}

fn cmd_raw_winsize() {
    let mut t = Termios::default();
    if unsafe { ioctl(0, TCGETS, &mut t as *mut Termios) } != 0 {
        fail(20, "tcgets");
    }
    t.c_lflag &= !(ICANON | ECHO | ISIG);
    t.c_cc[VMIN] = 1;
    t.c_cc[VTIME] = 0;
    if unsafe { ioctl(0, TCSETS, &t as *const Termios) } != 0 {
        fail(21, "tcsets");
    }
    let want_ws = Winsize {
        ws_row: 37,
        ws_col: 111,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { ioctl(0, TIOCSWINSZ, &want_ws as *const Winsize) } != 0 {
        fail(22, "tiocswinsz");
    }
    unsafe { signal(SIGWINCH, on_winch as *const () as usize) };
    WINCH_COUNT.store(0, Ordering::SeqCst);

    write_all(1, b"READY\n");

    let mut b = [0u8; 1];
    read_exact_fd(0, &mut b);
    if b[0] != b'c' {
        fail(23, "unexpected trigger byte");
    }

    let mut t2 = Termios::default();
    let mut ws2 = Winsize::default();
    if unsafe { ioctl(0, TCGETS, &mut t2 as *mut Termios) } != 0 {
        fail(24, "tcgets post");
    }
    if unsafe { ioctl(0, TIOCGWINSZ, &mut ws2 as *mut Winsize) } != 0 {
        fail(25, "tiocgwinsz post");
    }
    let check = format!(
        "CHECK:lflag={:x}:vmin={}:ws={}x{}:winch={}\n",
        t2.c_lflag,
        t2.c_cc[VMIN],
        ws2.ws_row,
        ws2.ws_col,
        WINCH_COUNT.load(Ordering::SeqCst)
    );
    write_all(1, check.as_bytes());

    for _ in 0..2000 {
        if WINCH_COUNT.load(Ordering::SeqCst) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut ws3 = Winsize::default();
    if unsafe { ioctl(0, TIOCGWINSZ, &mut ws3 as *mut Winsize) } != 0 {
        fail(26, "tiocgwinsz after resize");
    }
    let after = format!(
        "AFTER_RESIZE:ws={}x{}:winch={}\n",
        ws3.ws_row,
        ws3.ws_col,
        WINCH_COUNT.load(Ordering::SeqCst)
    );
    write_all(1, after.as_bytes());
}

fn cmd_ctrl_c() {
    unsafe { signal(SIGTTOU, SIG_IGN) };
    let mut p = [0; 2];
    if unsafe { pipe(p.as_mut_ptr()) } != 0 {
        fail(30, "pipe");
    }
    let pid = unsafe { fork() };
    if pid < 0 {
        fail(31, "fork");
    }
    if pid == 0 {
        unsafe { close(p[1]) };
        let my_pid = unsafe { getpid() };
        let _ = unsafe { setpgid(0, 0) };
        let mut go = [0u8; 1];
        read_exact_fd(p[0], &mut go);
        unsafe { close(p[0]) };
        let ready = format!("READY:{my_pid}\n");
        write_all(1, ready.as_bytes());
        loop {
            unsafe { pause() };
        }
    }
    unsafe { close(p[0]) };
    let _ = unsafe { setpgid(pid, pid) };
    if unsafe { ioctl(0, TIOCSPGRP, &pid as *const c_int) } != 0 {
        fail(32, "tiocspgrp");
    }
    write_all(p[1], b"1");
    unsafe { close(p[1]) };

    let mut status = 0;
    let w = unsafe { waitpid(pid, &mut status, 0) };
    if w != pid {
        fail(33, "waitpid");
    }
    let sig = status & 0x7f;
    if sig != SIGINT {
        fail(34, &format!("expected SIGINT, status={status:#x}"));
    }
    let msg = format!("CHILD_SIGINT:{pid}\n");
    write_all(1, msg.as_bytes());
}

fn cmd_guest_pty_pair() {
    let ptmx = CString::new("/dev/ptmx").unwrap();
    // Open and hold pty 0 temporarily so the tested pair gets index 1, verifying
    // non-zero `/dev/pts/N` preservation across snapshot/restore.
    let dummy = unsafe { open(ptmx.as_ptr(), O_RDWR | O_NOCTTY | O_NONBLOCK) };
    if dummy < 0 {
        fail(40, "open dummy ptmx");
    }
    let master = unsafe { open(ptmx.as_ptr(), O_RDWR | O_NOCTTY | O_NONBLOCK) };
    if master < 0 {
        fail(41, "open master ptmx");
    }
    unsafe { close(dummy) };

    let mut unlock: c_int = 0;
    if unsafe { ioctl(master, TIOCSPTLCK, &mut unlock as *mut c_int) } != 0 {
        fail(42, "tiocsptlck");
    }
    let mut n_before: u32 = u32::MAX;
    if unsafe { ioctl(master, TIOCGPTN, &mut n_before as *mut u32) } != 0 {
        fail(43, "tiocgptn before");
    }

    let mut c2p = [0; 2];
    let mut p2c = [0; 2];
    if unsafe { pipe(c2p.as_mut_ptr()) } != 0 || unsafe { pipe(p2c.as_mut_ptr()) } != 0 {
        fail(44, "pipes");
    }

    let pid = unsafe { fork() };
    if pid < 0 {
        fail(45, "fork");
    }
    if pid == 0 {
        unsafe {
            close(master);
            close(c2p[0]);
            close(p2c[1]);
        }
        if unsafe { setsid() } < 0 {
            std::process::exit(50);
        }
        let pts_path = CString::new(format!("/dev/pts/{n_before}")).unwrap();
        let slave = unsafe { open(pts_path.as_ptr(), O_RDWR) };
        if slave < 0 {
            std::process::exit(51);
        }
        let _ = unsafe { ioctl(slave, TIOCSCTTY, 0 as c_int) };

        let mut t = Termios::default();
        if unsafe { ioctl(slave, TCGETS, &mut t as *mut Termios) } != 0 {
            std::process::exit(52);
        }
        t.c_lflag &= !(ICANON | ECHO | ISIG);
        t.c_oflag = 0;
        t.c_iflag = 0;
        t.c_cc[VMIN] = 1;
        t.c_cc[VTIME] = 0;
        if unsafe { ioctl(slave, TCSETS, &t as *const Termios) } != 0 {
            std::process::exit(53);
        }

        // Buffer slave -> master bytes before snapshot.
        write_all(slave, b"S2M_BUF");
        write_all(c2p[1], b"1");
        unsafe { close(c2p[1]) };

        // Wait for parent signal after restore.
        let mut go = [0u8; 1];
        read_exact_fd(p2c[0], &mut go);
        unsafe { close(p2c[0]) };

        // Drain master -> slave bytes buffered before snapshot.
        let mut got = [0u8; 7];
        read_exact_fd(slave, &mut got);
        if &got != b"M2S_BUF" {
            std::process::exit(54);
        }

        // Open `/dev/tty` after restore to prove controlling terminal survived.
        let dev_tty = CString::new("/dev/tty").unwrap();
        let tty_fd = unsafe { open(dev_tty.as_ptr(), O_RDWR) };
        if tty_fd < 0 {
            std::process::exit(55);
        }
        write_all(tty_fd, b"POST_TTY");
        unsafe {
            close(tty_fd);
            close(slave);
        }
        std::process::exit(0);
    }

    unsafe {
        close(c2p[1]);
        close(p2c[0]);
    }
    let mut ready_b = [0u8; 1];
    read_exact_fd(c2p[0], &mut ready_b);
    unsafe { close(c2p[0]) };

    // Buffer master -> slave bytes before snapshot.
    write_all(master, b"M2S_BUF");

    let ready = format!("READY:{n_before}\n");
    write_all(1, ready.as_bytes());

    // Wait for test driver to send `'g'` after restore.
    let mut g = [0u8; 1];
    read_exact_fd(0, &mut g);
    if g[0] != b'g' {
        fail(46, "unexpected go byte");
    }

    let mut n_after: u32 = u32::MAX;
    if unsafe { ioctl(master, TIOCGPTN, &mut n_after as *mut u32) } != 0 {
        fail(47, "tiocgptn after");
    }
    if n_after != n_before {
        fail(48, &format!("pty index changed {n_before} -> {n_after}"));
    }

    let mut from_slave = [0u8; 7];
    read_exact_fd(master, &mut from_slave);
    if &from_slave != b"S2M_BUF" {
        fail(49, "mismatch S2M_BUF");
    }

    // Wake child to drain M2S_BUF and write POST_TTY via `/dev/tty`.
    write_all(p2c[1], b"1");
    unsafe { close(p2c[1]) };

    let mut post_tty = [0u8; 8];
    read_exact_fd(master, &mut post_tty);
    if &post_tty != b"POST_TTY" {
        fail(50, "mismatch POST_TTY");
    }

    let mut st = 0;
    if unsafe { waitpid(pid, &mut st, 0) } != pid || st != 0 {
        fail(51, &format!("child exit status={st:#x}"));
    }
    unsafe { close(master) };
    let ok = format!("PTY_OK:{n_after}\n");
    write_all(1, ok.as_bytes());
}

fn cmd_roundtrip_ready() {
    let mut t = Termios::default();
    if unsafe { ioctl(0, TCGETS, &mut t as *mut Termios) } != 0 {
        fail(60, "fd 0 is not a tty");
    }
    write_all(1, b"ready\n");
    loop {
        unsafe { pause() };
    }
}

fn cmd_pause_only() {
    write_all(1, b"ready\n");
    loop {
        unsafe { pause() };
    }
}

fn cmd_disagree_tty() {
    let mut t = Termios::default();
    if unsafe { ioctl(0, TCGETS, &mut t as *mut Termios) } != 0 {
        fail(60, "fd 0 is not a tty");
    }
    let rx = setup_usr1_self_pipe();
    write_all(1, b"READY_TTY\n");
    let mut b = [0u8; 1];
    read_exact_fd(rx, &mut b);
    let mut ws = Winsize::default();
    if unsafe { ioctl(0, TIOCGWINSZ, &mut ws as *mut Winsize) } != 0 {
        fail(61, "tiocgwinsz post");
    }
    let msg = format!("POST_TTY:ws={}x{}\n", ws.ws_row, ws.ws_col);
    write_all(1, msg.as_bytes());
}

fn cmd_disagree_plain() {
    let mut t = Termios::default();
    if unsafe { ioctl(0, TCGETS, &mut t as *mut Termios) } == 0 {
        fail(62, "fd 0 unexpectedly a tty");
    }
    let rx = setup_usr1_self_pipe();
    write_all(1, b"READY_PLAIN\n");
    let mut b = [0u8; 1];
    read_exact_fd(rx, &mut b);
    if unsafe { ioctl(0, TCGETS, &mut t as *mut Termios) } == 0 {
        fail(63, "fd 0 became a tty after restore");
    }
    write_all(1, b"POST_PLAIN:ok\n");
}

fn cmd_disagree_closed() {
    let mut t = Termios::default();
    if unsafe { ioctl(0, TCGETS, &mut t as *mut Termios) } != 0 {
        fail(64, "fd 0 is not a tty");
    }
    let rx = setup_usr1_self_pipe();
    write_all(1, b"READY_CLOSED\n");
    let mut b = [0u8; 1];
    read_exact_fd(rx, &mut b);
    let n = unsafe { read(0, b.as_mut_ptr().cast(), 1) };
    if n != 0 {
        std::process::exit(66);
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("read_line") => cmd_read_line(),
        Some("raw_winsize") => cmd_raw_winsize(),
        Some("ctrl_c") => cmd_ctrl_c(),
        Some("guest_pty_pair") => cmd_guest_pty_pair(),
        Some("roundtrip_ready") => cmd_roundtrip_ready(),
        Some("pause_only") => cmd_pause_only(),
        Some("disagree_tty") => cmd_disagree_tty(),
        Some("disagree_plain") => cmd_disagree_plain(),
        Some("disagree_closed") => cmd_disagree_closed(),
        _ => fail(2, "unknown subcommand"),
    }
}
