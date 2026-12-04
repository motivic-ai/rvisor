//! `cargo xtask fixtures`: musl-static gate fixtures, BusyBox, Ubuntu base rootfs, and Vivid.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::untar;
use crate::util::{
    DEV_DOCKERFILE, DEV_IMAGE_TAG, ensure_dev_image, installed_rust_targets, run_checked,
    sha256_file, unique_tmp_path,
};
use crate::vivid_desktop;
use crate::vivid_fixture;

const MUSL_ARM64_TARGET: &str = "aarch64-unknown-linux-musl";
const MUSL_X86_64_TARGET: &str = "x86_64-unknown-linux-musl";

/// Fixtures that use x86-64-only inline assembly (`xgetbv`, `global_asm!`) and therefore compile
/// only for `x86_64-unknown-linux-musl`.
const X86_64_ONLY_FIXTURES: &[&str] = &["xsave_fork_snapshot.rs", "xsave_signals.rs"];

/// Alpine's `busybox-static` from v3.21, unmodified. Alpine's mirror keeps only the newest
/// revision of a package, so the two pinned files are kept with their source in a pre-release of
/// this repository, and the mirror is the second source for the same bytes.
const BUSYBOX_RELEASE_URL: &str =
    "https://github.com/motivic-ai/rvisor/releases/download/fixtures-busybox-1.37.0-r15";
const BUSYBOX_APK_URL: &str = "https://dl-cdn.alpinelinux.org/alpine/v3.21/main";
const BUSYBOX_APK: &str = "busybox-static-1.37.0-r15.apk";
const BUSYBOX_APK_SHA256_AARCH64: &str =
    "47e3f057ab7742f95245a61d9bd0908f67bcb5660777b9dbab03de1c8eb51b76";
const BUSYBOX_APK_SHA256_X86_64: &str =
    "70b3e33622ef605102f3d0d589ff8bc3aa7f7b10438348f7e78b867225f5f92c";

/// Canonical's `ubuntu-base` tarball for 24.04.5, the last point release Canonical plans for 24.04.
const UBUNTU_BASE_URL: &str = "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release";
const UBUNTU_BASE_SHA256_ARM64: &str =
    "a91d5a93010193712d346d761372b7c9db6dfcf093893161c64ca107f05914f2";
const UBUNTU_BASE_SHA256_AMD64: &str =
    "e77b6f10c2590cef872b33ee9f635a0e3fd1f57fb074c0e52b5c7f56147a0c86";

pub(crate) const EM_X86_64: u16 = 62;
pub(crate) const EM_AARCH64: u16 = 183;

pub(crate) struct FixtureDirs {
    pub(crate) arm64: PathBuf,
    pub(crate) x86_64: Option<PathBuf>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum FixtureArch {
    Arm64,
    X86_64,
    All,
    Auto,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum MuslArch {
    Arm64,
    X86_64,
}

impl MuslArch {
    const fn rust_target(self) -> &'static str {
        match self {
            Self::Arm64 => MUSL_ARM64_TARGET,
            Self::X86_64 => MUSL_X86_64_TARGET,
        }
    }

    const fn out_subdir(self) -> &'static str {
        match self {
            Self::Arm64 => "aarch64-linux-musl",
            Self::X86_64 => "x86_64-linux-musl",
        }
    }

