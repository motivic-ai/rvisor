//! Read-only host-matching NVIDIA userspace driver layer discovery and staging.
//!
//! NVIDIA's kernel module enforces an exact version match (`NV_ESC_CHECK_VERSION_STR`)
//! between `/proc/driver/nvidia/version` and the guest's userspace libraries
//! (`libcuda.so.<ver>`, `libnvidia-ml.so.<ver>`, etc.). This module discovers the
//! host's matching libraries and tools under an injectable root (`/` in production),
//! filters them by [`CapabilityMask`], validates their ELF64 headers and root
//! confinement in pure safe Rust, and produces a deterministic [`DriverLayerManifest`]
//! that `rvisor-worker` / `rvisor-warden` can mount read-only or materialize into
//! a layer directory at sandbox spawn.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use crate::inventory::NvidiaHost;
use crate::passthrough::CapabilityMask;

const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT: u8 = 1;
const ELF64_EHDR_SIZE: usize = 64;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

/// Target guest architecture for the driver userspace layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DriverLayerArch {
    X86_64,
    Aarch64,
}

impl DriverLayerArch {
    /// Returns the architecture matching the host build target when supported.
    #[must_use]
    pub const fn host_default() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            Some(Self::X86_64)
        }
        #[cfg(target_arch = "aarch64")]
        {
            Some(Self::Aarch64)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            None
        }
    }

    /// Expected ELF64 `e_machine` value for this architecture.
    #[must_use]
    pub const fn elf_machine(self) -> u16 {
        match self {
            Self::X86_64 => EM_X86_64,
            Self::Aarch64 => EM_AARCH64,
        }
    }

    /// Default relative library search directories under `host_root`, ordered
    /// from Debian/Ubuntu multiarch to RHEL/Fedora `lib64` and generic `lib`.
    #[must_use]
    pub const fn default_host_lib_dirs(self) -> &'static [&'static str] {
        match self {
            Self::X86_64 => &[
                "usr/lib/x86_64-linux-gnu",
                "lib/x86_64-linux-gnu",
                "usr/lib64",
                "lib64",
                "usr/lib",
                "lib",
            ],
            Self::Aarch64 => &[
                "usr/lib/aarch64-linux-gnu",
                "lib/aarch64-linux-gnu",
                "usr/lib64",
                "lib64",
                "usr/lib",
                "lib",
            ],
        }
    }

    /// Default guest mount directory for shared libraries.
    #[must_use]
    pub const fn default_guest_lib_dir(self) -> &'static str {
        match self {
            Self::X86_64 => "/usr/lib/x86_64-linux-gnu",
            Self::Aarch64 => "/usr/lib/aarch64-linux-gnu",
        }
    }

    /// Default relative binary search directories under `host_root`.
    #[must_use]
    pub const fn default_host_bin_dirs() -> &'static [&'static str] {
        &["usr/bin", "usr/local/bin", "bin"]
    }

    /// Default guest mount directory for utility/compute binaries.
    #[must_use]
    pub const fn default_guest_bin_dir() -> &'static str {
        "/usr/bin"
    }
}

/// Configuration for [`DriverLayerManifest::discover`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverLayerConfig {
    /// Host filesystem root (`/` in production; injectable temporary directory in tests).
    pub host_root: PathBuf,
    /// Exact NVIDIA kernel driver version string (e.g. `"580.95.05"`).
    pub driver_version: String,
    /// Target ELF64 architecture for validated binaries and libraries.
    pub arch: DriverLayerArch,
    /// Requested sandbox GPU capabilities (`COMPUTE`, `UTILITY`, `VIDEO`, `GRAPHICS`).
    pub capabilities: CapabilityMask,
    /// Additional host library directories searched before the defaults.
    /// Relative paths are resolved under `host_root`; absolute paths must lie inside `host_root`.
    pub extra_host_lib_dirs: Vec<PathBuf>,
    /// Additional host binary directories searched before the defaults.
    pub extra_host_bin_dirs: Vec<PathBuf>,
    /// Absolute guest directory where shared libraries and SONAME symlinks are placed.
    pub guest_lib_dir: PathBuf,
    /// Absolute guest directory where executable tools (e.g. `nvidia-smi`) are placed.
    pub guest_bin_dir: PathBuf,
}

impl DriverLayerConfig {
    /// Builds a configuration with standard Linux library/binary paths for `arch`.
    #[must_use]
    pub fn new(
        host_root: impl Into<PathBuf>,
        driver_version: impl Into<String>,
        arch: DriverLayerArch,
        capabilities: CapabilityMask,
    ) -> Self {
        Self {
            host_root: host_root.into(),
            driver_version: driver_version.into(),
            arch,
            capabilities,
            extra_host_lib_dirs: Vec::new(),
            extra_host_bin_dirs: Vec::new(),
            guest_lib_dir: PathBuf::from(arch.default_guest_lib_dir()),
            guest_bin_dir: PathBuf::from(DriverLayerArch::default_guest_bin_dir()),
        }
    }

