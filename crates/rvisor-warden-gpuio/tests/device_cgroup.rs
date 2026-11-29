#![cfg(target_os = "linux")]

//! Spawns probe children inside a confined device cgroup and checks what the kernel lets
//! them open or `mknod`. Needs root (or a delegated writable cgroup and `CAP_SYS_ADMIN` for
//! `bpf(2)`); without it each test prints why and returns, unless `RVISOR_DEVCG_REQUIRE=1`
//! turns that skip into a failure.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use rvisor_warden_gpuio::{
    ACCESS_MKNOD, ACCESS_READ, ACCESS_WRITE, DeviceCgroup, DeviceRule, current_cgroup_dir,
};

const PROBE_ENV: &str = "RVISOR_DEVCG_PROBE";
const REQUIRE_ENV: &str = "RVISOR_DEVCG_REQUIRE";
const RW: u32 = ACCESS_READ | ACCESS_WRITE;
const NULL: (u32, u32) = (1, 3);
const ZERO: (u32, u32) = (1, 5);

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn unique(tag: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("rvisor-devcg-{tag}-{}-{n}", std::process::id())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(unique("tmp"));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn skip(why: String) {
    if std::env::var_os(REQUIRE_ENV).is_some_and(|v| v == "1") {
        panic!("{REQUIRE_ENV}=1 but {why}");
    }
    eprintln!("skipping: {why}");
}

fn confined(rules: &[DeviceRule]) -> Option<DeviceCgroup> {
    let parent = match current_cgroup_dir() {
        Ok(p) => p,
        Err(err) => {
            skip(format!("cannot find own cgroup v2 directory: {err}"));
            return None;
        }
    };
    match DeviceCgroup::create(&parent, &unique("test"), rules) {
        Ok(cg) => Some(cg),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::ReadOnlyFilesystem
                    | io::ErrorKind::Unsupported
            ) =>
        {
            skip(format!(
                "device cgroup confinement needs root or cgroup delegation \
                 (creating under {}: {err})",
                parent.display()
            ));
            None
        }
        Err(err) => panic!("DeviceCgroup::create failed: {err}"),
    }
}

/// Runs `ops` in a child confined to `cg` and returns one errno per op (0 for success).
fn probe(cg: &DeviceCgroup, ops: &[String]) -> Vec<i32> {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "probe_child", "--nocapture", "--test-threads=1"])
        .env(PROBE_ENV, ops.join(";"))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    cg.confine(&mut cmd).unwrap();
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "probe child failed: {:?}", out.status);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let results: Vec<i32> = stdout
        .lines()
        .filter_map(|l| l.split_once("PROBE ").map(|(_, v)| v))
        .map(|v| v.parse().unwrap())
        .collect();
    assert_eq!(results.len(), ops.len(), "probe output: {stdout}");
    results
}

fn open(mode: &str, path: &str) -> String {
    format!("open {mode} {path}")
}

fn mknod(path: &Path, (major, minor): (u32, u32)) -> String {
    format!("mknod {major} {minor} {}", path.display())
}

