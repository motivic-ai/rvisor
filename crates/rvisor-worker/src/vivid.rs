//! What the worker knows about the `vivid` runtime: whether this host can run the monitor,
//! and the monitor's command line. Device and ioctl knowledge stays in the monitor.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::HostProbe;

use crate::cli::VividConfig;

/// Host tools a Vivid job's writable root disk is made and read with.
const DISK_TOOLS: [&str; 2] = ["mke2fs", "debugfs"];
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
        if !tool_dirs.iter().any(|dir| dir.join(tool).is_file()) {
            return Err(format!("`{tool}` is not on PATH"));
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

/// The monitor to run Vivid jobs with, if this host can: `host` then advertises the runtime.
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
            Some(config)
        }
        Err(why) => {
            eprintln!("rvisor-worker: this worker will not run vivid jobs: {why}");
            None
        }
    }
}

fn run_probe(monitor_bin: &Path, timeout: Duration) -> Result<String, String> {
    let name = monitor_bin.display();
    let mut child = Command::new(monitor_bin)
        .arg("--probe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|err| format!("`{name} --probe` did not start: {err}"))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("`{name} --probe` did not finish in {timeout:?}"));
            }
            Err(err) => return Err(format!("`{name} --probe`: {err}")),
        }
    };
    if !status.success() {
        return Err(format!("`{name} --probe` ended with {status}"));
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_string(&mut out)
            .map_err(|err| format!("`{name} --probe`: {err}"))?;
    }
    Ok(out.lines().next().unwrap_or_default().to_owned())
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

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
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
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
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
            ("exit 0", "kvm=1"),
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
        assert!(advertise(Some(config), &mut host, &dirs).is_some());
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
