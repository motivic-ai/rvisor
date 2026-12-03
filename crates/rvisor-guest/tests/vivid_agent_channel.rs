#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rvisor_guest::agent::Client;
use rvisor_protocol::{WardenExec, WardenExecResult};

const WAIT: Duration = Duration::from_secs(20);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rvisor-guest-channel-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(argv: &[&str]) -> WardenExec {
    WardenExec {
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        env: Vec::new(),
        workdir: None,
        timeout_ms: 10_000,
    }
}

fn exited(code: i32, stdout: &[u8], stderr: &[u8]) -> WardenExecResult {
    WardenExecResult::Exited {
        exit_code: code,
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    }
}

fn all_bytes<R: Read, W: Write>(client: &mut Client<R, W>) {
    // Exec takes string arguments. Vary their wire lengths so even the request
    // contains every byte value, then decode the octal arguments onto cat's stdin.
    let mut req = command(&[
        "/bin/sh",
        "-c",
        r#"for arg do printf '%b' "${arg#*:}"; done | /bin/cat"#,
        "sh",
    ]);
    for byte in 0..=255 {
        req.argv.push(format!("{}:\\0{byte:03o}", "x".repeat(byte)));
    }
    let bytes: Vec<_> = (0..=255).collect();
    assert_eq!(client.exec(req).unwrap(), exited(0, &bytes, b""));
}

fn readable(fd: &impl std::os::fd::AsFd, timeout: Duration) -> io::Result<bool> {
    let timeout = timeout.try_into().unwrap();
    Ok(poll(&mut [PollFd::new(fd, PollFlags::IN)], Some(&timeout))? != 0)
}

struct PtyReader(File);

impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !readable(&self.0, WAIT)? {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.read(buf)
    }
}

#[test]
fn channel_pty_is_binary_clean() {
    let tmp = TempDir::new();
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let slave = ptsname(&master, Vec::new()).unwrap();
    let path = OsStr::from_bytes(slave.to_bytes());
    let mut agent = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-vivid-agent"))
            .arg("--channel")
            .arg(path)
            .current_dir(&tmp.0)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = agent.0.stderr.take().unwrap();
    let serving = format!("serving on {}", path.display());
    // Reads have their own timeout; a write to an agent that stopped draining the pty does not.
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        assert!(
            readable(&stderr, WAIT).unwrap(),
            "agent did not open the pty"
        );
        let line = BufReader::new(stderr).lines().next().unwrap().unwrap();
        assert_eq!(line, serving);
        let master = File::from(master);
        let mut client = Client::hello(PtyReader(master.try_clone().unwrap()), master).unwrap();
        all_bytes(&mut client);
        let (reader, _) = client.into_parts();
        assert!(
            !readable(&reader.0, Duration::ZERO).unwrap(),
            "unexpected echo after reply"
        );
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(WAIT)
        .expect("the exchange over the pty failed or did not finish in time");
}

#[test]
fn channel_unix_socket_serves_without_termios() {
    use std::os::unix::net::UnixListener;

    let tmp = TempDir::new();
    let path = tmp.0.join("channel.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let _agent = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-vivid-agent"))
            .arg("--channel")
            .arg(&path)
            .current_dir(&tmp.0)
            .spawn()
            .unwrap(),
    );
    assert!(readable(&listener, WAIT).unwrap());
    let (socket, _) = listener.accept().unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    socket.set_write_timeout(Some(WAIT)).unwrap();
    let mut client = Client::hello(socket.try_clone().unwrap(), socket).unwrap();
    assert_eq!(
        client.exec(command(&["/bin/echo", "socket"])).unwrap(),
        exited(0, b"socket\n", b"")
    );
}

#[test]
fn channel_refuses_what_is_not_a_device_or_a_socket() {
    let tmp = TempDir::new();
    let path = tmp.0.join("plain");
    fs::write(&path, b"not a channel").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rvisor-vivid-agent"))
        .arg("--channel")
        .arg(&path)
        .current_dir(&tmp.0)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a character device or a socket"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(&path).unwrap(), b"not a channel");
}
