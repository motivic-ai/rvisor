//! What the worker knows about the `vivid` runtime: whether this host can run the monitor,
//! and the monitor's command line. Device and ioctl knowledge stays in the monitor.

use std::io::{self, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::HostProbe;

use crate::cli::VividConfig;

/// Host tools a Vivid job's writable root disk is made and read with.
const DISK_TOOLS: [&str; 2] = ["mke2fs", "debugfs"];
const MAX_PROBE_LINE: usize = 4096;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// What this worker advertises for the runtime (`HostProbe::vivid`,
/// `HostProbe::vivid_partial_restore`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VividCaps {
    pub partial_restore: bool,
}

/// Ask the monitor what this host can do. `Err` says why no Vivid job can run here.
///
/// `<monitor> --probe` exits 0 and prints one line of `key=value` words. The worker reads
/// `kvm=1` (required) and `userfaultfd=1`, and ignores every other word.
pub fn probe(
    config: &VividConfig,
    has_kvm: bool,
    tool_dirs: &[PathBuf],
) -> Result<VividCaps, String> {
    if !has_kvm {
        return Err("/dev/kvm is not usable".into());
    }
    for tool in DISK_TOOLS {
        if !tool_dirs.iter().any(|dir| may_execute(&dir.join(tool))) {
            return Err(format!("no executable `{tool}` on PATH"));
        }
    }
    let line = run_probe(&config.monitor_bin, PROBE_TIMEOUT)?;
    let says = |key: &str| {
        line.split_whitespace()
            .any(|word| word.split_once('=') == Some((key, "1")))
    };
    if !says("kvm") {
        return Err(format!(
            "the monitor's probe does not say `kvm=1`: `{line}`"
        ));
    }
    Ok(VividCaps {
        partial_restore: says("userfaultfd"),
    })
}

/// Sets in `host` what the probe found, and returns the monitor to run Vivid jobs with.
/// A job is placed only on a worker with both capabilities, so the monitor is kept only then.
pub(crate) fn advertise(
    config: Option<VividConfig>,
    host: &mut HostProbe,
    tool_dirs: &[PathBuf],
) -> Option<VividConfig> {
    let config = config?;
    match probe(&config, host.has_kvm, tool_dirs) {
        Ok(caps) => {
            host.vivid = true;
            host.vivid_partial_restore = caps.partial_restore;
            if !caps.partial_restore {
                eprintln!(
                    "rvisor-worker: this worker will not run vivid jobs: the monitor's probe does not say `userfaultfd=1`"
                );
            }
            caps.partial_restore.then_some(config)
        }
        Err(why) => {
            eprintln!("rvisor-worker: this worker will not run vivid jobs: {why}");
            None
        }
    }
}

/// Whether this process may execute the file at `path`. The mode bits alone do not say: an
/// owner without its own execute bit is refused whatever the other classes have.
fn may_execute(path: &Path) -> bool {
    if !path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Access, AtFlags, CWD, accessat};
        accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
    }
    #[cfg(not(target_os = "linux"))]
    true
}

fn run_probe(monitor_bin: &Path, timeout: Duration) -> Result<String, String> {
    let name = monitor_bin.display();
    let deadline = Instant::now() + timeout;
    // A socket and not a pipe: its reads take a timeout, so this thread reads it, and nothing
    // of the worker's reads on when a process the probe started keeps the other end open.
    let start = || -> io::Result<(Child, UnixStream)> {
        let (ours, theirs) = UnixStream::pair()?;
        let child = Command::new(monitor_bin)
            .arg("--probe")
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::inherit())
            .spawn()?;
        Ok((child, ours))
    };
    let (mut child, mut out) =
        start().map_err(|err| format!("`{name} --probe` did not start: {err}"))?;
    let result = read_probe(&mut child, &mut out, deadline, timeout);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result.map_err(|err| format!("`{name} --probe`: {err}"))
}

/// The first line the probe wrote, once it has exited with status 0. What follows the line is
/// read and dropped while the probe runs, so a probe that writes more is not left blocked.
fn read_probe(
    child: &mut Child,
    out: &mut UnixStream,
    deadline: Instant,
    timeout: Duration,
) -> io::Result<String> {
    let mut line = Vec::new();
    let mut line_ended = false;
    let mut buf = [0u8; 4096];
    loop {
        let exited = match child.try_wait()? {
            Some(status) if !status.success() => {
                return Err(io::Error::other(format!("ended with {status}")));
            }
            status => status.is_some(),
        };
        if exited && line_ended {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::other(format!("did not finish in {timeout:?}")));
        }
        let wait = remaining.min(Duration::from_millis(5));
        out.set_read_timeout(Some(wait))?;
        match out.read(&mut buf) {
            // A probe that has exited wrote all it had: what a process it left behind writes
            // later is not its line.
            Ok(0) if exited => break,
            Ok(0) => thread::sleep(wait),
            Ok(n) if !line_ended => {
                let end = buf[..n].iter().position(|&b| b == b'\n');
                line.extend_from_slice(&buf[..end.unwrap_or(n)]);
                line_ended = end.is_some();
                if line.len() > MAX_PROBE_LINE {
                    return Err(io::Error::other("probe line exceeds 4096 bytes"));
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if exited {
                    break;
                }
            }
            Err(err) => return Err(err),
        }
    }
    if line.is_empty() {
        return Err(io::Error::other("empty probe line"));
    }
    String::from_utf8(line).map_err(io::Error::other)
}

