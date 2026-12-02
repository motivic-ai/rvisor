#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_warden_gpu::driver_layer::{
    CHECKPOINT_HELPER_BIN, DriverFileKind, DriverLayerArch, DriverLayerConfig, DriverLayerEntry,
    DriverLayerError, DriverLayerManifest, DriverSymlink, MaterializeMode,
};
use rvisor_warden_gpu::inventory::host_gpu_inventory;
use rvisor_warden_gpu::passthrough::CapabilityMask;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-gpu-driver-layer-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Builds a minimal valid 64-byte ELF64 little-endian header.
fn elf64(e_type: u16, e_machine: u16, extra: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 64];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // ELFDATA2LSB
    bytes[6] = 1; // EV_CURRENT
    bytes[16..18].copy_from_slice(&e_type.to_le_bytes());
    bytes[18..20].copy_from_slice(&e_machine.to_le_bytes());
    bytes.extend_from_slice(extra);
    bytes
}

fn elf32(e_type: u16, e_machine: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 52];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 1; // ELFCLASS32
    bytes[5] = 1; // ELFDATA2LSB
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&e_type.to_le_bytes());
    bytes[18..20].copy_from_slice(&e_machine.to_le_bytes());
    bytes
}

const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, bytes).expect("write file");
}

#[cfg(unix)]
fn symlink_file(target: &Path, link: &Path) {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).expect("create symlink parent");
    }
    std::os::unix::fs::symlink(target, link).expect("create symlink");
}

