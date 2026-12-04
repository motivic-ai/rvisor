//! Builder for the Vivid VNC + Chromium CDP desktop guest rootfs fixture
//! (`cargo xtask fixtures --vivid --vivid-desktop`).
//!
//! Produces under `target/fixtures/<arch>-vivid-desktop/`:
//! - `rootfs-desktop.ext4`: 2 GiB sparse ext4 root filesystem built from
//!   `docker/vivid-desktop.Dockerfile` with `/sbin/rvisor-vivid-agent` injected
//! - `MANIFEST`: SHA-256 digests of inputs and artifacts

use std::env;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::vivid_fixture::VividArch;
use crate::{run_checked, sha256_bytes, sha256_file, unique_tmp_path};

/// Bump whenever this builder's layout or recipe changes.
pub(crate) const VIVID_DESKTOP_BUILDER_VERSION: &str = "1";

const DESKTOP_DOCKERFILE_REL: &str = "docker/vivid-desktop.Dockerfile";
const DESKTOP_SCRIPTS_REL: &[&str] = &[
    "fixtures/vivid/desktop/rvisor-desktop-start",
    "fixtures/vivid/desktop/rvisor-desktop-ready",
    "fixtures/vivid/desktop/rvisor-desktop-ctl",
    "fixtures/vivid/desktop/vivid-desktop-init",
];

pub(crate) const DESKTOP_ROOTFS_IMAGE: &str = "rootfs-desktop.ext4";
const DESKTOP_ROOTFS_SIZE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DESKTOP_ROOTFS_UUID: &str = "8e6c2b40-9a1d-4c23-b5e7-1234567890cd";
const DESKTOP_ROOTFS_HASH_SEED: &str = "4f3e2d1c-0b9a-4876-a543-fedcba098765";
/// Unix epoch for `2026-11-23T00:00:00Z` (matches `vivid_fixture`).
const DESKTOP_SOURCE_DATE_EPOCH: u64 = 1_795_392_000;

const STAMP_FILE: &str = ".vivid-desktop-stamp";
const MANIFEST_FILE: &str = "MANIFEST";
const LOCK_FILE: &str = ".vivid-desktop.lock";

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct DesktopArchSpec {
    pub(crate) name: &'static str,
    pub(crate) out_dir_name: &'static str,
    pub(crate) docker_platform: &'static str,
    pub(crate) image_tag: &'static str,
}

pub(crate) fn desktop_arch_spec(arch: VividArch) -> DesktopArchSpec {
    match arch {
        VividArch::X86_64 => DesktopArchSpec {
            name: "x86_64",
            out_dir_name: "x86_64-vivid-desktop",
            docker_platform: "linux/amd64",
            image_tag: "rvisor-vivid-desktop:x86_64",
        },
        VividArch::Arm64 => DesktopArchSpec {
            name: "arm64",
            out_dir_name: "arm64-vivid-desktop",
            docker_platform: "linux/arm64",
            image_tag: "rvisor-vivid-desktop:arm64",
        },
    }
}

pub(crate) struct DesktopBuildOutcome {
    pub(crate) out_dir: PathBuf,
    pub(crate) reused: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DesktopBuildStamp {
    pub(crate) inputs_sha256: String,
    pub(crate) rootfs_sha256: String,
    pub(crate) manifest_sha256: String,
}

impl DesktopBuildStamp {
    pub(crate) fn to_text(&self) -> String {
        format!(
            "inputs_sha256={}\n{DESKTOP_ROOTFS_IMAGE}_sha256={}\n{MANIFEST_FILE}_sha256={}\n",
            self.inputs_sha256, self.rootfs_sha256, self.manifest_sha256
        )
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut inputs_sha256 = None;
        let mut rootfs_sha256 = None;
        let mut manifest_sha256 = None;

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
                "inputs_sha256" => inputs_sha256 = Some(val.to_owned()),
                "rootfs-desktop.ext4_sha256" => rootfs_sha256 = Some(val.to_owned()),
                "MANIFEST_sha256" => manifest_sha256 = Some(val.to_owned()),
                _ => return None,
            }
        }

        Some(Self {
            inputs_sha256: inputs_sha256?,
            rootfs_sha256: rootfs_sha256?,
            manifest_sha256: manifest_sha256?,
        })
    }
}

