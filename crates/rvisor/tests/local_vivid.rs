#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rvisor::local::{DEFAULT_GUEST, LocalMode, LocalStack, LocalUpOptions, WorkerKind};
use rvisor_sdk::{
    Client, ClientConfig, CreateSandboxRequest, ExecRequest, JobId, JobRuntime, WaitOptions,
};

const TEST: &str = "local_vivid_create_exec_terminate";

#[cfg(target_arch = "aarch64")]
const VIVID_FIXTURE_SUBDIR: &str = "arm64-vivid";
#[cfg(not(target_arch = "aarch64"))]
const VIVID_FIXTURE_SUBDIR: &str = "x86_64-vivid";

#[cfg(target_arch = "aarch64")]
const VIVID_KERNEL_NAME: &str = "Image";
#[cfg(not(target_arch = "aarch64"))]
const VIVID_KERNEL_NAME: &str = "vmlinux";

#[cfg(target_arch = "aarch64")]
const UBUNTU_FIXTURE_SUBDIR: &str = "aarch64-linux-gnu";
#[cfg(not(target_arch = "aarch64"))]
const UBUNTU_FIXTURE_SUBDIR: &str = "x86_64-linux-gnu";

#[cfg(target_arch = "aarch64")]
const MUSL_FIXTURE_ARCH: (&str, &str) = ("RVISOR_FIXTURES_DIR", "aarch64-linux-musl");
#[cfg(not(target_arch = "aarch64"))]
const MUSL_FIXTURE_ARCH: (&str, &str) = ("RVISOR_X86_64_FIXTURES_DIR", "x86_64-linux-musl");

struct Guest<'a>(&'a Client, Option<JobId>);

impl Guest<'_> {
    fn stop(&mut self) -> rvisor_sdk::Result<Option<rvisor_sdk::SandboxInfo>> {
        let Some(job) = self.1 else {
            return Ok(None);
        };
        self.0.terminate_sandbox(job, Some(5_000))?;
        let info = self.0.wait_for_exit(
            job,
            WaitOptions {
                timeout: Some(Duration::from_secs(30)),
                ..Default::default()
            },
        )?;
        self.1 = None;
        Ok(Some(info))
    }
}

