//! Builder for the Vivid virtual machine guest fixtures (`cargo xtask fixtures --vivid`).
//!
//! Produces under `target/fixtures/x86_64-vivid/` (x86-64) and `target/fixtures/arm64-vivid/`
//! (arm64):
//! - x86-64 kernel images: `vmlinux` (uncompressed Linux ELF) and `bzImage` (compressed boot image)
//! - arm64 kernel image: `Image` (flat arm64 boot image)
//! - `kernel.config`: full resolved `.config`
//! - `rootfs.ext4`: 64 MiB ext4 root filesystem built without root privileges
//! - `rootfs-quota.ext4`: the same root filesystem with quota and project features
//! - `MANIFEST`: pinned kernel version and SHA-256 digests of inputs and artifacts

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{
    FixtureArch, download_pinned, run_checked, sha256_bytes, sha256_file, unique_tmp_path,
};

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/vivid/root_attributes.rs"
));

/// Bump whenever this builder's layout or build recipe changes.
pub(crate) const VIVID_BUILDER_VERSION: &str = "3";

/// Pinned Linux 6.1 LTS release from kernel.org (`cdn.kernel.org/pub/linux/kernel/v6.x/`).
pub(crate) const VIVID_KERNEL_VERSION: &str = "6.1.193";
const VIVID_KERNEL_ARCHIVE: &str = "linux-6.1.193.tar.xz";
const VIVID_KERNEL_URL: &str = "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.1.193.tar.xz";
/// SHA-256 from `https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc`, verified against the
/// downloaded archive.
pub(crate) const VIVID_KERNEL_SHA256: &str =
    "e47276bbbc8aa191c5421ff2f6e0da87e25073042bc242e4afb1e53ab4ddcd80";

const KBUILD_BUILD_USER: &str = "rvisor";
const KBUILD_BUILD_HOST: &str = "fixture";
const KBUILD_BUILD_TIMESTAMP: &str = "Mon Nov 23 00:00:00 UTC 2026";
/// Unix epoch for `2026-11-23T00:00:00Z` (Linux 6.1.193 release date).
const SOURCE_DATE_EPOCH: u64 = 1_795_392_000;

const ROOTFS_SIZE_BYTES: u64 = 64 * 1024 * 1024;
const ROOTFS_UUID: &str = "7c4b3a90-5d6e-4f10-8a2b-0123456789ab";
const ROOTFS_HASH_SEED: &str = "9a8b7c6d-5e4f-4321-89ab-fedcba987654";
const QUOTA_IMAGE: &str = "rootfs-quota.ext4";
const TUNE2FS_ARGS: [&str; 2] = ["-O", "quota,project"];
const ROOT_ATTRIBUTE_COMMANDS: &str = "\
set_inode_field /cap/sh mode 0100755
set_inode_field /mode-file mode 0100600
set_inode_field /acl-file mode 0100640
ea_set -f capability /cap/sh security.capability
ea_set -f acl /acl-file system.posix_acl_access
";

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

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum VividArch {
    X86_64,
    Arm64,
}

struct VividArchSpec {
    arch: VividArch,
    name: &'static str,
    out_dir_name: &'static str,
    config_fragment_rel: &'static str,
    kbuild_arch: &'static str,
    native_host_arch: &'static str,
    cross_compile_prefix: Option<&'static str>,
    needs_libelf: bool,
    make_targets: &'static [&'static str],
    kernel_outputs: &'static [(&'static str, &'static str)],
    kernel_artifacts: &'static [&'static str],
    all_artifacts: &'static [&'static str],
}

const X86_64_SPEC: VividArchSpec = VividArchSpec {
    arch: VividArch::X86_64,
    name: "x86_64",
    out_dir_name: "x86_64-vivid",
    config_fragment_rel: "fixtures/vivid/x86_64.config",
    kbuild_arch: "x86_64",
    native_host_arch: "x86_64",
    cross_compile_prefix: None,
    needs_libelf: true,
    make_targets: &["vmlinux", "bzImage"],
    kernel_outputs: &[
        ("vmlinux", "vmlinux"),
        ("arch/x86/boot/bzImage", "bzImage"),
        (".config", "kernel.config"),
    ],
    kernel_artifacts: &["vmlinux", "bzImage", "kernel.config"],
    all_artifacts: &[
        "vmlinux",
        "bzImage",
        "kernel.config",
        "rootfs.ext4",
        QUOTA_IMAGE,
        MANIFEST_FILE,
    ],
};

const ARM64_SPEC: VividArchSpec = VividArchSpec {
    arch: VividArch::Arm64,
    name: "arm64",
    out_dir_name: "arm64-vivid",
    config_fragment_rel: "fixtures/vivid/arm64.config",
    kbuild_arch: "arm64",
    native_host_arch: "aarch64",
    cross_compile_prefix: Some("aarch64-linux-gnu-"),
    needs_libelf: false,
    make_targets: &["Image"],
    kernel_outputs: &[
        ("arch/arm64/boot/Image", "Image"),
        (".config", "kernel.config"),
    ],
    kernel_artifacts: &["Image", "kernel.config"],
    all_artifacts: &[
        "Image",
        "kernel.config",
        "rootfs.ext4",
        QUOTA_IMAGE,
        MANIFEST_FILE,
    ],
};

impl VividArch {
    fn spec(self) -> &'static VividArchSpec {
        match self {
            VividArch::X86_64 => &X86_64_SPEC,
            VividArch::Arm64 => &ARM64_SPEC,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        self.spec().name
    }

