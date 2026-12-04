pub(crate) struct TempDirGuard(
    pub(crate) std::path::PathBuf,
    #[allow(dead_code)] tempfile::TempDir,
);

impl TempDirGuard {
    pub(crate) fn new(label: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("rvisor-switch-t6-{label}-"))
            .tempdir()
            .expect("create unique temp dir");
        let path = dir.path().to_path_buf();
        Self(path, dir)
    }
}