    /// Builds a configuration matching the kernel driver version from [`NvidiaHost`].
    #[must_use]
    pub fn from_host_inventory(
        host_root: impl Into<PathBuf>,
        host: &NvidiaHost,
        arch: DriverLayerArch,
        capabilities: CapabilityMask,
    ) -> Self {
        Self::new(host_root, host.driver_version.clone(), arch, capabilities)
    }
}

/// Category of an entry in a [`DriverLayerManifest`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DriverFileKind {
    /// Shared object (`.so.<driver_version>`), validated as ELF64 `ET_DYN`.
    Library,
    /// Executable tool (e.g. `nvidia-smi`), validated as ELF64 `ET_EXEC` or `ET_DYN`.
    Binary,
}

/// A relative SONAME or linker symlink inside the guest layer directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverSymlink {
    /// Absolute guest path of the symlink (e.g. `/usr/lib/x86_64-linux-gnu/libcuda.so.1`).
    pub guest_path: PathBuf,
    /// Relative basename target within the same directory (e.g. `libcuda.so.580.95.05`).
    pub target: String,
}

/// A validated host file to expose read-only inside the guest driver layer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverLayerEntry {
    /// Logical name (`"libcuda.so"`, `"nvidia-smi"`, ...).
    pub name: String,
    pub kind: DriverFileKind,
    /// Capabilities that requested this entry.
    pub capability: CapabilityMask,
    /// Whether discovery fails if this file is absent or invalid.
    pub required: bool,
    /// Canonical host path, guaranteed to be a regular file inside `host_root`.
    pub host_path: PathBuf,
    /// Absolute guest mount path.
    pub guest_path: PathBuf,
    /// Relative symlinks to create alongside `guest_path` (e.g. `.so.1` -> `.so.<ver>`).
    pub symlinks: Vec<DriverSymlink>,
    /// File size in bytes on the host.
    pub size_bytes: u64,
    /// Whether the guest file should carry execute bits (`0o555` vs `0o444`).
    pub executable: bool,
}

/// Strategy for [`DriverLayerManifest::materialize`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaterializeMode {
    /// Try `hard_link` first (zero extra disk blocks) and fall back to `copy` on `EXDEV`/error.
    /// Does not modify permissions on hard-linked host inodes.
    HardlinkOrCopy,
    /// Copy every file into `layer_root` and apply read-only permissions (`0o444` / `0o555`).
    Copy,
    /// Create symlinks pointing to `host_path` (only usable when host paths are reachable).
    Symlink,
}

/// Errors returned by driver layer discovery or materialization.
#[derive(Debug)]
pub enum DriverLayerError {
    InvalidConfig(String),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// A candidate file or symlink resolved outside `host_root`.
    PathEscape {
        path: PathBuf,
        canonical: PathBuf,
        root: PathBuf,
    },
    /// A SONAME symlink (e.g. `libcuda.so.1`) points to a different driver version than the kernel.
    VersionMismatch {
        library: String,
        expected: String,
        found: String,
    },
    /// A required library or binary for the requested capabilities was not found.
    MissingRequired {
        name: String,
        driver_version: String,
        searched: Vec<PathBuf>,
    },
    /// A candidate file failed ELF64 architecture/type validation.
    InvalidElf {
        path: PathBuf,
        reason: String,
    },
}

