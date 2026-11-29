#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! `rvisor-warden --tty`: the guest console as a terminal, driven through a host
//! pty this test opens (never the test's own stdin) or through pipes (the
//! worker's shape), and the warden stdio behaviours the worker relies on.
//!
//! Busybox is the static musl fixture from `cargo xtask fixtures`; without it
//! these tests skip loudly (fail under `CI`).

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize};

const WAIT: Duration = Duration::from_secs(30);
const O_NOCTTY: i32 = 0o400;
const APPLETS: &[&str] = &["sh", "tty", "stty", "sleep", "cat", "ls"];

fn busybox() -> Option<Vec<u8>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let subdir = if cfg!(target_arch = "x86_64") {
        "x86_64-linux-musl"
    } else {
        "aarch64-linux-musl"
    };
    let bin = root.join("target/fixtures").join(subdir).join("busybox");
    match std::fs::read(&bin) {
        Ok(b) => Some(b),
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!(
                "{} missing: CI must run `cargo xtask fixtures` first",
                bin.display()
            )
        }
        Err(_) => {
            eprintln!(
                "SKIPPED: {} not built; run `cargo xtask fixtures` to enable the console tests",
                bin.display()
            );
            None
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-console-tty-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// `root/bin/busybox` with the applets as symlinks, plus a file for the
    /// warden's stderr.
    fn with_busybox(elf: &[u8]) -> Self {
        let dir = Self::new();
        let bin = dir.root().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("busybox"), elf).unwrap();
        std::fs::set_permissions(bin.join("busybox"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        for applet in APPLETS {
            std::os::unix::fs::symlink("busybox", bin.join(applet)).unwrap();
        }
        dir
    }

    fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    fn stderr(&self) -> PathBuf {
        self.0.join("warden.stderr")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The warden process: killed and reaped on drop.
struct Warden {
    child: Child,
    stderr: PathBuf,
}

impl Warden {
    fn spawn(dir: &TempDir, args: &[&str], stdin: Stdio, stdout: Stdio) -> Self {
        let stderr = dir.stderr();
        let child = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .env_clear()
            .env("PATH", "/bin")
            .env("HOME", "/")
            .env("PS1", "P> ")
            .env("TERM", "vt100")
            .arg("--rootfs")
            .arg(dir.root())
            .args(args)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .expect("spawn rvisor-warden");
        Self { child, stderr }
    }

    fn pid(&self) -> Pid {
        Pid::from_raw(self.child.id() as i32).unwrap()
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "warden still running after {timeout:?}; stderr: {}",
                self.stderr_text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

impl Drop for Warden {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What the warden wrote to its stdout, collected by a reader thread, and the
/// writer for its stdin.
struct Screen {
    out: Arc<Mutex<Vec<u8>>>,
    pos: usize,
    input: Option<Box<dyn Write + Send>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl Screen {
    fn new(mut src: impl Read + Send + 'static, input: Box<dyn Write + Send>) -> Self {
        let out = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (sink, halt) = (Arc::clone(&out), Arc::clone(&stop));
        let reader = thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while !halt.load(Ordering::Acquire) {
                match src.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
        Self {
            out,
            pos: 0,
            input: Some(input),
            stop,
            reader: Some(reader),
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let input = self.input.as_mut().expect("input open");
        input.write_all(bytes).unwrap();
        input.flush().unwrap();
    }

    /// Wait for `pat` after the previous match; returns the text up to it.
    fn expect(&mut self, pat: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            {
                let out = self.out.lock().unwrap();
                let rest = &out[self.pos..];
                if let Some(i) = rest.windows(pat.len()).position(|w| w == pat.as_bytes()) {
                    let seen = String::from_utf8_lossy(&rest[..i + pat.len()]).into_owned();
                    self.pos += i + pat.len();
                    return seen;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {pat:?}; output since the last match: {:?}",
                    String::from_utf8_lossy(rest)
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn all(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    /// Run `cmd` at the prompt and return what it printed before the next prompt.
    fn run(&mut self, cmd: &str, newline: &str) -> String {
        self.send(format!("{cmd}{newline}").as_bytes());
        self.expect(cmd);
        let out = self.expect(PROMPT);
        out[..out.len() - PROMPT.len()].to_owned()
    }

    /// Close the warden's stdin (and, for a pty, stop reading the master).
    fn close(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.input = None;
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.input = None;
    }
}

const PROMPT: &str = "P> ";

/// A host pty of `rows`x`cols`: `(master, slave)`; the master is non-blocking.
fn host_pty(rows: u16, cols: u16) -> (File, File) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    set_size(&master, rows, cols);
    rustix::io::ioctl_fionbio(&master, true).unwrap();
    let name = ptsname(&master, Vec::new()).unwrap();
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY)
        .open(name.to_str().unwrap())
        .unwrap();
    (File::from(master), slave)
}

fn set_size(master: impl rustix::fd::AsFd, rows: u16, cols: u16) {
    let ws = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(master, ws).unwrap();
}

/// `rvisor-warden --tty --run /bin/sh` on a host pty of 33x101.
fn shell_on_host_pty(dir: &TempDir) -> (Warden, Screen, File) {
    let (master, slave) = host_pty(33, 101);
    let warden = Warden::spawn(
        dir,
        &["--tty", "--run", "/bin/sh"],
        Stdio::from(slave.try_clone().unwrap()),
        Stdio::from(slave),
    );
    let screen = Screen::new(
        master.try_clone().unwrap(),
        Box::new(master.try_clone().unwrap()),
    );
    (warden, screen, master)
}

#[test]
fn tty_busybox_shell_through_a_host_pty() {
    let Some(elf) = busybox() else { return };
    let dir = TempDir::with_busybox(&elf);
    let (mut warden, mut sh, master) = shell_on_host_pty(&dir);
    sh.expect(PROMPT);

    assert!(
        sh.run("echo hi", "\r").contains("\r\nhi\r\n"),
        "{}",
        sh.all()
    );
    assert!(sh.run("tty", "\r").contains("/dev/pts/0"), "{}", sh.all());
    assert!(sh.run("stty size", "\r").contains("33 101"), "{}", sh.all());

    set_size(&master, 40, 120);
    kill_process(warden.pid(), Signal::WINCH).unwrap();
    // Busybox line editing redraws its prompt on `SIGWINCH`.
    sh.expect("\rP> \x1b[J");
    let deadline = Instant::now() + WAIT;
    while !sh.run("stty size", "\r").contains("40 120") {
        assert!(Instant::now() < deadline, "resize not seen: {}", sh.all());
        thread::sleep(Duration::from_millis(50));
    }

    sh.send(b"sleep 100\r");
    sh.expect("sleep 100");
    thread::sleep(Duration::from_millis(300));
    sh.send(b"\x03");
    sh.expect(PROMPT);
    assert!(sh.run("echo $?", "\r").contains("130"), "{}", sh.all());

    sh.run("sleep 100 &", "\r");
    assert!(sh.run("jobs", "\r").contains("Running"), "{}", sh.all());
    sh.run("kill %1", "\r");
    let deadline = Instant::now() + WAIT;
    while sh.run("jobs", "\r").contains("Running") {
        assert!(Instant::now() < deadline, "job not killed: {}", sh.all());
    }

    sh.send(b"sleep 100\r");
    sh.expect("sleep 100");
    thread::sleep(Duration::from_millis(300));
    sh.send(b"\x1a");
    sh.expect("Stopped");
    sh.expect(PROMPT);
    assert!(sh.run("jobs", "\r").contains("Stopped"), "{}", sh.all());
    sh.send(b"fg\r");
    sh.expect("sleep 100");
    thread::sleep(Duration::from_millis(300));
    sh.send(b"\x03");
    sh.expect(PROMPT);
    assert!(sh.run("echo $?", "\r").contains("130"), "{}", sh.all());

    // A background job reading the terminal gets `SIGTTIN`; writing it with
    // `TOSTOP` set, or changing its modes, gets `SIGTTOU`.
    sh.run("cat &", "\r");
    sh.run("stty tostop", "\r");
    sh.run("echo bg-out &", "\r");
    sh.run("stty -echoe &", "\r");
    let deadline = Instant::now() + WAIT;
    loop {
        let jobs = sh.run("jobs", "\r");
        if jobs.matches("Stopped").count() == 3 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background jobs not stopped: {}",
            sh.all()
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!sh.all().contains("\nbg-out\r"), "{}", sh.all());
    sh.run("stty -tostop", "\r");
    sh.run("kill -9 %1 %2 %3", "\r");
    while sh.run("jobs", "\r").contains("Stopped") {
        assert!(
            Instant::now() < deadline + WAIT,
            "jobs not killed: {}",
            sh.all()
        );
    }

    sh.send(b"exit 7\r");
    let status = warden.wait_exit(WAIT);
    eprintln!("transcript: {:?}", sh.all());
    assert_eq!(status.code(), Some(7), "stderr: {}", warden.stderr_text());
    assert!(
        !warden.stderr_text().contains("still live"),
        "stderr: {}",
        warden.stderr_text()
    );
}

/// The host terminal is raw while the sandbox runs and is put back however the
/// warden ends: guest killed, warden error, `SIGTERM` to the warden.
#[test]
fn tty_host_terminal_is_raw_while_running_and_restored_on_exit() {
    let Some(elf) = busybox() else { return };
    let dir = TempDir::with_busybox(&elf);
    let cases: [(&[&str], Option<i32>); 3] = [
        (&["--tty", "--run", "/bin/sh"], Some(128 + 9)),
        (&["--tty", "--run", "/bin/missing"], Some(1)),
        (&["--tty", "--run", "/bin/sh"], None),
    ];
    for (args, code) in cases {
        let (master, slave) = host_pty(24, 80);
        let before = tcgetattr(&slave).unwrap();
        assert!(before.local_modes.contains(LocalModes::ICANON));
        let mut warden = Warden::spawn(
            &dir,
            args,
            Stdio::from(slave.try_clone().unwrap()),
            Stdio::from(slave.try_clone().unwrap()),
        );
        let mut sh = Screen::new(
            master.try_clone().unwrap(),
            Box::new(master.try_clone().unwrap()),
        );
        if args[2] == "/bin/sh" {
            sh.expect(PROMPT);
            let raw = tcgetattr(&slave).unwrap();
            assert!(!raw.local_modes.contains(LocalModes::ICANON));
            assert!(!raw.local_modes.contains(LocalModes::ISIG));
            if code.is_some() {
                sh.send(b"kill -9 $$\r");
            } else {
                for _ in 0..2 {
                    kill_process(warden.pid(), Signal::TERM).unwrap();
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
        let status = warden.wait_exit(WAIT);
        if let Some(code) = code {
            assert_eq!(status.code(), Some(code), "{}", warden.stderr_text());
        }
        let after = tcgetattr(&slave).unwrap();
        assert_eq!(after.local_modes, before.local_modes, "{args:?}");
        assert_eq!(after.input_modes, before.input_modes, "{args:?}");
        assert_eq!(after.output_modes, before.output_modes, "{args:?}");
    }
}

#[test]
fn tty_closing_the_host_master_ends_the_warden() {
    let Some(elf) = busybox() else { return };
    let dir = TempDir::with_busybox(&elf);
    let (mut warden, mut sh, master) = shell_on_host_pty(&dir);
    sh.expect(PROMPT);
    sh.close();
    drop(master);
    let status = warden.wait_exit(Duration::from_secs(10));
    assert_eq!(status.code(), Some(128 + 1), "SIGHUP ends the shell");
}

#[test]
fn tty_over_pipes_gives_a_24x80_terminal_and_eof_hangs_up() {
    let Some(elf) = busybox() else { return };
    let dir = TempDir::with_busybox(&elf);
    let mut warden = Warden::spawn(
        &dir,
        &["--tty", "--run", "/bin/sh"],
        Stdio::piped(),
        Stdio::piped(),
    );
    let stdin = warden.child.stdin.take().unwrap();
    let stdout = warden.child.stdout.take().unwrap();
    let mut sh = Screen::new(stdout, Box::new(stdin));
    sh.expect(PROMPT);
    assert!(sh.run("echo hi", "\n").contains("hi\r\n"), "{}", sh.all());
    assert!(sh.run("stty size", "\n").contains("24 80"), "{}", sh.all());
    assert!(sh.run("tty", "\n").contains("/dev/pts/0"), "{}", sh.all());
    thread::sleep(Duration::from_millis(500));
    assert!(
        warden.child.try_wait().unwrap().is_none(),
        "no hangup before EOF"
    );
    sh.input = None;
    let status = warden.wait_exit(Duration::from_secs(10));
    assert_eq!(status.code(), Some(128 + 1), "SIGHUP ends the shell");
}

#[test]
fn tty_eof_on_stdin_sends_sighup_to_the_session_leader() {
    let Some(elf) = busybox() else { return };
    let dir = TempDir::with_busybox(&elf);
    let script = "trap 'exit 3' HUP; echo armed; while :; do sleep 1; done";
    let mut warden = Warden::spawn(
        &dir,
        &["--tty", "--run", "/bin/sh", "--", "-c", script],
        Stdio::piped(),
        Stdio::piped(),
    );
    let stdin = warden.child.stdin.take().unwrap();
    let stdout = warden.child.stdout.take().unwrap();
    let mut sh = Screen::new(stdout, Box::new(stdin));
    sh.expect("armed");
    sh.input = None;
    let status = warden.wait_exit(Duration::from_secs(10));
    assert_eq!(status.code(), Some(3), "stderr: {}", warden.stderr_text());
}

#[test]
fn stdin_eof_reaches_the_guest_only_when_the_writer_closes() {
    let Some(elf) = busybox() else { return };
    let dir = TempDir::with_busybox(&elf);
    let mut warden = Warden::spawn(
        &dir,
        &["--run", "/bin/sh", "--", "-c", "cat; echo done"],
        Stdio::piped(),
        Stdio::piped(),
    );
    let stdin = warden.child.stdin.take().unwrap();
    let stdout = warden.child.stdout.take().unwrap();
    let mut sh = Screen::new(stdout, Box::new(stdin));
    sh.send(b"abc\n");
    sh.expect("abc\n");
    thread::sleep(Duration::from_millis(500));
    assert!(!sh.all().contains("done"), "{}", sh.all());
    sh.input = None;
    sh.expect("done\n");
    assert_eq!(warden.wait_exit(WAIT).code(), Some(0));
}

#[test]
fn stdout_write_errors_neither_kill_nor_block_the_guest() {
    let Some(elf) = busybox() else { return };
    let dir = TempDir::with_busybox(&elf);
    let script = "i=0; while [ $i -lt 2000 ]; do echo line $i; i=$((i+1)); done; exit 5";
    for tty in [false, true] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut args = vec!["--run", "/bin/sh", "--", "-c", script];
        if tty {
            args.insert(0, "--tty");
        }
        let mut warden = Warden::spawn(&dir, &args, Stdio::null(), Stdio::from(writer));
        let status = warden.wait_exit(WAIT);
        assert_eq!(
            status.code(),
            Some(5),
            "tty={tty}: {}",
            warden.stderr_text()
        );
    }
}

#[test]
fn control_socket_mode_leaves_stdio_alone_before_start() {
    let dir = TempDir::new();
    let socket = dir.0.join("w.sock");
    let blobs = dir.0.join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let mut ours = reader.try_clone().unwrap();
    writer.write_all(b"not for the warden\n").unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
        .arg("--control-socket")
        .arg(&socket)
        .arg("--blob-dir")
        .arg(&blobs)
        .arg("--exit-journal")
        .arg(dir.0.join("exit.journal"))
        .stdin(Stdio::from(reader))
        .stdout(Stdio::piped())
        .stderr(File::create(dir.stderr()).unwrap())
        .spawn()
        .unwrap();
    let mut warden = Warden {
        child,
        stderr: dir.stderr(),
    };
    let deadline = Instant::now() + WAIT;
    while !socket.exists() {
        assert!(Instant::now() < deadline, "control socket never bound");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(500));
    kill_process(warden.pid(), Signal::TERM).unwrap();
    let mut out = Vec::new();
    let mut stdout = warden.child.stdout.take().unwrap();
    stdout.read_to_end(&mut out).unwrap();
    assert!(
        out.is_empty(),
        "stdout: {:?}",
        String::from_utf8_lossy(&out)
    );
    let status = warden.wait_exit(WAIT);
    assert!(status.success(), "{status:?}: {}", warden.stderr_text());
    drop(writer);
    let mut left = Vec::new();
    ours.read_to_end(&mut left).unwrap();
    assert_eq!(left, b"not for the warden\n");
}
