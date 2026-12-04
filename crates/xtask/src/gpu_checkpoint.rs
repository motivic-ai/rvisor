//! Pinned `GLIBC_2.28` builder and ELF symbol-version auditor for `rvisor-gpu-checkpoint`
//! (Issue #1779).
//!
//! Builds `rvisor-gpu-checkpoint` inside `docker/gpu-checkpoint.Dockerfile` (AlmaLinux 8,
//! GNU libc 2.28 on both x86_64 and arm64) with `-C panic=abort`, `-Wl,--as-needed`, and a
//! static `libgcc_s.so` linker script so the resulting binary has no `libgcc_s.so.1` dependency
//! and no `GLIBC_*` symbol version newer than `GLIBC_2.28`.

use std::env;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{run_checked, unique_tmp_path};

pub(crate) const GPU_CHECKPOINT_DOCKERFILE: &str = "docker/gpu-checkpoint.Dockerfile";

/// Maximum permitted `GLIBC_<major>.<minor>[.<patch>]` symbol version in `rvisor-gpu-checkpoint`.
pub const MAX_GLIBC_VERSION: (u32, u32, u32) = (2, 28, 0);

/// Strict `DT_NEEDED` allow-list for `rvisor-gpu-checkpoint`.
///
/// `libgcc_s.so.1` is intentionally excluded: `-C panic=abort`, `-Wl,--as-needed`, and the
/// static `libgcc_s.so` linker script inside the build container eliminate any runtime
/// dependency on `libgcc_s.so.1`.
pub const ALLOWED_DT_NEEDED: &[&str] = &[
    "libc.so.6",
    "libdl.so.2",
    "libpthread.so.0",
    "librt.so.1",
    "libm.so.6",
    "ld-linux-x86-64.so.2",
    "ld-linux-aarch64.so.1",
];

const BUILD_RUSTFLAGS: &str =
    "-C panic=abort -C link-arg=-Wl,--as-needed -C link-arg=-L/usr/local/lib/rvisor-static-libgcc";

const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

const USAGE: &str = "\
Usage: cargo xtask gpu-checkpoint [--arch x86_64|arm64] [--out <path>] [--check-only <binary>] [--no-self-test]

Options:
  --arch <x86_64|arm64>     Target architecture (default: host arch on x86_64/aarch64)
  --out <path>              Output binary path (default: target/gpu-checkpoint/<arch>-linux-gnu/rvisor-gpu-checkpoint)
  --check-only <binary>     Skip Docker build and audit an existing binary with readelf
  --no-self-test            Skip running `<binary> serve --self-test` after verification
  -h, --help                Show this help message";

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GpuCheckpointArch {
    X86_64,
    Arm64,
}

impl GpuCheckpointArch {
    pub fn from_cli(value: &str) -> Result<Self, String> {
        match value {
            "x86_64" | "amd64" => Ok(Self::X86_64),
            "arm64" | "aarch64" => Ok(Self::Arm64),
            other => Err(format!(
                "unknown gpu-checkpoint arch `{other}` (expected `x86_64` or `arm64`)"
            )),
        }
    }