    pub(crate) fn artifact_names(self) -> &'static [&'static str] {
        self.spec().all_artifacts
    }
}

impl VividArchSpec {
    fn cross_compile(&self, host_arch: &str) -> Option<&'static str> {
        if host_arch == self.native_host_arch {
            None
        } else {
            self.cross_compile_prefix
        }
    }
}

const VIVID_INIT_SCRIPT: &str = r#"#!/bin/sh
# Vivid guest PID 1 init: mounts /proc, /sys, /dev, /run, and /tmp, writes
# VIVID-FIXTURE-READY if /dev/console is a character device, then checks
# vivid.exit=reboot, then serves the agent on the device rvisor.agent=<device> names,
# or with no such word starts a console shell.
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

agent=""
for tok in $cmdline; do
    case "$tok" in
        vivid.exit=reboot)
            sync
            exec reboot -f
            ;;
        rvisor.agent=*)
            agent="${tok#rvisor.agent=}"
            ;;
    esac
done

if [ -n "$agent" ]; then
    exec /sbin/rvisor-vivid-agent --channel "$agent" 2>/dev/console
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
    pub(crate) fn to_text(&self, artifact_names: &[&str]) -> String {
        let mut out = format!(
            "kernel_inputs_sha256={}\nrootfs_inputs_sha256={}\n",
            self.kernel_inputs_sha256, self.rootfs_inputs_sha256
        );
        for &name in artifact_names {
            if let Some(sha) = self.artifacts.get(name) {
                out.push_str(&format!("{name}_sha256={sha}\n"));
            }
        }
        out
    }

    pub(crate) fn parse(text: &str, artifact_names: &[&str]) -> Option<Self> {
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
                    if !artifact_names.contains(&name) {
                        return None;
                    }
                    artifacts.insert(name.to_owned(), val.to_owned());
                }
            }
        }

        if artifact_names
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
    kernel_artifacts: &[&str],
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

    for &name in kernel_artifacts {
        if let Some(reason) = check_artifact_digest(stamp, name, &mut actual_digest)? {
            return Ok(ReuseDecision::RebuildAll { reason });
        }
    }

    if stamp.rootfs_inputs_sha256 != desired_rootfs_inputs {
        return Ok(ReuseDecision::RebuildRootfs {
            reason: "rootfs inputs changed".to_owned(),
        });
    }

    for name in ["rootfs.ext4", QUOTA_IMAGE, MANIFEST_FILE] {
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

fn check_vivid_host(target: VividArch, host_os: &str, host_arch: &str) -> Result<(), String> {
    match target {
        VividArch::X86_64 => {
            if host_os != "linux" || host_arch != "x86_64" {
                return Err(format!(
                    "building the x86_64 Vivid fixture requires a Linux x86_64 host (current host: {host_os}/{host_arch})"
                ));
            }
        }
        VividArch::Arm64 => {
            if host_os != "linux" || !matches!(host_arch, "x86_64" | "aarch64") {
                return Err(format!(
                    "building the arm64 Vivid fixture requires a Linux x86_64 or aarch64 host (current host: {host_os}/{host_arch})"
                ));
            }
        }
    }
    Ok(())
}

/// Validates `--vivid` architecture selection against `(host_os, host_arch)` and returns the
/// Vivid fixture architectures to build.
pub(crate) fn validate_vivid_arch(
    arch: FixtureArch,
    host_os: &str,
    host_arch: &str,
) -> Result<&'static [VividArch], String> {
    let targets: &'static [VividArch] = match arch {
        FixtureArch::X86_64 => &[VividArch::X86_64],
        FixtureArch::Arm64 => &[VividArch::Arm64],
        FixtureArch::All => &[VividArch::Arm64, VividArch::X86_64],
        FixtureArch::Auto => match host_arch {
            "x86_64" => &[VividArch::X86_64],
            "aarch64" => &[VividArch::Arm64],
            _ => {
                return Err(format!(
                    "Vivid fixtures are only available for x86_64 and arm64 (current host: {host_os}/{host_arch})"
                ));
            }
        },
    };
    for &target in targets {
        check_vivid_host(target, host_os, host_arch)?;
    }
    Ok(targets)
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

fn initrd(path: &Path) -> Result<Vec<u8>, String> {
    use crate::newc::{Entry, archive};
    let init = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    archive(&[
        (
            "init",
            Entry::File {
                mode: 0o755,
                data: &init,
            },
        ),
        ("dev", Entry::Directory),
        ("dev/console", Entry::CharDevice { major: 5, minor: 1 }),
        ("proc", Entry::Directory),
        ("sys", Entry::Directory),
        ("lower", Entry::Directory),
        ("upper", Entry::Directory),
        ("newroot", Entry::Directory),
        ("run", Entry::Directory),
    ])
}

