//! Builder for the x86-64 Vivid virtual machine guest fixture (`cargo xtask fixtures --vivid`).
//!
//! Produces under `target/fixtures/x86_64-vivid/`:
//! - `vmlinux`: uncompressed Linux ELF kernel
//! - `bzImage`: compressed boot image of the same kernel
//! - `kernel.config`: full resolved `.config`
//! - `rootfs.ext4`: 64 MiB ext4 root filesystem built without root privileges
//! - `MANIFEST`: pinned kernel version and SHA-256 digests of inputs and artifacts

use std::collections::HashSet;
use std::env;
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::{
    BUSYBOX_APK_SHA256_X86_64, EM_X86_64, FixtureArch, download_pinned, fetch_busybox, run_checked,
    sha256_file, unique_tmp_path,
};

/// Bump whenever this builder's layout, init script, or build recipe changes.
pub(crate) const VIVID_BUILDER_VERSION: &str = "1";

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

const VIVID_INIT_SCRIPT: &str = r#"#!/bin/sh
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

echo "VIVID-FIXTURE-READY" > /dev/console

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

exec /bin/sh </dev/console >/dev/console 2>&1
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
    pub(crate) builder_version: String,
    pub(crate) kernel_version: String,
    pub(crate) source_archive_sha256: String,
    pub(crate) config_fragment_sha256: String,
    pub(crate) busybox_sha256: String,
    pub(crate) vivid_agent_sha256: Option<String>,
}

impl BuildStamp {
    pub(crate) fn to_text(&self) -> String {
        let agent = self.vivid_agent_sha256.as_deref().unwrap_or("none");
        format!(
            "builder_version={}\n\
             kernel_version={}\n\
             source_archive_sha256={}\n\
             config_fragment_sha256={}\n\
             busybox_sha256={}\n\
             vivid_agent_sha256={agent}\n",
            self.builder_version,
            self.kernel_version,
            self.source_archive_sha256,
            self.config_fragment_sha256,
            self.busybox_sha256,
        )
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut builder_version = None;
        let mut kernel_version = None;
        let mut source_archive_sha256 = None;
        let mut config_fragment_sha256 = None;
        let mut busybox_sha256 = None;
        let mut vivid_agent_sha256 = None;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let (key, val) = line.split_once('=')?;
            match key {
                "builder_version" => builder_version = Some(val.to_owned()),
                "kernel_version" => kernel_version = Some(val.to_owned()),
                "source_archive_sha256" => source_archive_sha256 = Some(val.to_owned()),
                "config_fragment_sha256" => config_fragment_sha256 = Some(val.to_owned()),
                "busybox_sha256" => busybox_sha256 = Some(val.to_owned()),
                "vivid_agent_sha256" => {
                    vivid_agent_sha256 = Some(if val == "none" {
                        None
                    } else {
                        Some(val.to_owned())
                    });
                }
                _ => return None,
            }
        }

        Some(Self {
            builder_version: builder_version?,
            kernel_version: kernel_version?,
            source_archive_sha256: source_archive_sha256?,
            config_fragment_sha256: config_fragment_sha256?,
            busybox_sha256: busybox_sha256?,
            vivid_agent_sha256: vivid_agent_sha256?,
        })
    }

    pub(crate) fn kernel_matches(&self, other: &Self) -> bool {
        self.builder_version == other.builder_version
            && self.kernel_version == other.kernel_version
            && self.source_archive_sha256 == other.source_archive_sha256
            && self.config_fragment_sha256 == other.config_fragment_sha256
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        self == other
    }
}

/// Validates that `--vivid` is only requested for x86_64.
pub(crate) fn validate_vivid_arch(arch: FixtureArch, host_arch: &str) -> Result<(), String> {
    match arch {
        FixtureArch::X86_64 => Ok(()),
        FixtureArch::Auto if host_arch == "x86_64" => Ok(()),
        FixtureArch::Arm64 => Err(
            "the arm64 Vivid fixture is not available yet (pass `--arch x86_64` to build the x86_64 Vivid fixture)"
                .to_owned(),
        ),
        FixtureArch::All => Err(
            "the arm64 Vivid fixture is not available yet, so `--vivid` cannot be combined with `--arch all` (pass `--arch x86_64`)"
                .to_owned(),
        ),
        FixtureArch::Auto if host_arch == "aarch64" => Err(
            "the arm64 Vivid fixture is not available yet (host is aarch64; pass `--arch x86_64` on an x86_64 Linux host)"
                .to_owned(),
        ),
        FixtureArch::Auto => Err(format!(
            "Vivid fixture is only available for x86_64 (current host arch is `{host_arch}`; pass `--arch x86_64`)"
        )),
    }
}

