//! Builder for the x86-64 Vivid virtual machine guest fixture (`cargo xtask fixtures --vivid`).
//!
//! Produces under `target/fixtures/x86_64-vivid/`:
//! - `vmlinux`: uncompressed Linux ELF kernel
//! - `bzImage`: compressed boot image of the same kernel
//! - `kernel.config`: full resolved `.config`
//! - `rootfs.ext4`: 64 MiB ext4 root filesystem built without root privileges
//! - `MANIFEST`: pinned kernel version and SHA-256 digests of inputs and artifacts

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{
    FixtureArch, download_pinned, run_checked, sha256_bytes, sha256_file, unique_tmp_path,
};

/// Bump whenever this builder's layout, init script, or build recipe changes.
pub(crate) const VIVID_BUILDER_VERSION: &str = "2";

/// Pinned Linux 6.1 LTS release from kernel.org (`cdn.kernel.org/pub/linux/kernel/v6.x/`).
pub(crate) const VIVID_KERNEL_VERSION: &str = "6.1.193";
const VIVID_KERNEL_ARCHIVE: &str = "linux-6.1.193.tar.xz";
const VIVID_KERNEL_URL: &str = "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.1.193.tar.xz";
/// SHA-256 from `https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc`, verified against the
/// downloaded archive.
pub(crate) const VIVID_KERNEL_SHA256: &str =
    "e47276bbbc8aa191c5421ff2f6e0da87e25073042bc242e4afb1e53ab4ddcd80";

const VIVID_CONFIG_FRAGMENT_REL: &str = "fixtures/vivid/x86_64.config";

const KBUILD_BUILD_USER: &str = "rvisor";
const KBUILD_BUILD_HOST: &str = "fixture";
const KBUILD_BUILD_TIMESTAMP: &str = "Mon Nov 23 00:00:00 UTC 2026";
/// Unix epoch for `2026-11-23T00:00:00Z` (Linux 6.1.193 release date).
const SOURCE_DATE_EPOCH: u64 = 1_795_392_000;

const ROOTFS_SIZE_BYTES: u64 = 64 * 1024 * 1024;
const ROOTFS_UUID: &str = "7c4b3a90-5d6e-4f10-8a2b-0123456789ab";
const ROOTFS_HASH_SEED: &str = "9a8b7c6d-5e4f-4321-89ab-fedcba987654";

const STAMP_FILE: &str = ".vivid-build-stamp";
const MANIFEST_FILE: &str = "MANIFEST";
const VIVID_LOCK_FILE: &str = ".vivid.lock";
const VIVID_KERNEL_OBJ_PREFIX: &str = "vivid-kernel-obj";
const VIVID_KERNEL_SRC_PREFIX: &str = "vivid-kernel-src";
const VIVID_ROOTFS_WORK_PREFIX: &str = "vivid-rootfs";
const VIVID_WORK_DIR_PREFIXES: [&str; 3] = [
    VIVID_KERNEL_OBJ_PREFIX,
    VIVID_KERNEL_SRC_PREFIX,
    VIVID_ROOTFS_WORK_PREFIX,
];

const KERNEL_ARTIFACTS: [&str; 3] = ["vmlinux", "bzImage", "kernel.config"];
const VIVID_ARTIFACTS: [&str; 5] = [
    "vmlinux",
    "bzImage",
    "kernel.config",
    "rootfs.ext4",
    MANIFEST_FILE,
];

const VIVID_INIT_SCRIPT: &str = r#"#!/bin/sh
# Vivid guest PID 1 init: mounts /proc, /sys, /dev, /run, and /tmp, writes
# VIVID-FIXTURE-READY if /dev/console is a character device, then checks
# vivid.exit=reboot BEFORE execing /sbin/rvisor-vivid-agent (or /bin/sh).
# Execing the agent as PID 1 intentionally panics the guest if the agent exits.
export PATH=/sbin:/bin

is_mounted() {
    while read -r _ mp _; do
        if [ "$mp" = "$1" ]; then
            return 0
        fi
    done < /proc/mounts
    return 1
}

if [ ! -e /proc/mounts ]; then
    mount -t proc proc /proc
fi
if ! is_mounted /sys; then
    mount -t sysfs sysfs /sys
fi
if ! is_mounted /dev; then
    mount -t devtmpfs devtmpfs /dev
fi
if ! is_mounted /run; then
    mount -t tmpfs tmpfs /run
fi
if ! is_mounted /tmp; then
    mount -t tmpfs tmpfs /tmp
fi

if [ -c /dev/console ]; then
    echo "VIVID-FIXTURE-READY" > /dev/console
fi

cmdline=""
if [ -r /proc/cmdline ]; then
    read -r cmdline < /proc/cmdline
fi

for tok in $cmdline; do
    if [ "$tok" = "vivid.exit=reboot" ]; then
        sync
        exec reboot -f
    fi
done

if [ -x /sbin/rvisor-vivid-agent ]; then
    exec /sbin/rvisor-vivid-agent
fi

if [ -c /dev/console ]; then
    exec /bin/sh </dev/console >/dev/console 2>&1
fi
exec /bin/sh
"#;

/// BusyBox applets symlinked in `/bin` (pointing to `busybox`).
const BUSYBOX_BIN_APPLETS: &[&str] = &[
    "sh", "ash", "mount", "umount", "cat", "echo", "ls", "sleep", "reboot", "poweroff", "halt",
    "sync", "dd", "mkdir", "stty", "ln", "rm", "cp", "mv", "chmod", "touch", "pwd", "env", "id",
    "ps", "kill", "grep", "sed", "head", "tail", "wc", "uname", "dmesg", "ip", "ifconfig", "ping",
    "true", "false", "test", "[", "df", "free", "uptime", "hostname", "date", "stat", "mktemp",
];

/// BusyBox applets also symlinked in `/sbin` (pointing to `../bin/busybox`).
const BUSYBOX_SBIN_APPLETS: &[&str] = &["reboot", "poweroff", "halt"];

