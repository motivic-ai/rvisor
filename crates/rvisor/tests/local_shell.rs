#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use rvisor::local::{
    LocalMode, LocalStack, LocalUpOptions, TempDirGuard, WorkerKind, seed_ubuntu_shell_blob,
};
use rvisor_blob::{
    BlobClass, BlobId, BlobStore, BlobTag, HashAlgorithm, LocalDirStore, hex_encode,
};

/// Write a minimal POSIX ustar archive containing `/bin/bash` (executable regular file)
/// so `seed_ubuntu_shell_blob` can be tested hermetically without network or large fixtures.
fn write_tiny_rootfs_tar(path: &Path) {
    let mut tar = Vec::new();
    let payload = b"#!/bin/sh\necho hi\n";

    // Directory entry `bin/`
    tar.extend_from_slice(&tar_header(b"bin/", 0o755, 0, b'5'));
    // Regular file entry `bin/bash`
    tar.extend_from_slice(&tar_header(b"bin/bash", 0o755, payload.len(), b'0'));
    tar.extend_from_slice(payload);
    let pad = (512 - (payload.len() % 512)) % 512;
    tar.resize(tar.len() + pad, 0);
    // Two 512-byte zero blocks end the archive.
    tar.resize(tar.len() + 1024, 0);
    fs::write(path, tar).expect("write synthetic tar");
}

fn tar_header(name: &[u8], mode: u32, size: usize, typeflag: u8) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name);
    write_octal(&mut h[100..108], mode as u64);
    write_octal(&mut h[108..116], 0);
    write_octal(&mut h[116..124], 0);
    write_octal(&mut h[124..136], size as u64);
    write_octal(&mut h[136..148], 1_700_000_000);
    h[148..156].fill(b' ');
    h[156] = typeflag;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    let cksum = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(cksum.as_bytes());
    h
}

fn write_octal(dst: &mut [u8], val: u64) {
    let width = dst.len() - 1;
    let s = format!("{val:0width$o}\0");
    dst.copy_from_slice(s.as_bytes());
}

#[test]
fn seed_ubuntu_shell_blob_imports_rootfs_and_stores_bash_spec() {
    let tmp = TempDirGuard::new("rvisor-local-shell").expect("tempdir");
    let blob_dir = tmp.path().join("blobs");
    let tar_path = tmp.path().join("ubuntu-base.tar");
    write_tiny_rootfs_tar(&tar_path);

    let seeded = seed_ubuntu_shell_blob(&blob_dir, &tar_path).expect("seed ubuntu shell");
    assert_eq!(hex_encode(&seeded.spec_digest).len(), 64);
    assert_eq!(hex_encode(&seeded.image_id).len(), 66);

    let store = LocalDirStore::open(&blob_dir).expect("open blob store");
    let spec_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        seeded.spec_digest,
    );
    let spec = store
        .get_cold_boot_spec(&spec_id)
        .expect("read cold boot spec");
    assert_eq!(spec.image.to_bytes(), seeded.image_id);
    assert_eq!(spec.argv, vec!["/bin/bash".to_owned()]);
    assert!(spec.tty, "ubuntu shell ColdBootSpec must request a PTY");
    assert!(spec.env.iter().any(|e| e.starts_with("PATH=")));
    assert!(spec.env.iter().any(|e| e == "TERM=xterm-256color"));
    assert!(
        store
            .head(&spec.image)
            .expect("check image blob exists")
            .is_some()
    );
}

#[test]
fn local_up_shell_validation_and_sim_mode() {
    let tmp = TempDirGuard::new("rvisor-local-shell-val").expect("tempdir");

    // `--shell` with `--worker null` is refused cleanly in both `real` and default `auto` modes.
    for mode in [LocalMode::Real, LocalMode::Auto] {
        let err = LocalStack::start(&LocalUpOptions {
            mode,
            worker: WorkerKind::Null,
            shell: true,
            state_dir: Some(tmp.path().join(format!("null-state-{mode:?}"))),
            ..LocalUpOptions::default()
        })
        .err()
        .expect("null worker with --shell must fail");
        assert!(err.contains("--worker real"), "unexpected error: {err}");
    }

    // `--mode sim --shell` starts cleanly (sim serves its scripted shell without a tarball).
    let mut sim = LocalStack::start(&LocalUpOptions {
        mode: LocalMode::Sim,
        shell: true,
        state_dir: Some(tmp.path().join("sim-state")),
        ..LocalUpOptions::default()
    })
    .expect("sim with --shell starts");
    assert!(sim.backend().is_sim());
    assert!(sim.shell_guest().is_none());
    sim.stop();
}