/// Verifies that every `CONFIG_X=y` line in `fragment` is present as `CONFIG_X=y` in `dot_config`.
/// Returns `Err(missing)` listing the dropped option names in fragment order.
pub(crate) fn verify_config_fragment(fragment: &str, dot_config: &str) -> Result<(), Vec<String>> {
    let enabled: HashSet<&str> = dot_config.lines().map(str::trim).collect();
    let mut seen = HashSet::new();
    let mut missing = Vec::new();

    for raw in fragment.lines() {
        let line = raw.trim();
        if line.starts_with("CONFIG_")
            && line.ends_with("=y")
            && seen.insert(line)
            && !enabled.contains(line)
        {
            let sym = line.strip_suffix("=y").unwrap_or(line);
            missing.push(sym.to_owned());
        }
    }

    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

pub(crate) fn build_x86_64(
    root: &Path,
    vivid_agent: Option<&Path>,
) -> Result<VividBuildOutcome, String> {
    let fragment_path = root.join(VIVID_CONFIG_FRAGMENT_REL);
    if !fragment_path.is_file() {
        return Err(format!(
            "missing Vivid kernel configuration fragment at {}",
            fragment_path.display()
        ));
    }
    let fragment_sha256 = sha256_file(&fragment_path)?;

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

    // Reuse the pinned static x86-64 busybox fetched by the gate fixture code.
    let musl_x86_64_dir = root
        .join("target")
        .join("fixtures")
        .join("x86_64-linux-musl");
    fs::create_dir_all(&musl_x86_64_dir)
        .map_err(|e| format!("failed to create {}: {e}", musl_x86_64_dir.display()))?;
    fetch_busybox(
        root,
        &musl_x86_64_dir,
        "x86_64",
        BUSYBOX_APK_SHA256_X86_64,
        EM_X86_64,
    )?;
    let busybox_path = musl_x86_64_dir.join("busybox");
    let busybox_sha256 = sha256_file(&busybox_path)?;

    let out_dir = root.join("target").join("fixtures").join("x86_64-vivid");
    let vmlinux_dst = out_dir.join("vmlinux");
    let bzimage_dst = out_dir.join("bzImage");
    let config_dst = out_dir.join("kernel.config");
    let rootfs_dst = out_dir.join("rootfs.ext4");
    let manifest_dst = out_dir.join(MANIFEST_FILE);
    let stamp_path = out_dir.join(STAMP_FILE);

    let desired_stamp = BuildStamp {
        builder_version: VIVID_BUILDER_VERSION.to_owned(),
        kernel_version: VIVID_KERNEL_VERSION.to_owned(),
        source_archive_sha256: VIVID_KERNEL_SHA256.to_owned(),
        config_fragment_sha256: fragment_sha256.clone(),
        busybox_sha256,
        vivid_agent_sha256: vivid_agent_sha256.clone(),
    };

    let existing_stamp = fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| BuildStamp::parse(&s));

    let all_artifacts_present = [
        &vmlinux_dst,
        &bzimage_dst,
        &config_dst,
        &rootfs_dst,
        &manifest_dst,
    ]
    .iter()
    .all(|p| is_non_empty_file(p));

    if all_artifacts_present
        && existing_stamp
            .as_ref()
            .is_some_and(|s| s.matches(&desired_stamp))
    {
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

    let mke2fs_bin = check_host_tools()?;

    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
    let build_root = root.join("target").join("fixtures").join("build");
    fs::create_dir_all(&build_root)
        .map_err(|e| format!("failed to create {}: {e}", build_root.display()))?;

    let kernel_artifacts_present = [&vmlinux_dst, &bzimage_dst, &config_dst]
        .iter()
        .all(|p| is_non_empty_file(p));
    let kernel_reusable = kernel_artifacts_present
        && existing_stamp
            .as_ref()
            .is_some_and(|s| s.kernel_matches(&desired_stamp));

    if kernel_reusable {
        println!(
            "==> Reusing cached Vivid Linux {VIVID_KERNEL_VERSION} kernel in {} (only rebuilding rootfs)",
            out_dir.display()
        );
    } else {
        build_kernel(
            root,
            &build_root,
            &fragment_path,
            &vmlinux_dst,
            &bzimage_dst,
            &config_dst,
        )?;
    }

    build_rootfs(
        &build_root,
        &mke2fs_bin,
        &busybox_path,
        vivid_agent,
        &rootfs_dst,
    )?;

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
    write_atomic(&manifest_dst, manifest_text.as_bytes())?;
    write_atomic(&stamp_path, desired_stamp.to_text().as_bytes())?;

    Ok(VividBuildOutcome {
        out_dir,
        reused: false,
    })
}

fn is_non_empty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn check_host_tools() -> Result<PathBuf, String> {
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
    if !has_gelf_header(gcc_path.as_deref()) {
        missing.push("gelf.h (libelf-dev / elfutils-libelf-devel)");
    }

    if !missing.is_empty() {
        return Err(format!(
            "missing required host tools for Vivid fixture build: {}",
            missing.join(", ")
        ));
    }

    Ok(mke2fs_path.expect("checked above"))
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

    let src_dir = ensure_kernel_source_extracted(build_root, &archive_path)?;

    let obj_dir = build_root.join("x86_64-vivid-kernel");
    if obj_dir.exists() {
        fs::remove_dir_all(&obj_dir)
            .map_err(|e| format!("failed to clean {}: {e}", obj_dir.display()))?;
    }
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
    if let Err(missing) = verify_config_fragment(&fragment_text, &dot_config_text) {
        return Err(format!(
            "Vivid kernel config fragment options were silently dropped by Kconfig: {}",
            missing.join(", ")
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

    copy_atomic(&obj_dir.join("vmlinux"), vmlinux_dst)?;
    copy_atomic(&obj_dir.join("arch/x86/boot/bzImage"), bzimage_dst)?;
    copy_atomic(&dot_config_path, config_dst)?;
    Ok(())
}

fn configure_kbuild_env(cmd: &mut Command) {
    cmd.env("KBUILD_BUILD_USER", KBUILD_BUILD_USER)
        .env("KBUILD_BUILD_HOST", KBUILD_BUILD_HOST)
        .env("KBUILD_BUILD_TIMESTAMP", KBUILD_BUILD_TIMESTAMP)
        .env("SOURCE_DATE_EPOCH", SOURCE_DATE_EPOCH.to_string());
}

fn ensure_kernel_source_extracted(
    build_root: &Path,
    archive_path: &Path,
) -> Result<PathBuf, String> {
    let src_dir = build_root.join(format!("linux-{VIVID_KERNEL_VERSION}"));
    let stamp = src_dir.join(".extracted-sha256");
    if src_dir.is_dir() && fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == VIVID_KERNEL_SHA256)
    {
        return Ok(src_dir);
    }

    println!("==> Extracting Linux {VIVID_KERNEL_VERSION} source tree");
    let tmp_parent = unique_tmp_path(&src_dir);
    fs::create_dir_all(&tmp_parent)
        .map_err(|e| format!("failed to create {}: {e}", tmp_parent.display()))?;

    let mut tar = Command::new("tar");
    tar.arg("-xJf").arg(archive_path).arg("-C").arg(&tmp_parent);
    let res = run_checked(&mut tar, "extract Linux kernel archive").and_then(|()| {
        let extracted = tmp_parent.join(format!("linux-{VIVID_KERNEL_VERSION}"));
        if !extracted.is_dir() {
            return Err(format!(
                "expected extracted kernel source directory {}",
                extracted.display()
            ));
        }
        fs::write(
            extracted.join(".extracted-sha256"),
            format!("{VIVID_KERNEL_SHA256}\n"),
        )
        .map_err(|e| format!("failed to write extraction stamp: {e}"))?;
        if src_dir.exists() {
            fs::remove_dir_all(&src_dir)
                .map_err(|e| format!("failed to replace {}: {e}", src_dir.display()))?;
        }
        fs::rename(&extracted, &src_dir).map_err(|e| {
            format!(
                "failed to move {} -> {}: {e}",
                extracted.display(),
                src_dir.display()
            )
        })
    });
    let _ = fs::remove_dir_all(&tmp_parent);
    res.map(|()| src_dir)
}

fn build_rootfs(
    build_root: &Path,
    mke2fs_bin: &Path,
    busybox_path: &Path,
    vivid_agent: Option<&Path>,
    rootfs_dst: &Path,
) -> Result<(), String> {
    println!("==> Building 64 MiB ext4 Vivid root filesystem");
    let staging = unique_tmp_path(&build_root.join("vivid-rootfs-staging"));
    let tmp_img = unique_tmp_path(rootfs_dst);

    let res = (|| -> Result<(), String> {
        populate_rootfs_tree(&staging, busybox_path, vivid_agent)?;

        let img_file = File::create(&tmp_img)
            .map_err(|e| format!("failed to create {}: {e}", tmp_img.display()))?;
        img_file
            .set_len(ROOTFS_SIZE_BYTES)
            .map_err(|e| format!("failed to size {}: {e}", tmp_img.display()))?;
        drop(img_file);

        let mut mkfs = Command::new(mke2fs_bin);
        mkfs.env("SOURCE_DATE_EPOCH", SOURCE_DATE_EPOCH.to_string())
            .env("E2FSPROGS_FAKE_TIME", SOURCE_DATE_EPOCH.to_string())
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
            .arg(&tmp_img);
        run_checked(&mut mkfs, "mke2fs -t ext4 (Vivid rootfs)")?;

        fs::rename(&tmp_img, rootfs_dst).map_err(|e| {
            format!(
                "failed to atomically rename {} -> {}: {e}",
                tmp_img.display(),
                rootfs_dst.display()
            )
        })
    })();

    let _ = fs::remove_dir_all(&staging);
    if res.is_err() {
        let _ = fs::remove_file(&tmp_img);
    }
    res
}

fn populate_rootfs_tree(
    staging: &Path,
    busybox_path: &Path,
    vivid_agent: Option<&Path>,
) -> Result<(), String> {
    let fixed_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(SOURCE_DATE_EPOCH);

    create_dir_mode(staging, 0o755)?;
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
    }

    let bb_dst = staging.join("bin").join("busybox");
    fs::copy(busybox_path, &bb_dst).map_err(|e| {
        format!(
            "failed to copy {} -> {}: {e}",
            busybox_path.display(),
            bb_dst.display()
        )
    })?;
    set_file_mode_and_mtime(&bb_dst, 0o755, fixed_mtime)?;

    for applet in BUSYBOX_BIN_APPLETS {
        let link_path = staging.join("bin").join(applet);
        symlink("busybox", &link_path)
            .map_err(|e| format!("failed to symlink {}: {e}", link_path.display()))?;
    }
    for applet in BUSYBOX_SBIN_APPLETS {
        let link_path = staging.join("sbin").join(applet);
        symlink("../bin/busybox", &link_path)
            .map_err(|e| format!("failed to symlink {}: {e}", link_path.display()))?;
    }

    let init_dst = staging.join("sbin").join("vivid-init");
    fs::write(&init_dst, VIVID_INIT_SCRIPT)
        .map_err(|e| format!("failed to write {}: {e}", init_dst.display()))?;
    set_file_mode_and_mtime(&init_dst, 0o755, fixed_mtime)?;

    if let Some(agent_src) = vivid_agent {
        let agent_dst = staging.join("sbin").join("rvisor-vivid-agent");
        fs::copy(agent_src, &agent_dst).map_err(|e| {
            format!(
                "failed to copy {} -> {}: {e}",
                agent_src.display(),
                agent_dst.display()
            )
        })?;
        set_file_mode_and_mtime(&agent_dst, 0o755, fixed_mtime)?;
    }

    // Re-apply directory mtimes after populating their entries.
    for rel in [
        "bin", "sbin", "proc", "sys", "dev", "run", "tmp", "root", "etc",
    ] {
        let _ = File::open(staging.join(rel)).and_then(|f| f.set_modified(fixed_mtime));
    }
    let _ = File::open(staging).and_then(|f| f.set_modified(fixed_mtime));

    Ok(())
}

fn create_dir_mode(path: &Path, mode: u32) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    fs::set_permissions(path, Permissions::from_mode(mode))
        .map_err(|e| format!("failed to chmod {}: {e}", path.display()))
}

fn set_file_mode_and_mtime(path: &Path, mode: u32, mtime: SystemTime) -> Result<(), String> {
    fs::set_permissions(path, Permissions::from_mode(mode))
        .map_err(|e| format!("failed to chmod {}: {e}", path.display()))?;
    File::open(path)
        .and_then(|f| f.set_modified(mtime))
        .map_err(|e| format!("failed to set mtime on {}: {e}", path.display()))
}

fn copy_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = unique_tmp_path(dst);
    let res = fs::copy(src, &tmp)
        .map_err(|e| format!("failed to copy {} -> {}: {e}", src.display(), tmp.display()))
        .and_then(|_| {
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

fn write_atomic(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = unique_tmp_path(dst);
    let res = fs::write(&tmp, bytes)
        .map_err(|e| format!("failed to write {}: {e}", tmp.display()))
        .and_then(|()| {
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

    #[test]
    fn validate_vivid_arch_rejects_arm64_and_all_and_allows_x86_64() {
        assert!(validate_vivid_arch(FixtureArch::X86_64, "x86_64").is_ok());
        assert!(validate_vivid_arch(FixtureArch::X86_64, "aarch64").is_ok());
        assert!(validate_vivid_arch(FixtureArch::Auto, "x86_64").is_ok());

        let err_arm64 = validate_vivid_arch(FixtureArch::Arm64, "x86_64").unwrap_err();
        assert!(
            err_arm64.contains("arm64") && err_arm64.contains("not available"),
            "unexpected error: {err_arm64}"
        );

        let err_all = validate_vivid_arch(FixtureArch::All, "x86_64").unwrap_err();
        assert!(
            err_all.contains("arm64") && err_all.contains("not available"),
            "unexpected error: {err_all}"
        );

        let err_auto_arm = validate_vivid_arch(FixtureArch::Auto, "aarch64").unwrap_err();
        assert!(
            err_auto_arm.contains("arm64") && err_auto_arm.contains("not available"),
            "unexpected error: {err_auto_arm}"
        );
    }

    #[test]
    fn verify_config_fragment_detects_silently_dropped_options() {
        let fragment = "\
# comment
CONFIG_64BIT=y
CONFIG_VIRTIO_MMIO=y
CONFIG_VIRTIO_NET=y
# CONFIG_MODULES is not set
CONFIG_NR_CPUS=64
";
        let ok_config = "\
CONFIG_64BIT=y
CONFIG_VIRTIO_MMIO=y
CONFIG_VIRTIO_NET=y
CONFIG_OTHER=y
";
        assert_eq!(verify_config_fragment(fragment, ok_config), Ok(()));

        let dropped_config = "\
CONFIG_64BIT=y
# CONFIG_VIRTIO_MMIO is not set
CONFIG_VIRTIO_NET=m
";
        let missing = verify_config_fragment(fragment, dropped_config).unwrap_err();
        assert_eq!(
            missing,
            vec![
                "CONFIG_VIRTIO_MMIO".to_owned(),
                "CONFIG_VIRTIO_NET".to_owned()
            ]
        );
    }

    #[test]
    fn build_stamp_roundtrips_and_detects_changes() {
        let base = BuildStamp {
            builder_version: "1".to_owned(),
            kernel_version: "6.1.193".to_owned(),
            source_archive_sha256: "aaa".to_owned(),
            config_fragment_sha256: "bbb".to_owned(),
            busybox_sha256: "ccc".to_owned(),
            vivid_agent_sha256: None,
        };
        let parsed = BuildStamp::parse(&base.to_text()).expect("parse valid stamp");
        assert_eq!(parsed, base);
        assert!(parsed.matches(&base));
        assert!(parsed.kernel_matches(&base));

        // Changing builder version invalidates both kernel and full stamp.
        let mut diff_builder = base.clone();
        diff_builder.builder_version = "2".to_owned();
        assert!(!base.matches(&diff_builder));
        assert!(!base.kernel_matches(&diff_builder));

        // Changing source archive digest invalidates both kernel and full stamp.
        let mut diff_src = base.clone();
        diff_src.source_archive_sha256 = "zzz".to_owned();
        assert!(!base.matches(&diff_src));
        assert!(!base.kernel_matches(&diff_src));

        // Changing config fragment digest invalidates both kernel and full stamp.
        let mut diff_frag = base.clone();
        diff_frag.config_fragment_sha256 = "yyy".to_owned();
        assert!(!base.matches(&diff_frag));
        assert!(!base.kernel_matches(&diff_frag));

        // Adding a vivid agent invalidates the full stamp (rootfs) while keeping kernel reusable.
        let mut with_agent = base.clone();
        with_agent.vivid_agent_sha256 = Some("ddd".to_owned());
        let parsed_agent = BuildStamp::parse(&with_agent.to_text()).expect("parse agent stamp");
        assert_eq!(parsed_agent, with_agent);
        assert!(!base.matches(&with_agent));
        assert!(base.kernel_matches(&with_agent));

        // Malformed or partial stamp fails to parse.
        assert!(BuildStamp::parse("builder_version=1\n").is_none());
        assert!(BuildStamp::parse("unknown_key=1\n").is_none());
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