pub(crate) struct VividBuildOutcome {
    pub(crate) out_dir: PathBuf,
    pub(crate) reused: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BuildStamp {
    pub(crate) kernel_inputs_sha256: String,
    pub(crate) rootfs_inputs_sha256: String,
    pub(crate) artifacts: BTreeMap<String, String>,
}

impl BuildStamp {
    pub(crate) fn to_text(&self) -> String {
        let mut out = format!(
            "kernel_inputs_sha256={}\nrootfs_inputs_sha256={}\n",
            self.kernel_inputs_sha256, self.rootfs_inputs_sha256
        );
        for name in VIVID_ARTIFACTS {
            if let Some(sha) = self.artifacts.get(name) {
                out.push_str(&format!("{name}_sha256={sha}\n"));
            }
        }
        out
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut kernel_inputs_sha256 = None;
        let mut rootfs_inputs_sha256 = None;
        let mut artifacts = BTreeMap::new();

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let (key, val) = line.split_once('=')?;
            if val.is_empty() {
                return None;
            }
            match key {
                "kernel_inputs_sha256" => kernel_inputs_sha256 = Some(val.to_owned()),
                "rootfs_inputs_sha256" => rootfs_inputs_sha256 = Some(val.to_owned()),
                _ => {
                    let name = key.strip_suffix("_sha256")?;
                    if !VIVID_ARTIFACTS.contains(&name) {
                        return None;
                    }
                    artifacts.insert(name.to_owned(), val.to_owned());
                }
            }
        }

        if VIVID_ARTIFACTS
            .iter()
            .any(|name| !artifacts.contains_key(*name))
        {
            return None;
        }