/// The monitor's arguments for one job, before the configured ones. Not a warden's: the
/// monitor refuses every warden flag it does not know.
pub(crate) fn monitor_args(
    config: &VividConfig,
    job_dir: &Path,
    control_socket: &Path,
    exit_journal: &Path,
) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        "--job-dir".into(),
        job_dir.into(),
        "--control-socket".into(),
        control_socket.into(),
        "--exit-journal".into(),
        exit_journal.into(),
    ];
    args.extend(config.monitor_args.iter().map(Into::into));
    args
}

#[cfg(test)]
pub(crate) fn write_script(path: &Path, body: &str) {
    assert!(
        Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#,
                "write-script"
            ])
            .arg(path)
            .arg(format!("#!/bin/sh\n{body}\n"))
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-vivid-probe-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn script(&self, name: &str, body: &str) -> PathBuf {
            let path = self.0.join(name);
            write_script(&path, body);
            path
        }

        /// A directory holding both disk tools, and a monitor whose probe runs `body`.
        fn host(&self, body: &str) -> (VividConfig, Vec<PathBuf>) {
            for tool in DISK_TOOLS {
                self.script(tool, "exit 0");
            }
            let monitor_bin = self.script(
                "monitor",
                &format!("[ \"$*\" = --probe ] || exit 64\n{body}"),
            );
            let config = VividConfig {
                monitor_bin,
                monitor_args: Vec::new(),
            };
            (config, vec![self.0.join("absent"), self.0.clone()])
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_host_whose_monitor_reports_kvm_runs_vivid_jobs() {
        let tmp = TempDir::new();
        let (config, dirs) = tmp.host("echo 'kvm=1 userfaultfd=0 later=1'; echo 'kvm=0'");
        assert_eq!(
            probe(&config, true, &dirs),
            Ok(VividCaps {
                partial_restore: false
            })
        );

        let (config, dirs) = tmp.host("echo 'userfaultfd=1 kvm=1'");
        assert_eq!(
            probe(&config, true, &dirs),
            Ok(VividCaps {
                partial_restore: true
            })
        );
    }

    #[test]
    fn a_host_that_cannot_run_the_monitor_says_why() {
        let tmp = TempDir::new();
        let (config, dirs) = tmp.host("echo 'kvm=1 userfaultfd=1'");
        let why = |r: Result<VividCaps, String>| r.expect_err("must not advertise");

        assert!(why(probe(&config, false, &dirs)).contains("/dev/kvm"));
        assert!(why(probe(&config, true, &[])).contains("mke2fs"));
        fs::remove_file(tmp.0.join("debugfs")).unwrap();
        assert!(why(probe(&config, true, &dirs)).contains("debugfs"));

        for (body, expected) in [
            ("echo 'kvm=1'; exit 3", "ended with"),
            ("echo 'kvm=0 userfaultfd=1'", "kvm=1"),
            ("echo 'nokvm=1 kvm=10 kvm'", "kvm=1"),
            ("exit 0", "empty probe line"),
        ] {
            let (config, dirs) = tmp.host(body);
            let said = why(probe(&config, true, &dirs));
            assert!(said.contains(expected), "{body}: {said}");
        }

        let (mut config, dirs) = tmp.host("echo 'kvm=1'");
        let hangs = tmp.script("hangs", "exec sleep 30");
        let said = run_probe(&hangs, Duration::from_millis(100)).unwrap_err();
        assert!(said.contains("did not finish"), "{said}");
        config.monitor_bin = tmp.0.join("absent");
        assert!(why(probe(&config, true, &dirs)).contains("did not start"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_vivid_probe_obeys_the_deadline_with_inherited_stdout() {
        use rustix::process::{Pid, WaitOptions, set_child_subreaper, wait};
        const HELPER: &str = "RVISOR_VIVID_INHERITED_STDOUT_TEST";
        if std::env::var_os(HELPER).is_none() {
            let name = thread::current().name().unwrap().to_owned();
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }
        // Adopt the probe's orphaned writers in this isolated test process.
        set_child_subreaper(Some(Pid::INIT)).unwrap();
        struct ReapWriters;
        impl Drop for ReapWriters {
            fn drop(&mut self) {
                while matches!(
                    wait(WaitOptions::empty()),
                    Ok(_) | Err(rustix::io::Errno::INTR)
                ) {}
            }
        }
        let _reap = ReapWriters;
        let tmp = TempDir::new();
        let timeout = Duration::from_millis(200);
        let script = tmp.script("silent", "sleep 1 &");
        let start = Instant::now();
        let err = run_probe(&script, timeout).unwrap_err();
        assert!(err.contains("empty probe line"), "{err}");
        assert!(start.elapsed() < Duration::from_millis(750));

        let script = tmp.script("ready", "echo kvm=1; sleep 1 &");
        assert_eq!(run_probe(&script, timeout).unwrap(), "kvm=1");

        // Once the probe has returned, nothing of the worker's reads its output: a process
        // it left behind finds the other end closed.
        let told = tmp.0.join("told");
        let late = format!(
            "(trap '' PIPE; sleep 0.3; if echo late 2>/dev/null; then r=read; else r=closed; fi
echo $r > '{0}.tmp'; mv '{0}.tmp' '{0}') &
echo kvm=1",
            told.display()
        );
        let script = tmp.script("late", &late);
        assert_eq!(run_probe(&script, timeout).unwrap(), "kvm=1");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !told.exists() {
            assert!(Instant::now() < deadline, "the late writer did not report");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(&told).unwrap().trim(), "closed");
    }

    #[test]
    fn a_vivid_probe_drains_large_and_non_utf8_trailing_output() {
        let tmp = TempDir::new();
        // More than a socket buffer holds, so the probe exits only if the tail is read.
        for tail in [
            "dd if=/dev/zero bs=1048576 count=64 2>/dev/null",
            r"printf '\377'",
        ] {
            let (config, dirs) = tmp.host(&format!("echo kvm=1; {tail}"));
            assert!(probe(&config, true, &dirs).is_ok());
        }
    }

    #[test]
    fn a_vivid_probe_bounds_the_first_line() {
        let tmp = TempDir::new();
        let padded = format!("kvm=1{}", " ".repeat(4091));
        let script = tmp.script("monitor", &format!("echo '{padded}'"));
        assert_eq!(run_probe(&script, PROBE_TIMEOUT).unwrap(), padded);
        let script = tmp.script("monitor", &format!("echo '{padded}x'"));
        assert!(
            run_probe(&script, PROBE_TIMEOUT)
                .unwrap_err()
                .contains("4096")
        );
    }

    #[test]
    fn vivid_disk_tools_must_be_executable() {
        let tmp = TempDir::new();
        let (config, dirs) = tmp.host("echo kvm=1");
        let debugfs = tmp.0.join("debugfs");
        fs::set_permissions(&debugfs, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(probe(&config, true, &dirs).unwrap_err().contains("debugfs"));

        // An execute bit for another class is not one for the owner. Root runs it anyway,
        // so the expectation is whether this process can.
        #[cfg(target_os = "linux")]
        {
            fs::set_permissions(&debugfs, fs::Permissions::from_mode(0o601)).unwrap();
            let runs = Command::new(&debugfs).status().is_ok();
            assert_eq!(probe(&config, true, &dirs).is_ok(), runs);
        }
    }

    #[test]
    fn a_worker_advertises_what_the_probe_found_and_keeps_the_monitor_only_then() {
        let tmp = TempDir::new();
        let mut host = crate::probe::probe_host(&crate::probe::ProbeOptions {
            reclaimable: false,
            reclaim_notice_ms: 0,
            warden_bin: tmp.0.join("no-warden"),
        });
        assert!(!host.vivid && !host.vivid_partial_restore);
        assert_eq!(advertise(None, &mut host, &[]), None);

        host.has_kvm = false;
        let (config, dirs) = tmp.host("echo 'kvm=1 userfaultfd=1'");
        assert_eq!(advertise(Some(config.clone()), &mut host, &dirs), None);
        assert!(!host.vivid && !host.vivid_partial_restore);

        host.has_kvm = true;
        assert_eq!(
            advertise(Some(config.clone()), &mut host, &dirs),
            Some(config)
        );
        assert!(host.vivid && host.vivid_partial_restore);

        let (config, dirs) = tmp.host("echo 'kvm=1'");
        let mut host = HostProbe {
            vivid: false,
            vivid_partial_restore: false,
            ..host
        };
        assert_eq!(advertise(Some(config), &mut host, &dirs), None);
        assert!(host.vivid && !host.vivid_partial_restore);
    }

    #[test]
    fn the_monitor_gets_its_own_command_line() {
        let config = VividConfig {
            monitor_bin: "/opt/monitor".into(),
            monitor_args: vec!["--kernel=/boot/k".into(), "--vcpus".into(), "2".into()],
        };
        let args = monitor_args(
            &config,
            Path::new("/run/j.d"),
            Path::new("/run/j.sock"),
            Path::new("/run/j.exit"),
        );
        assert_eq!(
            args,
            [
                "--job-dir",
                "/run/j.d",
                "--control-socket",
                "/run/j.sock",
                "--exit-journal",
                "/run/j.exit",
                "--kernel=/boot/k",
                "--vcpus",
                "2",
            ]
        );
    }
}