impl fmt::Display for DriverLayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid driver layer config: {msg}"),
            Self::Io { path, source } => {
                write!(f, "driver layer I/O error at {}: {source}", path.display())
            }
            Self::PathEscape {
                path,
                canonical,
                root,
            } => write!(
                f,
                "path {} resolves to {} outside host root {}",
                path.display(),
                canonical.display(),
                root.display()
            ),
            Self::VersionMismatch {
                library,
                expected,
                found,
            } => write!(
                f,
                "driver/library version mismatch for {library}: kernel expects {expected}, host has {found}"
            ),
            Self::MissingRequired {
                name,
                driver_version,
                searched,
            } => write!(
                f,
                "required NVIDIA file {name} for driver {driver_version} not found (searched {} dirs)",
                searched.len()
            ),
            Self::InvalidElf { path, reason } => {
                write!(f, "invalid ELF file {}: {reason}", path.display())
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

/// Specification of one versioned library in the NVIDIA userspace catalog.
struct LibrarySpec {
    /// Prefix before `.<driver_version>`, e.g. `"libcuda.so"`.
    stem: &'static str,
    /// Capabilities that pull in this library (any overlap selects it).
    caps: CapabilityMask,
    /// Capabilities under which absence is a hard error.
    required_for: CapabilityMask,
    /// SONAME symlink chain to create, ordered closest to the versioned file first:
    /// e.g. `&[("libcuda.so.1", None), ("libcuda.so", Some("libcuda.so.1"))]`.
    /// When target is `None`, the symlink points to `<stem>.<driver_version>`.
    symlinks: &'static [(&'static str, Option<&'static str>)],
}

/// Specification of one executable binary in the NVIDIA userspace catalog.
struct BinarySpec {
    name: &'static str,
    caps: CapabilityMask,
    required_for: CapabilityMask,
}

const COMPUTE: CapabilityMask = CapabilityMask::COMPUTE;
const UTILITY: CapabilityMask = CapabilityMask::UTILITY;
const VIDEO: CapabilityMask = CapabilityMask::VIDEO;
const GRAPHICS: CapabilityMask = CapabilityMask::GRAPHICS;
const COMPUTE_OR_UTILITY: CapabilityMask = CapabilityMask(COMPUTE.0 | UTILITY.0);

const LIBRARY_CATALOG: &[LibrarySpec] = &[
    // Compute
    LibrarySpec {
        stem: "libcuda.so",
        caps: COMPUTE,
        required_for: COMPUTE,
        symlinks: &[("libcuda.so.1", None), ("libcuda.so", Some("libcuda.so.1"))],
    },
    LibrarySpec {
        stem: "libnvidia-ptxjitcompiler.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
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
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[
            ("libnvidia-nvvm.so.4", None),
            ("libnvidia-nvvm.so", Some("libnvidia-nvvm.so.4")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-gpucomp.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-fatbinaryloader.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-opencl.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libnvidia-opencl.so.1", None)],
    },
    LibrarySpec {
        stem: "libcudadebugger.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libcudadebugger.so.1", None)],
    },
    LibrarySpec {
        stem: "libnvidia-pkcs11-openssl3.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-pkcs11.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-tls.so",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    // Compute + Utility shared
    LibrarySpec {
        stem: "libnvidia-cfg.so",
        caps: COMPUTE_OR_UTILITY,
        required_for: CapabilityMask::NONE,
        symlinks: &[
            ("libnvidia-cfg.so.1", None),
            ("libnvidia-cfg.so", Some("libnvidia-cfg.so.1")),
        ],
    },
    // Utility
    LibrarySpec {
        stem: "libnvidia-ml.so",
        caps: UTILITY,
        required_for: UTILITY,
        symlinks: &[
            ("libnvidia-ml.so.1", None),
            ("libnvidia-ml.so", Some("libnvidia-ml.so.1")),
        ],
    },
    // Video
    LibrarySpec {
        stem: "libnvcuvid.so",
        caps: VIDEO,
        required_for: VIDEO,
        symlinks: &[
            ("libnvcuvid.so.1", None),
            ("libnvcuvid.so", Some("libnvcuvid.so.1")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-encode.so",
        caps: VIDEO,
        required_for: CapabilityMask::NONE,
        symlinks: &[
            ("libnvidia-encode.so.1", None),
            ("libnvidia-encode.so", Some("libnvidia-encode.so.1")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-opticalflow.so",
        caps: VIDEO,
        required_for: CapabilityMask::NONE,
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
        caps: VIDEO,
        required_for: CapabilityMask::NONE,
        symlinks: &[
            ("libnvidia-fbc.so.1", None),
            ("libnvidia-fbc.so", Some("libnvidia-fbc.so.1")),
        ],
    },
    // Graphics
    LibrarySpec {
        stem: "libGLX_nvidia.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libGLX_nvidia.so.0", None)],
    },
    LibrarySpec {
        stem: "libEGL_nvidia.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libEGL_nvidia.so.0", None)],
    },
    LibrarySpec {
        stem: "libGLESv1_CM_nvidia.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libGLESv1_CM_nvidia.so.1", None)],
    },
    LibrarySpec {
        stem: "libGLESv2_nvidia.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libGLESv2_nvidia.so.2", None)],
    },
    LibrarySpec {
        stem: "libnvidia-glcore.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-eglcore.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-glsi.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-glvkspirv.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-rtcore.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-allocator.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[
            ("libnvidia-allocator.so.1", None),
            ("libnvidia-allocator.so", Some("libnvidia-allocator.so.1")),
        ],
    },
    LibrarySpec {
        stem: "libnvidia-ngx.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libnvidia-ngx.so.1", None)],
    },
    LibrarySpec {
        stem: "libnvidia-present.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[],
    },
    LibrarySpec {
        stem: "libnvidia-vksc-core.so",
        caps: GRAPHICS,
        required_for: CapabilityMask::NONE,
        symlinks: &[("libnvidia-vksc-core.so.1", None)],
    },
];