        Some(Self {
            kernel_inputs_sha256: kernel_inputs_sha256?,
            rootfs_inputs_sha256: rootfs_inputs_sha256?,
            artifacts,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ReuseDecision {
    /// Stamp inputs and every artifact's on-disk digest match.
    ReuseAll,
    /// Kernel inputs and all kernel artifacts match the stamp; rebuild rootfs, MANIFEST, and stamp.
    RebuildRootfs { reason: String },
    /// Rebuild kernel, rootfs, MANIFEST, and stamp.
    RebuildAll { reason: String },
}

pub(crate) fn decide_reuse(
    existing_stamp: Option<&BuildStamp>,
    desired_kernel_inputs: &str,
    desired_rootfs_inputs: &str,
    mut actual_digest: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<ReuseDecision, String> {
    let Some(stamp) = existing_stamp else {
        return Ok(ReuseDecision::RebuildAll {
            reason: "missing or invalid build stamp".to_owned(),
        });
    };

    if stamp.kernel_inputs_sha256 != desired_kernel_inputs {
        return Ok(ReuseDecision::RebuildAll {
            reason: "kernel inputs changed".to_owned(),
        });
    }

    for name in KERNEL_ARTIFACTS {
        if let Some(reason) = check_artifact_digest(stamp, name, &mut actual_digest)? {
            return Ok(ReuseDecision::RebuildAll { reason });
        }
    }

    if stamp.rootfs_inputs_sha256 != desired_rootfs_inputs {
        return Ok(ReuseDecision::RebuildRootfs {
            reason: "rootfs inputs changed".to_owned(),
        });
    }

    for name in ["rootfs.ext4", MANIFEST_FILE] {
        if let Some(reason) = check_artifact_digest(stamp, name, &mut actual_digest)? {
            return Ok(ReuseDecision::RebuildRootfs { reason });
        }
    }

    Ok(ReuseDecision::ReuseAll)
}

fn check_artifact_digest(
    stamp: &BuildStamp,
    name: &str,
    actual_digest: &mut impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    let Some(expected) = stamp.artifacts.get(name) else {
        return Ok(Some(format!("stamp missing digest for artifact `{name}`")));
    };
    match actual_digest(name)? {
        None => Ok(Some(format!("missing artifact `{name}`"))),
        Some(got) if got != *expected => Ok(Some(format!(
            "artifact `{name}` digest mismatch (expected {expected}, got {got})"
        ))),
        Some(_) => Ok(None),
    }
}

/// Validates that `--vivid` is requested for x86_64 on a Linux x86_64 host.
pub(crate) fn validate_vivid_arch(
    arch: FixtureArch,
    host_os: &str,
    host_arch: &str,
) -> Result<(), String> {
    match arch {
        FixtureArch::X86_64 => {}
        FixtureArch::Auto if host_arch == "x86_64" => {}
        FixtureArch::Arm64 => {
            return Err(
                "the arm64 Vivid fixture is not available yet (pass `--arch x86_64` to build the x86_64 Vivid fixture)"
                    .to_owned(),
            );
        }
        FixtureArch::All => {
            return Err(
                "the arm64 Vivid fixture is not available yet, so `--vivid` cannot be combined with `--arch all` (pass `--arch x86_64`)"
                    .to_owned(),
            );
        }
        FixtureArch::Auto if host_arch == "aarch64" => {
            return Err(
                "the arm64 Vivid fixture is not available yet (host is aarch64; pass `--arch x86_64` on an x86_64 Linux host)"
                    .to_owned(),
            );
        }
        FixtureArch::Auto => {
            return Err(format!(
                "Vivid fixture is only available for x86_64 (current host arch is `{host_arch}`; pass `--arch x86_64`)"
            ));
        }
    }
    if host_os != "linux" || host_arch != "x86_64" {
        return Err(format!(
            "building the x86_64 Vivid fixture requires a Linux x86_64 host (current host: {host_os}/{host_arch})"
        ));
    }
    Ok(())
}

fn is_config_symbol(s: &str) -> bool {
    s.strip_prefix("CONFIG_").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// Verifies every active line in `fragment` against the resolved `dot_config`:
/// - `CONFIG_X=y` must appear as `CONFIG_X=y` in `dot_config`.
/// - `# CONFIG_X is not set` must be absent or unset (no `CONFIG_X=...` line) in `dot_config`.
/// - Blank lines and other `#` comments are ignored.
/// - Any other line (such as `=m` or `=<value>`) fails so nothing is silently unchecked.
pub(crate) fn verify_config_fragment(fragment: &str, dot_config: &str) -> Result<(), Vec<String>> {
    let mut resolved: HashMap<&str, &str> = HashMap::new();
    for raw in dot_config.lines() {
        let line = raw.trim();
        if line.starts_with("CONFIG_")
            && let Some((sym, val)) = line.split_once('=')
        {
            resolved.insert(sym, val);
        }
    }

    let mut seen = HashSet::new();
    let mut problems = Vec::new();

    for raw in fragment.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sym) = line
            .strip_prefix("# ")
            .and_then(|s| s.strip_suffix(" is not set"))
            .filter(|s| is_config_symbol(s))
        {
            if seen.insert(line)
                && let Some(val) = resolved.get(sym)
            {
                problems.push(format!("{sym} (expected unset, got {sym}={val})"));
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(sym) = line.strip_suffix("=y").filter(|s| is_config_symbol(s)) {
            if seen.insert(line) && resolved.get(sym) != Some(&"y") {
                problems.push(sym.to_owned());
            }
            continue;
        }
        if seen.insert(line) {
            problems.push(format!("unsupported fragment line `{line}`"));
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

struct VividBuildLock {
    _file: File,
}

fn acquire_vivid_lock(
    lock_path: &Path,
    mut on_wait: impl FnMut(),
) -> Result<VividBuildLock, String> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    // Never truncate or unlink the lock file; flock binds to the inode.
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(|e| format!("failed to open {}: {e}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(VividBuildLock { _file: file }),
        Err(TryLockError::WouldBlock) => {
            on_wait();
            file.lock()
                .map_err(|e| format!("failed to lock {}: {e}", lock_path.display()))?;
            Ok(VividBuildLock { _file: file })
        }
        Err(TryLockError::Error(e)) => Err(format!("failed to lock {}: {e}", lock_path.display())),
    }
}

struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn build_x86_64(
    root: &Path,
    busybox_path: &Path,
    vivid_agent: Option<&Path>,
) -> Result<VividBuildOutcome, String> {
    let fixtures_dir = root.join("target").join("fixtures");
    let _lock = acquire_vivid_lock(&fixtures_dir.join(VIVID_LOCK_FILE), || {
        println!("==> waiting for another --vivid build in this checkout");
    })?;

    let fragment_path = root.join(VIVID_CONFIG_FRAGMENT_REL);
    if !fragment_path.is_file() {
        return Err(format!(
            "missing Vivid kernel configuration fragment at {}",
            fragment_path.display()
        ));
    }
    let fragment_sha256 = sha256_file(&fragment_path)?;
    let busybox_sha256 = sha256_file(busybox_path)?;

    let vivid_agent_sha256 = match vivid_agent {
        Some(path) => {
            if !path.is_file() {
                return Err(format!(
                    "`--vivid-agent` path is not a regular file: {}",
                    path.display()
                ));
            }
            Some(sha256_file(path)?)
        }
        None => None,
    };

    let kernel_inputs_sha256 = sha256_bytes(
        format!(
            "builder_version={VIVID_BUILDER_VERSION}\n\
             kernel_version={VIVID_KERNEL_VERSION}\n\
             source_archive_sha256={VIVID_KERNEL_SHA256}\n\
             config_fragment_sha256={fragment_sha256}\n"
        )
        .as_bytes(),
    )?;
    let rootfs_inputs_sha256 = sha256_bytes(
        format!(
            "builder_version={VIVID_BUILDER_VERSION}\n\
             busybox_sha256={busybox_sha256}\n\
             vivid_agent_sha256={}\n",
            vivid_agent_sha256.as_deref().unwrap_or("none")
        )
        .as_bytes(),
    )?;

    let out_dir = fixtures_dir.join("x86_64-vivid");
    let vmlinux_dst = out_dir.join("vmlinux");
    let bzimage_dst = out_dir.join("bzImage");
    let config_dst = out_dir.join("kernel.config");
    let rootfs_dst = out_dir.join("rootfs.ext4");
    let manifest_dst = out_dir.join(MANIFEST_FILE);
    let stamp_path = out_dir.join(STAMP_FILE);

    let existing_stamp = fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| BuildStamp::parse(&s));

    let decision = decide_reuse(
        existing_stamp.as_ref(),
        &kernel_inputs_sha256,
        &rootfs_inputs_sha256,
        |name| {
            let path = out_dir.join(name);
            if !is_non_empty_file(&path) {
                return Ok(None);
            }
            sha256_file(&path).map(Some)
        },
    )?;

    if decision == ReuseDecision::ReuseAll {
        return Ok(VividBuildOutcome {
            out_dir,
            reused: true,
        });
    }

    if env::consts::OS != "linux" || env::consts::ARCH != "x86_64" {
        return Err(format!(
            "building the x86_64 Vivid fixture requires a Linux x86_64 host (current host: {}/{})",
            env::consts::OS,
            env::consts::ARCH
        ));
    }

    let tools = check_host_tools()?;

    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
    let build_root = fixtures_dir.join("build");
    fs::create_dir_all(&build_root)
        .map_err(|e| format!("failed to create {}: {e}", build_root.display()))?;
    sweep_orphaned_work_dirs(&build_root)?;

    // Remove the stamp and MANIFEST before mutating anything in out_dir so an interrupted
    // or failed build can never leave an old stamp vouching for mixed or new artifacts.
    remove_if_exists(&stamp_path)?;
    remove_if_exists(&manifest_dst)?;

    match decision {
        ReuseDecision::ReuseAll => unreachable!("returned above"),
        ReuseDecision::RebuildRootfs { reason } => {
            println!(
                "==> Reusing cached Vivid Linux {VIVID_KERNEL_VERSION} kernel in {} ({reason}; rebuilding rootfs)",
                out_dir.display()
            );
        }
        ReuseDecision::RebuildAll { reason } => {
            println!("==> Rebuilding Vivid fixture: {reason}");
            build_kernel(
                root,
                &build_root,
                &fragment_path,
                &vmlinux_dst,
                &bzimage_dst,
                &config_dst,
            )?;
        }
    }

    build_rootfs(&build_root, &tools, busybox_path, vivid_agent, &rootfs_dst)?;

    let vmlinux_sha256 = sha256_file(&vmlinux_dst)?;
    let bzimage_sha256 = sha256_file(&bzimage_dst)?;
    let config_sha256 = sha256_file(&config_dst)?;
    let rootfs_sha256 = sha256_file(&rootfs_dst)?;

    let manifest_text = format_manifest(
        VIVID_KERNEL_VERSION,
        VIVID_KERNEL_SHA256,
        &fragment_sha256,
        &vmlinux_sha256,
        &bzimage_sha256,
        &config_sha256,
        &rootfs_sha256,
        vivid_agent_sha256.as_deref(),
    );
    write_file_atomic(&manifest_dst, |tmp| {
        fs::write(tmp, manifest_text.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))
    })?;
    let manifest_sha256 = sha256_file(&manifest_dst)?;

    let stamp = BuildStamp {
        kernel_inputs_sha256,
        rootfs_inputs_sha256,
        artifacts: BTreeMap::from([
            ("vmlinux".to_owned(), vmlinux_sha256),
            ("bzImage".to_owned(), bzimage_sha256),
            ("kernel.config".to_owned(), config_sha256),
            ("rootfs.ext4".to_owned(), rootfs_sha256),
            (MANIFEST_FILE.to_owned(), manifest_sha256),
        ]),
    };
    write_file_atomic(&stamp_path, |tmp| {
        fs::write(tmp, stamp.to_text().as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))
    })?;

    Ok(VividBuildOutcome {
        out_dir,
        reused: false,
    })
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn remove_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to remove {}: {e}", path.display())),
    }
}

struct HostTools {
    mke2fs: PathBuf,
    debugfs: PathBuf,
}

fn check_host_tools() -> Result<HostTools, String> {
    let mut missing: Vec<&str> = Vec::new();

    let gcc_path = find_executable("gcc", &[]);
    if gcc_path.is_none() {
        missing.push("gcc");
    }
    for tool in ["make", "flex", "bison", "bc", "xz"] {
        if find_executable(tool, &[]).is_none() {
            missing.push(tool);
        }
    }
    let mke2fs_path = find_executable("mke2fs", &["/usr/sbin", "/sbin"]);
    if mke2fs_path.is_none() {
        missing.push("mke2fs");
    }
    let debugfs_path = find_executable("debugfs", &["/usr/sbin", "/sbin"]);
    if debugfs_path.is_none() {
        missing.push("debugfs");
    }
    if !has_gelf_header(gcc_path.as_deref()) {
        missing.push("gelf.h (libelf-dev / elfutils-libelf-devel)");
    }

    if !missing.is_empty() {
        return Err(format!(
            "missing required host tools for Vivid fixture build: {}",
            missing.join(", ")
        ));
    }

    Ok(HostTools {
        mke2fs: mke2fs_path.expect("checked above"),
        debugfs: debugfs_path.expect("checked above"),
    })
}

fn find_executable(name: &str, extra_dirs: &[&str]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    for dir in extra_dirs {
        dirs.push(PathBuf::from(dir));
    }
    for dir in dirs {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

fn has_gelf_header(gcc_path: Option<&Path>) -> bool {
    for standard in ["/usr/include/gelf.h", "/usr/local/include/gelf.h"] {
        if Path::new(standard).is_file() {
            return true;
        }
    }
    let Some(gcc) = gcc_path else {
        return false;
    };
    let Ok(mut child) = Command::new(gcc)
        .args(["-E", "-x", "c", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"#include <gelf.h>\n");
    }
    child.wait().is_ok_and(|s| s.success())
}

/// Removes per-run Vivid work directories left behind by a killed run (where Drop could not run).
/// Caller must hold `VIVID_LOCK_FILE`.
fn sweep_orphaned_work_dirs(build_root: &Path) -> Result<(), String> {
    let entries = match fs::read_dir(build_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("failed to read {}: {e}", build_root.display())),
    };
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("failed to inspect {}: {e}", build_root.display()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let is_vivid_tmp = VIVID_WORK_DIR_PREFIXES.iter().any(|prefix| {
            name_str
                .strip_prefix('.')
                .and_then(|rest| rest.strip_prefix(prefix))
                .is_some_and(|rest| rest.starts_with(".tmp-"))
        });
        if is_vivid_tmp {
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(&path).map_err(|e| {
                    format!(
                        "failed to remove orphaned Vivid work dir {}: {e}",
                        path.display()
                    )
                })?;
            }
        }
    }
    Ok(())
}

fn build_kernel(
    root: &Path,
    build_root: &Path,
    fragment_path: &Path,
    vmlinux_dst: &Path,
    bzimage_dst: &Path,
    config_dst: &Path,
) -> Result<(), String> {
    let downloads_dir = root.join("target").join("fixtures").join("downloads");
    let archive_path = downloads_dir.join(VIVID_KERNEL_ARCHIVE);
    println!("==> Ensuring Linux {VIVID_KERNEL_VERSION} source archive");
    download_pinned(VIVID_KERNEL_URL, VIVID_KERNEL_SHA256, &archive_path)?;

    let (_src_guard, src_dir) = extract_kernel_source(build_root, &archive_path)?;

    let obj_dir = unique_tmp_path(&build_root.join(VIVID_KERNEL_OBJ_PREFIX));
    let _obj_guard = RemoveDirOnDrop(obj_dir.clone());
    fs::create_dir_all(&obj_dir)
        .map_err(|e| format!("failed to create {}: {e}", obj_dir.display()))?;

    println!(
        "==> Configuring Linux {VIVID_KERNEL_VERSION} (allnoconfig + {})",
        VIVID_CONFIG_FRAGMENT_REL
    );
    let mut cfg_cmd = Command::new("make");
    configure_kbuild_env(&mut cfg_cmd);
    cfg_cmd
        .arg("-C")
        .arg(&src_dir)
        .arg(format!("O={}", obj_dir.display()))
        .arg("ARCH=x86_64")
        .arg(format!("KCONFIG_ALLCONFIG={}", fragment_path.display()))
        .arg("allnoconfig");
    run_checked(&mut cfg_cmd, "configure Vivid Linux kernel (allnoconfig)")?;

    let fragment_text = fs::read_to_string(fragment_path)
        .map_err(|e| format!("failed to read {}: {e}", fragment_path.display()))?;
    let dot_config_path = obj_dir.join(".config");
    let dot_config_text = fs::read_to_string(&dot_config_path)
        .map_err(|e| format!("failed to read {}: {e}", dot_config_path.display()))?;
    if let Err(problems) = verify_config_fragment(&fragment_text, &dot_config_text) {
        return Err(format!(
            "Vivid kernel config fragment verification failed: {}",
            problems.join(", ")
        ));
    }

    let jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    println!("==> Building Linux {VIVID_KERNEL_VERSION} vmlinux and bzImage (-j{jobs})");
    let mut make_cmd = Command::new("make");
    configure_kbuild_env(&mut make_cmd);
    make_cmd
        .arg("-C")
        .arg(&src_dir)
        .arg(format!("O={}", obj_dir.display()))
        .arg("ARCH=x86_64")
        .arg(format!("-j{jobs}"))
        .arg("vmlinux")
        .arg("bzImage");
    run_checked(&mut make_cmd, "build Vivid Linux kernel (vmlinux bzImage)")?;

    for (src, dst) in [
        (obj_dir.join("vmlinux"), vmlinux_dst),
        (obj_dir.join("arch/x86/boot/bzImage"), bzimage_dst),
        (dot_config_path, config_dst),
    ] {
        write_file_atomic(dst, |tmp| {
            fs::copy(&src, tmp)
                .map(|_| ())
                .map_err(|e| format!("failed to copy {} -> {}: {e}", src.display(), tmp.display()))
        })?;
    }
    Ok(())
}

fn configure_kbuild_env(cmd: &mut Command) {
    cmd.env("KBUILD_BUILD_USER", KBUILD_BUILD_USER)
        .env("KBUILD_BUILD_HOST", KBUILD_BUILD_HOST)
        .env("KBUILD_BUILD_TIMESTAMP", KBUILD_BUILD_TIMESTAMP)
        .env("SOURCE_DATE_EPOCH", SOURCE_DATE_EPOCH.to_string());
}

fn extract_kernel_source(
    build_root: &Path,
    archive_path: &Path,
) -> Result<(RemoveDirOnDrop, PathBuf), String> {
    println!("==> Extracting Linux {VIVID_KERNEL_VERSION} source tree");
    let tmp_parent = unique_tmp_path(&build_root.join(VIVID_KERNEL_SRC_PREFIX));
    let guard = RemoveDirOnDrop(tmp_parent.clone());
    fs::create_dir_all(&tmp_parent)
        .map_err(|e| format!("failed to create {}: {e}", tmp_parent.display()))?;

    let mut tar = Command::new("tar");
    tar.arg("--no-same-owner")
        .arg("-xJf")
        .arg(archive_path)
        .arg("-C")
        .arg(&tmp_parent);
    run_checked(&mut tar, "extract Linux kernel archive")?;

    let extracted = tmp_parent.join(format!("linux-{VIVID_KERNEL_VERSION}"));
    if !extracted.is_dir() {
        return Err(format!(
            "expected extracted kernel source directory {}",
            extracted.display()
        ));
    }
    Ok((guard, extracted))
}

fn build_rootfs(
    build_root: &Path,
    tools: &HostTools,
    busybox_path: &Path,
    vivid_agent: Option<&Path>,
    rootfs_dst: &Path,
) -> Result<(), String> {
    println!("==> Building 64 MiB ext4 Vivid root filesystem");
    let work_dir = unique_tmp_path(&build_root.join(VIVID_ROOTFS_WORK_PREFIX));
    let _work_guard = RemoveDirOnDrop(work_dir.clone());
    let staging = work_dir.join("tree");
    let debugfs_cmds_path = work_dir.join("debugfs.cmds");

    fs::create_dir_all(&work_dir)
        .map_err(|e| format!("failed to create {}: {e}", work_dir.display()))?;
    let image_paths = populate_rootfs_tree(&staging, busybox_path, vivid_agent)?;
    let debugfs_script = format_debugfs_commands(&image_paths, SOURCE_DATE_EPOCH);
    fs::write(&debugfs_cmds_path, debugfs_script)
        .map_err(|e| format!("failed to write {}: {e}", debugfs_cmds_path.display()))?;

    let fake_time = SOURCE_DATE_EPOCH.to_string();
    write_file_atomic(rootfs_dst, |tmp_img| {
        let img_file = File::create(tmp_img)
            .map_err(|e| format!("failed to create {}: {e}", tmp_img.display()))?;
        img_file
            .set_len(ROOTFS_SIZE_BYTES)
            .map_err(|e| format!("failed to size {}: {e}", tmp_img.display()))?;
        drop(img_file);

        let mut mkfs = Command::new(&tools.mke2fs);
        mkfs.env("E2FSPROGS_FAKE_TIME", &fake_time)
            .args([
                "-t",
                "ext4",
                "-b",
                "4096",
                "-L",
                "vivid-rootfs",
                "-U",
                ROOTFS_UUID,
                "-E",
                &format!("hash_seed={ROOTFS_HASH_SEED},root_owner=0:0"),
                "-d",
            ])
            .arg(&staging)
            .arg("-F")
            .arg(tmp_img);
        run_checked(&mut mkfs, "mke2fs -t ext4 (Vivid rootfs)")?;

        let out = Command::new(&tools.debugfs)
            .env("E2FSPROGS_FAKE_TIME", &fake_time)
            .arg("-w")
            .arg("-f")
            .arg(&debugfs_cmds_path)
            .arg(tmp_img)
            .output()
            .map_err(|e| format!("failed to spawn `debugfs`: {e}"))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let unexpected_err: Vec<&str> = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("debugfs "))
            .collect();
        if !out.status.success() || !unexpected_err.is_empty() {
            return Err(format!(
                "`debugfs -w` failed ({}): {}",
                out.status,
                if unexpected_err.is_empty() {
                    stderr.trim().to_owned()
                } else {
                    unexpected_err.join("; ")
                }
            ));
        }
        Ok(())
    })
}

fn format_debugfs_commands(image_paths: &[String], epoch: u64) -> String {
    let mut script = String::with_capacity(image_paths.len() * 192);
    for path in image_paths {
        script.push_str(&format!(
            "set_inode_field {path} uid 0\n\
             set_inode_field {path} gid 0\n\
             set_inode_field {path} atime @{epoch}\n\
             set_inode_field {path} ctime @{epoch}\n\
             set_inode_field {path} mtime @{epoch}\n\
             set_inode_field {path} crtime @{epoch}\n"
        ));
    }
    script
}

/// Populates `staging` and returns every image path created (starting with `"/"`) so `debugfs`
/// can normalize ownership and timestamps on every inode put into the image.
fn populate_rootfs_tree(
    staging: &Path,
    busybox_path: &Path,
    vivid_agent: Option<&Path>,
) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();

    create_dir_mode(staging, 0o755)?;
    paths.push("/".to_owned());

    for (rel, mode) in [
        ("bin", 0o755),
        ("sbin", 0o755),
        ("proc", 0o755),
        ("sys", 0o755),
        ("dev", 0o755),
        ("run", 0o755),
        ("tmp", 0o1777),
        ("root", 0o700),
        ("etc", 0o755),
    ] {
        create_dir_mode(&staging.join(rel), mode)?;
        paths.push(format!("/{rel}"));
    }

    let bb_dst = staging.join("bin").join("busybox");
    fs::copy(busybox_path, &bb_dst).map_err(|e| {
        format!(
            "failed to copy {} -> {}: {e}",
            busybox_path.display(),
            bb_dst.display()
        )
    })?;
    set_file_mode(&bb_dst, 0o755)?;
    paths.push("/bin/busybox".to_owned());

    for applet in BUSYBOX_BIN_APPLETS {
        let link_path = staging.join("bin").join(applet);
        symlink("busybox", &link_path)
            .map_err(|e| format!("failed to symlink {}: {e}", link_path.display()))?;
        paths.push(format!("/bin/{applet}"));
    }
    for applet in BUSYBOX_SBIN_APPLETS {
        let link_path = staging.join("sbin").join(applet);
        symlink("../bin/busybox", &link_path)
            .map_err(|e| format!("failed to symlink {}: {e}", link_path.display()))?;
        paths.push(format!("/sbin/{applet}"));
    }

    let init_dst = staging.join("sbin").join("vivid-init");
    fs::write(&init_dst, VIVID_INIT_SCRIPT)
        .map_err(|e| format!("failed to write {}: {e}", init_dst.display()))?;
    set_file_mode(&init_dst, 0o755)?;
    paths.push("/sbin/vivid-init".to_owned());

    if let Some(agent_src) = vivid_agent {
        let agent_dst = staging.join("sbin").join("rvisor-vivid-agent");
        fs::copy(agent_src, &agent_dst).map_err(|e| {
            format!(
                "failed to copy {} -> {}: {e}",
                agent_src.display(),
                agent_dst.display()
            )
        })?;
        set_file_mode(&agent_dst, 0o755)?;
        paths.push("/sbin/rvisor-vivid-agent".to_owned());
    }

    Ok(paths)
}

fn create_dir_mode(path: &Path, mode: u32) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    set_file_mode(path, mode)
}

fn set_file_mode(path: &Path, mode: u32) -> Result<(), String> {
    fs::set_permissions(path, Permissions::from_mode(mode))
        .map_err(|e| format!("failed to chmod {}: {e}", path.display()))
}

fn write_file_atomic(
    dst: &Path,
    write_tmp: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let tmp = unique_tmp_path(dst);
    let res = write_tmp(&tmp).and_then(|()| {
        fs::rename(&tmp, dst).map_err(|e| {
            format!(
                "failed to atomically rename {} -> {}: {e}",
                tmp.display(),
                dst.display()
            )
        })
    });
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn format_manifest(
    kernel_version: &str,
    source_archive_sha256: &str,
    config_fragment_sha256: &str,
    vmlinux_sha256: &str,
    bzimage_sha256: &str,
    config_sha256: &str,
    rootfs_sha256: &str,
    vivid_agent_sha256: Option<&str>,
) -> String {
    let mut out = format!(
        "kernel_version={kernel_version}\n\
         source_archive_sha256={source_archive_sha256}\n\
         config_fragment_sha256={config_fragment_sha256}\n\
         vmlinux_sha256={vmlinux_sha256}\n\
         bzImage_sha256={bzimage_sha256}\n\
         kernel.config_sha256={config_sha256}\n\
         rootfs.ext4_sha256={rootfs_sha256}\n"
    );
    if let Some(agent_sha) = vivid_agent_sha256 {
        out.push_str(&format!("vivid_agent_sha256={agent_sha}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stamp() -> BuildStamp {
        BuildStamp {
            kernel_inputs_sha256: "kern_in".to_owned(),
            rootfs_inputs_sha256: "rfs_in".to_owned(),
            artifacts: BTreeMap::from([
                ("vmlinux".to_owned(), "sha_vmlinux".to_owned()),
                ("bzImage".to_owned(), "sha_bzimage".to_owned()),
                ("kernel.config".to_owned(), "sha_config".to_owned()),
                ("rootfs.ext4".to_owned(), "sha_rootfs".to_owned()),
                (MANIFEST_FILE.to_owned(), "sha_manifest".to_owned()),
            ]),
        }
    }

    #[test]
    fn validate_vivid_arch_rejects_arm64_all_and_wrong_host() {
        assert!(validate_vivid_arch(FixtureArch::X86_64, "linux", "x86_64").is_ok());
        assert!(validate_vivid_arch(FixtureArch::Auto, "linux", "x86_64").is_ok());

        for (arch, host_os, host_arch) in [
            (FixtureArch::X86_64, "macos", "aarch64"),
            (FixtureArch::X86_64, "macos", "x86_64"),
            (FixtureArch::X86_64, "linux", "aarch64"),
            (FixtureArch::Auto, "macos", "x86_64"),
        ] {
            let err = validate_vivid_arch(arch, host_os, host_arch).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "building the x86_64 Vivid fixture requires a Linux x86_64 host (current host: {host_os}/{host_arch})"
                )
            );
        }

        let err_arm64 = validate_vivid_arch(FixtureArch::Arm64, "linux", "x86_64").unwrap_err();
        assert!(
            err_arm64.contains("arm64") && err_arm64.contains("not available"),
            "unexpected error: {err_arm64}"
        );

        let err_all = validate_vivid_arch(FixtureArch::All, "linux", "x86_64").unwrap_err();
        assert!(
            err_all.contains("arm64") && err_all.contains("not available"),
            "unexpected error: {err_all}"
        );

        let err_auto_arm = validate_vivid_arch(FixtureArch::Auto, "linux", "aarch64").unwrap_err();
        assert!(
            err_auto_arm.contains("arm64") && err_auto_arm.contains("not available"),
            "unexpected error: {err_auto_arm}"
        );
    }

    #[test]
    fn verify_config_fragment_checks_y_unset_and_rejects_other_lines() {
        let fragment = "\
# comment

CONFIG_64BIT=y
CONFIG_VIRTIO_MMIO=y
CONFIG_VIRTIO_NET=y
# CONFIG_MODULES is not set
# CONFIG_ACPI is not set
";
        let ok_config = "\
CONFIG_64BIT=y
CONFIG_VIRTIO_MMIO=y
CONFIG_VIRTIO_NET=y
# CONFIG_MODULES is not set
CONFIG_OTHER=y
";
        assert_eq!(verify_config_fragment(fragment, ok_config), Ok(()));

        // Dropped =y and violated `# CONFIG_X is not set`.
        let bad_config = "\
CONFIG_64BIT=y
# CONFIG_VIRTIO_MMIO is not set
CONFIG_VIRTIO_NET=m
CONFIG_MODULES=y
CONFIG_ACPI=m
";
        let problems = verify_config_fragment(fragment, bad_config).unwrap_err();
        assert_eq!(
            problems,
            vec![
                "CONFIG_VIRTIO_MMIO".to_owned(),
                "CONFIG_VIRTIO_NET".to_owned(),
                "CONFIG_MODULES (expected unset, got CONFIG_MODULES=y)".to_owned(),
                "CONFIG_ACPI (expected unset, got CONFIG_ACPI=m)".to_owned(),
            ]
        );

        // Unsupported lines (=m, numeric value, string value, malformed) must fail.
        let unsupported_fragment = "\
# ok comment
CONFIG_64BIT=y
CONFIG_NR_CPUS=64
CONFIG_FOO=m
CONFIG_BAR=\"baz\"
not_a_config_line
";
        let unsupported = verify_config_fragment(unsupported_fragment, ok_config).unwrap_err();
        assert_eq!(
            unsupported,
            vec![
                "unsupported fragment line `CONFIG_NR_CPUS=64`".to_owned(),
                "unsupported fragment line `CONFIG_FOO=m`".to_owned(),
                "unsupported fragment line `CONFIG_BAR=\"baz\"`".to_owned(),
                "unsupported fragment line `not_a_config_line`".to_owned(),
            ]
        );
    }

    #[test]
    fn build_stamp_roundtrips_and_rejects_malformed() {
        let base = sample_stamp();
        let parsed = BuildStamp::parse(&base.to_text()).expect("parse valid stamp");
        assert_eq!(parsed, base);

        // Missing artifact digests, empty values, or unknown keys fail to parse.
        assert!(BuildStamp::parse("kernel_inputs_sha256=a\nrootfs_inputs_sha256=b\n").is_none());
        assert!(BuildStamp::parse("unknown_key=1\n").is_none());
        let truncated = base.to_text().replace("MANIFEST_sha256=sha_manifest\n", "");
        assert!(BuildStamp::parse(&truncated).is_none());
        let empty_val = base.to_text().replace("sha_vmlinux", "");
        assert!(BuildStamp::parse(&empty_val).is_none());
    }

    #[test]
    fn decide_reuse_covers_matching_changed_missing_corrupted_and_no_stamp() {
        let stamp = sample_stamp();
        let disk = stamp.artifacts.clone();

        // Matching stamp and on-disk digests -> ReuseAll.
        assert_eq!(
            decide_reuse(Some(&stamp), "kern_in", "rfs_in", |name| {
                Ok(disk.get(name).cloned())
            })
            .unwrap(),
            ReuseDecision::ReuseAll
        );

        // Missing stamp -> RebuildAll.
        assert!(matches!(
            decide_reuse(None, "kern_in", "rfs_in", |name| Ok(disk
                .get(name)
                .cloned()))
            .unwrap(),
            ReuseDecision::RebuildAll { .. }
        ));

        // Changed kernel input -> RebuildAll.
        assert!(matches!(
            decide_reuse(Some(&stamp), "kern_in_new", "rfs_in", |name| {
                Ok(disk.get(name).cloned())
            })
            .unwrap(),
            ReuseDecision::RebuildAll { .. }
        ));

        // Changed rootfs input -> RebuildRootfs (kernel verified & reused).
        assert!(matches!(
            decide_reuse(Some(&stamp), "kern_in", "rfs_in_new", |name| {
                Ok(disk.get(name).cloned())
            })
            .unwrap(),
            ReuseDecision::RebuildRootfs { .. }
        ));

        // Missing kernel artifact -> RebuildAll naming the artifact.
        let mut missing_vmlinux = disk.clone();
        missing_vmlinux.remove("vmlinux");
        match decide_reuse(Some(&stamp), "kern_in", "rfs_in", |name| {
            Ok(missing_vmlinux.get(name).cloned())
        })
        .unwrap()
        {
            ReuseDecision::RebuildAll { reason } => {
                assert!(reason.contains("vmlinux"), "unexpected reason: {reason}");
            }
            other => panic!("expected RebuildAll, got {other:?}"),
        }

        // Missing rootfs artifact -> RebuildRootfs naming rootfs.ext4.
        let mut missing_rootfs = disk.clone();
        missing_rootfs.remove("rootfs.ext4");
        match decide_reuse(Some(&stamp), "kern_in", "rfs_in", |name| {
            Ok(missing_rootfs.get(name).cloned())
        })
        .unwrap()
        {
            ReuseDecision::RebuildRootfs { reason } => {
                assert!(
                    reason.contains("rootfs.ext4"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected RebuildRootfs, got {other:?}"),
        }

        // Corrupted kernel artifact (digest differs) -> RebuildAll naming bzImage.
        let mut bad_bzimage = disk.clone();
        bad_bzimage.insert("bzImage".to_owned(), "corrupted_sha".to_owned());
        match decide_reuse(Some(&stamp), "kern_in", "rfs_in", |name| {
            Ok(bad_bzimage.get(name).cloned())
        })
        .unwrap()
        {
            ReuseDecision::RebuildAll { reason } => {
                assert!(
                    reason.contains("bzImage") && reason.contains("corrupted_sha"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected RebuildAll, got {other:?}"),
        }

        // Corrupted MANIFEST (digest differs) -> RebuildRootfs naming MANIFEST.
        let mut bad_manifest = disk;
        bad_manifest.insert(MANIFEST_FILE.to_owned(), "wrong_manifest".to_owned());
        match decide_reuse(Some(&stamp), "kern_in", "rfs_in", |name| {
            Ok(bad_manifest.get(name).cloned())
        })
        .unwrap()
        {
            ReuseDecision::RebuildRootfs { reason } => {
                assert!(
                    reason.contains(MANIFEST_FILE),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected RebuildRootfs, got {other:?}"),
        }
    }

    #[test]
    fn format_debugfs_commands_sets_owner_and_timestamps() {
        let paths = vec!["/".to_owned(), "/bin/sh".to_owned()];
        let script = format_debugfs_commands(&paths, 1_795_392_000);
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(
            lines,
            vec![
                "set_inode_field / uid 0",
                "set_inode_field / gid 0",
                "set_inode_field / atime @1795392000",
                "set_inode_field / ctime @1795392000",
                "set_inode_field / mtime @1795392000",
                "set_inode_field / crtime @1795392000",
                "set_inode_field /bin/sh uid 0",
                "set_inode_field /bin/sh gid 0",
                "set_inode_field /bin/sh atime @1795392000",
                "set_inode_field /bin/sh ctime @1795392000",
                "set_inode_field /bin/sh mtime @1795392000",
                "set_inode_field /bin/sh crtime @1795392000",
            ]
        );
    }

    #[test]
    fn sweep_orphaned_work_dirs_removes_only_vivid_tmp_dirs() {
        let dir = unique_tmp_path(&env::temp_dir().join("xtask-vivid-sweep"));
        let _guard = RemoveDirOnDrop(dir.clone());
        fs::create_dir_all(dir.join(".vivid-kernel-obj.tmp-123-0")).unwrap();
        fs::create_dir_all(dir.join(".vivid-kernel-src.tmp-123-1")).unwrap();
        fs::create_dir_all(dir.join(".vivid-rootfs.tmp-123-2")).unwrap();
        fs::create_dir_all(dir.join("firecracker-v1.18.0")).unwrap();
        fs::create_dir_all(dir.join("linux-6.1.193")).unwrap();
        fs::create_dir_all(dir.join("other-dir")).unwrap();

        sweep_orphaned_work_dirs(&dir).unwrap();

        assert!(!dir.join(".vivid-kernel-obj.tmp-123-0").exists());
        assert!(!dir.join(".vivid-kernel-src.tmp-123-1").exists());
        assert!(!dir.join(".vivid-rootfs.tmp-123-2").exists());
        assert!(dir.join("firecracker-v1.18.0").is_dir());
        assert!(dir.join("linux-6.1.193").is_dir());
        assert!(dir.join("other-dir").is_dir());
    }

    #[test]
    fn acquire_vivid_lock_serializes_concurrent_holders() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;

        let dir = unique_tmp_path(&env::temp_dir().join("xtask-vivid-lock"));
        let _guard = RemoveDirOnDrop(dir.clone());
        let lock_path = dir.join(VIVID_LOCK_FILE);

        let mut first_waited = false;
        let first_lock = acquire_vivid_lock(&lock_path, || first_waited = true).unwrap();
        assert!(!first_waited);

        let released = Arc::new(AtomicBool::new(false));
        let (wait_tx, wait_rx) = mpsc::channel();
        let lock_path_t2 = lock_path.clone();
        let released_t2 = Arc::clone(&released);

        let handle = std::thread::spawn(move || {
            let mut waited = false;
            let _second_lock = acquire_vivid_lock(&lock_path_t2, || {
                waited = true;
                wait_tx.send(()).unwrap();
            })
            .unwrap();
            assert!(waited, "second holder should observe contention");
            assert!(
                released_t2.load(Ordering::Acquire),
                "second holder acquired lock before first released it"
            );
        });

        wait_rx
            .recv()
            .expect("second thread should enter on_wait while first holds lock");
        released.store(true, Ordering::Release);
        drop(first_lock);
        handle.join().unwrap();
    }

    #[test]
    fn remove_dir_on_drop_cleans_up_directory() {
        let dir = unique_tmp_path(&env::temp_dir().join("xtask-vivid-drop-guard"));
        {
            let _guard = RemoveDirOnDrop(dir.clone());
            fs::create_dir_all(dir.join("nested")).unwrap();
            fs::write(dir.join("nested").join("file"), b"data").unwrap();
            assert!(dir.is_dir());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn format_manifest_contains_all_required_lines() {
        let m = format_manifest(
            "6.1.193", "src_sha", "frag_sha", "vml_sha", "bzi_sha", "cfg_sha", "rfs_sha", None,
        );
        let lines: Vec<&str> = m.lines().collect();
        assert_eq!(
            lines,
            vec![
                "kernel_version=6.1.193",
                "source_archive_sha256=src_sha",
                "config_fragment_sha256=frag_sha",
                "vmlinux_sha256=vml_sha",
                "bzImage_sha256=bzi_sha",
                "kernel.config_sha256=cfg_sha",
                "rootfs.ext4_sha256=rfs_sha",
            ]
        );

        let m_agent = format_manifest(
            "6.1.193",
            "src_sha",
            "frag_sha",
            "vml_sha",
            "bzi_sha",
            "cfg_sha",
            "rfs_sha",
            Some("agent_sha"),
        );
        assert!(m_agent.contains("vivid_agent_sha256=agent_sha\n"));
    }
}
