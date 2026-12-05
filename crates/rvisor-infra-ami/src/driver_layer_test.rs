use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tempfile::TempDir;

use super::{
    CHECKPOINT_HELPER_BIN, DriverLayerArch, DriverLayerEntryKind, DriverLayerError,
    DriverLayerPopulateConfig, populate_nvidia_driver_layer,
};

fn write_file(path: &Path, bytes: &[u8], executable: bool) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
    #[cfg(unix)]
    {
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
    }
}

fn seed_minimal_host_driver(root: &Path, version: &str) {
    let lib_dir = root.join("host_lib");
    let bin_dir = root.join("host_bin");
    write_file(
        &lib_dir.join(format!("libcuda.so.{version}")),
        b"fake-libcuda",
        false,
    );
    write_file(
        &lib_dir.join(format!("libnvidia-ml.so.{version}")),
        b"fake-nvml",
        false,
    );
    write_file(
        &lib_dir.join(format!("libnvidia-ptxjitcompiler.so.{version}")),
        b"fake-ptxjit",
        false,
    );
    write_file(&bin_dir.join("nvidia-smi"), b"#!/bin/sh\necho smi\n", true);
    write_file(
        &bin_dir.join(CHECKPOINT_HELPER_BIN),
        b"#!/bin/sh\necho ckpt\n",
        true,
    );
}

#[test]
fn populates_libraries_tools_symlinks_and_checkpoint_helper() {
    let tmp = TempDir::new().unwrap();
    let version = "580.95.05";
    seed_minimal_host_driver(tmp.path(), version);
    let target = tmp.path().join("driver-layer");

    let cfg = DriverLayerPopulateConfig {
        driver_version: version.into(),
        arch: DriverLayerArch::X86_64,
        host_lib_dirs: vec![tmp.path().join("host_lib")],
        host_bin_dirs: vec![tmp.path().join("host_bin")],
        checkpoint_helper_path: None,
        require_checkpoint_helper: true,
        target_dir: target.clone(),
    };

    let report = populate_nvidia_driver_layer(&cfg).expect("populate driver layer");
    assert_eq!(report.driver_version, version);
    assert_eq!(report.arch, DriverLayerArch::X86_64);
    assert!(report.checkpoint_helper_included);
    assert_ne!(report.manifest_sha256, [0u8; 32]);
    assert_eq!(report.files.len(), 5);

    let lib_root = target.join("usr/lib/x86_64-linux-gnu");
    assert!(lib_root.join(format!("libcuda.so.{version}")).is_file());
    assert!(
        lib_root
            .join(format!("libnvidia-ml.so.{version}"))
            .is_file()
    );
    #[cfg(unix)]
    {
        assert_eq!(
            fs::read_link(lib_root.join("libcuda.so.1")).unwrap(),
            Path::new(&format!("libcuda.so.{version}"))
        );
        assert_eq!(
            fs::read_link(lib_root.join("libcuda.so")).unwrap(),
            Path::new("libcuda.so.1")
        );
    }

    let bin_root = target.join("usr/bin");
    let smi = bin_root.join("nvidia-smi");
    let ckpt = bin_root.join(CHECKPOINT_HELPER_BIN);
    assert!(smi.is_file());
    assert!(ckpt.is_file());
    #[cfg(unix)]
    {
        assert_ne!(fs::metadata(&smi).unwrap().permissions().mode() & 0o111, 0);
        assert_ne!(fs::metadata(&ckpt).unwrap().permissions().mode() & 0o111, 0);
    }

    assert!(
        report
            .files
            .iter()
            .any(|f| f.kind == DriverLayerEntryKind::CheckpointHelper)
    );

    // Re-populating over an existing target directory replaces it atomically with identical digest.
    let report2 = populate_nvidia_driver_layer(&cfg).expect("re-populate driver layer");
    assert_eq!(report2.manifest_sha256, report.manifest_sha256);
    assert_eq!(report2.total_bytes, report.total_bytes);
}