/// Guest tool the warden runs around a GPU snapshot (`rvisor-warden-gpuio`'s binary).
pub const CHECKPOINT_HELPER_BIN: &str = "rvisor-gpu-checkpoint";

const BINARY_CATALOG: &[BinarySpec] = &[
    BinarySpec {
        name: CHECKPOINT_HELPER_BIN,
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
    },
    BinarySpec {
        name: "nvidia-smi",
        caps: UTILITY,
        required_for: UTILITY,
    },
    BinarySpec {
        name: "nvidia-debugdump",
        caps: UTILITY,
        required_for: CapabilityMask::NONE,
    },
    BinarySpec {
        name: "nvidia-persistenced",
        caps: UTILITY,
        required_for: CapabilityMask::NONE,
    },
    BinarySpec {
        name: "nvidia-cuda-mps-control",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
    },
    BinarySpec {
        name: "nvidia-cuda-mps-server",
        caps: COMPUTE,
        required_for: CapabilityMask::NONE,
    },
];

/// Validated, deterministic read-only NVIDIA userspace layer manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverLayerManifest {
    pub driver_version: String,
    pub arch: DriverLayerArch,
    pub capabilities: CapabilityMask,
    pub entries: Vec<DriverLayerEntry>,
    pub warnings: Vec<String>,
    pub total_bytes: u64,
}

