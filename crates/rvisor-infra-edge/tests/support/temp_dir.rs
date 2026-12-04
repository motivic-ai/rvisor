use std::path::{Path, PathBuf};

pub struct TempDir(pub PathBuf, #[allow(dead_code)] tempfile::TempDir);

impl TempDir {
    pub fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("rvisor-edge-tun-")
            .tempdir()
            .expect("create temporary directory");
        let path = dir.path().to_path_buf();
        Self(path, dir)
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.0
    }
}
