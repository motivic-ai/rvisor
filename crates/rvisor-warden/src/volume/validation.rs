use std::collections::HashMap;

use rvisor_blob::VolumeMountSpec;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{S_IFDIR, S_IFLNK, S_IFMT, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_warden_snapshot::VolumeMountManifestEntry;

use crate::error::WardenError;

/// Reserved guest path prefixes where shared volumes may not be mounted.
const RESERVED_MOUNT_PREFIXES: [&str; 4] = ["/proc", "/sys", "/dev", "/run/rvisor"];

/// Validate a guest volume mountpoint path.
///
/// Must be absolute, normalized (no trailing `/`, no `//`, no `.` or `..`), not `/`,
/// free of NUL bytes, and not `/proc`, `/sys`, `/dev`, `/run/rvisor`, or under them.
pub(crate) fn validate_volume_mount_path(path: &str) -> Result<(), String> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(format!(
            "volume guest path {path:?} must be an absolute path"
        ));
    }
    if path.as_bytes().contains(&0) {
        return Err(format!(
            "volume guest path {path:?} must not contain NUL bytes"
        ));
    }
    if path == "/" {
        return Err("volume guest path must not be `/`".into());
    }
    if path.ends_with('/') {
        return Err(format!(
            "volume guest path {path:?} must be normalized (no trailing `/`)"
        ));
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!(
                "volume guest path {path:?} must be normalized (no `//`, `.`, or `..`)"
            ));
        }
    }
    for prefix in RESERVED_MOUNT_PREFIXES {
        if path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|r| r.starts_with('/'))
        {
            return Err(format!(
                "volume guest path {path:?} cannot be under reserved path `{prefix}`"
            ));
        }
    }
    Ok(())
}

/// Return `true` if two normalized absolute mount paths are equal or one is an ancestor of the other.
pub(crate) fn volume_mount_paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
}

pub(crate) fn validate_volume_mount_specs(specs: &[VolumeMountSpec]) -> Result<(), String> {
    for (i, spec) in specs.iter().enumerate() {
        validate_volume_mount_path(&spec.path)?;
        for prev in &specs[..i] {
            if prev.path == spec.path {
                return Err(format!("duplicate volume guest path {:?}", spec.path));
            }
            if volume_mount_paths_overlap(&prev.path, &spec.path) {
                return Err(format!(
                    "overlapping volume guest paths {:?} and {:?}",
                    prev.path, spec.path
                ));
            }
        }
    }
    Ok(())
}

/// Walk and create each component of a validated absolute mountpoint without following symlinks.
pub(super) fn prepare_mountpoint_no_symlinks(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    path: &str,
) -> Result<(), WardenError> {
    let bytes = path.as_bytes();
    let mut i = 1;
    while i <= bytes.len() {
        if i == bytes.len() || bytes[i] == b'/' {
            let prefix = &bytes[..i];
            match vfs.lstat(thread, fs_ctx, prefix) {
                Ok(st) => {
                    let kind = st.mode & S_IFMT;
                    if kind == S_IFLNK {
                        return Err(WardenError::Volume(format!(
                            "volume mount path {path:?} traverses symlink {:?}",
                            String::from_utf8_lossy(prefix)
                        )));
                    }
                    if kind != S_IFDIR {
                        return Err(WardenError::Volume(format!(
                            "volume mount path {path:?}: component {:?} is not a directory ({:?})",
                            String::from_utf8_lossy(prefix),
                            Errno::ENOTDIR
                        )));
                    }
                }
                Err(Errno::ENOENT) => {
                    vfs.mkdir(thread, fs_ctx, prefix, 0o755).map_err(|errno| {
                        WardenError::Volume(format!(
                            "volume mount path {path:?}: mkdir {:?} failed: {errno:?}",
                            String::from_utf8_lossy(prefix)
                        ))
                    })?;
                }
                Err(errno) => {
                    return Err(WardenError::Volume(format!(
                        "volume mount path {path:?}: lstat {:?} failed: {errno:?}",
                        String::from_utf8_lossy(prefix)
                    )));
                }
            }
        }
        i += 1;
    }
    Ok(())
}

pub(crate) fn check_volume_mounts_match(
    manifest_mounts: &[VolumeMountManifestEntry],
    requested: &[VolumeMountSpec],
) -> Result<(), String> {
    if manifest_mounts.is_empty() && requested.is_empty() {
        return Ok(());
    }
    if manifest_mounts.is_empty() {
        let extra: Vec<String> = requested
            .iter()
            .map(|s| format!("{}:{}", s.volume_id, s.path))
            .collect();
        return Err(format!(
            "manifest has no mounted shared volumes, but --volume flags were supplied ({})",
            extra.join(", ")
        ));
    }
    if requested.is_empty() {
        let expected: Vec<String> = manifest_mounts
            .iter()
            .map(|m| format!("{}:{}", m.volume_id, m.mount_path))
            .collect();
        return Err(format!(
            "manifest requires mounted shared volumes ({}), but no --volume flags were supplied",
            expected.join(", ")
        ));
    }
    for entry in manifest_mounts {
        if entry.state_blob.is_some() {
            return Err(format!(
                "volume mount {} carries a state blob that this build does not restore",
                entry.mount_path
            ));
        }
    }
    validate_volume_mount_specs(requested)?;

    let req_by_path: HashMap<&str, &VolumeMountSpec> =
        requested.iter().map(|s| (s.path.as_str(), s)).collect();
    let man_by_path: HashMap<&str, &VolumeMountManifestEntry> = manifest_mounts
        .iter()
        .map(|m| (m.mount_path.as_str(), m))
        .collect();

    for entry in manifest_mounts {
        match req_by_path.get(entry.mount_path.as_str()) {
            None => {
                return Err(format!(
                    "volume mount mismatch: manifest expects volume {} at {} (ro={}), missing from --volume flags",
                    entry.volume_id, entry.mount_path, entry.read_only
                ));
            }
            Some(spec) => {
                if spec.volume_id != entry.volume_id {
                    return Err(format!(
                        "volume mount mismatch at {}: manifest expects volume_id {}, got {}",
                        entry.mount_path, entry.volume_id, spec.volume_id
                    ));
                }
                if spec.read_only != entry.read_only {
                    return Err(format!(
                        "volume mount mismatch at {}: manifest expects read_only={}, got {}",
                        entry.mount_path, entry.read_only, spec.read_only
                    ));
                }
            }
        }
    }
    for spec in requested {
        if !man_by_path.contains_key(spec.path.as_str()) {
            return Err(format!(
                "volume mount mismatch: unexpected --volume {} at {} not present in manifest",
                spec.volume_id, spec.path
            ));
        }
    }
    Ok(())
}