impl DriverLayerManifest {
    /// Discovers and validates host NVIDIA userspace files matching `config`.
    pub fn discover(config: &DriverLayerConfig) -> Result<Self, DriverLayerError> {
        validate_driver_version(&config.driver_version)?;
        validate_guest_dir(&config.guest_lib_dir, "guest_lib_dir")?;
        validate_guest_dir(&config.guest_bin_dir, "guest_bin_dir")?;

        let canonical_root =
            fs::canonicalize(&config.host_root).map_err(|source| DriverLayerError::Io {
                path: config.host_root.clone(),
                source,
            })?;

        let lib_dirs = resolve_search_dirs(
            &config.host_root,
            &canonical_root,
            &config.extra_host_lib_dirs,
            config.arch.default_host_lib_dirs(),
        )?;
        let bin_dirs = resolve_search_dirs(
            &config.host_root,
            &canonical_root,
            &config.extra_host_bin_dirs,
            DriverLayerArch::default_host_bin_dirs(),
        )?;

        let mut entries = Vec::new();
        let mut warnings = Vec::new();

        for spec in LIBRARY_CATALOG {
            let matched_caps = CapabilityMask(config.capabilities.0 & spec.caps.0);
            if matched_caps.is_empty() {
                continue;
            }
            let required = (config.capabilities.0 & spec.required_for.0) != 0;
            let file_name = format!("{}.{}", spec.stem, config.driver_version);

            match find_validated_file(
                &canonical_root,
                &lib_dirs,
                &file_name,
                DriverFileKind::Library,
                config.arch,
            ) {
                Ok(Some((host_path, size_bytes))) => {
                    let guest_path = config.guest_lib_dir.join(&file_name);
                    let symlinks = spec
                        .symlinks
                        .iter()
                        .map(|&(link_name, target_override)| DriverSymlink {
                            guest_path: config.guest_lib_dir.join(link_name),
                            target: target_override
                                .map_or_else(|| file_name.clone(), str::to_owned),
                        })
                        .collect();
                    entries.push(DriverLayerEntry {
                        name: spec.stem.to_owned(),
                        kind: DriverFileKind::Library,
                        capability: matched_caps,
                        required,
                        host_path,
                        guest_path,
                        symlinks,
                        size_bytes,
                        executable: false,
                    });
                }
                Ok(None) => {
                    // Before declaring it missing, check whether a SONAME symlink in the
                    // search directories points to a different driver version (e.g. kernel
                    // 580.95.05 vs upgraded userspace libcuda.so.580.178.04).
                    if let Some(found_ver) = detect_mismatched_version(
                        &canonical_root,
                        &lib_dirs,
                        spec,
                        &config.driver_version,
                        config.arch,
                    )? {
                        if required {
                            return Err(DriverLayerError::VersionMismatch {
                                library: spec.stem.to_owned(),
                                expected: config.driver_version.clone(),
                                found: found_ver,
                            });
                        }
                        warnings.push(format!(
                            "optional library {} version mismatch: kernel expects {}, host has {}",
                            spec.stem, config.driver_version, found_ver
                        ));
                    } else if required {
                        return Err(DriverLayerError::MissingRequired {
                            name: file_name,
                            driver_version: config.driver_version.clone(),
                            searched: lib_dirs.clone(),
                        });
                    } else {
                        warnings.push(format!(
                            "optional library {file_name} not found in host search directories"
                        ));
                    }
                }
                Err(err @ DriverLayerError::InvalidElf { .. }) if !required => {
                    warnings.push(format!("skipping optional library {file_name}: {err}"));
                }
                Err(err) => return Err(err),
            }
        }

        for spec in BINARY_CATALOG {
            let matched_caps = CapabilityMask(config.capabilities.0 & spec.caps.0);
            if matched_caps.is_empty() {
                continue;
            }
            let required = (config.capabilities.0 & spec.required_for.0) != 0;

            match find_validated_file(
                &canonical_root,
                &bin_dirs,
                spec.name,
                DriverFileKind::Binary,
                config.arch,
            ) {
                Ok(Some((host_path, size_bytes))) => {
                    entries.push(DriverLayerEntry {
                        name: spec.name.to_owned(),
                        kind: DriverFileKind::Binary,
                        capability: matched_caps,
                        required,
                        host_path,
                        guest_path: config.guest_bin_dir.join(spec.name),
                        symlinks: Vec::new(),
                        size_bytes,
                        executable: true,
                    });
                }
                Ok(None) if required => {
                    return Err(DriverLayerError::MissingRequired {
                        name: spec.name.to_owned(),
                        driver_version: config.driver_version.clone(),
                        searched: bin_dirs.clone(),
                    });
                }
                Ok(None) => {
                    warnings.push(format!(
                        "optional binary {} not found in host search directories",
                        spec.name
                    ));
                }
                Err(err @ DriverLayerError::InvalidElf { .. }) if !required => {
                    warnings.push(format!("skipping optional binary {}: {err}", spec.name));
                }
                Err(err) => return Err(err),
            }
        }

        entries.sort_by(|a, b| a.guest_path.cmp(&b.guest_path));
        let total_bytes = entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.size_bytes));

        Ok(Self {
            driver_version: config.driver_version.clone(),
            arch: config.arch,
            capabilities: config.capabilities,
            entries,
            warnings,
            total_bytes,
        })
    }

    /// Materializes every file and relative SONAME symlink into `layer_root`.
    ///
    /// Guest paths must be normalized absolute paths with unique destinations, and
    /// every intermediate directory under `layer_root` is walked without following
    /// symlinks so nothing can be created, unlinked, or `chmod`ded outside `layer_root`.
    pub fn materialize(
        &self,
        layer_root: &Path,
        mode: MaterializeMode,
    ) -> Result<(), DriverLayerError> {
        fs::create_dir_all(layer_root).map_err(|source| DriverLayerError::Io {
            path: layer_root.to_path_buf(),
            source,
        })?;
        let canonical_layer_root =
            fs::canonicalize(layer_root).map_err(|source| DriverLayerError::Io {
                path: layer_root.to_path_buf(),
                source,
            })?;
        let mut materialized = BTreeSet::new();

        for entry in &self.entries {
            let rel = guest_relative_path(&entry.guest_path)?;
            if !materialized.insert(rel.clone()) {
                return Err(DriverLayerError::InvalidConfig(format!(
                    "duplicate guest path {} in manifest",
                    entry.guest_path.display()
                )));
            }
            let dest = prepare_confined_dest(&canonical_layer_root, &rel)?;

            let copied = match mode {
                MaterializeMode::HardlinkOrCopy => match fs::hard_link(&entry.host_path, &dest) {
                    Ok(()) => false,
                    Err(_) => {
                        fs::copy(&entry.host_path, &dest).map_err(|source| {
                            DriverLayerError::Io {
                                path: dest.clone(),
                                source,
                            }
                        })?;
                        true
                    }
                },
                MaterializeMode::Copy => {
                    fs::copy(&entry.host_path, &dest).map_err(|source| DriverLayerError::Io {
                        path: dest.clone(),
                        source,
                    })?;
                    true
                }
                MaterializeMode::Symlink => {
                    create_symlink(&entry.host_path, &dest)?;
                    false
                }
            };

            // Only chmod newly created copies so we never alter permissions on
            // hard-linked host system files.
            if copied {
                set_readonly_permissions(&dest, entry.executable)?;
            }

            for link in &entry.symlinks {
                validate_symlink_target(&link.target)?;
                let link_rel = guest_relative_path(&link.guest_path)?;
                if !materialized.insert(link_rel.clone()) {
                    return Err(DriverLayerError::InvalidConfig(format!(
                        "colliding guest path {} in manifest",
                        link.guest_path.display()
                    )));
                }
                let link_dest = prepare_confined_dest(&canonical_layer_root, &link_rel)?;
                create_symlink(Path::new(&link.target), &link_dest)?;
            }
        }
        Ok(())
    }

    /// Returns the entry matching a logical name (e.g. `"libcuda.so"` or `"nvidia-smi"`).
    #[must_use]
    pub fn entry(&self, name: &str) -> Option<&DriverLayerEntry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