pub(crate) fn should_reuse_desktop(
    existing_stamp: Option<&DesktopBuildStamp>,
    desired_inputs: &str,
    mut actual_digest: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<bool, String> {
    let Some(stamp) = existing_stamp else {
        return Ok(false);
    };
    if stamp.inputs_sha256 != desired_inputs {
        return Ok(false);
    }
    if actual_digest(DESKTOP_ROOTFS_IMAGE)?.as_deref() != Some(stamp.rootfs_sha256.as_str()) {
        return Ok(false);
    }
    if actual_digest(MANIFEST_FILE)?.as_deref() != Some(stamp.manifest_sha256.as_str()) {
        return Ok(false);
    }
    Ok(true)
}

pub(crate) fn format_desktop_manifest(
    arch_name: &str,
    docker_platform: &str,
    dockerfile_sha256: &str,
    agent_sha256: &str,
    rootfs_sha256: &str,
) -> String {
    format!(
        "arch={arch_name}\n\
         docker_platform={docker_platform}\n\
         builder_version={VIVID_DESKTOP_BUILDER_VERSION}\n\
         dockerfile_sha256={dockerfile_sha256}\n\
         vivid_agent_sha256={agent_sha256}\n\
         {DESKTOP_ROOTFS_IMAGE}_sha256={rootfs_sha256}\n"
    )
}

struct DesktopBuildLock {
    _file: File,
}

fn acquire_lock(lock_path: &Path) -> Result<DesktopBuildLock, String> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .map_err(|e| format!("failed to open {}: {e}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(DesktopBuildLock { _file: file }),
        Err(TryLockError::WouldBlock) => {
            println!("==> waiting for another --vivid-desktop build in this checkout");
            file.lock()
                .map_err(|e| format!("failed to lock {}: {e}", lock_path.display()))?;
            Ok(DesktopBuildLock { _file: file })
        }
        Err(TryLockError::Error(e)) => Err(format!("failed to lock {}: {e}", lock_path.display())),
    }
}

struct RemoveContainerOnDrop(String);

impl Drop for RemoveContainerOnDrop {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub(crate) fn build_vivid_desktop(
    arch: VividArch,
    root: &Path,
    agent_path: &Path,
) -> Result<DesktopBuildOutcome, String> {
    let spec = desktop_arch_spec(arch);
    let fixtures_dir = root.join("target").join("fixtures");
    let _lock = acquire_lock(&fixtures_dir.join(LOCK_FILE))?;

    if !agent_path.is_file() {
        return Err(format!(
            "Vivid guest agent binary not found at {}",
            agent_path.display()
        ));
    }
    let dockerfile_path = root.join(DESKTOP_DOCKERFILE_REL);
    if !dockerfile_path.is_file() {
        return Err(format!(
            "missing Vivid desktop Dockerfile at {}",
            dockerfile_path.display()
        ));
    }

    let dockerfile_sha256 = sha256_file(&dockerfile_path)?;
    let agent_sha256 = sha256_file(agent_path)?;
    let mut inputs_desc = format!(
        "builder_version={VIVID_DESKTOP_BUILDER_VERSION}\n\
         arch={}\n\
         docker_platform={}\n\
         dockerfile_sha256={dockerfile_sha256}\n\
         vivid_agent_sha256={agent_sha256}\n",
        spec.name, spec.docker_platform
    );
    for &rel in DESKTOP_SCRIPTS_REL {
        let script_path = root.join(rel);
        if !script_path.is_file() {
            return Err(format!(
                "missing Vivid desktop script at {}",
                script_path.display()
            ));
        }
        let sha = sha256_file(&script_path)?;
        inputs_desc.push_str(&format!("{rel}={sha}\n"));
    }
    let inputs_sha256 = sha256_bytes(inputs_desc.as_bytes())?;

    let out_dir = fixtures_dir.join(spec.out_dir_name);
    let rootfs_dst = out_dir.join(DESKTOP_ROOTFS_IMAGE);
    let manifest_dst = out_dir.join(MANIFEST_FILE);
    let stamp_path = out_dir.join(STAMP_FILE);

    let existing_stamp = fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| DesktopBuildStamp::parse(&s));
    if should_reuse_desktop(existing_stamp.as_ref(), &inputs_sha256, |name| {
        let path = out_dir.join(name);
        if !fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Ok(None);
        }
        sha256_file(&path).map(Some)
    })? {
        return Ok(DesktopBuildOutcome {
            out_dir,
            reused: true,
        });
    }

    let mke2fs = find_desktop_host_tools()?;

    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
    let build_root = fixtures_dir.join("build");
    fs::create_dir_all(&build_root)
        .map_err(|e| format!("failed to create {}: {e}", build_root.display()))?;

    remove_if_exists(&stamp_path)?;
    remove_if_exists(&manifest_dst)?;

    println!(
        "==> Building {} Vivid desktop container image `{}` ({})",
        spec.name, spec.image_tag, spec.docker_platform
    );
    let mut build_cmd = Command::new("docker");
    build_cmd.current_dir(root).args([
        "build",
        "--platform",
        spec.docker_platform,
        "-t",
        spec.image_tag,
        "-f",
        DESKTOP_DOCKERFILE_REL,
        ".",
    ]);
    run_checked(
        &mut build_cmd,
        &format!("docker build Vivid desktop ({})", spec.name),
    )?;

    let create_out = Command::new("docker")
        .args(["create", "--platform", spec.docker_platform, spec.image_tag])
        .output()
        .map_err(|e| format!("failed to spawn `docker create`: {e}"))?;
    if !create_out.status.success() {
        return Err(format!(
            "`docker create` failed ({}): {}",
            create_out.status,
            String::from_utf8_lossy(&create_out.stderr).trim()
        ));
    }
    let container_id = String::from_utf8_lossy(&create_out.stdout)
        .trim()
        .to_owned();
    if container_id.is_empty() {
        return Err("`docker create` returned an empty container ID".to_owned());
    }
    let _container_guard = RemoveContainerOnDrop(container_id.clone());

    let staging = tempfile::Builder::new()
        .prefix("vivid-desktop-")
        .tempdir_in(&build_root)
        .map_err(|e| {
            format!(
                "failed to create staging dir in {}: {e}",
                build_root.display()
            )
        })?;

    println!(
        "==> Exporting Vivid desktop container filesystem into {}",
        staging.path().display()
    );
    export_container_to_dir(&container_id, staging.path())?;

    let sbin_dir = resolve_staging_sbin(staging.path())?;
    let agent_dst = sbin_dir.join("rvisor-vivid-agent");
    fs::copy(agent_path, &agent_dst).map_err(|e| {
        format!(
            "failed to copy {} -> {}: {e}",
            agent_path.display(),
            agent_dst.display()
        )
    })?;
    fs::set_permissions(&agent_dst, Permissions::from_mode(0o755))
        .map_err(|e| format!("failed to chmod {}: {e}", agent_dst.display()))?;

    println!(
        "==> Packing 2 GiB sparse ext4 Vivid desktop image at {}",
        rootfs_dst.display()
    );
    pack_ext4_image(&mke2fs, staging.path(), &rootfs_dst)?;

    let rootfs_sha256 = sha256_file(&rootfs_dst)?;
    let manifest_text = format_desktop_manifest(
        spec.name,
        spec.docker_platform,
        &dockerfile_sha256,
        &agent_sha256,
        &rootfs_sha256,
    );
    write_file_atomic(&manifest_dst, |tmp| {
        fs::write(tmp, manifest_text.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))
    })?;
    let manifest_sha256 = sha256_file(&manifest_dst)?;

    let stamp = DesktopBuildStamp {
        inputs_sha256,
        rootfs_sha256,
        manifest_sha256,
    };
    write_file_atomic(&stamp_path, |tmp| {
        fs::write(tmp, stamp.to_text().as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))
    })?;

    Ok(DesktopBuildOutcome {
        out_dir,
        reused: false,
    })
}

