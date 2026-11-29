#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! A stock `ubuntu:24.04` userland under the warden: dynamically linked glibc
//! `bash -lc` runs `ubuntu/script.sh` from the unmodified root filesystem and
//! prints what the same script prints in `docker run ubuntu:24.04`
//! (`ubuntu/expected.txt`, checked against docker by the second test).
//!
//! The root is `RVISOR_UBUNTU_ROOTFS` (an export of `IMAGE`), else `IMAGE` exported
//! once with docker into `target/fixtures/`. Without either the tests print `SKIP`
//! and pass. Devex's `cargo xtask fixtures --ubuntu` tree is Canonical's
//! `ubuntu-base` tarball, a different image (apt 2.8.3, no `/etc/mtab`, setuid
//! bits dropped by the unprivileged unpack), so `expected.txt` does not describe it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

const IMAGE: &str =
    "ubuntu:24.04@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b";
const SCRIPT: &str = include_str!("ubuntu/script.sh");
const EXPECTED: &str = include_str!("ubuntu/expected.txt");
const EXIT: i32 = 9;
const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Sections of `script.sh` whose output still differs from Linux, and why.
const KNOWN_GAPS: &[(&str, &str)] = &[
    (
        "redirects",
        "/dev/stdout and /dev/fd/1 reach /proc/self/fd/1, which cannot reopen the console fd yet",
    ),
    (
        "ownership",
        "a host directory unpacked without privilege records no groups such as shadow or mail",
    ),
    (
        "proc status",
        "/proc/<pid>/status Name is not set for forked and exec'd processes",
    ),
    ("proc maps", "/proc/<pid>/maps lists no mappings"),
    (
        "proc self auxv",
        "/proc/<pid>/auxv is recorded for init only, not on fork or exec",
    ),
];

fn docker_usable() -> bool {
    Command::new("timeout")
        .args(["30", "docker", "info"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd:?}: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Unpacks `IMAGE`'s file system into `dest` (`/dev` left out: the warden mounts its own).
fn export_with_docker(dest: &Path) -> Result<(), String> {
    let id = run(Command::new("timeout").args(["600", "docker", "create", IMAGE, "/bin/true"]))?;
    let tmp = dest.with_extension(format!("tmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let unpacked = run(Command::new("timeout")
        .args([
            "300",
            "sh",
            "-c",
            r#"docker export "$1" | tar -xp -C "$2" --exclude='dev/*'"#,
        ])
        .args(["sh", &id])
        .arg(&tmp));
    let _ = run(Command::new("timeout").args(["60", "docker", "rm", &id]));
    unpacked?;
    match std::fs::rename(&tmp, dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.is_dir() => {
            let _ = std::fs::remove_dir_all(&tmp);
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn ubuntu_root() -> Option<PathBuf> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| {
        if let Some(dir) = std::env::var_os("RVISOR_UBUNTU_ROOTFS") {
            return Some(PathBuf::from(dir));
        }
        let digest = &IMAGE[IMAGE.len() - 64..][..12];
        let dest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(format!("ubuntu-24.04-{digest}"));
        if dest.join("usr/bin/bash").is_file() {
            return Some(dest);
        }
        if !docker_usable() {
            eprintln!(
                "SKIP: no Ubuntu root: set RVISOR_UBUNTU_ROOTFS to an export of {IMAGE} or make docker usable"
            );
            return None;
        }
        match export_with_docker(&dest) {
            Ok(()) => Some(dest),
            Err(e) => {
                eprintln!("SKIP: exporting {IMAGE} with docker failed: {e}");
                None
            }
        }
    })
    .clone()
}

/// `== <name>` headers of `script.sh` to the lines printed under them.
fn sections(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut name = String::new();
    for line in text.lines() {
        if let Some(n) = line.strip_prefix("== ") {
            name = n.to_string();
            out.insert(name.clone(), String::new());
        } else {
            let body = out.entry(name.clone()).or_default();
            body.push_str(line);
            body.push('\n');
        }
    }
    out
}

#[test]
fn ubuntu_bash_script_matches_linux() {
    let Some(root) = ubuntu_root() else { return };
    let out = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&out);
    set_console_sink(Some(Arc::new(move |b: &[u8]| {
        sink.lock().unwrap().extend_from_slice(b)
    })));
    let boot = ResolvedColdBoot {
        elf_bytes: Vec::new(),
        argv: vec![
            b"/bin/bash".to_vec(),
            b"-lc".to_vec(),
            SCRIPT.as_bytes().to_vec(),
        ],
        envp: vec![PATH.as_bytes().to_vec(), b"HOME=/root".to_vec()],
        execfn: b"/bin/bash".to_vec(),
    };
    let fs = SandboxFsConfig::with_root(RootSource::HostDir(root));
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs).expect("launch bash");
    let done = sandbox
        .recv_completion_timeout(Duration::from_secs(300))
        .expect("bash finished within 300 s");
    set_console_sink(None);
    let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();

    let (want, got) = (sections(EXPECTED), sections(&text));
    let mut failed = Vec::new();
    for (name, body) in &want {
        let same = got.get(name) == Some(body);
        match KNOWN_GAPS.iter().find(|(gap, _)| gap == name) {
            Some((_, cause)) if same => {
                eprintln!(
                    "KNOWN GAP NOW PASSES: section `{name}` ({cause}): drop it from KNOWN_GAPS"
                )
            }
            Some((_, cause)) => eprintln!("KNOWN GAP: section `{name}`: {cause}"),
            None if !same => failed.push(name.as_str()),
            None => {}
        }
    }
    assert!(
        failed.is_empty(),
        "sections {failed:?} differ; full output:\n{text}"
    );
    assert_eq!(
        done.result.expect("run loop ok"),
        TaskExit::GroupExited(EXIT),
        "{text}"
    );
    assert_eq!(done.live_frames_after_teardown, 0);
}

/// `expected.txt` is what Linux prints: the same script in the same image under docker.
#[test]
fn ubuntu_expected_output_is_linux() {
    if !docker_usable() {
        eprintln!("SKIP: docker is not usable, so expected.txt is not re-checked against Linux");
        return;
    }
    let out = Command::new("timeout")
        .args(["300", "docker", "run", "--rm", IMAGE, "bash", "-lc", SCRIPT])
        .output()
        .expect("docker run");
    assert_eq!(out.status.code(), Some(EXIT), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
}