fn validate_driver_version(version: &str) -> Result<(), DriverLayerError> {
    if version.is_empty() || version.len() > 64 {
        return Err(DriverLayerError::InvalidConfig(format!(
            "driver_version {version:?} must be 1..=64 characters"
        )));
    }
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(DriverLayerError::InvalidConfig(format!(
            "driver_version {version:?} must be dot-separated ASCII numbers (e.g. 580.95.05)"
        )));
    }
    Ok(())
}

fn validate_guest_dir(path: &Path, field: &str) -> Result<(), DriverLayerError> {
    if !path.is_absolute() {
        return Err(DriverLayerError::InvalidConfig(format!(
            "{field} {} must be an absolute path",
            path.display()
        )));
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(_) => has_normal = true,
            _ => {
                return Err(DriverLayerError::InvalidConfig(format!(
                    "{field} {} must be normalized without '.' or '..'",
                    path.display()
                )));
            }
        }
    }
    if !has_normal {
        return Err(DriverLayerError::InvalidConfig(format!(
            "{field} cannot be root '/'"
        )));
    }
    Ok(())
}

fn guest_relative_path(guest_path: &Path) -> Result<PathBuf, DriverLayerError> {
    if !guest_path.is_absolute() {
        return Err(DriverLayerError::InvalidConfig(format!(
            "guest path {} must be an absolute path",
            guest_path.display()
        )));
    }
    let mut rel = PathBuf::new();
    for comp in guest_path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(seg) => rel.push(seg),
            _ => {
                return Err(DriverLayerError::InvalidConfig(format!(
                    "guest path {} contains non-normal component",
                    guest_path.display()
                )));
            }
        }
    }
    if rel.as_os_str().is_empty() {
        return Err(DriverLayerError::InvalidConfig(
            "guest path cannot be empty".to_owned(),
        ));
    }
    Ok(rel)
}

/// Walks and creates parent directories under `canonical_layer_root` one normal
/// component at a time without following any pre-existing symlink, verifies the
/// resolved parent stays inside `canonical_layer_root`, and removes any pre-existing
/// leaf file/symlink at the destination.
fn prepare_confined_dest(
    canonical_layer_root: &Path,
    rel: &Path,
) -> Result<PathBuf, DriverLayerError> {
    let file_name = rel.file_name().ok_or_else(|| {
        DriverLayerError::InvalidConfig(format!("guest path {} has no file name", rel.display()))
    })?;
    let mut cur = canonical_layer_root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            let Component::Normal(seg) = comp else {
                return Err(DriverLayerError::InvalidConfig(format!(
                    "guest path {} contains non-normal component",
                    rel.display()
                )));
            };
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        let canonical = fs::canonicalize(&cur).unwrap_or_else(|_| cur.clone());
                        return Err(DriverLayerError::PathEscape {
                            path: cur,
                            canonical,
                            root: canonical_layer_root.to_path_buf(),
                        });
                    }
                    if !meta.is_dir() {
                        return Err(DriverLayerError::Io {
                            path: cur,
                            source: io::Error::new(
                                io::ErrorKind::AlreadyExists,
                                "intermediate component is not a directory",
                            ),
                        });
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&cur).map_err(|source| DriverLayerError::Io {
                        path: cur.clone(),
                        source,
                    })?;
                }
                Err(source) => {
                    return Err(DriverLayerError::Io { path: cur, source });
                }
            }
        }
    }
    let canonical_parent = fs::canonicalize(&cur).map_err(|source| DriverLayerError::Io {
        path: cur.clone(),
        source,
    })?;
    if !canonical_parent.starts_with(canonical_layer_root) {
        return Err(DriverLayerError::PathEscape {
            path: cur,
            canonical: canonical_parent,
            root: canonical_layer_root.to_path_buf(),
        });
    }

    let dest = canonical_parent.join(file_name);
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.is_dir() {
            return Err(DriverLayerError::Io {
                path: dest,
                source: io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination path is a directory",
                ),
            });
        }
        fs::remove_file(&dest).map_err(|source| DriverLayerError::Io {
            path: dest.clone(),
            source,
        })?;
    }
    Ok(dest)
}

fn validate_symlink_target(target: &str) -> Result<(), DriverLayerError> {
    if target.is_empty()
        || target.contains('/')
        || target.contains('\\')
        || target == "."
        || target == ".."
    {
        return Err(DriverLayerError::InvalidConfig(format!(
            "symlink target {target:?} must be a plain filename"
        )));
    }
    Ok(())
}