    const fn apk_arch(self) -> &'static str {
        match self {
            Self::Arm64 => "aarch64",
            Self::X86_64 => "x86_64",
        }
    }

    const fn busybox_sha256(self) -> &'static str {
        match self {
            Self::Arm64 => BUSYBOX_APK_SHA256_AARCH64,
            Self::X86_64 => BUSYBOX_APK_SHA256_X86_64,
        }
    }

    const fn elf_machine(self) -> u16 {
        match self {
            Self::Arm64 => EM_AARCH64,
            Self::X86_64 => EM_X86_64,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FixtureArgs {
    pub(crate) arch: FixtureArch,
    pub(crate) ubuntu: bool,
    pub(crate) vivid: bool,
    pub(crate) vivid_agent: Option<PathBuf>,
    pub(crate) vivid_initrd: bool,
    pub(crate) vivid_desktop: bool,
}

/// Discover every top-level `fixtures/*.rs` source file applicable to `arch`, returning sorted
/// `(relative_source_path, binary_name)` pairs (with underscores converted to hyphens).
pub(crate) fn discover_musl_fixtures(
    root: &Path,
    arch: MuslArch,
) -> Result<Vec<(String, String)>, String> {
    let fixtures_dir = root.join("fixtures");
    let mut files: Vec<String> = fs::read_dir(&fixtures_dir)
        .map_err(|e| format!("failed to read {}: {e}", fixtures_dir.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            if !path.is_file() {
                return None;
            }
            let name = e.file_name().into_string().ok()?;
            name.ends_with(".rs").then_some(name)
        })
        .collect();
    files.sort();

    let mut out = Vec::with_capacity(files.len());
    for file_name in files {
        if arch == MuslArch::Arm64 && X86_64_ONLY_FIXTURES.contains(&file_name.as_str()) {
            continue;
        }
        let stem = file_name.strip_suffix(".rs").expect("checked .rs suffix");
        let bin_name = stem.replace('_', "-");
        out.push((format!("fixtures/{file_name}"), bin_name));
    }
    Ok(out)
}

pub(crate) fn parse_fixture_args(args: &[String]) -> Result<FixtureArgs, String> {
    let mut arch = FixtureArch::Auto;
    let mut ubuntu = false;
    let mut vivid = false;
    let mut vivid_initrd = false;
    let mut vivid_desktop = false;
    let mut vivid_agent: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--vivid-agent=") {
            if val.is_empty() {
                return Err("`--vivid-agent` requires a non-empty path".into());
            }
            vivid_agent = Some(PathBuf::from(val));
            i += 1;
            continue;
        }
        match arg {
            "--arch" => {
                i += 1;
                let Some(val) = args.get(i).map(String::as_str) else {
                    return Err("`--arch` requires one of: arm64, x86_64, all".into());
                };
                arch = match val {
                    "arm64" | "aarch64" => FixtureArch::Arm64,
                    "x86_64" | "amd64" => FixtureArch::X86_64,
                    "all" | "both" => FixtureArch::All,
                    other => {
                        return Err(format!(
                            "unknown fixture arch `{other}` (expected arm64, x86_64, or all)"
                        ));
                    }
                };
            }
            "--ubuntu" => ubuntu = true,
            "--vivid" => vivid = true,
            "--vivid-initrd" => vivid_initrd = true,
            "--vivid-desktop" => vivid_desktop = true,
            "--vivid-agent" => {
                i += 1;
                let Some(val) = args.get(i).map(String::as_str) else {
                    return Err(
                        "`--vivid-agent` requires `built` or a path to a static executable".into(),
                    );
                };
                if val.is_empty() {
                    return Err("`--vivid-agent` requires a non-empty path".into());
                }
                vivid_agent = Some(PathBuf::from(val));
            }
            other => {
                return Err(format!(
                    "unknown `fixtures` argument `{other}` (usage: cargo xtask fixtures [--arch arm64|x86_64|all] [--ubuntu] [--vivid] [--vivid-agent <path|built>] [--vivid-initrd] [--vivid-desktop])"
                ));
            }
        }
        i += 1;
    }
    if vivid_initrd && !vivid {
        return Err("`--vivid-initrd` requires `--vivid`".into());
    }
    if vivid_agent.is_some() && !vivid && !vivid_desktop {
        return Err("`--vivid-agent` requires `--vivid` or `--vivid-desktop`".into());
    }
    if arch == FixtureArch::All
        && vivid_agent
            .as_deref()
            .is_some_and(|p| p != Path::new("built"))
    {
        return Err(
            "`--vivid-agent` is a single-architecture executable and cannot be combined with `--arch all` (pass `--arch x86_64` or `--arch arm64`)"
                .into(),
        );
    }
    Ok(FixtureArgs {
        arch,
        ubuntu,
        vivid,
        vivid_agent,
        vivid_initrd,
        vivid_desktop,
    })
}

fn ensure_vivid_busybox(
    root: &Path,
    existing_dir: Option<&Path>,
    arch: vivid_fixture::VividArch,
) -> Result<PathBuf, String> {
    if let Some(dir) = existing_dir {
        return Ok(dir.join("busybox"));
    }
    let musl_arch = match arch {
        vivid_fixture::VividArch::Arm64 => MuslArch::Arm64,
        vivid_fixture::VividArch::X86_64 => MuslArch::X86_64,
    };
    let dir = root
        .join("target")
        .join("fixtures")
        .join(musl_arch.out_subdir());
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    fetch_busybox(
        root,
        &dir,
        musl_arch.apk_arch(),
        musl_arch.busybox_sha256(),
        musl_arch.elf_machine(),
    )?;
    Ok(dir.join("busybox"))
}