impl Drop for Guest<'_> {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn skip_or_fail(reason: &str) {
    assert!(
        env::var("RVISOR_REQUIRE_LOCAL_VIVID").as_deref() != Ok("1"),
        "{TEST}: required prerequisite missing ({reason})"
    );
    eprintln!("{TEST}: skipped ({reason})");
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn find_disk_tool(name: &str) -> Option<PathBuf> {
    let is_exec = |p: &Path| {
        p.is_file() && fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    };
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if is_exec(&candidate) {
                return Some(candidate);
            }
        }
    }
    for dir in ["/usr/sbin", "/sbin"] {
        let candidate = Path::new(dir).join(name);
        if is_exec(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn probe_monitor(monitor_bin: &Path) -> Result<(), String> {
    let output = Command::new(monitor_bin)
        .arg("--probe")
        .output()
        .map_err(|e| format!("failed to run `{} --probe`: {e}", monitor_bin.display()))?;
    if !output.status.success() {
        return Err(format!(
            "`{} --probe` exited with {}: {}",
            monitor_bin.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let words: Vec<&str> = line.split_whitespace().collect();
    for required in ["kvm=1", "userfaultfd=1", "overlay=1", "agent=1"] {
        if !words.contains(&required) {
            return Err(format!(
                "monitor probe missing `{required}` (got `{}`)",
                line.trim()
            ));
        }
    }
    Ok(())
}

fn find_vivid_fixture(bin_dir: &Path) -> Option<PathBuf> {
    let candidates = env::var_os("RVISOR_VIVID_FIXTURE")
        .map(PathBuf::from)
        .into_iter()
        .chain(
            bin_dir
                .parent()
                .map(|t| t.join("fixtures").join(VIVID_FIXTURE_SUBDIR)),
        )
        .chain(std::iter::once(
            workspace_root()
                .join("target")
                .join("fixtures")
                .join(VIVID_FIXTURE_SUBDIR),
        ));
    candidates
        .into_iter()
        .find(|dir| dir.join(VIVID_KERNEL_NAME).is_file() && dir.join("initrd.cpio").is_file())
}

fn find_ubuntu_tarball(bin_dir: &Path) -> Option<PathBuf> {
    let candidates = env::var_os("RVISOR_UBUNTU_FIXTURE_DIR")
        .map(|d| PathBuf::from(d).join("ubuntu-base.tar.gz"))
        .into_iter()
        .chain(bin_dir.parent().map(|t| {
            t.join("fixtures")
                .join(UBUNTU_FIXTURE_SUBDIR)
                .join("ubuntu-base.tar.gz")
        }))
        .chain(std::iter::once(
            workspace_root()
                .join("target")
                .join("fixtures")
                .join(UBUNTU_FIXTURE_SUBDIR)
                .join("ubuntu-base.tar.gz"),
        ));
    candidates.into_iter().find(|p| p.is_file())
}

fn find_musl_fixtures(bin_dir: &Path) -> Option<PathBuf> {
    let (env_var, subdir) = MUSL_FIXTURE_ARCH;
    let candidates = env::var_os(env_var)
        .map(PathBuf::from)
        .into_iter()
        .chain(bin_dir.parent().map(|t| t.join("fixtures").join(subdir)))
        .chain(std::iter::once(
            workspace_root()
                .join("target")
                .join("fixtures")
                .join(subdir),
        ));
    candidates
        .into_iter()
        .find(|dir| dir.join(DEFAULT_GUEST).is_file())
}

#[test]
fn local_vivid_create_exec_terminate() {
    let cli = Path::new(env!("CARGO_BIN_EXE_rvisor"));
    let bin_dir = cli.parent().expect("rvisor bin dir");

    for name in [
        "rvisor-infra-api",
        "rvisor-infra-scheduler",
        "rvisor-worker",
        "rvisor-warden",
    ] {
        if !bin_dir.join(name).is_file() {
            return skip_or_fail(&format!("missing `{name}` in {}", bin_dir.display()));
        }
    }

    let monitor_bin = env::var_os("RVISOR_VIVID_MONITOR")
        .map(PathBuf::from)
        .unwrap_or_else(|| bin_dir.join("rvisor-vivid-monitor"));
    if !monitor_bin.is_file() {
        return skip_or_fail(&format!(
            "missing `rvisor-vivid-monitor` at {}",
            monitor_bin.display()
        ));
    }

    if let Err(reason) = probe_monitor(&monitor_bin) {
        return skip_or_fail(&reason);
    }

    for tool in ["mke2fs", "debugfs"] {
        if find_disk_tool(tool).is_none() {
            return skip_or_fail(&format!("missing `{tool}` on PATH / /usr/sbin / /sbin"));
        }
    }

    let Some(fixture_dir) = find_vivid_fixture(bin_dir) else {
        return skip_or_fail(&format!(
            "missing Vivid fixture `{VIVID_FIXTURE_SUBDIR}` with `{VIVID_KERNEL_NAME}` and `initrd.cpio`"
        ));
    };

    let Some(ubuntu_tarball) = find_ubuntu_tarball(bin_dir) else {
        return skip_or_fail(&format!(
            "missing Ubuntu fixture tarball `{UBUNTU_FIXTURE_SUBDIR}/ubuntu-base.tar.gz`"
        ));
    };

    let Some(musl_fixtures) = find_musl_fixtures(bin_dir) else {
        return skip_or_fail(&format!(
            "missing musl gate fixture `{DEFAULT_GUEST}` in `{}`",
            MUSL_FIXTURE_ARCH.1
        ));
    };

    let mut stack = LocalStack::start(&LocalUpOptions {
        mode: LocalMode::Real,
        worker: WorkerKind::Warden,
        bin_dir: Some(bin_dir.to_path_buf()),
        fixtures_dir: Some(musl_fixtures),
        shell: true,
        ubuntu_tarball: Some(ubuntu_tarball),
        vivid: true,
        vivid_fixture: Some(fixture_dir),
        vivid_monitor_bin: Some(monitor_bin),
        vivid_upper_mib: Some(128),
        startup_timeout: Duration::from_secs(45),
        ..LocalUpOptions::default()
    })
    .expect("start local stack with --vivid");

    let client = Client::new(
        ClientConfig::new(stack.api_url()).with_request_timeout(Duration::from_secs(30)),
    )
    .expect("create rvisor SDK client");

    let created = client
        .create_sandbox(
            &CreateSandboxRequest::new()
                .with_runtime(JobRuntime::Vivid)
                .with_image("ubuntu")
                .with_wait_ready(true),
        )
        .expect("create vivid sandbox");
    let job_id = created.job_id;
    let mut guest = Guest(&client, Some(job_id));

    let info = client.get_sandbox(job_id).expect("get vivid sandbox");
    assert_eq!(
        info.runtime,
        Some(JobRuntime::Vivid),
        "expected JobRuntime::Vivid, got {:?}",
        info.runtime
    );

    let exec = client
        .exec_sandbox(
            job_id,
            &ExecRequest::new(["/bin/sh", "-c", "echo vivid-e2e-ok && uname -s"])
                .with_timeout_ms(15_000),
        )
        .expect("exec in vivid sandbox");
    assert_eq!(
        exec.exit_code, 0,
        "exec failed (exit_code={}): stdout={:?} stderr={:?}",
        exec.exit_code, exec.stdout, exec.stderr
    );
    assert!(
        exec.stdout.contains("vivid-e2e-ok"),
        "expected `vivid-e2e-ok` in stdout, got {:?}",
        exec.stdout
    );
    assert!(
        exec.stdout.contains("Linux"),
        "expected `Linux` in stdout, got {:?}",
        exec.stdout
    );

    let final_info = guest
        .stop()
        .expect("terminate vivid sandbox")
        .expect("sandbox info after terminate");
    assert!(
        final_info.is_terminal(),
        "expected terminal state after terminate, got state={}",
        final_info.state
    );

    stack.stop();
    println!("RAN {TEST} job={job_id} runtime=vivid");
}
