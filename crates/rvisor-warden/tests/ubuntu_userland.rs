#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! A stock Ubuntu 24.04 userland under the warden: dynamically linked glibc
//! `bash -lc` runs `ubuntu/script.sh` from the pinned `ubuntu-base` root of
//! `cargo xtask fixtures --ubuntu` and prints `ubuntu/expected.txt`, which the
//! second test re-checks against the same tarball imported into docker.
//!
//! The root is `RVISOR_UBUNTU_ROOTFS`, else `$RVISOR_UBUNTU_FIXTURE_DIR/ubuntu-rootfs`,
//! else the fixture's default place under `target/fixtures/`; without one the tests
//! print `SKIP` and pass. `expected.txt` was recorded on x86-64; on arm64 the
//! sections are compared and reported but only exit status and teardown are asserted.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

const SCRIPT: &str = include_str!("ubuntu/script.sh");
const EXPECTED: &str = include_str!("ubuntu/expected.txt");
const EXIT: i32 = 9;
const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const ASSERT_SECTIONS: bool = cfg!(target_arch = "x86_64");

/// Sections of `script.sh` whose output still differs from Linux, and why.
const KNOWN_GAPS: &[(&str, &str)] = &[
    (
        "redirects",
        "/dev/stdout and /dev/fd/1 reach /proc/self/fd/1, which cannot reopen the console fd yet",
    ),
    (
        "ownership",
        "the fixture is unpacked without privilege: no shadow/mail/staff groups, setuid bits cleared",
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

/// `target/fixtures/<arch>-linux-gnu/`, where `cargo xtask fixtures --ubuntu` installs.
fn fixture_dir() -> PathBuf {
    match std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(format!("{}-linux-gnu", std::env::consts::ARCH)),
    }
}

/// A root that is configured but missing fails the test; only an unconfigured one skips.
fn ubuntu_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RVISOR_UBUNTU_ROOTFS") {
        let dir = PathBuf::from(dir);
        assert!(
            dir.join("bin/bash").exists(),
            "RVISOR_UBUNTU_ROOTFS={} has no /bin/bash",
            dir.display()
        );
        return Some(dir);
    }
    let dir = fixture_dir();
    if dir.join("ubuntu-rootfs.sha256").is_file() {
        return Some(dir.join("ubuntu-rootfs"));
    }
    assert!(
        std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR").is_none(),
        "RVISOR_UBUNTU_FIXTURE_DIR={} has no unpacked Ubuntu root",
        dir.display()
    );
    eprintln!(
        "SKIP: no Ubuntu root in {}: run `cargo xtask fixtures --ubuntu` or set RVISOR_UBUNTU_ROOTFS",
        dir.display()
    );
    None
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
    if ASSERT_SECTIONS {
        assert!(
            failed.is_empty(),
            "sections {failed:?} differ; full output:\n{text}"
        );
    } else if !failed.is_empty() {
        eprintln!("NOT ASSERTED on this arch: sections {failed:?} differ; full output:\n{text}");
    }
    assert_eq!(
        done.result.expect("run loop ok"),
        TaskExit::GroupExited(EXIT),
        "{text}"
    );
    assert_eq!(done.live_frames_after_teardown, 0);
}

fn docker(args: &[&str]) -> Option<std::process::Output> {
    Command::new("timeout")
        .arg("300")
        .arg("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()
}

/// `expected.txt` is what Linux prints: the same script in the fixture's tarball
/// imported into docker, without the two files docker adds (`/.dockerenv`, `/etc/mtab`).
#[test]
fn ubuntu_expected_output_is_linux() {
    let dir = fixture_dir();
    let (tarball, stamp) = (
        dir.join("ubuntu-base.tar.gz"),
        dir.join("ubuntu-rootfs.sha256"),
    );
    let Ok(sha) = std::fs::read_to_string(&stamp) else {
        assert!(
            std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR").is_none(),
            "RVISOR_UBUNTU_FIXTURE_DIR={} has no {}",
            dir.display(),
            stamp.display()
        );
        eprintln!(
            "SKIP: {} missing: run `cargo xtask fixtures --ubuntu`",
            stamp.display()
        );
        return;
    };
    if !docker(&["info"]).is_some_and(|o| o.status.success()) {
        eprintln!("SKIP: docker is not usable, so expected.txt is not re-checked against Linux");
        return;
    }
    let image = format!("rvisor-ubuntu-base:{}", &sha.trim()[..12]);
    if !docker(&["image", "inspect", &image]).is_some_and(|o| o.status.success()) {
        let tar = tarball.to_str().expect("utf-8 fixture path");
        let imported = docker(&["import", tar, &image]).expect("docker import");
        assert!(imported.status.success(), "{imported:?}");
    }
    let out = docker(&[
        "run",
        "--rm",
        &image,
        "bash",
        "-c",
        r#"rm -f /.dockerenv /etc/mtab; exec bash -lc "$0""#,
        SCRIPT,
    ])
    .expect("docker run");
    assert_eq!(out.status.code(), Some(EXIT), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    if ASSERT_SECTIONS {
        assert_eq!(text, EXPECTED);
    } else if text != EXPECTED {
        eprintln!("NOT ASSERTED on this arch: native output differs from expected.txt:\n{text}");
    }
}