    pub fn from_host(host_arch: &str) -> Result<Self, String> {
        match host_arch {
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Arm64),
            other => Err(format!(
                "unsupported host architecture `{other}` for `gpu-checkpoint` (pass `--arch x86_64` or `--arch arm64`)"
            )),
        }
    }

    pub fn docker_platform(self) -> &'static str {
        match self {
            Self::X86_64 => "linux/amd64",
            Self::Arm64 => "linux/arm64",
        }
    }

    pub fn image_tag(self) -> &'static str {
        match self {
            Self::X86_64 => "rvisor-gpu-checkpoint-glibc228:x86_64",
            Self::Arm64 => "rvisor-gpu-checkpoint-glibc228:arm64",
        }
    }

    pub fn rust_target(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-unknown-linux-gnu",
            Self::Arm64 => "aarch64-unknown-linux-gnu",
        }
    }

    pub fn out_dir_name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-linux-gnu",
            Self::Arm64 => "aarch64-linux-gnu",
        }
    }

    pub fn host_arch_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "aarch64",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuCheckpointArgs {
    pub arch: Option<GpuCheckpointArch>,
    pub out: Option<PathBuf>,
    pub check_only: Option<PathBuf>,
    pub no_self_test: bool,
    pub help: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ElfAuditSummary {
    pub needed: Vec<String>,
    pub max_glibc: (u32, u32, u32),
}

pub fn parse_args(args: &[String]) -> Result<GpuCheckpointArgs, String> {
    let mut arch: Option<GpuCheckpointArch> = None;
    let mut out: Option<PathBuf> = None;
    let mut check_only: Option<PathBuf> = None;
    let mut no_self_test = false;
    let mut help = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--arch=") {
            arch = Some(GpuCheckpointArch::from_cli(val)?);
        } else if let Some(val) = arg.strip_prefix("--out=") {
            if val.is_empty() {
                return Err("`--out` requires a non-empty path".into());
            }
            out = Some(PathBuf::from(val));
        } else if let Some(val) = arg.strip_prefix("--check-only=") {
            if val.is_empty() {
                return Err("`--check-only` requires a non-empty binary path".into());
            }
            check_only = Some(PathBuf::from(val));
        } else {
            match arg {
                "-h" | "--help" => help = true,
                "--no-self-test" | "--skip-self-test" => no_self_test = true,
                "--arch" => {
                    i += 1;
                    let Some(val) = args.get(i).map(String::as_str) else {
                        return Err("`--arch` requires one of: x86_64, arm64".into());
                    };
                    arch = Some(GpuCheckpointArch::from_cli(val)?);
                }
                "--out" => {
                    i += 1;
                    let Some(val) = args.get(i).map(String::as_str) else {
                        return Err("`--out` requires a path".into());
                    };
                    if val.is_empty() {
                        return Err("`--out` requires a non-empty path".into());
                    }
                    out = Some(PathBuf::from(val));
                }
                "--check-only" => {
                    i += 1;
                    let Some(val) = args.get(i).map(String::as_str) else {
                        return Err("`--check-only` requires a binary path".into());
                    };
                    if val.is_empty() {
                        return Err("`--check-only` requires a non-empty binary path".into());
                    }
                    check_only = Some(PathBuf::from(val));
                }
                other => {
                    return Err(format!(
                        "unknown `gpu-checkpoint` argument `{other}`\n{USAGE}"
                    ));
                }
            }
        }
        i += 1;
    }

    if !help && check_only.is_some() {
        if out.is_some() {
            return Err("`--out` and `--check-only` are mutually exclusive".into());
        }
        if arch.is_some() {
            return Err("`--arch` and `--check-only` are mutually exclusive".into());
        }
    }

    Ok(GpuCheckpointArgs {
        arch,
        out,
        check_only,
        no_self_test,
        help,
    })
}

pub fn default_output_path(root: &Path, arch: GpuCheckpointArch) -> PathBuf {
    root.join("target")
        .join("gpu-checkpoint")
        .join(arch.out_dir_name())
        .join("rvisor-gpu-checkpoint")
}

pub fn format_glibc_version((major, minor, patch): (u32, u32, u32)) -> String {
    if patch == 0 {
        format!("GLIBC_{major}.{minor}")
    } else {
        format!("GLIBC_{major}.{minor}.{patch}")
    }
}

/// Parse `DT_NEEDED` shared library names from `readelf -d` stdout.
pub fn parse_dt_needed(readelf_d_stdout: &str) -> Vec<String> {
    let mut needed = Vec::new();
    for line in readelf_d_stdout.lines() {
        if !line.contains("(NEEDED)") {
            continue;
        }
        let Some(after_label) = line.split_once("Shared library:").map(|(_, rhs)| rhs) else {
            continue;
        };
        let Some(start) = after_label.find('[') else {
            continue;
        };
        let rest = &after_label[start + 1..];
        let Some(end) = rest.find(']') else {
            continue;
        };
        let lib = rest[..end].trim();
        if !lib.is_empty() {
            needed.push(lib.to_owned());
        }
    }
    needed
}

