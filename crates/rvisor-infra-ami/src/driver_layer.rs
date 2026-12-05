//! Host `--nvidia-driver-layer` directory population for GPU worker AMIs (#1779).
//!
//! Discovers host NVIDIA userspace libraries, utility/compute tools, and the
//! `rvisor-gpu-checkpoint` helper binary, stages them atomically into a target
//! `--nvidia-driver-layer` directory (hardlink with copy fallback, preserving
//! executable permissions on tools and helper), creates SONAME symlinks, and
//! returns a deterministic [`DriverLayerReport`] with SHA-256 digests.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest as _, Sha256};

/// Guest helper binary invoked by `rvisor-warden` around GPU snapshots.
pub const CHECKPOINT_HELPER_BIN: &str = "rvisor-gpu-checkpoint";

/// Target guest architecture for the populated NVIDIA driver layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DriverLayerArch {
    X86_64,
    Aarch64,
}

impl DriverLayerArch {
    /// Relative library directory inside the populated `--nvidia-driver-layer`.
    #[must_use]
    pub const fn guest_lib_rel_dir(self) -> &'static str {
        match self {
            Self::X86_64 => "usr/lib/x86_64-linux-gnu",
            Self::Aarch64 => "usr/lib/aarch64-linux-gnu",
        }
    }

    /// Relative binary directory inside the populated `--nvidia-driver-layer`.
    #[must_use]
    pub const fn guest_bin_rel_dir() -> &'static str {
        "usr/bin"
    }

    /// Canonical architecture identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

/// Category of an entry placed into the populated driver layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DriverLayerEntryKind {
    Library,
    Tool,
    CheckpointHelper,
}

/// Configuration for [`populate_nvidia_driver_layer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverLayerPopulateConfig {
    /// Exact NVIDIA host driver version string (e.g. `"580.95.05"`).
    pub driver_version: String,
    /// Target architecture layout inside `target_dir`.
    pub arch: DriverLayerArch,
    /// Host directories searched in order for versioned NVIDIA shared libraries.
    pub host_lib_dirs: Vec<PathBuf>,
    /// Host directories searched in order for NVIDIA userspace tools (and
    /// `rvisor-gpu-checkpoint` when `checkpoint_helper_path` is `None`).
    pub host_bin_dirs: Vec<PathBuf>,
    /// Explicit host path to `rvisor-gpu-checkpoint`, overriding `host_bin_dirs`.
    pub checkpoint_helper_path: Option<PathBuf>,
    /// When `true`, fail if `rvisor-gpu-checkpoint` is missing or not executable.
    pub require_checkpoint_helper: bool,
    /// Destination `--nvidia-driver-layer` directory to populate atomically.
    pub target_dir: PathBuf,
}

/// One file materialized into the `--nvidia-driver-layer` directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PopulatedDriverFile {
    /// Logical file name (e.g. `"libcuda.so.580.95.05"`, `"nvidia-smi"`, `"rvisor-gpu-checkpoint"`).
    pub name: String,
    pub kind: DriverLayerEntryKind,
    /// Resolved host source path.
    pub source_path: PathBuf,
    /// Path relative to `target_dir` (e.g. `usr/lib/x86_64-linux-gnu/libcuda.so.580.95.05`).
    pub relative_path: PathBuf,
    /// Relative SONAME symlink paths created alongside `relative_path`.
    pub symlinks: Vec<PathBuf>,
    pub size_bytes: u64,
    pub sha256: [u8; 32],
    pub executable: bool,
}

/// Summary report returned by [`populate_nvidia_driver_layer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverLayerReport {
    pub driver_version: String,
    pub arch: DriverLayerArch,
    pub target_dir: PathBuf,
    pub files: Vec<PopulatedDriverFile>,
    pub checkpoint_helper_included: bool,
    pub total_bytes: u64,
    pub manifest_sha256: [u8; 32],
}

