use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// The busybox fixture, or `None` (test skipped) when it has not been built.
/// Under CI (`CI` set) a missing fixture fails instead.
pub fn busybox() -> Option<Vec<u8>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let subdir = if cfg!(target_arch = "x86_64") {
        "x86_64-linux-musl"
    } else {
        "aarch64-linux-musl"
    };
    let bin = root.join("target/fixtures").join(subdir).join("busybox");
    match std::fs::read(&bin) {
        Ok(b) => Some(b),
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!(
                "{} missing: CI must run `cargo xtask fixtures` first",
                bin.display()
            )
        }
        Err(_) => {
            eprintln!(
                "SKIPPED: {} not built; run `cargo xtask fixtures` to enable the M2 busybox acceptance",
                bin.display()
            );
            None
        }
    }
}

/// Host directory with `/bin/busybox` and `/bin/<applet> -> busybox` symlinks.
pub struct RootDir(pub PathBuf);

impl RootDir {
    pub fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    pub fn with_busybox(elf: &[u8], applets: &[&str]) -> Self {
        let root = Self::new("rvisor-m2-busybox");
        let bin = root.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("busybox"), elf).unwrap();
        std::fs::set_permissions(bin.join("busybox"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        for applet in applets {
            std::os::unix::fs::symlink("busybox", bin.join(applet)).unwrap();
        }
        root
    }
}

impl Drop for RootDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