fn build_vivid_agent(root: &Path, arch: vivid_fixture::VividArch) -> Result<PathBuf, String> {
    let target = match arch {
        vivid_fixture::VividArch::Arm64 => MUSL_ARM64_TARGET,
        vivid_fixture::VividArch::X86_64 => MUSL_X86_64_TARGET,
    };
    let target_dir = root.join("target");
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args([
            "build",
            "--release",
            "-p",
            "rvisor-guest",
            "--bin",
            "rvisor-vivid-agent",
            "--target",
            target,
            "--target-dir",
        ])
        .arg(&target_dir);
    run_checked(&mut cmd, "build musl-static Vivid guest agent")?;
    Ok(target_dir.join(target).join("release/rvisor-vivid-agent"))
}

pub(crate) fn cmd_fixtures(root: &Path, args: &[String]) -> Result<(), String> {
    let parsed = parse_fixture_args(args)?;
    let vivid_arches = if parsed.vivid || parsed.vivid_desktop {
        vivid_fixture::validate_vivid_arch(parsed.arch, env::consts::OS, env::consts::ARCH)?
    } else {
        &[]
    };
    let (arm64_dir, x86_64_dir) = match parsed.arch {
        FixtureArch::Arm64 => {
            let out_dir = build_musl_fixtures(root, MuslArch::Arm64)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                out_dir.display()
            );
            (Some(out_dir), None)
        }
        FixtureArch::X86_64 => {
            let out_dir = build_musl_fixtures(root, MuslArch::X86_64)?;
            println!(
                "==> Built musl-static x86_64 fixtures in {}",
                out_dir.display()
            );
            (None, Some(out_dir))
        }
        FixtureArch::All => {
            let arm_dir = build_musl_fixtures(root, MuslArch::Arm64)?;
            let x86_dir = build_musl_fixtures(root, MuslArch::X86_64)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                arm_dir.display()
            );
            println!(
                "==> Built musl-static x86_64 fixtures in {}",
                x86_dir.display()
            );
            (Some(arm_dir), Some(x86_dir))
        }
        FixtureArch::Auto => {
            let dirs = build_fixtures(root)?;
            println!(
                "==> Built musl-static arm64 fixtures in {}",
                dirs.arm64.display()
            );
            if let Some(x86_dir) = &dirs.x86_64 {
                println!(
                    "==> Built musl-static x86_64 fixtures in {}",
                    x86_dir.display()
                );
            } else {
                println!(
                    "==> Skipped x86_64 fixture (`{MUSL_X86_64_TARGET}` not installed; run `rustup target add {MUSL_X86_64_TARGET}` to enable)"
                );
            }
            (Some(dirs.arm64), dirs.x86_64)
        }
    };
    if parsed.ubuntu {
        let arches: &[&str] = match parsed.arch {
            FixtureArch::Arm64 => &["aarch64"],
            FixtureArch::X86_64 => &["x86_64"],
            FixtureArch::All => &["aarch64", "x86_64"],
            FixtureArch::Auto if env::consts::ARCH == "aarch64" => &["aarch64"],
            FixtureArch::Auto => &["x86_64"],
        };
        for arch in arches {
            let dir = fetch_ubuntu(root, arch)?;
            println!(
                "==> Ubuntu 24.04 {arch} `ubuntu-base.tar.gz` and `ubuntu-rootfs/` in {}",
                dir.display()
            );
        }
    }
    for &vivid_arch in vivid_arches {
        let existing_dir = match vivid_arch {
            vivid_fixture::VividArch::Arm64 => arm64_dir.as_deref(),
            vivid_fixture::VividArch::X86_64 => x86_64_dir.as_deref(),
        };
        let disk_agent = parsed.vivid_agent.as_deref();
        let build_agent = disk_agent == Some(Path::new("built"));
        let need_built_agent =
            parsed.vivid_initrd || build_agent || (parsed.vivid_desktop && disk_agent.is_none());
        let built = need_built_agent
            .then(|| build_vivid_agent(root, vivid_arch))
            .transpose()?;
        let agent = if build_agent {
            built.as_deref()
        } else {
            disk_agent
        };
        if parsed.vivid {
            let busybox_path = ensure_vivid_busybox(root, existing_dir, vivid_arch)?;
            let init = built.as_deref().filter(|_| parsed.vivid_initrd);
            let outcome = vivid_fixture::build_vivid(vivid_arch, root, &busybox_path, agent, init)?;
            if outcome.reused {
                println!(
                    "==> Reusing cached {} Vivid fixture in {} (stamp and artifact digests verified)",
                    vivid_arch.name(),
                    outcome.out_dir.display()
                );
            } else {
                println!(
                    "==> Built {} Vivid fixture (Linux {}, {}) in {}",
                    vivid_arch.name(),
                    vivid_fixture::VIVID_KERNEL_VERSION,
                    vivid_arch.artifact_names().join(", ")
                        + if parsed.vivid_initrd {
                            ", initrd.cpio"
                        } else {
                            ""
                        },
                    outcome.out_dir.display()
                );
            }
        }
        if parsed.vivid_desktop {
            let desktop_agent = agent
                .or(built.as_deref())
                .expect("rvisor-vivid-agent built when --vivid-agent not given");
            let desktop_outcome =
                vivid_desktop::build_vivid_desktop(vivid_arch, root, desktop_agent)?;
            if desktop_outcome.reused {
                println!(
                    "==> Reusing cached {} Vivid desktop fixture in {} (stamp and artifact digests verified)",
                    vivid_arch.name(),
                    desktop_outcome.out_dir.display()
                );
            } else {
                println!(
                    "==> Built {} Vivid desktop fixture ({}) in {}",
                    vivid_arch.name(),
                    vivid_desktop::DESKTOP_ROOTFS_IMAGE,
                    desktop_outcome.out_dir.display()
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn build_fixtures(root: &Path) -> Result<FixtureDirs, String> {
    let installed = installed_rust_targets();
    let arm64 = build_musl_fixtures_with_targets(root, MuslArch::Arm64, &installed)?;
    let x86_64 = if installed.iter().any(|t| t == MUSL_X86_64_TARGET) {
        Some(build_musl_fixtures_with_targets(
            root,
            MuslArch::X86_64,
            &installed,
        )?)
    } else if cfg!(target_os = "macos") {
        // Best-effort in Auto mode on macOS in case an existing dev image predates x86_64 target.
        build_musl_fixtures_with_targets(root, MuslArch::X86_64, &installed).ok()
    } else {
        None
    };
    Ok(FixtureDirs { arm64, x86_64 })
}

pub(crate) fn build_musl_fixtures(root: &Path, arch: MuslArch) -> Result<PathBuf, String> {
    let installed = installed_rust_targets();
    build_musl_fixtures_with_targets(root, arch, &installed)
}

fn build_musl_fixtures_with_targets(
    root: &Path,
    arch: MuslArch,
    installed: &[String],
) -> Result<PathBuf, String> {
    let target = arch.rust_target();
    let out_subdir = arch.out_subdir();
    let out_dir = root.join("target").join("fixtures").join(out_subdir);
    let fixtures = discover_musl_fixtures(root, arch)?;

    if installed.iter().any(|t| t == target) {
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
        for (src_rel, bin_name) in &fixtures {
            compile_musl_fixture(root, target, src_rel, &out_dir.join(bin_name))?;
        }
        fetch_busybox(
            root,
            &out_dir,
            arch.apk_arch(),
            arch.busybox_sha256(),
            arch.elf_machine(),
        )?;
        return Ok(out_dir);
    }

    if cfg!(target_os = "macos") {
        ensure_dev_image(root, false)?;
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
        for (src_rel, bin_name) in &fixtures {
            compile_musl_fixture_in_docker(root, target, out_subdir, src_rel, bin_name).map_err(
                |e| {
                    if arch == MuslArch::X86_64 {
                        format!(
                            "{e} (if `{DEV_IMAGE_TAG}` predates {MUSL_X86_64_TARGET}, rebuild it with `docker build --platform linux/arm64 -t {DEV_IMAGE_TAG} -f {DEV_DOCKERFILE} .`)"
                        )
                    } else {
                        e
                    }
                },
            )?;
        }
        fetch_busybox(
            root,
            &out_dir,
            arch.apk_arch(),
            arch.busybox_sha256(),
            arch.elf_machine(),
        )?;
        return Ok(out_dir);
    }

    Err(format!(
        "Rust target `{target}` is not installed. Run `rustup target add {target}`."
    ))
}

fn fixture_is_up_to_date(src: &Path, dst: &Path) -> bool {
    let Ok(dst_meta) = fs::metadata(dst) else {
        return false;
    };
    if !dst_meta.is_file() || dst_meta.len() == 0 {
        return false;
    }
    let Ok(dst_mtime) = dst_meta.modified() else {
        return false;
    };
    let Ok(src_mtime) = fs::metadata(src).and_then(|m| m.modified()) else {
        return false;
    };
    if dst_mtime < src_mtime {
        return false;
    }
    if let Ok(exe) = env::current_exe()
        && let Ok(exe_mtime) = fs::metadata(exe).and_then(|m| m.modified())
        && dst_mtime < exe_mtime
    {
        return false;
    }
    true
}

fn compile_musl_fixture_in_docker(
    root: &Path,
    target: &str,
    out_subdir: &str,
    src_rel: &str,
    bin_name: &str,
) -> Result<(), String> {
    let src = root.join(src_rel);
    let dst = root
        .join("target")
        .join("fixtures")
        .join(out_subdir)
        .join(bin_name);
    if fixture_is_up_to_date(&src, &dst) {
        return Ok(());
    }
    let tmp_host = unique_tmp_path(&dst);
    let tmp_name = tmp_host
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid temp fixture filename".to_owned())?;
    let mut docker = Command::new("docker");
    docker.current_dir(root).args([
        "run",
        "--rm",
        "--platform",
        "linux/arm64",
        "-v",
        &format!("{}:/work", root.display()),
        "-w",
        "/work",
        DEV_IMAGE_TAG,
        "rustc",
        "--edition=2024",
        "--target",
        target,
        "-C",
        "linker=rust-lld",
        "-C",
        "target-feature=+crt-static",
        "-C",
        "relocation-model=static",
        "-O",
        "-o",
        &format!("/work/target/fixtures/{out_subdir}/{tmp_name}"),
        src_rel,
    ]);
    let res = run_checked(
        &mut docker,
        &format!("docker build fixture {target}/{bin_name}"),
    );
    if res.is_err() {
        let _ = fs::remove_file(&tmp_host);
        return res;
    }
    fs::rename(&tmp_host, &dst).map_err(|e| {
        let _ = fs::remove_file(&tmp_host);
        format!(
            "failed to atomically rename {} -> {}: {e}",
            tmp_host.display(),
            dst.display()
        )
    })
}

fn compile_musl_fixture(
    root: &Path,
    target: &str,
    src_rel: &str,
    dst: &Path,
) -> Result<(), String> {
    let src = root.join(src_rel);
    if fixture_is_up_to_date(&src, dst) {
        return Ok(());
    }
    let tmp = unique_tmp_path(dst);
    let mut cmd = Command::new("rustc");
    cmd.current_dir(root).args([
        "--edition=2024",
        "--target",
        target,
        "-C",
        "linker=rust-lld",
        "-C",
        "target-feature=+crt-static",
        "-C",
        "relocation-model=static",
        "-O",
        "-o",
    ]);
    cmd.arg(&tmp).arg(&src);
    let label = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("fixture");
    let res = run_checked(&mut cmd, &format!("build fixture {target}/{label}"));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        return res;
    }
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "failed to atomically rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        )
    })
}

fn fetch_busybox(
    root: &Path,
    out_dir: &Path,
    arch: &str,
    sha256: &str,
    machine: u16,
) -> Result<(), String> {
    let cache_dir = root.join("target").join("fixtures").join("downloads");
    let name = format!("{arch}-{BUSYBOX_APK}");
    let apk = cache_dir.join(&name);
    download_pinned_from(
        &[
            &format!("{BUSYBOX_RELEASE_URL}/{name}"),
            &format!("{BUSYBOX_APK_URL}/{arch}/{BUSYBOX_APK}"),
        ],
        sha256,
        &apk,
    )?;

    let dst = out_dir.join("busybox");
    if fixture_is_up_to_date(&apk, &dst) {
        return Ok(());
    }
    let tmp_dir = unique_tmp_path(&dst);
    let res = extract_busybox(&apk, &tmp_dir, machine).and_then(|bin| {
        fs::rename(&bin, &dst).map_err(|e| format!("failed to rename to {}: {e}", dst.display()))
    });
    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

/// Downloads the first of `urls` that yields the pinned digest. An attempt is cut off at one
/// minute and a source gets at most two, so a source that hangs leaves the next one time within
/// the fixtures step.
pub(crate) fn download_pinned_from(urls: &[&str], sha256: &str, dst: &Path) -> Result<(), String> {
    const LIMITS: [&str; 8] = [
        "--connect-timeout",
        "15",
        "--max-time",
        "60",
        "--retry",
        "1",
        "--retry-max-time",
        "60",
    ];
    let mut errors = Vec::new();
    for url in urls {
        match download_pinned_within(url, sha256, dst, &LIMITS) {
            Ok(()) => return Ok(()),
            Err(e) => errors.push(e),
        }
    }
    Err(errors.join("; then "))
}

/// Downloads `url` to `dst` unless `dst` already has the pinned digest.
pub(crate) fn download_pinned(url: &str, sha256: &str, dst: &Path) -> Result<(), String> {
    download_pinned_within(url, sha256, dst, &["--retry", "3", "--max-time", "300"])
}

/// A `dst` with the pinned digest is used as it is, without writing beside it. One with any other
/// digest is removed first, so a failed download leaves nothing there; that check, the removal
/// and the rename run under `dst`'s lock, so one run cannot remove what another has just verified.
fn download_pinned_within(
    url: &str,
    sha256: &str,
    dst: &Path,
    limits: &[&str],
) -> Result<(), String> {
    // Only a hit counts here: a file that another run removes under this read is settled below.
    if matches!(has_digest(dst, sha256), Ok(true)) {
        return Ok(());
    }
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    }
    let _lock = lock_download(dst)?;
    fetch_pinned_locked(url, sha256, dst, limits)
}

fn has_digest(path: &Path, sha256: &str) -> Result<bool, String> {
    Ok(path.is_file() && sha256_file(path)? == sha256)
}

fn fetch_pinned_locked(url: &str, sha256: &str, dst: &Path, limits: &[&str]) -> Result<(), String> {
    if has_digest(dst, sha256)? {
        return Ok(());
    }
    if dst.is_file() {
        fs::remove_file(dst).map_err(|e| format!("failed to remove {}: {e}", dst.display()))?;
    }
    let tmp = unique_tmp_path(dst);
    let mut curl = Command::new("curl");
    curl.arg("-fsSL").args(limits).arg("-o").arg(&tmp).arg(url);
    let res = run_checked(&mut curl, &format!("download {url}")).and_then(|()| {
        let got = sha256_file(&tmp)?;
        if got != sha256 {
            return Err(format!(
                "sha256 mismatch for {url}: expected {sha256}, got {got}"
            ));
        }
        fs::rename(&tmp, dst).map_err(|e| format!("failed to rename to {}: {e}", dst.display()))
    });
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub(crate) fn download_lock_path(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("fixture");
    dst.with_file_name(format!(".{name}.lock"))
}

pub(crate) fn lock_download(dst: &Path) -> Result<File, String> {
    let path = download_lock_path(dst);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("failed to lock {}: {e}", path.display()))?;
    Ok(file)
}

fn ubuntu_base(arch: &str) -> (&'static str, &'static str) {
    match arch {
        "aarch64" => ("arm64", UBUNTU_BASE_SHA256_ARM64),
        _ => ("amd64", UBUNTU_BASE_SHA256_AMD64),
    }
}

fn ubuntu_rootfs_is_current(out_dir: &Path, sha256: &str) -> bool {
    out_dir.join("ubuntu-rootfs").is_dir()
        && fs::read_to_string(out_dir.join("ubuntu-rootfs.sha256"))
            .is_ok_and(|s| s.trim() == sha256)
}

/// `target/fixtures/<arch>-linux-gnu/`, once `fixtures --ubuntu` has installed the pinned release there.
pub(crate) fn ubuntu_fixture_dir(root: &Path, arch: &str) -> Option<PathBuf> {
    let dir = root
        .join("target")
        .join("fixtures")
        .join(format!("{arch}-linux-gnu"));
    ubuntu_rootfs_is_current(&dir, ubuntu_base(arch).1).then_some(dir)
}

/// Installs the pinned `ubuntu-base.tar.gz` in `target/fixtures/<arch>-linux-gnu/` and, beside it,
/// the tree unpacked as the calling user (`ubuntu-rootfs/`), the list of what that unpack leaves out
/// (`ubuntu-rootfs.dropped`) and the digest of the tarball the tree came from (`ubuntu-rootfs.sha256`).
fn fetch_ubuntu(root: &Path, arch: &str) -> Result<PathBuf, String> {
    let (deb_arch, sha256) = ubuntu_base(arch);
    let out_dir = root
        .join("target")
        .join("fixtures")
        .join(format!("{arch}-linux-gnu"));
    let tarball = out_dir.join("ubuntu-base.tar.gz");
    let url = format!("{UBUNTU_BASE_URL}/ubuntu-base-24.04.5-base-{deb_arch}.tar.gz");
    download_pinned(&url, sha256, &tarball)?;

    let rootfs = out_dir.join("ubuntu-rootfs");
    let stamp = out_dir.join("ubuntu-rootfs.sha256");
    if ubuntu_rootfs_is_current(&out_dir, sha256) {
        return Ok(out_dir);
    }
    let tmp = unique_tmp_path(&rootfs);
    let res = unpack_tar_gz(&tarball, &tmp).and_then(|dropped| {
        if ubuntu_rootfs_is_current(&out_dir, sha256) {
            return fs::remove_dir_all(&tmp)
                .map_err(|e| format!("failed to remove {}: {e}", tmp.display()));
        }
        let install = || {
            let _ = fs::remove_file(&stamp);
            if rootfs.exists() {
                fs::remove_dir_all(&rootfs)?;
            }
            fs::rename(&tmp, &rootfs)?;
            fs::write(
                out_dir.join("ubuntu-rootfs.dropped"),
                dropped.join("\n") + "\n",
            )?;
            fs::write(&stamp, format!("{sha256}\n"))
        };
        install()
            .map_err(|e: std::io::Error| format!("failed to install {}: {e}", rootfs.display()))
    });
    if res.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    res.map(|()| out_dir)
}

fn unpack_tar_gz(tarball: &Path, dest: &Path) -> Result<Vec<String>, String> {
    let mut gzip = Command::new("gzip")
        .arg("-dc")
        .arg(tarball)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn gzip: {e}"))?;
    let stdout = gzip.stdout.take().expect("stdout was piped");
    let res = untar::unpack(BufReader::new(stdout), dest);
    let status = gzip
        .wait()
        .map_err(|e| format!("failed while waiting for gzip: {e}"))?;
    let dropped = res?;
    if !status.success() {
        return Err(format!("gzip -dc {} failed ({status})", tarball.display()));
    }
    Ok(dropped)
}

fn extract_busybox(apk: &Path, tmp_dir: &Path, machine: u16) -> Result<PathBuf, String> {
    fs::create_dir_all(tmp_dir)
        .map_err(|e| format!("failed to create {}: {e}", tmp_dir.display()))?;
    let out = Command::new("tar")
        .arg("-xmzf")
        .arg(apk)
        .arg("-C")
        .arg(tmp_dir)
        .arg("bin/busybox.static")
        .output()
        .map_err(|e| format!("failed to spawn tar: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "failed to extract {}: {}",
            apk.display(),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let bin = tmp_dir.join("bin").join("busybox.static");
    let bytes = fs::read(&bin).map_err(|e| format!("failed to read {}: {e}", bin.display()))?;
    check_static_elf(&bytes, machine)
        .map_err(|e| format!("{} is not a static ELF64 executable: {e}", bin.display()))?;
    Ok(bin)
}

/// Requires a little-endian ELF64 of `machine` with no `PT_INTERP` and no `PT_DYNAMIC`.
pub(crate) fn check_static_elf(b: &[u8], machine: u16) -> Result<(), String> {
    let le = |off: u64, len: usize| -> Option<u64> {
        let s = b.get(usize::try_from(off).ok()?..)?.get(..len)?;
        Some(s.iter().rev().fold(0, |acc, &x| acc << 8 | u64::from(x)))
    };
    if b.get(..6) != Some(b"\x7fELF\x02\x01") {
        return Err("not a little-endian ELF64".into());
    }
    if le(18, 2) != Some(u64::from(machine)) {
        return Err(format!("e_machine {:?}, expected {machine}", le(18, 2)));
    }
    let (Some(phoff), Some(phentsize), Some(phnum)) = (le(32, 8), le(54, 2), le(56, 2)) else {
        return Err("truncated header".into());
    };
    for i in 0..phnum {
        match phoff.checked_add(i * phentsize).and_then(|off| le(off, 4)) {
            None => return Err("truncated program headers".into()),
            Some(2) => return Err("has PT_DYNAMIC".into()),
            Some(3) => return Err("has PT_INTERP".into()),
            Some(_) => {}
        }
    }
    Ok(())
}