/// Errors returned by [`populate_nvidia_driver_layer`].
#[derive(Debug)]
pub enum DriverLayerError {
    InvalidConfig(String),
    MissingRequiredFile {
        name: String,
        searched: Vec<PathBuf>,
    },
    NotExecutable {
        name: String,
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for DriverLayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid driver layer config: {msg}"),
            Self::MissingRequiredFile { name, searched } => write!(
                f,
                "required NVIDIA driver-layer file `{name}` not found (searched {} path(s))",
                searched.len()
            ),
            Self::NotExecutable { name, path } => write!(
                f,
                "driver-layer executable `{name}` at {} does not have execute permissions",
                path.display()
            ),
            Self::Io { path, source } => {
                write!(f, "driver-layer I/O error at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for DriverLayerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

struct LibrarySpec {
    stem: &'static str,
    required: bool,
    symlinks: &'static [(&'static str, Option<&'static str>)],
}

struct ToolSpec {
    name: &'static str,
    required: bool,
}

/// Matches the NVIDIA userspace library catalogue expected by `rvisor-warden-gpu`.
const LIBRARY_CATALOG: &[LibrarySpec] = &[
    LibrarySpec {
        stem: "libcuda.so",
        required: true,
        symlinks: &[("libcuda.so.1", None), ("libcuda.so", Some("libcuda.so.1"))],
    },
    LibrarySpec {
        stem: "libnvidia-ml.so",
        required: true,
        symlinks: &[
            ("libnvidia-ml.so.1", None),
            ("libnvidia-ml.so", Some("libnvidia-ml.so.1")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-ptxjitcompiler.so",
        required: false,
        symlinks: &[
            ("libnvidia-ptxjitcompiler.so.1", None),
            (
                "libnvidia-ptxjitcompiler.so",
                Some("libnvidia-ptxjitcompiler.so.1"),
            ),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-nvvm.so",
        required: false,
        symlinks: &[
            ("libnvidia-nvvm.so.4", None),
            ("libnvidia-nvvm.so", Some("libnvidia-nvvm.so.4")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-gpucomp.so",
        required: false,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-fatbinaryloader.so",
        required: false,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-opencl.so",
        required: false,
        symlinks: &[("libnvidia-opencl.so.1", None)],
    },
    LibrarySpec {
        stem: "libcudadebugger.so",
        required: false,
        symlinks: &[("libcudadebugger.so.1", None)],
    },
    LibrarySpec {
        stem: "libnvidia-pkcs11-openssl3.so",
        required: false,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-pkcs11.so",
        required: false,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-tls.so",
        required: false,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-cfg.so",
        required: false,
        symlinks: &[
            ("libnvidia-cfg.so.1", None),
            ("libnvidia-cfg.so", Some("libnvidia-cfg.so.1")),
        ],
    },
    LibrarySpec {
        stem: "libnvcuvid.so",
        required: false,
        symlinks: &[
            ("libnvcuvid.so.1", None),
            ("libnvcuvid.so", Some("libnvcuvid.so.1")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-encode.so",
        required: false,
        symlinks: &[
            ("libnvidia-encode.so.1", None),
            ("libnvidia-encode.so", Some("libnvidia-encode.so.1")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-opticalflow.so",
        required: false,
        symlinks: &[
            ("libnvidia-opticalflow.so.1", None),
            (
                "libnvidia-opticalflow.so",
                Some("libnvidia-opticalflow.so.1"),
            ),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-fbc.so",
        required: false,
        symlinks: &[
            ("libnvidia-fbc.so.1", None),
            ("libnvidia-fbc.so", Some("libnvidia-fbc.so.1")),
        ],
    },
];

const TOOL_CATALOG: &[ToolSpec] = &[
    ToolSpec {
        name: "nvidia-smi",
        required: true,
    },
    ToolSpec {
        name: "nvidia-debugdump",
        required: false,
    },
    ToolSpec {
        name: "nvidia-persistenced",
        required: false,
    },
    ToolSpec {
        name: "nvidia-cuda-mps-control",
        required: false,
    },
    ToolSpec {
        name: "nvidia-cuda-mps-server",
        required: false,
    },
];

struct PlannedEntry {
    name: String,
    kind: DriverLayerEntryKind,
    source_path: PathBuf,
    relative_path: PathBuf,
    symlinks: Vec<(String, String)>,
    executable: bool,
}

/// Discover NVIDIA userspace libraries/tools plus optional `rvisor-gpu-checkpoint`,
/// populate `config.target_dir` atomically, and return SHA-256 digests and metadata.
pub fn populate_nvidia_driver_layer(
    config: &DriverLayerPopulateConfig,
) -> Result<DriverLayerReport, DriverLayerError> {
    validate_config(config)?;

    let lib_rel_dir = Path::new(config.arch.guest_lib_rel_dir());
    let bin_rel_dir = Path::new(DriverLayerArch::guest_bin_rel_dir());

    let mut planned: Vec<PlannedEntry> = Vec::new();

    for spec in LIBRARY_CATALOG {
        let filename = format!("{}.{}", spec.stem, config.driver_version);
        if let Some(src) = find_regular_file(&config.host_lib_dirs, &filename) {
            let symlinks = spec
                .symlinks
                .iter()
                .map(|(link_name, target)| {
                    (
                        (*link_name).to_owned(),
                        target.unwrap_or(filename.as_str()).to_owned(),
                    )
                })
                .collect();
            planned.push(PlannedEntry {
                name: filename.clone(),
                kind: DriverLayerEntryKind::Library,
                source_path: src,
                relative_path: lib_rel_dir.join(&filename),
                symlinks,
                executable: false,
            });
        } else if spec.required {
            return Err(DriverLayerError::MissingRequiredFile {
                name: filename,
                searched: config.host_lib_dirs.clone(),
            });
        }
    }

    for spec in TOOL_CATALOG {
        if let Some(src) = find_regular_file(&config.host_bin_dirs, spec.name) {
            ensure_executable(spec.name, &src)?;
            planned.push(PlannedEntry {
                name: spec.name.to_owned(),
                kind: DriverLayerEntryKind::Tool,
                source_path: src,
                relative_path: bin_rel_dir.join(spec.name),
                symlinks: Vec::new(),
                executable: true,
            });
        } else if spec.required {
            return Err(DriverLayerError::MissingRequiredFile {
                name: spec.name.to_owned(),
                searched: config.host_bin_dirs.clone(),
            });
        }
    }

    let mut checkpoint_helper_included = false;
    match &config.checkpoint_helper_path {
        Some(explicit) => {
            if !is_regular_file(explicit) {
                return Err(DriverLayerError::MissingRequiredFile {
                    name: CHECKPOINT_HELPER_BIN.to_owned(),
                    searched: vec![explicit.clone()],
                });
            }
            ensure_executable(CHECKPOINT_HELPER_BIN, explicit)?;
            planned.push(PlannedEntry {
                name: CHECKPOINT_HELPER_BIN.to_owned(),
                kind: DriverLayerEntryKind::CheckpointHelper,
                source_path: explicit.clone(),
                relative_path: bin_rel_dir.join(CHECKPOINT_HELPER_BIN),
                symlinks: Vec::new(),
                executable: true,
            });
            checkpoint_helper_included = true;
        }
        None => {
            if let Some(src) = find_regular_file(&config.host_bin_dirs, CHECKPOINT_HELPER_BIN) {
                ensure_executable(CHECKPOINT_HELPER_BIN, &src)?;
                planned.push(PlannedEntry {
                    name: CHECKPOINT_HELPER_BIN.to_owned(),
                    kind: DriverLayerEntryKind::CheckpointHelper,
                    source_path: src,
                    relative_path: bin_rel_dir.join(CHECKPOINT_HELPER_BIN),
                    symlinks: Vec::new(),
                    executable: true,
                });
                checkpoint_helper_included = true;
            } else if config.require_checkpoint_helper {
                return Err(DriverLayerError::MissingRequiredFile {
                    name: CHECKPOINT_HELPER_BIN.to_owned(),
                    searched: config.host_bin_dirs.clone(),
                });
            }
        }
    }

    let staging_dir = create_staging_dir(&config.target_dir)?;
    let stage_result = (|| -> Result<(Vec<PopulatedDriverFile>, u64), DriverLayerError> {
        let mut files = Vec::with_capacity(planned.len());
        let mut total_bytes = 0u64;

        for entry in planned {
            let dest = staging_dir.join(&entry.relative_path);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|source| DriverLayerError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            stage_file(&entry.source_path, &dest, entry.executable)?;

            let mut symlink_rel_paths = Vec::with_capacity(entry.symlinks.len());
            if let Some(rel_parent) = entry.relative_path.parent() {
                for (link_name, target) in &entry.symlinks {
                    let link_rel = rel_parent.join(link_name);
                    let link_abs = staging_dir.join(&link_rel);
                    create_relative_symlink(target, &link_abs)?;
                    symlink_rel_paths.push(link_rel);
                }
            }

            let (size_bytes, sha256) = hash_file(&dest)?;
            total_bytes = total_bytes.saturating_add(size_bytes);
            files.push(PopulatedDriverFile {
                name: entry.name,
                kind: entry.kind,
                source_path: entry.source_path,
                relative_path: entry.relative_path,
                symlinks: symlink_rel_paths,
                size_bytes,
                sha256,
                executable: entry.executable,
            });
        }

        swap_staging_into_target(&staging_dir, &config.target_dir)?;
        Ok((files, total_bytes))
    })();

    let (files, total_bytes) = match stage_result {
        Ok(res) => res,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
    };

    let manifest_sha256 = compute_manifest_digest(&config.driver_version, config.arch, &files);
    Ok(DriverLayerReport {
        driver_version: config.driver_version.clone(),
        arch: config.arch,
        target_dir: config.target_dir.clone(),
        files,
        checkpoint_helper_included,
        total_bytes,
        manifest_sha256,
    })
}

fn validate_config(config: &DriverLayerPopulateConfig) -> Result<(), DriverLayerError> {
    let ver = config.driver_version.as_str();
    if ver.is_empty()
        || !ver.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || ver.starts_with('.')
        || ver.ends_with('.')
        || ver.contains("..")
    {
        return Err(DriverLayerError::InvalidConfig(format!(
            "invalid NVIDIA driver version `{ver}`"
        )));
    }
    if config.target_dir.as_os_str().is_empty() {
        return Err(DriverLayerError::InvalidConfig(
            "target_dir must not be empty".into(),
        ));
    }
    Ok(())
}

fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn find_regular_file(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(name);
        if is_regular_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn ensure_executable(name: &str, path: &Path) -> Result<(), DriverLayerError> {
    let meta = fs::metadata(path).map_err(|source| DriverLayerError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(DriverLayerError::NotExecutable {
                name: name.to_owned(),
                path: path.to_path_buf(),
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (name, meta);
    }
    Ok(())
}

fn create_staging_dir(target_dir: &Path) -> Result<PathBuf, DriverLayerError> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = target_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| DriverLayerError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let base = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("nvidia-driver-layer");
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(".{base}.staging-{}-{seq}", std::process::id()));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging).map_err(|source| DriverLayerError::Io {
        path: staging.clone(),
        source,
    })?;
    Ok(staging)
}

fn stage_file(src: &Path, dst: &Path, executable: bool) -> Result<(), DriverLayerError> {
    // Resolve symlinks (e.g. Debian/Ubuntu update-alternatives or versioned .so symlinks) so
    // hard_link links the underlying regular file inode rather than the symlink inode itself.
    let resolved = fs::canonicalize(src).map_err(|source| DriverLayerError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    // Prefer hardlink for zero-copy staging; fall back to copy across filesystems.
    if fs::hard_link(&resolved, dst).is_ok() {
        return Ok(());
    }
    fs::copy(&resolved, dst).map_err(|source| DriverLayerError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        let mode = if executable { 0o555 } else { 0o444 };
        fs::set_permissions(dst, fs::Permissions::from_mode(mode)).map_err(|source| {
            DriverLayerError::Io {
                path: dst.to_path_buf(),
                source,
            }
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
    }
    Ok(())
}

#[cfg(unix)]
fn create_relative_symlink(target: &str, link_path: &Path) -> Result<(), DriverLayerError> {
    symlink(target, link_path).map_err(|source| DriverLayerError::Io {
        path: link_path.to_path_buf(),
        source,
    })
}

#[cfg(not(unix))]
fn create_relative_symlink(_target: &str, _link_path: &Path) -> Result<(), DriverLayerError> {
    Ok(())
}

fn hash_file(path: &Path) -> Result<(u64, [u8; 32]), DriverLayerError> {
    let mut file = File::open(path).map_err(|source| DriverLayerError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|source| DriverLayerError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((total, digest))
}

fn swap_staging_into_target(staging: &Path, target: &Path) -> Result<(), DriverLayerError> {
    if !target.exists() {
        return fs::rename(staging, target).map_err(|source| DriverLayerError::Io {
            path: target.to_path_buf(),
            source,
        });
    }
    let mut backup_os = staging.as_os_str().to_os_string();
    backup_os.push(".old");
    let backup = PathBuf::from(backup_os);
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    fs::rename(target, &backup).map_err(|source| DriverLayerError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    if let Err(source) = fs::rename(staging, target) {
        let _ = fs::rename(&backup, target);
        return Err(DriverLayerError::Io {
            path: target.to_path_buf(),
            source,
        });
    }
    let _ = fs::remove_dir_all(&backup);
    Ok(())
}

fn compute_manifest_digest(
    driver_version: &str,
    arch: DriverLayerArch,
    files: &[PopulatedDriverFile],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"rvisor-nvidia-driver-layer-v1\0");
    hasher.update(driver_version.as_bytes());
    hasher.update(b"\0");
    hasher.update(arch.as_str().as_bytes());
    hasher.update(b"\0");
    for file in files {
        let rel = file.relative_path.to_string_lossy();
        hasher.update((rel.len() as u64).to_le_bytes());
        hasher.update(rel.as_bytes());
        hasher.update(file.sha256);
    }
    hasher.finalize().into()
}

#[cfg(test)]
#[path = "driver_layer_test.rs"]
mod tests;