fn run_op(op: &str) -> io::Result<()> {
    let mut words = op.splitn(4, ' ');
    match words.next() {
        Some("open") => {
            let mode = words.next().unwrap();
            OpenOptions::new()
                .read(mode.contains('r'))
                .write(mode.contains('w'))
                .open(words.next().unwrap())
                .map(drop)
        }
        Some("mknod") => {
            let major: u32 = words.next().unwrap().parse().unwrap();
            let minor: u32 = words.next().unwrap().parse().unwrap();
            let path = CString::new(Path::new(words.next().unwrap()).as_os_str().as_bytes())?;
            let dev = libc::makedev(major, minor);
            // SAFETY: `path` is a valid NUL-terminated string.
            if unsafe { libc::mknod(path.as_ptr(), libc::S_IFCHR | 0o600, dev) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
        _ => panic!("unknown probe op `{op}`"),
    }
}

fn on_nodev_mount(path: &Path) -> bool {
    let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `cpath` is NUL-terminated and `st` is writable storage for `statvfs`.
    assert_eq!(unsafe { libc::statvfs(cpath.as_ptr(), st.as_mut_ptr()) }, 0);
    // SAFETY: `statvfs` succeeded and initialised `st`.
    unsafe { st.assume_init() }.f_flag & libc::ST_NODEV != 0
}

#[test]
fn probe_child() {
    let Ok(script) = std::env::var(PROBE_ENV) else {
        return;
    };
    for op in script.split(';') {
        let errno = run_op(op)
            .err()
            .map_or(0, |e| e.raw_os_error().unwrap_or(-1));
        println!("PROBE {errno}");
    }
}

#[test]
fn null_only_cgroup_denies_zero_with_eperm() {
    let Some(cg) = confined(&[DeviceRule::char(NULL.0, NULL.1, RW)]) else {
        return;
    };
    let got = probe(
        &cg,
        &[
            open("rw", "/dev/null"),
            open("r", "/dev/zero"),
            open("w", "/dev/zero"),
        ],
    );
    assert_eq!(got, [0, libc::EPERM, libc::EPERM]);
}

#[test]
fn empty_allowlist_denies_every_device() {
    let Some(cg) = confined(&[]) else {
        return;
    };
    let got = probe(&cg, &[open("r", "/dev/null"), open("r", "/dev/zero")]);
    assert_eq!(got, [libc::EPERM, libc::EPERM]);
}

#[test]
fn access_bits_are_enforced() {
    let Some(cg) = confined(&[
        DeviceRule::char(ZERO.0, ZERO.1, ACCESS_READ),
        DeviceRule::char(NULL.0, NULL.1, ACCESS_WRITE),
    ]) else {
        return;
    };
    let got = probe(
        &cg,
        &[
            open("r", "/dev/zero"),
            open("w", "/dev/zero"),
            open("rw", "/dev/zero"),
            open("w", "/dev/null"),
            open("r", "/dev/null"),
        ],
    );
    assert_eq!(got, [0, libc::EPERM, libc::EPERM, 0, libc::EPERM]);
}

#[test]
fn wildcard_major_matches_any_major() {
    let Some(cg) = confined(&[DeviceRule {
        major: None,
        minor: Some(NULL.1),
        access: RW,
    }]) else {
        return;
    };
    // `/dev/null` is 1:3, `/dev/zero` is 1:5, `/dev/tty` is 5:0.
    let got = probe(
        &cg,
        &[
            open("rw", "/dev/null"),
            open("r", "/dev/zero"),
            open("r", "/dev/tty"),
        ],
    );
    assert_eq!(got, [0, libc::EPERM, libc::EPERM]);
}

#[test]
fn wildcard_minor_matches_any_minor_of_its_major() {
    let Some(cg) = confined(&[DeviceRule {
        major: Some(1),
        minor: None,
        access: ACCESS_READ,
    }]) else {
        return;
    };
    let got = probe(
        &cg,
        &[
            open("r", "/dev/null"),
            open("r", "/dev/zero"),
            open("w", "/dev/null"),
            open("r", "/dev/tty"),
        ],
    );
    assert_eq!(got, [0, 0, libc::EPERM, libc::EPERM]);
}

#[test]
fn mknod_needs_the_mknod_bit() {
    let Some(cg) = confined(&[
        DeviceRule::char(NULL.0, NULL.1, RW | ACCESS_MKNOD),
        DeviceRule::char(ZERO.0, ZERO.1, RW),
    ]) else {
        return;
    };
    let dir = TempDir::new();
    let got = probe(
        &cg,
        &[
            mknod(&dir.0.join("null"), NULL),
            mknod(&dir.0.join("zero"), ZERO),
        ],
    );
    assert_eq!(got, [0, libc::EPERM]);
    if on_nodev_mount(&dir.0) {
        eprintln!("skipping open of the new node: temp dir is mounted nodev");
        return;
    }
    let got = probe(
        &cg,
        &[open("rw", &dir.0.join("null").display().to_string())],
    );
    assert_eq!(got, [0]);
}

#[test]
fn cgroup_is_removed_on_drop_and_kill_empties_it() {
    let Some(cg) = confined(&[]) else {
        return;
    };
    let path = cg.path().to_path_buf();
    let mut cmd = Command::new("sleep");
    cmd.arg("60").stdin(Stdio::null());
    cg.confine(&mut cmd).unwrap();
    let mut child = Reaped(cmd.spawn().unwrap());
    let procs = fs::read_to_string(path.join("cgroup.procs")).unwrap();
    assert_eq!(procs.trim(), child.0.id().to_string());
    cg.kill().unwrap();
    child.0.wait().unwrap();
    drop(cg);
    assert!(!path.exists(), "cgroup {} left behind", path.display());
}

#[test]
fn assigned_gpu_node_opens_and_others_are_denied() {
    use std::os::unix::fs::MetadataExt;

    let Ok(meta) = fs::metadata("/dev/dxg") else {
        eprintln!("skipping: /dev/dxg absent on this host");
        return;
    };
    let rdev = meta.rdev();
    let dxg = DeviceRule::char(libc::major(rdev), libc::minor(rdev), RW);
    let Some(cg) = confined(&[dxg]) else {
        return;
    };
    let got = probe(&cg, &[open("rw", "/dev/dxg"), open("r", "/dev/null")]);
    assert_eq!(got, [0, libc::EPERM]);
}
