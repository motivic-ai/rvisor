use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use super::discover::{detect_binary_version, detect_runsc_version};

/// Execution mode for `--runner rvisor`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum WardenMode {
    /// Direct standalone execution agreed on Issue #6:
    /// `rvisor-warden --run <elf-path> [-- <guest-args...>]`.
    #[default]
    Direct,
    /// Control-socket execution: `--control-socket <sock> --blob-dir <dir> --exit-journal <file>`,
    /// populating `LocalDirStore` with the image + `ColdBootSpec` blobs and speaking
    /// framed `RuntimeControlMessage` (`Hello`/`HelloAck` + `StartColdBoot` + `Exited`).
    ControlSocket,
}

impl WardenMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::ControlSocket => "control-socket",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "direct" | "run" => Ok(Self::Direct),
            "control-socket" | "socket" | "control" => Ok(Self::ControlSocket),
            other => Err(format!(
                "unknown warden mode `{other}` (expected `direct` or `control-socket`)"
            )),
        }
    }
}

impl fmt::Display for WardenMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution backend for running static conformance test binaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunnerKind {
    /// Run static binaries directly on host Linux.
    Native,
    /// Run static binaries inside `rvisor-warden` via direct `--run` mode or
    /// framed `RuntimeControlMessage` over a fresh Unix control socket.
    Rvisor {
        warden_bin: PathBuf,
        mode: WardenMode,
        /// `RVISOR_PLATFORM` passed to the warden (`systrap`, `kvm`, `ptrace`, `auto`);
        /// `None` inherits the caller's environment.
        platform: Option<String>,
        /// Static `busybox` staged as `/bin/{sh,true,...}` in the direct-mode guest root.
        busybox: Option<PathBuf>,
    },
    /// Run static binaries via gVisor's `runsc` runtime if installed.
    Runsc {
        runsc_bin: PathBuf,
        platform: Option<String>,
    },
}

impl RunnerKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Rvisor { .. } => "rvisor",
            Self::Runsc { .. } => "runsc",
        }
    }

    /// Optional platform/mode descriptor recorded in [`crate::matrix::HostMetadata`].
    pub fn platform_label(&self) -> Option<String> {
        match self {
            Self::Native => Some("host".into()),
            Self::Rvisor { mode, platform, .. } => Some(format!(
                "{}, warden-mode={mode}",
                resolve_rvisor_platform(platform.as_deref()).unwrap_or("unresolved")
            )),
            Self::Runsc { platform, .. } => {
                Some(platform.clone().unwrap_or_else(|| "systrap".into()))
            }
        }
    }

    /// Detect the runner version string when available (e.g. `runsc --version`).
    pub fn detect_version(&self) -> Option<String> {
        match self {
            Self::Native => None,
            Self::Rvisor { warden_bin, .. } => detect_binary_version(warden_bin),
            Self::Runsc { runsc_bin, .. } => detect_runsc_version(runsc_bin),
        }
    }
}

/// Backend `rvisor-warden` resolves for `RVISOR_PLATFORM` (explicit value, else the
/// inherited environment, else `auto`), matching its `resolve_auto_backend` per arch.
pub fn resolve_rvisor_platform(explicit: Option<&str>) -> Result<&'static str, String> {
    let raw = explicit
        .map(str::to_owned)
        .or_else(|| std::env::var("RVISOR_PLATFORM").ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let arch = std::env::consts::ARCH;
    match (arch, raw.as_str()) {
        ("x86_64" | "aarch64", "" | "auto" | "systrap" | "seccomp-trap") => Ok("systrap"),
        ("x86_64", "kvm") => Ok("kvm"),
        ("x86_64" | "aarch64", "ptrace") => Ok("ptrace"),
        ("x86_64" | "aarch64", other) => Err(format!(
            "unsupported rvisor platform `{other}` on {arch} (expected auto, systrap, {}ptrace)",
            if arch == "x86_64" { "kvm, " } else { "" }
        )),
        _ => Ok("ptrace"),
    }
}

/// Parse a comma-separated `--rvisor-platforms` list (`systrap|kvm|ptrace|auto`),
/// deduplicating while preserving user order. Rejects empty lists, empty segments,
/// and unknown or architecture-unsupported platform names.
pub fn parse_rvisor_platforms(spec: &str) -> Result<Vec<String>, String> {
    if spec.trim().is_empty() {
        return Err(
            "`--rvisor-platforms` requires at least one platform (expected comma-separated `systrap`, `kvm`, `ptrace`, or `auto`)"
                .into(),
        );
    }
    let mut out = Vec::new();
    for raw in spec.split(',') {
        let norm = raw.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return Err("empty platform segment in `--rvisor-platforms`".into());
        }
        match norm.as_str() {
            "systrap" | "kvm" | "ptrace" | "auto" => {
                resolve_rvisor_platform(Some(&norm))?;
            }
            other => {
                return Err(format!(
                    "unknown rvisor platform `{other}` in `--rvisor-platforms` (expected `systrap`, `kvm`, `ptrace`, or `auto`)"
                ));
            }
        }
        if !out.iter().any(|existing| existing == &norm) {
            out.push(norm);
        }
    }
    Ok(out)
}

/// Check host prerequisites for a resolved rvisor platform backend before running tests.
pub fn check_rvisor_platform_prereqs(resolved_platform: &str) -> Result<(), String> {
    if resolved_platform == "kvm" {
        check_dev_kvm(Path::new("/dev/kvm"))?;
    }
    Ok(())
}

fn check_dev_kvm(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!(
            "rvisor kvm platform unavailable: {} does not exist",
            path.display()
        ));
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(drop)
        .map_err(|e| {
            format!(
                "rvisor kvm platform unavailable: cannot open {} read-write: {e}",
                path.display()
            )
        })
}