pub(crate) fn build_vivid(
    arch: VividArch,
    root: &Path,
    busybox_path: &Path,
    vivid_agent: Option<&Path>,
    init: Option<&Path>,
) -> Result<VividBuildOutcome, String> {
    let spec = arch.spec();
    let fixtures_dir = root.join("target").join("fixtures");
    let _lock = acquire_vivid_lock(&fixtures_dir.join(VIVID_LOCK_FILE), || {
        println!("==> waiting for another --vivid build in this checkout");
    })?;

    let fragment_path = root.join(spec.config_fragment_rel);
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
             vivid_agent_sha256={}\n\
             init_script={VIVID_INIT_SCRIPT}\n\
             attribute_commands={ROOT_ATTRIBUTE_COMMANDS}\
             capability={:02x?}\nacl={:02x?}\nline={ROOT_FILE_LINE}\n\
             tune2fs_args={}\n",
            vivid_agent_sha256.as_deref().unwrap_or("none"),
            capability_xattr(),
            acl_xattr(),
            TUNE2FS_ARGS.join(" "),
        )
        .as_bytes(),
    )?;

    let out_dir = fixtures_dir.join(spec.out_dir_name);
    let rootfs_dst = out_dir.join("rootfs.ext4");
    let manifest_dst = out_dir.join(MANIFEST_FILE);
    let stamp_path = out_dir.join(STAMP_FILE);

    let existing_stamp = fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| BuildStamp::parse(&s, spec.all_artifacts));

    let decision = decide_reuse(
        spec.kernel_artifacts,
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

    let archive = init.map(initrd).transpose()?;
    let archive_path = out_dir.join("initrd.cpio");
    let archive_manifest = match &archive {
        Some(bytes) => format!(
            "initrd.cpio_sha256={}\ninitrd.cpio_size={}\n",
            sha256_bytes(bytes)?,
            bytes.len()
        ),
        None => String::new(),
    };
    let reuse_disk = decision == ReuseDecision::ReuseAll;
    let archive_matches = || -> Result<bool, String> {
        let manifest = fs::read_to_string(&manifest_dst).map_err(|e| e.to_string())?;
        Ok(match &archive {
            None => !archive_path.exists() && !manifest.contains("initrd.cpio_sha256="),
            Some(bytes) => {
                manifest.ends_with(&archive_manifest)
                    && fs::read(&archive_path).is_ok_and(|disk| disk == *bytes)
            }
        })
    };
    if reuse_disk && archive_matches()? {
        return Ok(VividBuildOutcome {
            out_dir,
            reused: true,
        });
    }

    check_vivid_host(spec.arch, env::consts::OS, env::consts::ARCH)?;
    let cross_compile = spec.cross_compile(env::consts::ARCH);
    let tools = check_host_tools(cross_compile, spec.needs_libelf)?;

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
        ReuseDecision::ReuseAll => {}
        ReuseDecision::RebuildRootfs { reason } => {
            println!(
                "==> Reusing cached Vivid Linux {VIVID_KERNEL_VERSION} ({}) kernel in {} ({reason}; rebuilding rootfs)",
                spec.name,
                out_dir.display()
            );
        }
        ReuseDecision::RebuildAll { reason } => {
            println!("==> Rebuilding {} Vivid fixture: {reason}", spec.name);
            build_kernel(
                spec,
                cross_compile,
                root,
                &build_root,
                &fragment_path,
                &out_dir,
            )?;
        }
    }

    if !reuse_disk {
        build_rootfs(&build_root, &tools, busybox_path, vivid_agent, &rootfs_dst)?;
    }
    if let Some(bytes) = archive {
        write_file_atomic(&archive_path, |tmp| {
            fs::write(tmp, &bytes).map_err(|e| format!("write initrd.cpio: {e}"))
        })?;
    } else {
        remove_if_exists(&archive_path)?;
    }

    let mut artifacts = BTreeMap::new();
    let mut manifest_digests: Vec<(&str, String)> = Vec::new();
    for &name in spec.all_artifacts {
        if name == MANIFEST_FILE {
            continue;
        }
        let sha = sha256_file(&out_dir.join(name))?;
        manifest_digests.push((name, sha.clone()));
        artifacts.insert(name.to_owned(), sha);
    }

    let digest_refs: Vec<(&str, &str)> = manifest_digests
        .iter()
        .map(|(name, sha)| (*name, sha.as_str()))
        .collect();
    let mut manifest_text = format_manifest(
        VIVID_KERNEL_VERSION,
        VIVID_KERNEL_SHA256,
        &fragment_sha256,
        &digest_refs,
        vivid_agent_sha256.as_deref(),
    );
    manifest_text.push_str(&archive_manifest);
    write_file_atomic(&manifest_dst, |tmp| {
        fs::write(tmp, manifest_text.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))
    })?;
    let manifest_sha256 = sha256_file(&manifest_dst)?;
    artifacts.insert(MANIFEST_FILE.to_owned(), manifest_sha256);

    let stamp = BuildStamp {
        kernel_inputs_sha256,
        rootfs_inputs_sha256,
        artifacts,
    };
    write_file_atomic(&stamp_path, |tmp| {
        fs::write(tmp, stamp.to_text(spec.all_artifacts).as_bytes())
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

#[derive(Debug)]
struct HostTools {
    mke2fs: PathBuf,
    debugfs: PathBuf,
    tune2fs: PathBuf,
}

fn check_host_tools(cross_compile: Option<&str>, needs_libelf: bool) -> Result<HostTools, String> {
    let path_dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    check_host_tools_in(
        cross_compile,
        needs_libelf,
        &path_dirs,
        &[Path::new("/usr/sbin"), Path::new("/sbin")],
        has_gelf_header,
    )
}

fn check_host_tools_in(
    cross_compile: Option<&str>,
    needs_libelf: bool,
    path_dirs: &[PathBuf],
    sbin_dirs: &[&Path],
    check_gelf: fn(Option<&Path>) -> bool,
) -> Result<HostTools, String> {
    let mut missing: Vec<String> = Vec::new();

    let gcc_path = find_executable_in("gcc", path_dirs, &[]);
    if gcc_path.is_none() {
        missing.push("gcc".to_owned());
    }
    if let Some(prefix) = cross_compile {
        for tool in ["gcc", "ld", "objcopy", "ar", "nm"] {
            let name = format!("{prefix}{tool}");
            if find_executable_in(&name, path_dirs, &[]).is_none() {
                missing.push(format!("{name} (cross toolchain)"));
            }
        }
    }
    for tool in ["make", "flex", "bison", "bc", "xz"] {
        if find_executable_in(tool, path_dirs, &[]).is_none() {
            missing.push(tool.to_owned());
        }
    }
    let mke2fs_path = find_executable_in("mke2fs", path_dirs, sbin_dirs);
    if mke2fs_path.is_none() {
        missing.push("mke2fs".to_owned());
    }
    let debugfs_path = find_executable_in("debugfs", path_dirs, sbin_dirs);
    if debugfs_path.is_none() {
        missing.push("debugfs".to_owned());
    }
    let tune2fs_path = find_executable_in("tune2fs", path_dirs, sbin_dirs);
    if tune2fs_path.is_none() {
        missing.push("tune2fs".to_owned());
    }
    if needs_libelf && !check_gelf(gcc_path.as_deref()) {
        missing.push("gelf.h (libelf-dev / elfutils-libelf-devel)".to_owned());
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
        tune2fs: tune2fs_path.expect("checked above"),
    })
}

fn find_executable_in(name: &str, path_dirs: &[PathBuf], extra_dirs: &[&Path]) -> Option<PathBuf> {
    for dir in path_dirs
        .iter()
        .map(PathBuf::as_path)
        .chain(extra_dirs.iter().copied())
    {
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
    spec: &VividArchSpec,
    cross_compile: Option<&str>,
    root: &Path,
    build_root: &Path,
    fragment_path: &Path,
    out_dir: &Path,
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
        "==> Configuring Linux {VIVID_KERNEL_VERSION} ({}, allnoconfig + {})",
        spec.kbuild_arch, spec.config_fragment_rel
    );
    let mut cfg_cmd = Command::new("make");
    configure_kbuild_env(&mut cfg_cmd);
    cfg_cmd
        .arg("-C")
        .arg(&src_dir)
        .arg(format!("O={}", obj_dir.display()))
        .arg(format!("ARCH={}", spec.kbuild_arch));
    if let Some(prefix) = cross_compile {
        cfg_cmd.arg(format!("CROSS_COMPILE={prefix}"));
    }
    cfg_cmd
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
    let target_list = spec.make_targets.join(" ");
    println!(
        "==> Building Linux {VIVID_KERNEL_VERSION} ({}) {target_list} (-j{jobs})",
        spec.kbuild_arch
    );
    let mut make_cmd = Command::new("make");
    configure_kbuild_env(&mut make_cmd);
    make_cmd
        .arg("-C")
        .arg(&src_dir)
        .arg(format!("O={}", obj_dir.display()))
        .arg(format!("ARCH={}", spec.kbuild_arch));
    if let Some(prefix) = cross_compile {
        make_cmd.arg(format!("CROSS_COMPILE={prefix}"));
    }
    make_cmd.arg(format!("-j{jobs}"));
    for &target in spec.make_targets {
        make_cmd.arg(target);
    }
    run_checked(
        &mut make_cmd,
        &format!("build Vivid Linux kernel ({target_list})"),
    )?;

    for &(rel_src, artifact_name) in spec.kernel_outputs {
        let src = obj_dir.join(rel_src);
        let dst = out_dir.join(artifact_name);
        write_file_atomic(&dst, |tmp| {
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
    for (name, bytes) in [("capability", capability_xattr()), ("acl", acl_xattr())] {
        let path = work_dir.join(name);
        fs::write(&path, bytes).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }
    let debugfs_script = format_debugfs_commands(&work_dir, &image_paths, SOURCE_DATE_EPOCH);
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
    })?;

    write_file_atomic(&rootfs_dst.with_file_name(QUOTA_IMAGE), |tmp_img| {
        copy_sparse(rootfs_dst, tmp_img)?;
        run_checked(
            Command::new(&tools.tune2fs)
                .env("E2FSPROGS_FAKE_TIME", &fake_time)
                .args(TUNE2FS_ARGS)
                .arg(tmp_img),
            "enable Vivid rootfs quotas",
        )
    })
}

/// Copies `src` to `dst`, leaving a hole wherever a block of `src` is all zeroes.
fn copy_sparse(src: &Path, dst: &Path) -> Result<(), String> {
    let failed = |what: &str, path: &Path, e: std::io::Error| {
        format!("failed to {what} {}: {e}", path.display())
    };
    let mut input = File::open(src).map_err(|e| failed("open", src, e))?;
    let mut output = File::create(dst).map_err(|e| failed("create", dst, e))?;
    let mut block = vec![0u8; 64 * 1024];
    let mut len = 0u64;
    loop {
        let n = input.read(&mut block).map_err(|e| failed("read", src, e))?;
        if n == 0 {
            break;
        }
        let written = if block[..n].iter().all(|&byte| byte == 0) {
            output.seek(SeekFrom::Current(n as i64)).map(drop)
        } else {
            output.write_all(&block[..n])
        };
        written.map_err(|e| failed("write", dst, e))?;
        len += n as u64;
    }
    output.set_len(len).map_err(|e| failed("size", dst, e))
}

fn capability_xattr() -> Vec<u8> {
    // struct vfs_cap_data, revision 2, with the effective flag set.
    [0x0200_0001, CAP_NET_RAW, 0, 0, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

fn acl_xattr() -> Vec<u8> {
    // debugfs accepts the getxattr encoding: version 2, then (tag, permissions, id).
    let mut acl = 2_u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (0x01_u16, 6_u16, u32::MAX),
        (0x02, 4, ACL_USER_ID),
        (0x04, 0, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 0, u32::MAX),
    ] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    acl
}

/// `values_dir` holds the attribute values that `ROOT_ATTRIBUTE_COMMANDS` names.
fn format_debugfs_commands(values_dir: &Path, image_paths: &[String], epoch: u64) -> String {
    let mut script = String::with_capacity(image_paths.len() * 192);
    let mut commands = ROOT_ATTRIBUTE_COMMANDS.to_owned();
    for name in ["capability", "acl"] {
        // Quoted, so that the path is one argument to debugfs whatever the directory is called.
        let quoted = format!("-f \"{}\" ", values_dir.join(name).display());
        commands = commands.replace(&format!("-f {name} "), &quoted);
    }
    script.push_str(&commands);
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
        ("cap", 0o755),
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

    for name in ["bin/busybox", "cap/sh"] {
        let dst = staging.join(name);
        fs::copy(busybox_path, &dst).map_err(|e| {
            format!(
                "failed to copy {} -> {}: {e}",
                busybox_path.display(),
                dst.display()
            )
        })?;
        set_file_mode(&dst, 0o755)?;
        paths.push(format!("/{name}"));
    }

    for name in ["mode-file", "acl-file"] {
        let path = staging.join(name);
        fs::write(&path, format!("{ROOT_FILE_LINE}\n"))
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        paths.push(format!("/{name}"));
    }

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

fn format_manifest(
    kernel_version: &str,
    source_archive_sha256: &str,
    config_fragment_sha256: &str,
    artifact_digests: &[(&str, &str)],
    vivid_agent_sha256: Option<&str>,
) -> String {
    let mut out = format!(
        "kernel_version={kernel_version}\n\
         source_archive_sha256={source_archive_sha256}\n\
         config_fragment_sha256={config_fragment_sha256}\n"
    );
    for (name, sha) in artifact_digests {
        out.push_str(&format!("{name}_sha256={sha}\n"));
    }
    if let Some(agent_sha) = vivid_agent_sha256 {
        out.push_str(&format!("vivid_agent_sha256={agent_sha}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_x86_64_stamp() -> BuildStamp {
        BuildStamp {
            kernel_inputs_sha256: "kern_in".to_owned(),
            rootfs_inputs_sha256: "rfs_in".to_owned(),
            artifacts: BTreeMap::from([
                ("vmlinux".to_owned(), "sha_vmlinux".to_owned()),
                ("bzImage".to_owned(), "sha_bzimage".to_owned()),
                ("kernel.config".to_owned(), "sha_config".to_owned()),
                ("rootfs.ext4".to_owned(), "sha_rootfs".to_owned()),
                (QUOTA_IMAGE.to_owned(), "sha_quota".to_owned()),
                (MANIFEST_FILE.to_owned(), "sha_manifest".to_owned()),
            ]),
        }
    }

    fn sample_arm64_stamp() -> BuildStamp {
        BuildStamp {
            kernel_inputs_sha256: "kern_in".to_owned(),
            rootfs_inputs_sha256: "rfs_in".to_owned(),
            artifacts: BTreeMap::from([
                ("Image".to_owned(), "sha_image".to_owned()),
                ("kernel.config".to_owned(), "sha_config".to_owned()),
                ("rootfs.ext4".to_owned(), "sha_rootfs".to_owned()),
                (QUOTA_IMAGE.to_owned(), "sha_quota".to_owned()),
                (MANIFEST_FILE.to_owned(), "sha_manifest".to_owned()),
            ]),
        }
    }

    #[test]
    fn arch_specs_have_consistent_artifact_lists() {
        for spec in [&X86_64_SPEC, &ARM64_SPEC] {
            let output_names: Vec<&str> = spec.kernel_outputs.iter().map(|(_, n)| *n).collect();
            assert_eq!(output_names.as_slice(), spec.kernel_artifacts);
            let mut expected_all = output_names;
            expected_all.extend(["rootfs.ext4", "rootfs-quota.ext4"]);
            expected_all.push(MANIFEST_FILE);
            assert_eq!(expected_all.as_slice(), spec.all_artifacts);
        }
        assert_eq!(X86_64_SPEC.cross_compile("x86_64"), None);
        assert_eq!(ARM64_SPEC.cross_compile("aarch64"), None);
        assert_eq!(
            ARM64_SPEC.cross_compile("x86_64"),
            Some("aarch64-linux-gnu-")
        );
    }

    #[test]
    fn validate_vivid_arch_covers_all_arch_and_host_combinations() {
        // X86_64: only Linux x86_64.
        assert_eq!(
            validate_vivid_arch(FixtureArch::X86_64, "linux", "x86_64"),
            Ok(&[VividArch::X86_64][..])
        );
        for (host_os, host_arch) in [
            ("linux", "aarch64"),
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("linux", "riscv64"),
        ] {
            assert_eq!(
                validate_vivid_arch(FixtureArch::X86_64, host_os, host_arch).unwrap_err(),
                format!(
                    "building the x86_64 Vivid fixture requires a Linux x86_64 host (current host: {host_os}/{host_arch})"
                )
            );
        }

        // Arm64: Linux x86_64 (cross) and Linux aarch64 (native).
        assert_eq!(
            validate_vivid_arch(FixtureArch::Arm64, "linux", "x86_64"),
            Ok(&[VividArch::Arm64][..])
        );
        assert_eq!(
            validate_vivid_arch(FixtureArch::Arm64, "linux", "aarch64"),
            Ok(&[VividArch::Arm64][..])
        );
        for (host_os, host_arch) in [
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("linux", "riscv64"),
        ] {
            assert_eq!(
                validate_vivid_arch(FixtureArch::Arm64, host_os, host_arch).unwrap_err(),
                format!(
                    "building the arm64 Vivid fixture requires a Linux x86_64 or aarch64 host (current host: {host_os}/{host_arch})"
                )
            );
        }

        // All: both on Linux x86_64; fails naming which and why elsewhere.
        assert_eq!(
            validate_vivid_arch(FixtureArch::All, "linux", "x86_64"),
            Ok(&[VividArch::Arm64, VividArch::X86_64][..])
        );
        assert_eq!(
            validate_vivid_arch(FixtureArch::All, "linux", "aarch64").unwrap_err(),
            "building the x86_64 Vivid fixture requires a Linux x86_64 host (current host: linux/aarch64)"
        );
        for (host_os, host_arch) in [
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("linux", "riscv64"),
        ] {
            let err = validate_vivid_arch(FixtureArch::All, host_os, host_arch).unwrap_err();
            assert!(
                err.contains(&format!("{host_os}/{host_arch}")) && err.contains("Linux"),
                "unexpected error for All on {host_os}/{host_arch}: {err}"
            );
        }

        // Auto: host's own architecture on Linux x86_64 / aarch64; errors elsewhere.
        assert_eq!(
            validate_vivid_arch(FixtureArch::Auto, "linux", "x86_64"),
            Ok(&[VividArch::X86_64][..])
        );
        assert_eq!(
            validate_vivid_arch(FixtureArch::Auto, "linux", "aarch64"),
            Ok(&[VividArch::Arm64][..])
        );
        assert_eq!(
            validate_vivid_arch(FixtureArch::Auto, "macos", "x86_64").unwrap_err(),
            "building the x86_64 Vivid fixture requires a Linux x86_64 host (current host: macos/x86_64)"
        );
        assert_eq!(
            validate_vivid_arch(FixtureArch::Auto, "macos", "aarch64").unwrap_err(),
            "building the arm64 Vivid fixture requires a Linux x86_64 or aarch64 host (current host: macos/aarch64)"
        );
        let err_riscv = validate_vivid_arch(FixtureArch::Auto, "linux", "riscv64").unwrap_err();
        assert!(
            err_riscv.contains("x86_64")
                && err_riscv.contains("arm64")
                && err_riscv.contains("linux/riscv64"),
            "unexpected error for Auto on linux/riscv64: {err_riscv}"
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
        let base = sample_x86_64_stamp();
        let text = base.to_text(X86_64_SPEC.all_artifacts);
        let parsed =
            BuildStamp::parse(&text, X86_64_SPEC.all_artifacts).expect("parse valid stamp");
        assert_eq!(parsed, base);

        // Missing artifact digests, empty values, or unknown keys fail to parse.
        assert!(
            BuildStamp::parse(
                "kernel_inputs_sha256=a\nrootfs_inputs_sha256=b\n",
                X86_64_SPEC.all_artifacts,
            )
            .is_none()
        );
        assert!(BuildStamp::parse("unknown_key=1\n", X86_64_SPEC.all_artifacts).is_none());
        let truncated = text.replace("MANIFEST_sha256=sha_manifest\n", "");
        assert!(BuildStamp::parse(&truncated, X86_64_SPEC.all_artifacts).is_none());
        let empty_val = text.replace("sha_vmlinux", "");
        assert!(BuildStamp::parse(&empty_val, X86_64_SPEC.all_artifacts).is_none());
        // x86_64 stamp does not parse as an arm64 stamp.
        assert!(BuildStamp::parse(&text, ARM64_SPEC.all_artifacts).is_none());
    }

    #[test]
    fn arm64_stamp_names_image_and_never_vmlinux_or_bzimage() {
        let base = sample_arm64_stamp();
        let text = base.to_text(ARM64_SPEC.all_artifacts);
        assert!(text.contains("Image_sha256=sha_image\n"));
        assert!(!text.contains("vmlinux"));
        assert!(!text.contains("bzImage"));

        let parsed = BuildStamp::parse(&text, ARM64_SPEC.all_artifacts).expect("parse arm64 stamp");
        assert_eq!(parsed, base);
        assert!(BuildStamp::parse(&text, X86_64_SPEC.all_artifacts).is_none());
    }

    #[test]
    fn decide_reuse_covers_matching_changed_missing_corrupted_and_no_stamp() {
        let stamp = sample_x86_64_stamp();
        let disk = stamp.artifacts.clone();

        // Matching stamp and on-disk digests -> ReuseAll.
        assert_eq!(
            decide_reuse(
                X86_64_SPEC.kernel_artifacts,
                Some(&stamp),
                "kern_in",
                "rfs_in",
                |name| Ok(disk.get(name).cloned()),
            )
            .unwrap(),
            ReuseDecision::ReuseAll
        );

        // Missing stamp -> RebuildAll.
        assert!(matches!(
            decide_reuse(
                X86_64_SPEC.kernel_artifacts,
                None,
                "kern_in",
                "rfs_in",
                |name| Ok(disk.get(name).cloned()),
            )
            .unwrap(),
            ReuseDecision::RebuildAll { .. }
        ));

        // Changed kernel input -> RebuildAll.
        assert!(matches!(
            decide_reuse(
                X86_64_SPEC.kernel_artifacts,
                Some(&stamp),
                "kern_in_new",
                "rfs_in",
                |name| Ok(disk.get(name).cloned()),
            )
            .unwrap(),
            ReuseDecision::RebuildAll { .. }
        ));

        // Changed rootfs input -> RebuildRootfs (kernel verified & reused).
        assert!(matches!(
            decide_reuse(
                X86_64_SPEC.kernel_artifacts,
                Some(&stamp),
                "kern_in",
                "rfs_in_new",
                |name| Ok(disk.get(name).cloned()),
            )
            .unwrap(),
            ReuseDecision::RebuildRootfs { .. }
        ));

        // Missing kernel artifact -> RebuildAll naming the artifact.
        let mut missing_vmlinux = disk.clone();
        missing_vmlinux.remove("vmlinux");
        match decide_reuse(
            X86_64_SPEC.kernel_artifacts,
            Some(&stamp),
            "kern_in",
            "rfs_in",
            |name| Ok(missing_vmlinux.get(name).cloned()),
        )
        .unwrap()
        {
            ReuseDecision::RebuildAll { reason } => {
                assert!(reason.contains("vmlinux"), "unexpected reason: {reason}");
            }
            other => panic!("expected RebuildAll, got {other:?}"),
        }

        for name in ["rootfs.ext4", QUOTA_IMAGE] {
            for digest in [None, Some("corrupted_sha".to_owned())] {
                let decision = decide_reuse(
                    X86_64_SPEC.kernel_artifacts,
                    Some(&stamp),
                    "kern_in",
                    "rfs_in",
                    |artifact| {
                        if artifact == name {
                            Ok(digest.clone())
                        } else {
                            Ok(disk.get(artifact).cloned())
                        }
                    },
                )
                .unwrap();
                match decision {
                    ReuseDecision::RebuildRootfs { reason } => {
                        assert!(reason.contains(name), "unexpected reason: {reason}");
                    }
                    other => panic!("expected RebuildRootfs, got {other:?}"),
                }
            }
        }

        // Corrupted kernel artifact (digest differs) -> RebuildAll naming bzImage.
        let mut bad_bzimage = disk.clone();
        bad_bzimage.insert("bzImage".to_owned(), "corrupted_sha".to_owned());
        match decide_reuse(
            X86_64_SPEC.kernel_artifacts,
            Some(&stamp),
            "kern_in",
            "rfs_in",
            |name| Ok(bad_bzimage.get(name).cloned()),
        )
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
        match decide_reuse(
            X86_64_SPEC.kernel_artifacts,
            Some(&stamp),
            "kern_in",
            "rfs_in",
            |name| Ok(bad_manifest.get(name).cloned()),
        )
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
    fn decide_reuse_for_arm64_checks_image_and_rootfs() {
        let stamp = sample_arm64_stamp();
        let disk = stamp.artifacts.clone();

        assert_eq!(
            decide_reuse(
                ARM64_SPEC.kernel_artifacts,
                Some(&stamp),
                "kern_in",
                "rfs_in",
                |name| Ok(disk.get(name).cloned()),
            )
            .unwrap(),
            ReuseDecision::ReuseAll
        );

        let mut missing_image = disk.clone();
        missing_image.remove("Image");
        match decide_reuse(
            ARM64_SPEC.kernel_artifacts,
            Some(&stamp),
            "kern_in",
            "rfs_in",
            |name| Ok(missing_image.get(name).cloned()),
        )
        .unwrap()
        {
            ReuseDecision::RebuildAll { reason } => {
                assert!(reason.contains("Image"), "unexpected reason: {reason}");
            }
            other => panic!("expected RebuildAll, got {other:?}"),
        }

        let mut bad_image = disk.clone();
        bad_image.insert("Image".to_owned(), "corrupted_image".to_owned());
        match decide_reuse(
            ARM64_SPEC.kernel_artifacts,
            Some(&stamp),
            "kern_in",
            "rfs_in",
            |name| Ok(bad_image.get(name).cloned()),
        )
        .unwrap()
        {
            ReuseDecision::RebuildAll { reason } => {
                assert!(
                    reason.contains("Image") && reason.contains("corrupted_image"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected RebuildAll, got {other:?}"),
        }

        let mut missing_rootfs = disk;
        missing_rootfs.remove("rootfs.ext4");
        match decide_reuse(
            ARM64_SPEC.kernel_artifacts,
            Some(&stamp),
            "kern_in",
            "rfs_in",
            |name| Ok(missing_rootfs.get(name).cloned()),
        )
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
    }

    #[test]
    fn copy_sparse_keeps_the_bytes_and_the_length() {
        let dir = unique_tmp_path(&env::temp_dir().join("xtask-vivid-sparse"));
        let _guard = RemoveDirOnDrop(dir.clone());
        fs::create_dir_all(&dir).unwrap();

        // Data, then zeroes across several blocks, then data that ends inside a block of zeroes.
        let mut bytes = vec![0u8; 300 * 1024];
        bytes[..5].copy_from_slice(b"first");
        bytes[200 * 1024 + 7..][..4].copy_from_slice(b"last");
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        fs::write(&src, &bytes).unwrap();
        copy_sparse(&src, &dst).unwrap();
        assert!(fs::read(&dst).unwrap() == bytes);
    }

    #[test]
    fn check_host_tools_names_missing_cross_toolchain_host_gcc_and_libelf_only_when_needed() {
        let dir = unique_tmp_path(&env::temp_dir().join("xtask-vivid-tools"));
        let _guard = RemoveDirOnDrop(dir.clone());
        fs::create_dir_all(&dir).unwrap();

        let make_exec = |name: &str| {
            let path = dir.join(name);
            fs::write(&path, b"#!/bin/sh\n").unwrap();
            set_file_mode(&path, 0o755).unwrap();
        };

        for tool in [
            "gcc", "make", "flex", "bison", "bc", "xz", "mke2fs", "debugfs",
        ] {
            make_exec(tool);
        }

        let path_dirs = [dir.clone()];

        let cross = ARM64_SPEC.cross_compile("x86_64");
        let cross_tools =
            ["gcc", "ld", "objcopy", "ar", "nm"].map(|t| format!("aarch64-linux-gnu-{t}"));

        let err = check_host_tools_in(None, true, &path_dirs, &[], |_| true).unwrap_err();
        assert!(err.ends_with(": tune2fs"), "unexpected error: {err}");
        make_exec("tune2fs");
        assert!(check_host_tools_in(None, true, &path_dirs, &[], |_| true).is_ok());

        let err = check_host_tools_in(cross, false, &path_dirs, &[], |_| true).unwrap_err();
        assert!(
            err.contains("missing required host tools"),
            "unexpected error: {err}"
        );
        for tool in &cross_tools {
            assert!(err.contains(tool.as_str()), "{tool} not named: {err}");
        }
        assert!(
            !err.contains("make") && !err.contains("mke2fs"),
            "present tools should not be listed as missing: {err}"
        );

        for tool in &cross_tools[..4] {
            make_exec(tool);
        }
        let err = check_host_tools_in(cross, false, &path_dirs, &[], |_| true).unwrap_err();
        assert!(
            err.contains("aarch64-linux-gnu-nm") && !err.contains("aarch64-linux-gnu-gcc"),
            "unexpected error: {err}"
        );
        make_exec(&cross_tools[4]);
        assert!(check_host_tools_in(cross, false, &path_dirs, &[], |_| true).is_ok());

        let err = check_host_tools_in(cross, X86_64_SPEC.needs_libelf, &path_dirs, &[], |_| false)
            .unwrap_err();
        assert!(err.contains("gelf.h"), "unexpected error: {err}");
        assert!(
            check_host_tools_in(cross, ARM64_SPEC.needs_libelf, &path_dirs, &[], |_| false).is_ok()
        );

        fs::remove_file(dir.join("gcc")).unwrap();
        let err = check_host_tools_in(cross, false, &path_dirs, &[], |_| true).unwrap_err();
        assert!(
            err.ends_with(": gcc"),
            "the host gcc stays required for a cross build: {err}"
        );
    }

    #[test]
    fn format_debugfs_commands_sets_owner_and_timestamps() {
        let paths = vec!["/".to_owned(), "/bin/sh".to_owned()];
        let script = format_debugfs_commands(Path::new("/work"), &paths, 1_795_392_000);
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(
            lines,
            vec![
                "set_inode_field /cap/sh mode 0100755",
                "set_inode_field /mode-file mode 0100600",
                "set_inode_field /acl-file mode 0100640",
                "ea_set -f \"/work/capability\" /cap/sh security.capability",
                "ea_set -f \"/work/acl\" /acl-file system.posix_acl_access",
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

        let script = format_debugfs_commands(Path::new("build tree/work"), &[], 0);
        assert!(
            script
                .ends_with("ea_set -f \"build tree/work/acl\" /acl-file system.posix_acl_access\n"),
            "{script}"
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
            "6.1.193",
            "src_sha",
            "frag_sha",
            &[
                ("vmlinux", "vml_sha"),
                ("bzImage", "bzi_sha"),
                ("kernel.config", "cfg_sha"),
                ("rootfs.ext4", "rfs_sha"),
                (QUOTA_IMAGE, "quota_sha"),
            ],
            None,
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
                "rootfs-quota.ext4_sha256=quota_sha",
            ]
        );

        let m_agent = format_manifest(
            "6.1.193",
            "src_sha",
            "frag_sha",
            &[
                ("vmlinux", "vml_sha"),
                ("bzImage", "bzi_sha"),
                ("kernel.config", "cfg_sha"),
                ("rootfs.ext4", "rfs_sha"),
                (QUOTA_IMAGE, "quota_sha"),
            ],
            Some("agent_sha"),
        );
        assert!(m_agent.contains("vivid_agent_sha256=agent_sha\n"));

        let m_arm64 = format_manifest(
            "6.1.193",
            "src_sha",
            "frag_sha",
            &[
                ("Image", "img_sha"),
                ("kernel.config", "cfg_sha"),
                ("rootfs.ext4", "rfs_sha"),
                (QUOTA_IMAGE, "quota_sha"),
            ],
            None,
        );
        let arm64_lines: Vec<&str> = m_arm64.lines().collect();
        assert_eq!(
            arm64_lines,
            vec![
                "kernel_version=6.1.193",
                "source_archive_sha256=src_sha",
                "config_fragment_sha256=frag_sha",
                "Image_sha256=img_sha",
                "kernel.config_sha256=cfg_sha",
                "rootfs.ext4_sha256=rfs_sha",
                "rootfs-quota.ext4_sha256=quota_sha",
            ]
        );
        assert!(!m_arm64.contains("vmlinux"));
        assert!(!m_arm64.contains("bzImage"));
    }
}
