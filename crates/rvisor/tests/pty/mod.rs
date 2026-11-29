//! A pseudo-terminal and a child process on it, for tests and benchmarks that drive the real
//! `rvisor` binary the way a terminal emulator would.

#![allow(dead_code)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags};
use rustix::process::{Pid, Signal, kill_process};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Termios, Winsize, tcgetattr, tcsetwinsize};

pub const WAIT: Duration = Duration::from_secs(20);

pub struct Pty {
    pub master: File,
    slave: OwnedFd,
}

impl Pty {
    pub fn open(rows: u16, cols: u16) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
        grantpt(&master).expect("grantpt");
        unlockpt(&master).expect("unlockpt");
        let name = ptsname(&master, Vec::new()).expect("ptsname");
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY,
            Mode::empty(),
        )
        .expect("open pty slave");
        let pty = Self {
            master: File::from(master),
            slave,
        };
        pty.set_size(rows, cols);
        pty
    }

    pub fn set_size(&self, rows: u16, cols: u16) {
        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&self.slave, size).expect("set window size");
    }

    pub fn termios(&self) -> Termios {
        tcgetattr(&self.slave).expect("tcgetattr")
    }

    pub fn stdio(&self) -> Stdio {
        Stdio::from(self.slave.try_clone().expect("dup pty slave"))
    }

    /// Run `command` with the terminal on stdin, stdout and stderr.
    pub fn spawn(&self, command: &mut Command) -> Proc {
        let child = command
            .stdin(self.stdio())
            .stdout(self.stdio())
            .stderr(self.stdio())
            .spawn()
            .expect("spawn on pty");
        Proc(child)
    }

    pub fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to pty");
    }

    /// Collect everything the terminal shows from now on.
    pub fn screen(&self) -> Screen {
        let shared = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let mut master = self.master.try_clone().expect("dup pty master");
        let sink = Arc::clone(&shared);
        thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n) = master.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.0.lock().unwrap().extend_from_slice(&buf[..n]);
                sink.1.notify_all();
            }
        });
        Screen(shared)
    }
}

#[derive(Clone)]
pub struct Screen(Arc<(Mutex<Vec<u8>>, Condvar)>);

impl Screen {
    pub fn len(&self) -> usize {
        self.0.0.lock().unwrap().len()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.0.lock().unwrap()).into_owned()
    }

    /// Wait until `needle` shows at or after byte `from`; returns the offset just past it.
    pub fn wait_for(&self, from: usize, needle: &[u8]) -> usize {
        let deadline = Instant::now() + WAIT;
        let mut seen = self.0.0.lock().unwrap();
        let mut start = from;
        loop {
            let found = seen
                .get(start..)
                .and_then(|tail| tail.windows(needle.len()).position(|w| w == needle));
            if let Some(pos) = found {
                return start + pos + needle.len();
            }
            start = start.max((seen.len() + 1).saturating_sub(needle.len()));
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "`{}` did not show after offset {from}; the terminal has: {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&seen[seen.len().saturating_sub(2000)..])
            );
            seen = self.0.1.wait_timeout(seen, left).unwrap().0;
        }
    }
}

/// A child that is killed and reaped when the test ends, however it ends.
pub struct Proc(pub Child);

impl Proc {
    pub fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.0), signal).expect("signal child");
    }

    pub fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().expect("wait for child") {
                return status;
            }
            assert!(Instant::now() < deadline, "child did not exit");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
