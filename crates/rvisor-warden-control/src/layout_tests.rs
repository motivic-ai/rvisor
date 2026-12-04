use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn deterministic_layout_matches_worker_job_run_layout() {
    let root = Path::new("/run/rvisor");
    let job_id = JobId::new(0x00ab, 0x0000_0000_0000_12ef);
    let dir = WardenJobDir::for_job(root, job_id);

    assert_eq!(
        dir.job_dir(),
        Path::new("/run/rvisor/jobs/00ab-00000000000012ef")
    );
    assert_eq!(
        dir.control_socket_path(),
        PathBuf::from("/run/rvisor/jobs/00ab-00000000000012ef/warden.sock")
    );
    assert_eq!(
        dir.exit_journal_path(),
        PathBuf::from("/run/rvisor/jobs/00ab-00000000000012ef/exit.journal")
    );
    assert_eq!(
        dir.staging_dir(),
        PathBuf::from("/run/rvisor/jobs/00ab-00000000000012ef/staging")
    );
    assert_eq!(
        dir.nic_dir(),
        PathBuf::from("/run/rvisor/jobs/00ab-00000000000012ef/nic")
    );
    assert_eq!(format_job_dir_name(job_id), "00ab-00000000000012ef");
    assert_eq!(parse_job_dir_name("00ab-00000000000012ef"), Some(job_id));
}

#[test]
fn parse_job_dir_name_rejects_non_canonical_inputs() {
    assert_eq!(parse_job_dir_name("00AB-00000000000012ef"), None);
    assert_eq!(parse_job_dir_name("ab-00000000000012ef"), None);
    assert_eq!(parse_job_dir_name("00ab-12ef"), None);
    assert_eq!(parse_job_dir_name("00ab_00000000000012ef"), None);
    assert_eq!(parse_job_dir_name("00zz-00000000000012ef"), None);
    assert_eq!(
        parse_job_dir_name("ffff-ffffffffffffffff"),
        Some(JobId::new(u16::MAX, u64::MAX))
    );
    assert_eq!(
        parse_job_dir_name("0000-0000000000000000"),
        Some(JobId::new(0, 0))
    );
}

#[test]
fn new_and_ensure_dirs_creates_expected_tree() {
    let tmp = TempDir::new("rvisor-wc-job-dir");
    let job_id = JobId::new(7, 42);
    let layout = WardenJobDir::for_job(&tmp.0, job_id);

    assert!(!layout.job_dir().exists());
    layout.ensure_dirs().expect("ensure_dirs");
    assert!(layout.job_dir().is_dir());
    assert!(layout.staging_dir().is_dir());
    assert!(layout.nic_dir().is_dir());

    // Idempotent when called a second time, and `WardenJobDir::new` wraps identically.
    let wrapped = WardenJobDir::new(layout.job_dir().to_path_buf());
    wrapped.ensure_dirs().expect("idempotent ensure_dirs");
    assert_eq!(wrapped, layout);
}
