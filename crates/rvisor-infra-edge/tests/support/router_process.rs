use std::fs::{self, File};
use std::io;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::support::temp_dir::TempDir;

pub struct ChildGuard(pub Child);

impl ChildGuard {
    pub fn wait(&mut self, timeout: Duration) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "child did not exit before deadline",
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn command_output(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    let tmp = TempDir::new();
    let stdout = tmp.0.join("stdout");
    let stderr = tmp.0.join("stderr");
    let mut child = ChildGuard(
        cmd.stdin(Stdio::null())
            .stdout(File::create(&stdout)?)
            .stderr(File::create(&stderr)?)
            .spawn()?,
    );
    Ok(Output {
        status: child.wait(timeout)?,
        stdout: fs::read(stdout)?,
        stderr: fs::read(stderr)?,
    })
}

pub fn router_command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"));
    cmd.env_remove("RVISOR_ROUTER_TOKEN");
    cmd
}

pub fn assert_key_absent(output: &str, hex: &str) {
    let hex = hex.to_ascii_lowercase();
    assert!(
        !output.to_ascii_lowercase().contains(&hex),
        "hex key in service-router output"
    );
    let bytes: Vec<_> = hex
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect();
    let debug = format!("{bytes:?}");
    assert!(
        !output.contains(debug.trim_end_matches(']')),
        "key bytes in service-router output"
    );
}

pub fn mentions_flag(output: &str, flag: &str) -> bool {
    output
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|word| word == flag)
}