/// Extract all `GLIBC_<major>.<minor>[.<patch>]` symbol versions from `readelf -V` stdout.
///
/// Rejects `GLIBC_PRIVATE` and any malformed `GLIBC_*` version token.
pub fn parse_glibc_versions(readelf_v_stdout: &str) -> Result<Vec<(u32, u32, u32)>, String> {
    const PREFIX: &str = "GLIBC_";
    let bytes = readelf_v_stdout.as_bytes();
    let mut versions = Vec::new();
    let mut pos = 0;

    while let Some(rel) = readelf_v_stdout[pos..].find(PREFIX) {
        let start = pos + rel;
        let preceded_by_ident =
            start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let ver_start = start + PREFIX.len();
        let mut ver_end = ver_start;
        while ver_end < bytes.len()
            && (bytes[ver_end].is_ascii_alphanumeric()
                || bytes[ver_end] == b'.'
                || bytes[ver_end] == b'_')
        {
            ver_end += 1;
        }
        pos = ver_end;

        if preceded_by_ident {
            continue;
        }

        let suffix = &readelf_v_stdout[ver_start..ver_end];
        if suffix == "PRIVATE" {
            return Err("binary references forbidden symbol version `GLIBC_PRIVATE`".into());
        }
        let parsed = parse_glibc_tuple(suffix)?;
        versions.push(parsed);
    }

    versions.sort_unstable();
    versions.dedup();
    Ok(versions)
}

fn parse_glibc_tuple(suffix: &str) -> Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = suffix.split('.').collect();
    if !(2..=3).contains(&parts.len()) {
        return Err(format!(
            "unrecognized GLIBC symbol version `GLIBC_{suffix}`"
        ));
    }
    let parse_part = |part: &str| {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "unrecognized GLIBC symbol version `GLIBC_{suffix}`"
            ));
        }
        part.parse::<u32>()
            .map_err(|_| format!("unrecognized GLIBC symbol version `GLIBC_{suffix}`"))
    };
    let major = parse_part(parts[0])?;
    let minor = parse_part(parts[1])?;
    let patch = if parts.len() == 3 {
        parse_part(parts[2])?
    } else {
        0
    };
    Ok((major, minor, patch))
}

/// Audit `readelf -d` and `readelf -V` outputs against the `GLIBC_2.28` floor and
/// `DT_NEEDED` allow-list.
pub fn verify_readelf_outputs(readelf_d: &str, readelf_v: &str) -> Result<ElfAuditSummary, String> {
    let needed = parse_dt_needed(readelf_d);
    if !needed.iter().any(|lib| lib == "libc.so.6") {
        return Err(format!(
            "expected `libc.so.6` in DT_NEEDED (got {needed:?}); binary may be corrupted or not dynamically linked against glibc"
        ));
    }

    let mut disallowed = Vec::new();
    for lib in &needed {
        if lib == "libgcc_s.so.1" {
            return Err(
                "forbidden DT_NEEDED entry `libgcc_s.so.1` (ensure `-C panic=abort`, `-Wl,--as-needed`, and the static `libgcc_s.so` linker script are active)"
                    .into(),
            );
        }
        if !ALLOWED_DT_NEEDED.contains(&lib.as_str()) {
            disallowed.push(lib.clone());
        }
    }
    if !disallowed.is_empty() {
        return Err(format!(
            "disallowed DT_NEEDED entries: {} (allowed: {})",
            disallowed.join(", "),
            ALLOWED_DT_NEEDED.join(", ")
        ));
    }

    let versions = parse_glibc_versions(readelf_v)?;
    let Some(max_glibc) = versions.iter().copied().max() else {
        return Err(
            "expected at least one `GLIBC_*` symbol version in `readelf -V` output (binary may be corrupted or missing `.gnu.version_r`)"
                .into(),
        );
    };
    let too_new: Vec<String> = versions
        .iter()
        .copied()
        .filter(|&v| v > MAX_GLIBC_VERSION)
        .map(format_glibc_version)
        .collect();
    if !too_new.is_empty() {
        return Err(format!(
            "binary requires GLIBC symbol versions above {}: {}",
            format_glibc_version(MAX_GLIBC_VERSION),
            too_new.join(", ")
        ));
    }

    Ok(ElfAuditSummary { needed, max_glibc })
}

/// Run host `readelf -d` and `readelf -V` on `binary` and audit the output.
pub fn verify_elf_glibc_floor(binary: &Path) -> Result<ElfAuditSummary, String> {
    let readelf_d = run_host_readelf(binary, "-d")?;
    let readelf_v = run_host_readelf(binary, "-V")?;
    verify_readelf_outputs(&readelf_d, &readelf_v)
}

