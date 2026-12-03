use std::sync::atomic::{AtomicUsize, Ordering};

static TEMP_CTR: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct TempDirGuard(pub(crate) std::path::PathBuf);

impl TempDirGuard {
    pub(crate) fn new(label: &str) -> Self {
        let seq = TEMP_CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-switch-t6-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).expect("create unique temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