fn resolve_search_dirs(
    host_root: &Path,
    canonical_root: &Path,
    extra: &[PathBuf],
    defaults: &[&str],
) -> Result<Vec<PathBuf>, DriverLayerError> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();

    for dir in extra {
        for comp in dir.components() {
            match comp {
                Component::RootDir | Component::Normal(_) => {}
                Component::ParentDir | Component::CurDir | Component::Prefix(_) => {
                    return Err(DriverLayerError::InvalidConfig(format!(
                        "extra search directory {} must not contain '.', '..', or path prefixes",
                        dir.display()
                    )));
                }
            }
        }
        let candidate = if dir.is_absolute() {
            if !dir.starts_with(canonical_root) && !dir.starts_with(host_root) {
                return Err(DriverLayerError::PathEscape {
                    path: dir.clone(),
                    canonical: dir.clone(),
                    root: canonical_root.to_path_buf(),
                });
            }
            dir.clone()
        } else {
            canonical_root.join(dir)
        };
        match fs::canonicalize(&candidate) {
            Ok(canon) => {
                if !canon.starts_with(canonical_root) {
                    return Err(DriverLayerError::PathEscape {
                        path: candidate,
                        canonical: canon,
                        root: canonical_root.to_path_buf(),
                    });
                }
                if canon.is_dir() && seen.insert(canon.clone()) {
                    dirs.push(canon);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(source) => {
                return Err(DriverLayerError::Io {
                    path: candidate,
                    source,
                });
            }
        }
    }

    for rel in defaults {
        let candidate = canonical_root.join(rel);
        match fs::canonicalize(&candidate) {
            Ok(canon) => {
                if !canon.starts_with(canonical_root) {
                    return Err(DriverLayerError::PathEscape {
                        path: candidate,
                        canonical: canon,
                        root: canonical_root.to_path_buf(),
                    });
                }
                if canon.is_dir() && seen.insert(canon.clone()) {
                    dirs.push(canon);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(source) => {
                return Err(DriverLayerError::Io {
                    path: candidate,
                    source,
                });
            }
        }
    }

    Ok(dirs)
}

fn find_validated_file(
    canonical_root: &Path,
    search_dirs: &[PathBuf],
    file_name: &str,
    kind: DriverFileKind,
    arch: DriverLayerArch,
) -> Result<Option<(PathBuf, u64)>, DriverLayerError> {
    let mut first_elf_err: Option<DriverLayerError> = None;
    for dir in search_dirs {
        let candidate = dir.join(file_name);
        if candidate.symlink_metadata().is_err() {
            continue;
        }
        let canonical = match fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // Dangling symlink: skip rather than failing if another dir has it.
                continue;
            }
            Err(source) => {
                return Err(DriverLayerError::Io {
                    path: candidate,
                    source,
                });
            }
        };
        if !canonical.starts_with(canonical_root) {
            return Err(DriverLayerError::PathEscape {
                path: candidate,
                canonical,
                root: canonical_root.to_path_buf(),
            });
        }
        let meta = fs::metadata(&canonical).map_err(|source| DriverLayerError::Io {
            path: canonical.clone(),
            source,
        })?;
        if !meta.is_file() {
            continue;
        }
        match validate_elf64(&canonical, kind, arch) {
            Ok(()) => return Ok(Some((canonical, meta.len()))),
            Err(err @ DriverLayerError::InvalidElf { .. }) => {
                // Keep searching later directories (e.g. multilib host with a 32-bit
                // library in one search dir and the matching 64-bit library in another).
                if first_elf_err.is_none() {
                    first_elf_err = Some(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    if let Some(err) = first_elf_err {
        return Err(err);
    }
    Ok(None)
}

fn detect_mismatched_version(
    canonical_root: &Path,
    search_dirs: &[PathBuf],
    spec: &LibrarySpec,
    expected_version: &str,
    arch: DriverLayerArch,
) -> Result<Option<String>, DriverLayerError> {
    let prefix = format!("{}.", spec.stem);
    for dir in search_dirs {
        // 1. Follow any SONAME symlink (e.g. libcuda.so.1 -> libcuda.so.580.178.04).
        for &(link_name, _) in spec.symlinks {
            let candidate = dir.join(link_name);
            let Ok(canonical) = fs::canonicalize(&candidate) else {
                continue;
            };
            if !canonical.starts_with(canonical_root) {
                return Err(DriverLayerError::PathEscape {
                    path: candidate,
                    canonical,
                    root: canonical_root.to_path_buf(),
                });
            }
            let Ok(meta) = fs::metadata(&canonical) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if validate_elf64(&canonical, DriverFileKind::Library, arch).is_err() {
                continue;
            }
            if let Some(name) = canonical.file_name().and_then(|n| n.to_str())
                && let Some(ver) = extract_driver_version_suffix(name, &prefix)
                && ver != expected_version
            {
                return Ok(Some(ver.to_owned()));
            }
        }

        // 2. Scan directory entries for `<stem>.<other_version>` (handles libraries
        //    without SONAME symlinks like `libnvidia-gpucomp.so.<ver>`), enforcing
        //    root confinement, regular-file check, and ELF64 architecture match.
        let Ok(read_dir) = fs::read_dir(dir) else {
            continue;
        };
        let mut versions = BTreeSet::new();
        for entry in read_dir.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(ver) = extract_driver_version_suffix(name, &prefix) else {
                continue;
            };
            if ver == expected_version {
                continue;
            }
            let candidate = entry.path();
            let canonical = match fs::canonicalize(&candidate) {
                Ok(p) => p,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(DriverLayerError::Io {
                        path: candidate,
                        source,
                    });
                }
            };
            if !canonical.starts_with(canonical_root) {
                return Err(DriverLayerError::PathEscape {
                    path: candidate,
                    canonical,
                    root: canonical_root.to_path_buf(),
                });
            }
            let Ok(meta) = fs::metadata(&canonical) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if validate_elf64(&canonical, DriverFileKind::Library, arch).is_ok() {
                versions.insert(ver.to_owned());
            }
        }
        if let Some(found) = versions.into_iter().next() {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn extract_driver_version_suffix<'a>(file_name: &'a str, prefix: &str) -> Option<&'a str> {
    let suffix = file_name.strip_prefix(prefix)?;
    // Must look like a multi-component NVIDIA driver version (`major.minor[.patch]`),
    // NOT a single-number SONAME like `1` or `4`.
    let parts: Vec<&str> = suffix.split('.').collect();
    if parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        Some(suffix)
    } else {
        None
    }
}

fn validate_elf64(
    path: &Path,
    kind: DriverFileKind,
    arch: DriverLayerArch,
) -> Result<(), DriverLayerError> {
    let mut file = File::open(path).map_err(|source| DriverLayerError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hdr = [0u8; ELF64_EHDR_SIZE];
    if let Err(err) = file.read_exact(&mut hdr) {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            return Err(DriverLayerError::InvalidElf {
                path: path.to_path_buf(),
                reason: format!("truncated ELF64 header (< {ELF64_EHDR_SIZE} bytes): {err}"),
            });
        }
        return Err(DriverLayerError::Io {
            path: path.to_path_buf(),
            source: err,
        });
    }
    if hdr[0..4] != ELF_MAGIC {
        return Err(DriverLayerError::InvalidElf {
            path: path.to_path_buf(),
            reason: "missing ELF magic".to_owned(),
        });
    }
    if hdr[4] != ELFCLASS64 {
        return Err(DriverLayerError::InvalidElf {
            path: path.to_path_buf(),
            reason: format!("expected ELFCLASS64 (2), got {}", hdr[4]),
        });
    }
    if hdr[5] != ELFDATA2LSB {
        return Err(DriverLayerError::InvalidElf {
            path: path.to_path_buf(),
            reason: format!("expected little-endian ELFDATA2LSB (1), got {}", hdr[5]),
        });
    }
    if hdr[6] != EV_CURRENT {
        return Err(DriverLayerError::InvalidElf {
            path: path.to_path_buf(),
            reason: format!("expected ELF EV_CURRENT (1), got {}", hdr[6]),
        });
    }
    let e_type = u16::from_le_bytes([hdr[16], hdr[17]]);
    let valid_type = match kind {
        DriverFileKind::Library => e_type == ET_DYN,
        DriverFileKind::Binary => e_type == ET_EXEC || e_type == ET_DYN,
    };
    if !valid_type {
        return Err(DriverLayerError::InvalidElf {
            path: path.to_path_buf(),
            reason: format!("unexpected ELF e_type {e_type} for {kind:?}"),
        });
    }
    let e_machine = u16::from_le_bytes([hdr[18], hdr[19]]);
    if e_machine != arch.elf_machine() {
        return Err(DriverLayerError::InvalidElf {
            path: path.to_path_buf(),
            reason: format!(
                "ELF architecture mismatch: expected e_machine {} ({arch:?}), got {e_machine}",
                arch.elf_machine()
            ),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, link_path: &Path) -> Result<(), DriverLayerError> {
    std::os::unix::fs::symlink(target, link_path).map_err(|source| DriverLayerError::Io {
        path: link_path.to_path_buf(),
        source,
    })
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, link_path: &Path) -> Result<(), DriverLayerError> {
    Err(DriverLayerError::Io {
        path: link_path.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks are only supported on Unix hosts",
        ),
    })
}

#[cfg(unix)]
fn set_readonly_permissions(path: &Path, executable: bool) -> Result<(), DriverLayerError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o555 } else { 0o444 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|source| {
        DriverLayerError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(not(unix))]
fn set_readonly_permissions(_path: &Path, _executable: bool) -> Result<(), DriverLayerError> {
    Ok(())
}