fn run_host_readelf(binary: &Path, flag: &str) -> Result<String, String> {
    let out = Command::new("readelf")
        .env("LC_ALL", "C")
        .args(["-W", flag])
        .arg(binary)
        .output()
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                "GNU `readelf` not found in PATH (install `binutils` to run `--check-only`)"
                    .to_owned()
            } else {
                format!("failed to spawn `readelf -W {flag}`: {e}")
            }
        })?;
    if !out.status.success() {
        return Err(format!(
            "`readelf -W {flag} {}` failed ({}): {}",
            binary.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_container_readelf(
    arch: GpuCheckpointArch,
    tmp_target: &Path,
    container_bin_path: &str,
    flag: &str,
) -> Result<String, String> {
    let out = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--platform",
            arch.docker_platform(),
            "-e",
            "LC_ALL=C",
            "-v",
            &format!("{}:/build-target:ro", tmp_target.display()),
            arch.image_tag(),
            "readelf",
            "-W",
            flag,
            container_bin_path,
        ])
        .output()
        .map_err(|e| format!("failed to spawn `docker run ... readelf -W {flag}`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "container `readelf -W {flag} {container_bin_path}` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn verify_built_binary(
    built_bin: &Path,
    arch: GpuCheckpointArch,
    tmp_target: &Path,
    container_bin_path: &str,
) -> Result<ElfAuditSummary, String> {
    match Command::new("readelf")
        .env("LC_ALL", "C")
        .args(["-W", "-d"])
        .arg(built_bin)
        .output()
    {
        Ok(out_d) => {
            if !out_d.status.success() {
                return Err(format!(
                    "`readelf -W -d {}` failed ({}): {}",
                    built_bin.display(),
                    out_d.status,
                    String::from_utf8_lossy(&out_d.stderr).trim()
                ));
            }
            let readelf_d = String::from_utf8_lossy(&out_d.stdout).into_owned();
            let readelf_v = run_host_readelf(built_bin, "-V")?;
            verify_readelf_outputs(&readelf_d, &readelf_v)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let readelf_d = run_container_readelf(arch, tmp_target, container_bin_path, "-d")?;
            let readelf_v = run_container_readelf(arch, tmp_target, container_bin_path, "-V")?;
            verify_readelf_outputs(&readelf_d, &readelf_v)
        }
        Err(e) => Err(format!("failed to spawn `readelf -W -d`: {e}")),
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create_under(parent: &Path, prefix: &str) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        let dir = parent.join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn current_unix_uid_gid() -> Option<String> {
    let uid = Command::new("id").arg("-u").output().ok()?;
    let gid = Command::new("id").arg("-g").output().ok()?;
    if !uid.status.success() || !gid.status.success() {
        return None;
    }
    let uid = String::from_utf8_lossy(&uid.stdout).trim().to_owned();
    let gid = String::from_utf8_lossy(&gid.stdout).trim().to_owned();
    if uid.is_empty() || gid.is_empty() {
        return None;
    }
    Some(format!("{uid}:{gid}"))
}

#[cfg(not(unix))]
fn current_unix_uid_gid() -> Option<String> {
    None
}

fn elf64_le_machine(path: &Path) -> Result<u16, String> {
    let mut file =
        File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let mut header = [0u8; 20];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
            return Err(format!(
                "{} is not a little-endian ELF64 binary",
                path.display()
            ));
        }
        Err(e) => return Err(format!("failed to read {}: {e}", path.display())),
    }
    if &header[..6] != b"\x7fELF\x02\x01" {
        return Err(format!(
            "{} is not a little-endian ELF64 binary",
            path.display()
        ));
    }
    Ok(u16::from_le_bytes([header[18], header[19]]))
}

fn host_matches_elf_machine(machine: u16) -> bool {
    if env::consts::OS != "linux" {
        return false;
    }
    matches!(
        (env::consts::ARCH, machine),
        ("x86_64", EM_X86_64) | ("aarch64", EM_AARCH64)
    )
}

/// Ensure a bare filename (with no directory separator) resolves relative to the current
/// directory instead of searching `PATH` via `execvp`.
fn executable_path_for_spawn(binary: &Path) -> PathBuf {
    if binary.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        Path::new(".").join(binary)
    } else {
        binary.to_path_buf()
    }
}

fn run_self_test(binary: &Path) -> Result<(), String> {
    let exec_path = executable_path_for_spawn(binary);
    println!(
        "==> Running self-test ({} serve --self-test)",
        exec_path.display()
    );
    let out = Command::new(&exec_path)
        .args(["serve", "--self-test"])
        .output()
        .map_err(|e| format!("failed to spawn `{}`: {e}", exec_path.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return Err(format!(
            "`{} serve --self-test` failed ({}): stdout=`{}` stderr=`{}`",
            binary.display(),
            out.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    if !stdout.contains("PASS") {
        return Err(format!(
            "`{} serve --self-test` exited 0 without `PASS` on stdout: `{}`",
            binary.display(),
            stdout.trim()
        ));
    }
    println!("    self-test: {}", stdout.trim());
    Ok(())
}

fn install_binary_atomically(src: &Path, dst: &Path) -> Result<u64, String> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let tmp = unique_tmp_path(dst);
    let bytes = fs::copy(src, &tmp).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to copy {} -> {}: {e}", src.display(), tmp.display())
    })?;
    #[cfg(unix)]
    if let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to chmod 0755 {}: {e}", tmp.display()));
    }
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "failed to atomically rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        )
    })?;
    Ok(bytes)
}

fn print_audit_summary(path: &Path, size_bytes: Option<u64>, summary: &ElfAuditSummary) {
    let max_glibc = format_glibc_version(summary.max_glibc);
    println!("==> ELF audit passed: {}", path.display());
    if let Some(size) = size_bytes {
        println!("    size:      {size} bytes");
    }
    println!("    DT_NEEDED: {}", summary.needed.join(", "));
    println!(
        "    max GLIBC: {max_glibc} (floor <= {})",
        format_glibc_version(MAX_GLIBC_VERSION)
    );
}

pub(crate) fn cmd_gpu_checkpoint(root: &Path, args: &[String]) -> Result<(), String> {
    let parsed = parse_args(args)?;
    if parsed.help {
        println!("{USAGE}");
        return Ok(());
    }

    if let Some(binary) = parsed.check_only {
        if !binary.is_file() {
            return Err(format!("binary not found: {}", binary.display()));
        }
        let summary = verify_elf_glibc_floor(&binary)?;
        let size = fs::metadata(&binary).ok().map(|m| m.len());
        print_audit_summary(&binary, size, &summary);
        if !parsed.no_self_test {
            let machine = elf64_le_machine(&binary)?;
            if host_matches_elf_machine(machine) {
                run_self_test(&binary)?;
            } else {
                println!(
                    "==> Skipping self-test (host is {}/{}, ELF e_machine={machine})",
                    env::consts::OS,
                    env::consts::ARCH
                );
            }
        }
        return Ok(());
    }

    let arch = match parsed.arch {
        Some(a) => a,
        None => GpuCheckpointArch::from_host(env::consts::ARCH)?,
    };
    let out_path = parsed
        .out
        .unwrap_or_else(|| default_output_path(root, arch));

    // 1. Build the pinned GLIBC 2.28 AlmaLinux 8 container image using `docker/` as minimal context.
    println!(
        "==> Building pinned GLIBC 2.28 container `{}` ({})",
        arch.image_tag(),
        arch.docker_platform()
    );
    let mut build_img = Command::new("docker");
    build_img.current_dir(root).args([
        "build",
        "--platform",
        arch.docker_platform(),
        "-f",
        GPU_CHECKPOINT_DOCKERFILE,
        "-t",
        arch.image_tag(),
        "docker",
    ]);
    run_checked(&mut build_img, "docker build gpu-checkpoint container")?;

    // 2. Compile `rvisor-gpu-checkpoint` in an isolated temp target dir; mount workspace read-only.
    let target_root = root.join("target");
    let tmp_target = TempDirGuard::create_under(&target_root, "gpu-checkpoint-build")?;
    let cargo_cache = target_root.join("gpu-checkpoint-cargo-cache");
    fs::create_dir_all(&cargo_cache)
        .map_err(|e| format!("failed to create {}: {e}", cargo_cache.display()))?;

    println!(
        "==> Compiling `rvisor-gpu-checkpoint` for {} inside `{}`",
        arch.rust_target(),
        arch.image_tag()
    );
    let mut docker = Command::new("docker");
    docker
        .current_dir(root)
        .args(["run", "--rm", "--platform", arch.docker_platform()]);
    if let Some(uid_gid) = current_unix_uid_gid() {
        docker.args(["-u", &uid_gid]);
    }
    docker.args([
        "-v",
        &format!("{}:/work:ro", root.display()),
        "-v",
        &format!("{}:/build-target", tmp_target.path().display()),
        "-v",
        &format!("{}:/cargo-cache", cargo_cache.display()),
        "-w",
        "/work",
        "-e",
        "HOME=/tmp",
        "-e",
        "CARGO_HOME=/cargo-cache",
        "-e",
        "CARGO_TARGET_DIR=/build-target",
        "-e",
        &format!("RUSTFLAGS={BUILD_RUSTFLAGS}"),
        arch.image_tag(),
        "cargo",
        "build",
        "--release",
        "--locked",
        "--target",
        arch.rust_target(),
        "-p",
        "rvisor-warden-gpuio",
        "--bin",
        "rvisor-gpu-checkpoint",
    ]);
    run_checked(&mut docker, "docker build rvisor-gpu-checkpoint")?;

    // 3. Audit the built binary via `readelf -d` and `readelf -V`.
    let built_bin = tmp_target
        .path()
        .join(arch.rust_target())
        .join("release")
        .join("rvisor-gpu-checkpoint");
    let container_bin_path = format!(
        "/build-target/{}/release/rvisor-gpu-checkpoint",
        arch.rust_target()
    );
    let summary = verify_built_binary(&built_bin, arch, tmp_target.path(), &container_bin_path)?;

    // 4. Atomically install the verified binary to `--out` with 0755 permissions.
    let size = install_binary_atomically(&built_bin, &out_path)?;
    print_audit_summary(&out_path, Some(size), &summary);

    // 5. Run `<out> serve --self-test` when host OS and arch match.
    if !parsed.no_self_test {
        if env::consts::OS == "linux" && env::consts::ARCH == arch.host_arch_str() {
            run_self_test(&out_path)?;
        } else {
            println!(
                "==> Skipping self-test (host is {}/{}, built target is linux/{})",
                env::consts::OS,
                env::consts::ARCH,
                arch.host_arch_str()
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_READELF_D_X86_64: &str = "\
Dynamic section at offset 0x2de0 contains 27 entries:
  Tag        Type                         Name/Value
 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]
 0x0000000000000001 (NEEDED)             Shared library: [libdl.so.2]
 0x0000000000000001 (NEEDED)             Shared library: [libpthread.so.0]
 0x0000000000000001 (NEEDED)             Shared library: [ld-linux-x86-64.so.2]
 0x000000000000000c (INIT)               0x401000
";

    const SAMPLE_READELF_D_ARM64: &str = "\
Dynamic section at offset 0x1a00 contains 25 entries:
  Tag        Type                         Name/Value
 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]
 0x0000000000000001 (NEEDED)             Shared library: [libm.so.6]
 0x0000000000000001 (NEEDED)             Shared library: [librt.so.1]
 0x0000000000000001 (NEEDED)             Shared library: [ld-linux-aarch64.so.1]
";

    const SAMPLE_READELF_V_OK: &str = "\
Version symbols section '.gnu.version' contains 42 entries:
 Addr: 0x0000000000000600  Offset: 0x000600  Link: 5 (.dynsym)
  000:   0 (*local*)       2 (GLIBC_2.2.5)   3 (GLIBC_2.9)     4 (GLIBC_2.28)

Version needs section '.gnu.version_r' contains 2 entries:
 Addr: 0x0000000000000720  Offset: 0x000720  Link: 6 (.dynstr)
  000000: Version: 1  File: libc.so.6  Cnt: 4
  0x0010:   Name: GLIBC_2.28  Flags: none  Version: 4
  0x0020:   Name: GLIBC_2.17  Flags: none  Version: 5
  0x0030:   Name: GLIBC_2.9  Flags: none  Version: 3
  0x0040:   Name: GLIBC_2.2.5  Flags: none  Version: 2
";

    fn parse(args: &[&str]) -> Result<GpuCheckpointArgs, String> {
        parse_args(&args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn parse_args_accepts_valid_combinations() {
        assert_eq!(
            parse(&[]).unwrap(),
            GpuCheckpointArgs {
                arch: None,
                out: None,
                check_only: None,
                no_self_test: false,
                help: false,
            }
        );
        assert_eq!(
            parse(&["--arch", "x86_64", "--out", "/tmp/bin", "--no-self-test"]).unwrap(),
            GpuCheckpointArgs {
                arch: Some(GpuCheckpointArch::X86_64),
                out: Some(PathBuf::from("/tmp/bin")),
                check_only: None,
                no_self_test: true,
                help: false,
            }
        );
        assert_eq!(
            parse(&["--arch=arm64", "--out=/tmp/arm-bin"]).unwrap(),
            GpuCheckpointArgs {
                arch: Some(GpuCheckpointArch::Arm64),
                out: Some(PathBuf::from("/tmp/arm-bin")),
                check_only: None,
                no_self_test: false,
                help: false,
            }
        );
        assert_eq!(
            parse(&["--check-only", "/tmp/existing", "--skip-self-test"]).unwrap(),
            GpuCheckpointArgs {
                arch: None,
                out: None,
                check_only: Some(PathBuf::from("/tmp/existing")),
                no_self_test: true,
                help: false,
            }
        );
        assert_eq!(
            parse(&["--check-only=/tmp/existing2"]).unwrap(),
            GpuCheckpointArgs {
                arch: None,
                out: None,
                check_only: Some(PathBuf::from("/tmp/existing2")),
                no_self_test: false,
                help: false,
            }
        );
        assert!(parse(&["--help"]).unwrap().help);
    }

    #[test]
    fn parse_args_rejects_invalid_flags_and_conflicts() {
        assert!(parse(&["--arch", "riscv64"]).is_err());
        assert!(parse(&["--arch"]).is_err());
        assert!(parse(&["--out", ""]).is_err());
        assert!(parse(&["--out="]).is_err());
        assert!(parse(&["--out"]).is_err());
        assert!(parse(&["--check-only", ""]).is_err());
        assert!(parse(&["--check-only="]).is_err());
        assert!(parse(&["--check-only"]).is_err());
        assert!(parse(&["--unknown-flag"]).is_err());

        let conflict = parse(&["--out", "/tmp/a", "--check-only", "/tmp/b"]).unwrap_err();
        assert!(conflict.contains("mutually exclusive"), "{conflict}");

        let arch_conflict = parse(&["--arch", "x86_64", "--check-only", "/tmp/b"]).unwrap_err();
        assert!(
            arch_conflict.contains("mutually exclusive"),
            "{arch_conflict}"
        );
    }

    #[test]
    fn executable_path_for_spawn_qualifies_bare_filenames() {
        assert_eq!(
            executable_path_for_spawn(Path::new("rvisor-gpu-checkpoint")),
            PathBuf::from("./rvisor-gpu-checkpoint")
        );
        assert_eq!(
            executable_path_for_spawn(Path::new("./rvisor-gpu-checkpoint")),
            PathBuf::from("./rvisor-gpu-checkpoint")
        );
        assert_eq!(
            executable_path_for_spawn(Path::new("target/bin/rvisor-gpu-checkpoint")),
            PathBuf::from("target/bin/rvisor-gpu-checkpoint")
        );
        assert_eq!(
            executable_path_for_spawn(Path::new("/usr/bin/rvisor-gpu-checkpoint")),
            PathBuf::from("/usr/bin/rvisor-gpu-checkpoint")
        );
    }

    #[test]
    fn host_arch_resolution_handles_supported_and_unsupported() {
        assert_eq!(
            GpuCheckpointArch::from_host("x86_64").unwrap(),
            GpuCheckpointArch::X86_64
        );
        assert_eq!(
            GpuCheckpointArch::from_host("aarch64").unwrap(),
            GpuCheckpointArch::Arm64
        );
        assert!(GpuCheckpointArch::from_host("riscv64").is_err());
    }

    #[test]
    fn parse_dt_needed_extracts_libraries() {
        assert_eq!(
            parse_dt_needed(SAMPLE_READELF_D_X86_64),
            vec![
                "libc.so.6",
                "libdl.so.2",
                "libpthread.so.0",
                "ld-linux-x86-64.so.2",
            ]
        );
        assert_eq!(
            parse_dt_needed(SAMPLE_READELF_D_ARM64),
            vec![
                "libc.so.6",
                "libm.so.6",
                "librt.so.1",
                "ld-linux-aarch64.so.1",
            ]
        );
    }

    #[test]
    fn parse_glibc_versions_sorts_numerically_not_lexicographically() {
        let versions = parse_glibc_versions(SAMPLE_READELF_V_OK).unwrap();
        assert_eq!(versions, vec![(2, 2, 5), (2, 9, 0), (2, 17, 0), (2, 28, 0)]);
        assert!(versions[0] < versions[1]);
        assert!(versions[1] < versions[2]);
        assert!(versions[2] < versions[3]);
    }

    #[test]
    fn verify_readelf_outputs_accepts_valid_x86_64_and_arm64() {
        let x86 = verify_readelf_outputs(SAMPLE_READELF_D_X86_64, SAMPLE_READELF_V_OK).unwrap();
        assert_eq!(x86.max_glibc, (2, 28, 0));
        assert_eq!(format_glibc_version(x86.max_glibc), "GLIBC_2.28");

        let arm = verify_readelf_outputs(SAMPLE_READELF_D_ARM64, SAMPLE_READELF_V_OK).unwrap();
        assert_eq!(arm.max_glibc, (2, 28, 0));
    }

    #[test]
    fn verify_readelf_outputs_fails_closed_when_no_glibc_versions_present() {
        for empty_v in ["", "No version information found in this file.\n"] {
            let err = verify_readelf_outputs(SAMPLE_READELF_D_X86_64, empty_v).unwrap_err();
            assert!(
                err.contains("GLIBC_*"),
                "expected fail-closed GLIBC version error, got: {err}"
            );
        }
    }

    #[test]
    fn verify_readelf_outputs_rejects_glibc_versions_above_2_28_and_private() {
        for bad_ver in ["GLIBC_2.29", "GLIBC_2.34", "GLIBC_2.28.1", "GLIBC_3.0"] {
            let v = format!(
                "{SAMPLE_READELF_V_OK}\n  0x0050:   Name: {bad_ver}  Flags: none  Version: 9\n"
            );
            let err = verify_readelf_outputs(SAMPLE_READELF_D_X86_64, &v).unwrap_err();
            assert!(
                err.contains(bad_ver),
                "expected error mentioning {bad_ver}, got: {err}"
            );
        }

        let priv_v = format!(
            "{SAMPLE_READELF_V_OK}\n  0x0050:   Name: GLIBC_PRIVATE  Flags: none  Version: 9\n"
        );
        let err = verify_readelf_outputs(SAMPLE_READELF_D_X86_64, &priv_v).unwrap_err();
        assert!(err.contains("GLIBC_PRIVATE"), "{err}");
    }

    #[test]
    fn verify_readelf_outputs_rejects_libgcc_unknown_libs_and_missing_libc() {
        let with_libgcc = format!(
            "{SAMPLE_READELF_D_X86_64} 0x0000000000000001 (NEEDED)             Shared library: [libgcc_s.so.1]\n"
        );
        let err = verify_readelf_outputs(&with_libgcc, SAMPLE_READELF_V_OK).unwrap_err();
        assert!(err.contains("libgcc_s.so.1"), "{err}");

        let with_libstdcxx = format!(
            "{SAMPLE_READELF_D_X86_64} 0x0000000000000001 (NEEDED)             Shared library: [libstdc++.so.6]\n"
        );
        let err = verify_readelf_outputs(&with_libstdcxx, SAMPLE_READELF_V_OK).unwrap_err();
        assert!(err.contains("libstdc++.so.6"), "{err}");

        let missing_libc =
            " 0x0000000000000001 (NEEDED)             Shared library: [libdl.so.2]\n";
        let err = verify_readelf_outputs(missing_libc, SAMPLE_READELF_V_OK).unwrap_err();
        assert!(err.contains("libc.so.6"), "{err}");

        let empty_needed = "There is no dynamic section in this file.\n";
        let err = verify_readelf_outputs(empty_needed, SAMPLE_READELF_V_OK).unwrap_err();
        assert!(err.contains("libc.so.6"), "{err}");
    }
}