/// Resolves the destination directory for `/sbin/rvisor-vivid-agent` inside `staging` without
/// following a symlink that might point outside `staging` (Ubuntu 24.04 merges `/sbin` -> `usr/sbin`).
pub(crate) fn resolve_staging_sbin(staging: &Path) -> Result<PathBuf, String> {
    let sbin = staging.join("sbin");
    let target = match fs::symlink_metadata(&sbin) {
        Ok(meta) if meta.file_type().is_symlink() => staging.join("usr").join("sbin"),
        _ => sbin,
    };
    fs::create_dir_all(&target)
        .map_err(|e| format!("failed to create {}: {e}", target.display()))?;
    Ok(target)
}

fn export_container_to_dir(container_id: &str, dst: &Path) -> Result<(), String> {
    let mut exporter = Command::new("docker")
        .args(["export", container_id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn `docker export`: {e}"))?;
    let export_stdout = exporter
        .stdout
        .take()
        .ok_or_else(|| "missing `docker export` stdout pipe".to_owned())?;

    let tar_child = Command::new("tar")
        .arg("--no-same-owner")
        .arg("-xf")
        .arg("-")
        .arg("-C")
        .arg(dst)
        .stdin(Stdio::from(export_stdout))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();

    let tar_child = match tar_child {
        Ok(child) => child,
        Err(e) => {
            let _ = exporter.kill();
            let _ = exporter.wait();
            return Err(format!("failed to spawn `tar`: {e}"));
        }
    };

    let tar_out = tar_child
        .wait_with_output()
        .map_err(|e| format!("failed while waiting for `tar`: {e}"))?;
    let export_out = exporter
        .wait_with_output()
        .map_err(|e| format!("failed while waiting for `docker export`: {e}"))?;

    if !export_out.status.success() {
        return Err(format!(
            "`docker export` failed ({}): {}",
            export_out.status,
            String::from_utf8_lossy(&export_out.stderr).trim()
        ));
    }
    if !tar_out.status.success() {
        return Err(format!(
            "`tar` extract failed ({}): {}",
            tar_out.status,
            String::from_utf8_lossy(&tar_out.stderr).trim()
        ));
    }
    Ok(())
}

fn pack_ext4_image(mke2fs: &Path, staging: &Path, dst: &Path) -> Result<(), String> {
    let fake_time = DESKTOP_SOURCE_DATE_EPOCH.to_string();
    write_file_atomic(dst, |tmp_img| {
        let img_file = File::create(tmp_img)
            .map_err(|e| format!("failed to create {}: {e}", tmp_img.display()))?;
        img_file
            .set_len(DESKTOP_ROOTFS_SIZE_BYTES)
            .map_err(|e| format!("failed to size {}: {e}", tmp_img.display()))?;
        drop(img_file);

        let mut mkfs = Command::new(mke2fs);
        mkfs.env("E2FSPROGS_FAKE_TIME", &fake_time)
            .args([
                "-t",
                "ext4",
                "-b",
                "4096",
                "-L",
                "vivid-desktop",
                "-U",
                DESKTOP_ROOTFS_UUID,
                "-E",
                &format!("hash_seed={DESKTOP_ROOTFS_HASH_SEED},root_owner=0:0"),
                "-d",
            ])
            .arg(staging)
            .arg("-F")
            .arg(tmp_img);
        run_checked(&mut mkfs, "mke2fs -t ext4 (Vivid desktop rootfs)")
    })
}

fn find_desktop_host_tools() -> Result<PathBuf, String> {
    let path_dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    let sbin_dirs = [Path::new("/usr/sbin"), Path::new("/sbin")];
    let mut missing = Vec::new();
    for tool in ["docker", "tar"] {
        if find_executable_in(tool, &path_dirs, &[]).is_none() {
            missing.push(tool);
        }
    }
    let mke2fs = find_executable_in("mke2fs", &path_dirs, &sbin_dirs);
    if mke2fs.is_none() {
        missing.push("mke2fs");
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing required host tools for Vivid desktop fixture build: {}",
            missing.join(", ")
        ));
    }
    Ok(mke2fs.expect("checked above"))
}

fn find_executable_in(name: &str, path_dirs: &[PathBuf], extra_dirs: &[&Path]) -> Option<PathBuf> {
    for dir in path_dirs
        .iter()
        .map(PathBuf::as_path)
        .chain(extra_dirs.iter().copied())
    {
        let candidate = dir.join(name);
        if fs::metadata(&candidate)
            .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        {
            return Some(candidate);
        }
    }
    None
}

fn remove_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to remove {}: {e}", path.display())),
    }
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

#[cfg(test)]
#[path = "vivid_desktop_test.rs"]
mod tests;