#[test]
fn discovers_compute_and_utility_layer_and_materializes_readonly() {
    let host = TempDir::new("ubuntu-x86");
    let ver = "580.95.05";
    let lib_dir = host.path().join("usr/lib/x86_64-linux-gnu");
    let bin_dir = host.path().join("usr/bin");

    write_file(
        &lib_dir.join(format!("libcuda.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"cuda-payload"),
    );
    write_file(
        &lib_dir.join(format!("libnvidia-ml.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"nvml-payload"),
    );
    write_file(
        &lib_dir.join(format!("libnvidia-ptxjitcompiler.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"ptx"),
    );
    write_file(
        &lib_dir.join(format!("libnvidia-nvvm.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"nvvm"),
    );
    write_file(
        &lib_dir.join(format!("libnvidia-gpucomp.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"gpucomp"),
    );
    // Stale mismatched file that must never be picked up.
    write_file(
        &lib_dir.join("libnvidia-gtk2.so.580.105.08"),
        &elf64(ET_DYN, EM_X86_64, b"stale"),
    );
    // PIE nvidia-smi binary (ET_DYN).
    write_file(
        &bin_dir.join("nvidia-smi"),
        &elf64(ET_DYN, EM_X86_64, b"smi"),
    );

    let cfg = DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let manifest = DriverLayerManifest::discover(&cfg).expect("discover layer");

    assert_eq!(manifest.driver_version, ver);
    assert_eq!(manifest.arch, DriverLayerArch::X86_64);
    assert_eq!(manifest.entries.len(), 6);
    assert!(
        manifest
            .entries
            .windows(2)
            .all(|w| w[0].guest_path < w[1].guest_path),
        "manifest entries must be sorted deterministically by guest_path"
    );

    let cuda = manifest.entry("libcuda.so").expect("libcuda entry");
    assert_eq!(cuda.kind, DriverFileKind::Library);
    assert!(cuda.required);
    assert!(!cuda.executable);
    assert_eq!(
        cuda.guest_path,
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libcuda.so.580.95.05")
    );
    assert_eq!(cuda.symlinks.len(), 2);
    assert_eq!(
        cuda.symlinks[0].guest_path,
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libcuda.so.1")
    );
    assert_eq!(cuda.symlinks[0].target, "libcuda.so.580.95.05");
    assert_eq!(
        cuda.symlinks[1].guest_path,
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libcuda.so")
    );
    assert_eq!(cuda.symlinks[1].target, "libcuda.so.1");

    let smi = manifest.entry("nvidia-smi").expect("nvidia-smi entry");
    assert_eq!(smi.kind, DriverFileKind::Binary);
    assert!(smi.required);
    assert!(smi.executable);
    assert_eq!(smi.guest_path, PathBuf::from("/usr/bin/nvidia-smi"));

    let expected_total: u64 = manifest.entries.iter().map(|e| e.size_bytes).sum();
    assert_eq!(manifest.total_bytes, expected_total);

    // Materialize via Copy mode -> verify files, relative symlinks, and read-only perms.
    let layer_copy = TempDir::new("layer-copy");
    manifest
        .materialize(layer_copy.path(), MaterializeMode::Copy)
        .expect("materialize copy");

    let guest_cuda = layer_copy
        .path()
        .join("usr/lib/x86_64-linux-gnu/libcuda.so.580.95.05");
    let guest_cuda_1 = layer_copy
        .path()
        .join("usr/lib/x86_64-linux-gnu/libcuda.so.1");
    let guest_smi = layer_copy.path().join("usr/bin/nvidia-smi");

    assert_eq!(
        fs::read(&guest_cuda).unwrap(),
        elf64(ET_DYN, EM_X86_64, b"cuda-payload")
    );
    assert_eq!(
        fs::read_link(&guest_cuda_1).unwrap(),
        PathBuf::from("libcuda.so.580.95.05")
    );
    assert_eq!(
        fs::read(&guest_cuda_1).unwrap(),
        elf64(ET_DYN, EM_X86_64, b"cuda-payload")
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&guest_cuda).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert_eq!(
            fs::metadata(&guest_smi).unwrap().permissions().mode() & 0o777,
            0o555
        );
    }

    // Materialize via HardlinkOrCopy -> must NOT mutate host file permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let host_cuda = &cuda.host_path;
        let orig_mode = fs::metadata(host_cuda).unwrap().permissions().mode() & 0o777;
        let layer_hl = TempDir::new("layer-hardlink");
        manifest
            .materialize(layer_hl.path(), MaterializeMode::HardlinkOrCopy)
            .expect("materialize hardlink");
        let hl_cuda = layer_hl
            .path()
            .join("usr/lib/x86_64-linux-gnu/libcuda.so.580.95.05");
        assert_eq!(
            fs::metadata(&hl_cuda).unwrap().ino(),
            fs::metadata(host_cuda).unwrap().ino(),
            "hardlink mode should share inode on same filesystem"
        );
        assert_eq!(
            fs::metadata(host_cuda).unwrap().permissions().mode() & 0o777,
            orig_mode,
            "hardlink mode must never chmod host files"
        );
    }
}

#[test]
fn capability_filtering_selects_only_requested_families() {
    let host = TempDir::new("cap-filter");
    let ver = "570.133.07";
    let lib_dir = host.path().join("usr/lib64");
    let bin_dir = host.path().join("usr/bin");

    for lib in [
        "libcuda.so",
        "libnvidia-ml.so",
        "libnvcuvid.so",
        "libnvidia-encode.so",
        "libGLX_nvidia.so",
        "libnvidia-glcore.so",
    ] {
        write_file(
            &lib_dir.join(format!("{lib}.{ver}")),
            &elf64(ET_DYN, EM_X86_64, b"x"),
        );
    }
    write_file(&bin_dir.join("nvidia-smi"), &elf64(ET_EXEC, EM_X86_64, b""));

    // The checkpoint helper is optional for every capability: a layer without it, or with
    // a file of that name that is not an ELF binary, is valid and says so.
    let all_caps = CapabilityMask::COMPUTE
        .union(CapabilityMask::UTILITY)
        .union(CapabilityMask::VIDEO)
        .union(CapabilityMask::GRAPHICS);
    let helper_path = bin_dir.join(CHECKPOINT_HELPER_BIN);
    for (state, warning) in [
        ("absent", "optional binary rvisor-gpu-checkpoint not found"),
        ("not ELF", "skipping optional binary rvisor-gpu-checkpoint"),
    ] {
        let manifest = DriverLayerManifest::discover(&DriverLayerConfig::new(
            host.path(),
            ver,
            DriverLayerArch::X86_64,
            all_caps,
        ))
        .unwrap_or_else(|e| panic!("discovery with the helper {state}: {e}"));
        assert!(manifest.entry(CHECKPOINT_HELPER_BIN).is_none(), "{state}");
        assert!(
            manifest.warnings.iter().any(|w| w.contains(warning)),
            "{state}: {:?}",
            manifest.warnings
        );
        write_file(&helper_path, b"#!/bin/sh\n");
    }

    write_file(&helper_path, &elf64(ET_DYN, EM_X86_64, b""));

    // COMPUTE only: gets libcuda.so and the checkpoint helper, NOT libnvidia-ml.so,
    // nvidia-smi, video, or graphics.
    let compute = DriverLayerManifest::discover(&DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    ))
    .expect("compute-only discovery");
    assert!(compute.entry("libcuda.so").is_some());
    let helper = compute
        .entry(CHECKPOINT_HELPER_BIN)
        .expect("checkpoint helper entry");
    assert_eq!(helper.kind, DriverFileKind::Binary);
    assert!(helper.executable);
    assert!(!helper.required);
    assert_eq!(
        helper.guest_path,
        PathBuf::from("/usr/bin/rvisor-gpu-checkpoint")
    );
    assert!(compute.entry("libnvidia-ml.so").is_none());
    assert!(compute.entry("nvidia-smi").is_none());
    assert!(compute.entry("libnvcuvid.so").is_none());
    assert!(compute.entry("libGLX_nvidia.so").is_none());

    // UTILITY only: gets libnvidia-ml.so + nvidia-smi, NOT libcuda.so.
    let utility = DriverLayerManifest::discover(&DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::UTILITY,
    ))
    .expect("utility-only discovery");
    assert!(utility.entry("libnvidia-ml.so").is_some());
    assert!(utility.entry("nvidia-smi").is_some());
    assert!(utility.entry("libcuda.so").is_none());
    assert!(utility.entry(CHECKPOINT_HELPER_BIN).is_none());

    // VIDEO + GRAPHICS: gets video + graphics entries.
    let media = DriverLayerManifest::discover(&DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::VIDEO.union(CapabilityMask::GRAPHICS),
    ))
    .expect("video+graphics discovery");
    assert!(media.entry("libnvcuvid.so").is_some());
    assert!(media.entry("libnvidia-encode.so").is_some());
    assert!(media.entry("libGLX_nvidia.so").is_some());
    assert!(media.entry("libnvidia-glcore.so").is_some());
    assert!(media.entry("libcuda.so").is_none());
    assert!(media.entry(CHECKPOINT_HELPER_BIN).is_none());
}

#[test]
fn detects_kernel_vs_userspace_driver_version_mismatch() {
    let host = TempDir::new("version-mismatch");
    let lib_dir = host.path().join("usr/lib/x86_64-linux-gnu");
    write_file(
        &lib_dir.join("libcuda.so.580.178.04"),
        &elf64(ET_DYN, EM_X86_64, b""),
    );
    #[cfg(unix)]
    symlink_file(
        Path::new("libcuda.so.580.178.04"),
        &lib_dir.join("libcuda.so.1"),
    );

    let cfg = DriverLayerConfig::new(
        host.path(),
        "580.95.05",
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    );
    let err = DriverLayerManifest::discover(&cfg).expect_err("must detect mismatch");
    match err {
        DriverLayerError::VersionMismatch {
            library,
            expected,
            found,
        } => {
            assert_eq!(library, "libcuda.so");
            assert_eq!(expected, "580.95.05");
            assert_eq!(found, "580.178.04");
        }
        other => panic!("expected VersionMismatch, got {other:?}"),
    }
}

#[test]
fn validates_elf64_arch_type_and_handles_multilib_fallback() {
    let host = TempDir::new("elf-and-multilib");
    let ver = "580.95.05";

    // Wrong arch (aarch64 library when x86_64 requested) -> InvalidElf.
    write_file(
        &host
            .path()
            .join(format!("usr/lib/x86_64-linux-gnu/libcuda.so.{ver}")),
        &elf64(ET_DYN, EM_AARCH64, b""),
    );
    let err = DriverLayerManifest::discover(&DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    ))
    .expect_err("wrong arch must fail");
    assert!(matches!(err, DriverLayerError::InvalidElf { .. }));

    // Replace with valid aarch64 under aarch64 dir -> aarch64 discovery succeeds.
    write_file(
        &host
            .path()
            .join(format!("usr/lib/aarch64-linux-gnu/libcuda.so.{ver}")),
        &elf64(ET_DYN, EM_AARCH64, b"arm64"),
    );
    let arm = DriverLayerManifest::discover(&DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::Aarch64,
        CapabilityMask::COMPUTE,
    ))
    .expect("aarch64 discovery");
    assert_eq!(
        arm.entry("libcuda.so").unwrap().guest_path,
        PathBuf::from("/usr/lib/aarch64-linux-gnu/libcuda.so.580.95.05")
    );

    // Multilib host: 32-bit lib in extra dir searched first, valid 64-bit in usr/lib64.
    let multi = TempDir::new("multilib");
    write_file(
        &multi.path().join(format!("usr/lib32/libcuda.so.{ver}")),
        &elf32(ET_DYN, 3 /* EM_386 */),
    );
    write_file(
        &multi.path().join(format!("usr/lib64/libcuda.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"64bit"),
    );
    // Optional library is a non-ELF text file -> warning + skipped, not fatal.
    write_file(
        &multi
            .path()
            .join(format!("usr/lib64/libnvidia-gpucomp.so.{ver}")),
        b"#!/bin/sh\necho nope\n",
    );
    let mut cfg = DriverLayerConfig::new(
        multi.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    );
    cfg.extra_host_lib_dirs.push(PathBuf::from("usr/lib32"));
    let manifest = DriverLayerManifest::discover(&cfg).expect("multilib fallback");
    assert!(
        manifest
            .entry("libcuda.so")
            .unwrap()
            .host_path
            .ends_with("usr/lib64/libcuda.so.580.95.05")
    );
    assert!(manifest.entry("libnvidia-gpucomp.so").is_none());
    assert!(
        manifest
            .warnings
            .iter()
            .any(|w| w.contains("libnvidia-gpucomp.so"))
    );
}

#[test]
fn rejects_invalid_config_and_symlink_escapes_outside_host_root() {
    let host = TempDir::new("confinement");
    let outside = TempDir::new("outside");
    let ver = "580.95.05";

    for bad_ver in ["", "580", "../580.95", "580.95/evil", "580..95", "580.95a"] {
        let cfg = DriverLayerConfig::new(
            host.path(),
            bad_ver,
            DriverLayerArch::X86_64,
            CapabilityMask::COMPUTE,
        );
        assert!(
            matches!(
                DriverLayerManifest::discover(&cfg),
                Err(DriverLayerError::InvalidConfig(_))
            ),
            "bad version {bad_ver:?} must be rejected"
        );
    }

    let mut bad_guest = DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    );
    bad_guest.guest_lib_dir = PathBuf::from("/usr/../etc");
    assert!(matches!(
        DriverLayerManifest::discover(&bad_guest),
        Err(DriverLayerError::InvalidConfig(_))
    ));

    #[cfg(unix)]
    {
        let escaped_lib = outside.path().join(format!("libcuda.so.{ver}"));
        write_file(&escaped_lib, &elf64(ET_DYN, EM_X86_64, b"outside"));
        symlink_file(
            &escaped_lib,
            &host
                .path()
                .join(format!("usr/lib/x86_64-linux-gnu/libcuda.so.{ver}")),
        );
        let cfg = DriverLayerConfig::new(
            host.path(),
            ver,
            DriverLayerArch::X86_64,
            CapabilityMask::COMPUTE,
        );
        assert!(
            matches!(
                DriverLayerManifest::discover(&cfg),
                Err(DriverLayerError::PathEscape { .. })
            ),
            "symlink escaping host_root must fail closed with PathEscape"
        );
    }

    // Non-existent `..` and out-of-root absolute paths in `extra_host_lib_dirs`
    // must fail closed lexically (no host-filesystem existence oracle).
    let mut dotdot_cfg = DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    );
    dotdot_cfg
        .extra_host_lib_dirs
        .push(PathBuf::from("../definitely-does-not-exist-rvisor"));
    assert!(matches!(
        DriverLayerManifest::discover(&dotdot_cfg),
        Err(DriverLayerError::InvalidConfig(_))
    ));

    let mut outside_abs_cfg = DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    );
    outside_abs_cfg
        .extra_host_lib_dirs
        .push(outside.path().join("nonexistent-subdir"));
    assert!(matches!(
        DriverLayerManifest::discover(&outside_abs_cfg),
        Err(DriverLayerError::PathEscape { .. })
    ));
}

#[test]
fn materialize_rejects_symlink_escape_collisions_and_relative_guest_paths() {
    let host = TempDir::new("mat-host");
    let ver = "580.95.05";
    let lib = host
        .path()
        .join(format!("usr/lib/x86_64-linux-gnu/libcuda.so.{ver}"));
    write_file(&lib, &elf64(ET_DYN, EM_X86_64, b"cuda"));

    let manifest = DriverLayerManifest::discover(&DriverLayerConfig::new(
        host.path(),
        ver,
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    ))
    .expect("discover");

    // 1. Pre-existing intermediate symlink inside layer_root must fail closed with PathEscape.
    #[cfg(unix)]
    {
        let layer = TempDir::new("mat-layer-escape");
        let outside = TempDir::new("mat-outside");
        symlink_file(outside.path(), &layer.path().join("usr"));
        let err = manifest
            .materialize(layer.path(), MaterializeMode::Copy)
            .expect_err("symlink inside layer_root must fail closed");
        assert!(matches!(err, DriverLayerError::PathEscape { .. }));
        assert!(
            fs::read_dir(outside.path()).unwrap().next().is_none(),
            "nothing may be created outside layer_root"
        );
    }

    // 2. Relative guest_path in a manually constructed manifest must be rejected.
    let mut bad_rel = manifest.clone();
    bad_rel.entries[0].guest_path = PathBuf::from("usr/lib/libcuda.so.580.95.05");
    let layer_rel = TempDir::new("mat-rel");
    assert!(matches!(
        bad_rel.materialize(layer_rel.path(), MaterializeMode::Copy),
        Err(DriverLayerError::InvalidConfig(_))
    ));

    // 3. Duplicate/colliding guest paths in a manually constructed manifest must be rejected.
    let mut dup_manifest = manifest.clone();
    let clone_entry = DriverLayerEntry {
        symlinks: vec![DriverSymlink {
            guest_path: dup_manifest.entries[0].guest_path.clone(),
            target: "libcuda.so.580.95.05".to_owned(),
        }],
        ..dup_manifest.entries[0].clone()
    };
    dup_manifest.entries = vec![clone_entry];
    let layer_dup = TempDir::new("mat-dup");
    assert!(matches!(
        dup_manifest.materialize(layer_dup.path(), MaterializeMode::Copy),
        Err(DriverLayerError::InvalidConfig(_))
    ));
}

#[test]
fn mismatch_scan_validates_elf_confinement_and_full_elf64_header() {
    let host = TempDir::new("mismatch-checks");
    let lib_dir = host.path().join("usr/lib/x86_64-linux-gnu");

    // 1. A 32-bit library or directory with another version must NOT trigger VersionMismatch.
    write_file(
        &lib_dir.join("libcuda.so.580.178.04"),
        &elf32(ET_DYN, 3 /* EM_386 */),
    );
    fs::create_dir_all(lib_dir.join("libcuda.so.580.199.00")).unwrap();
    let cfg = DriverLayerConfig::new(
        host.path(),
        "580.95.05",
        DriverLayerArch::X86_64,
        CapabilityMask::COMPUTE,
    );
    assert!(matches!(
        DriverLayerManifest::discover(&cfg),
        Err(DriverLayerError::MissingRequired { .. })
    ));

    // 2. Truncated 32-byte ELF64 header (< 64-byte Elf64_Ehdr) must fail with InvalidElf.
    let mut trunc = elf64(ET_DYN, EM_X86_64, b"");
    trunc.truncate(32);
    write_file(&lib_dir.join("libcuda.so.580.95.05"), &trunc);
    assert!(matches!(
        DriverLayerManifest::discover(&cfg),
        Err(DriverLayerError::InvalidElf { .. })
    ));

    // 3. Wrong e_ident[6] (EV_CURRENT != 1) must fail with InvalidElf.
    let mut bad_ev = elf64(ET_DYN, EM_X86_64, b"");
    bad_ev[6] = 0;
    write_file(&lib_dir.join("libcuda.so.580.95.05"), &bad_ev);
    assert!(matches!(
        DriverLayerManifest::discover(&cfg),
        Err(DriverLayerError::InvalidElf { .. })
    ));

    // 4. Escaping symlink under another version in step 2 scan must fail closed with PathEscape.
    #[cfg(unix)]
    {
        fs::remove_file(lib_dir.join("libcuda.so.580.95.05")).unwrap();
        let outside = TempDir::new("mismatch-escape");
        let ext = outside.path().join("libcuda.so.580.200.00");
        write_file(&ext, &elf64(ET_DYN, EM_X86_64, b""));
        symlink_file(&ext, &lib_dir.join("libcuda.so.580.200.00"));
        assert!(matches!(
            DriverLayerManifest::discover(&cfg),
            Err(DriverLayerError::PathEscape { .. })
        ));
    }
}

#[test]
fn discovers_driver_layer_from_host_gpu_inventory() {
    let host = TempDir::new("from-inventory");
    let ver = "580.95.05";
    write_file(
        &host.path().join("proc/devices"),
        b"Character devices:\n195 nvidia-frontend\n",
    );
    write_file(
        &host.path().join("proc/driver/nvidia/version"),
        format!("NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  {ver}  Release Build\n")
            .as_bytes(),
    );
    write_file(
        &host
            .path()
            .join(format!("usr/lib/x86_64-linux-gnu/libcuda.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"cuda"),
    );
    write_file(
        &host
            .path()
            .join(format!("usr/lib/x86_64-linux-gnu/libnvidia-ml.so.{ver}")),
        &elf64(ET_DYN, EM_X86_64, b"nvml"),
    );
    write_file(
        &host.path().join("usr/bin/nvidia-smi"),
        &elf64(ET_DYN, EM_X86_64, b"smi"),
    );

    let inv = host_gpu_inventory(host.path()).expect("host inventory");
    let nv = inv.nvidia.expect("nvidia host");
    let cfg = DriverLayerConfig::from_host_inventory(
        host.path(),
        &nv,
        DriverLayerArch::X86_64,
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let manifest = DriverLayerManifest::discover(&cfg).expect("discover from inventory");
    assert_eq!(manifest.driver_version, ver);
    assert_eq!(manifest.entries.len(), 3);
}

#[cfg(target_os = "linux")]
#[test]
fn live_host_nvidia_driver_layer_smoke() {
    let require = std::env::var("RVISOR_REQUIRE_NVIDIA").as_deref() == Ok("1");
    let inv = host_gpu_inventory(Path::new("/")).expect("read live host inventory");
    let Some(nv) = inv.nvidia else {
        if require {
            panic!("RVISOR_REQUIRE_NVIDIA=1 set, but /proc/driver/nvidia/version is absent");
        }
        return;
    };
    let arch = DriverLayerArch::host_default().expect("supported Linux arch");
    let cfg = DriverLayerConfig::from_host_inventory(
        Path::new("/"),
        &nv,
        arch,
        CapabilityMask::DEFAULT_COMPUTE,
    );
    match DriverLayerManifest::discover(&cfg) {
        Ok(manifest) => {
            assert!(manifest.entry("libcuda.so").is_some());
            assert!(manifest.entry("libnvidia-ml.so").is_some());
            assert!(manifest.entry("nvidia-smi").is_some());
            eprintln!(
                "live_host_nvidia_driver_layer_smoke: MATCHED driver={} entries={} total_bytes={}",
                manifest.driver_version,
                manifest.entries.len(),
                manifest.total_bytes
            );
        }
        Err(DriverLayerError::VersionMismatch {
            library,
            expected,
            found,
        }) => {
            // Host has a real kernel/userspace minor drift: verify that discovering
            // against the userspace version succeeds and validates all ELF64 files.
            let cfg_userspace = DriverLayerConfig::new(
                Path::new("/"),
                &found,
                arch,
                CapabilityMask::DEFAULT_COMPUTE,
            );
            let manifest = DriverLayerManifest::discover(&cfg_userspace)
                .expect("userspace version discovery should succeed on mismatched host");
            assert!(manifest.entry("libcuda.so").is_some());
            assert!(manifest.entry("libnvidia-ml.so").is_some());
            assert!(manifest.entry("nvidia-smi").is_some());
            eprintln!(
                "live_host_nvidia_driver_layer_smoke: DETECTED_MISMATCH ({library}: kernel={expected}, userspace={found}); userspace_entries={} total_bytes={}",
                manifest.entries.len(),
                manifest.total_bytes
            );
        }
        Err(err) => panic!("unexpected live host discovery error: {err}"),
    }
}