#[test]
fn fails_clearly_when_required_checkpoint_helper_is_missing_or_not_executable() {
    let tmp = TempDir::new().unwrap();
    let version = "580.95.05";
    seed_minimal_host_driver(tmp.path(), version);
    fs::remove_file(tmp.path().join("host_bin").join(CHECKPOINT_HELPER_BIN)).unwrap();
    let target = tmp.path().join("layer-missing");

    let cfg = DriverLayerPopulateConfig {
        driver_version: version.into(),
        arch: DriverLayerArch::Aarch64,
        host_lib_dirs: vec![tmp.path().join("host_lib")],
        host_bin_dirs: vec![tmp.path().join("host_bin")],
        checkpoint_helper_path: None,
        require_checkpoint_helper: true,
        target_dir: target.clone(),
    };
    let err = populate_nvidia_driver_layer(&cfg).unwrap_err();
    assert!(matches!(
        err,
        DriverLayerError::MissingRequiredFile { ref name, .. } if name == CHECKPOINT_HELPER_BIN
    ));
    assert!(!target.exists());

    // Non-executable explicit checkpoint helper is rejected.
    let helper_path = tmp.path().join("custom/rvisor-gpu-checkpoint");
    write_file(&helper_path, b"not-executable", false);
    let cfg_non_exec = DriverLayerPopulateConfig {
        checkpoint_helper_path: Some(helper_path.clone()),
        ..cfg
    };
    #[cfg(unix)]
    {
        let err = populate_nvidia_driver_layer(&cfg_non_exec).unwrap_err();
        assert!(matches!(
            err,
            DriverLayerError::NotExecutable { ref name, ref path }
                if name == CHECKPOINT_HELPER_BIN && path == &helper_path
        ));
    }
    #[cfg(not(unix))]
    {
        let _ = cfg_non_exec;
    }
}

#[test]
fn fails_when_required_library_is_missing_or_driver_version_is_invalid() {
    let tmp = TempDir::new().unwrap();
    let version = "580.95.05";
    let cfg = DriverLayerPopulateConfig {
        driver_version: version.into(),
        arch: DriverLayerArch::X86_64,
        host_lib_dirs: vec![tmp.path().join("empty_lib")],
        host_bin_dirs: vec![tmp.path().join("empty_bin")],
        checkpoint_helper_path: None,
        require_checkpoint_helper: false,
        target_dir: tmp.path().join("layer"),
    };
    let err = populate_nvidia_driver_layer(&cfg).unwrap_err();
    assert!(matches!(
        err,
        DriverLayerError::MissingRequiredFile { ref name, .. } if name == "libcuda.so.580.95.05"
    ));

    let bad_ver = DriverLayerPopulateConfig {
        driver_version: "../580.95.05".into(),
        ..cfg
    };
    assert!(matches!(
        populate_nvidia_driver_layer(&bad_ver).unwrap_err(),
        DriverLayerError::InvalidConfig(_)
    ));
}

#[cfg(unix)]
#[test]
fn stages_symlinked_host_files_by_resolving_to_regular_target() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let version = "580.95.05";
    seed_minimal_host_driver(tmp.path(), version);
    let host_lib = tmp.path().join("host_lib");
    let host_bin = tmp.path().join("host_bin");

    // Replace libcuda.so.<ver> with a relative symlink to a real file in a sibling directory,
    // and nvidia-smi with an absolute symlink (mirroring Debian/Ubuntu update-alternatives).
    let alt_dir = tmp.path().join("alternatives");
    fs::create_dir_all(&alt_dir).unwrap();
    let real_libcuda = alt_dir.join(format!("real-libcuda.so.{version}"));
    let libcuda_bytes = b"ELF-symlinked-libcuda-target";
    write_file(&real_libcuda, libcuda_bytes, false);
    let libcuda_link = host_lib.join(format!("libcuda.so.{version}"));
    fs::remove_file(&libcuda_link).unwrap();
    symlink(
        format!("../alternatives/real-libcuda.so.{version}"),
        &libcuda_link,
    )
    .unwrap();

    let real_smi = alt_dir.join("real-nvidia-smi");
    let smi_bytes = b"#!/bin/sh\necho symlinked-smi\n";
    write_file(&real_smi, smi_bytes, true);
    let smi_link = host_bin.join("nvidia-smi");
    fs::remove_file(&smi_link).unwrap();
    symlink(&real_smi, &smi_link).unwrap();

    let target = tmp.path().join("layer");
    let cfg = DriverLayerPopulateConfig {
        driver_version: version.into(),
        arch: DriverLayerArch::X86_64,
        host_lib_dirs: vec![host_lib],
        host_bin_dirs: vec![host_bin],
        checkpoint_helper_path: None,
        require_checkpoint_helper: false,
        target_dir: target.clone(),
    };

    let manifest = populate_nvidia_driver_layer(&cfg).expect("populate symlinked host files");
    assert_eq!(manifest.driver_version, version);

    let staged_lib = target.join(format!("usr/lib/x86_64-linux-gnu/libcuda.so.{version}"));
    let staged_lib_meta = fs::symlink_metadata(&staged_lib).unwrap();
    assert!(
        staged_lib_meta.file_type().is_file(),
        "staged libcuda must be a regular file, not a symlink"
    );
    assert_eq!(fs::read(&staged_lib).unwrap(), libcuda_bytes);

    let staged_smi = target.join("usr/bin/nvidia-smi");
    let staged_smi_meta = fs::symlink_metadata(&staged_smi).unwrap();
    assert!(
        staged_smi_meta.file_type().is_file(),
        "staged nvidia-smi must be a regular file, not a symlink"
    );
    assert_eq!(fs::read(&staged_smi).unwrap(), smi_bytes);
}
