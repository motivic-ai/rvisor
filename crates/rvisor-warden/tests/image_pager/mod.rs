//! Shared by `image_via_pager` and `image_pager_bench`: an image published to an S3-compatible
//! store, an in-process `PagerDaemon` over it, and `rvisor-warden --image` driven through the
//! pager's ring socket.

#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobId, BlobStore, DEFAULT_LEAF_SIZE, LeafManifest, LocalDirStore, MockS3Server, S3Config,
    S3Store,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    PagerAdminClient, PagerBlobStore, PagerConfig, PagerDaemon, SandboxRegistration,
};

pub const BUCKET: &str = "images";

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-img-pager-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The effective uid of this process (the owner of a file it just created).
    pub fn uid(&self) -> u32 {
        fs::metadata(&self.0).expect("stat temp dir").uid()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct ChildGuard(Option<Child>);

impl ChildGuard {
    pub fn spawn(mut cmd: Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child");
        Self(Some(child))
    }

    pub fn wait_output(mut self, timeout: Duration) -> Output {
        let deadline = Instant::now() + timeout;
        let mut child = self.0.take().expect("child running");
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let out = thread::spawn(move || {
            let mut v = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut v);
            v
        });
        let err = thread::spawn(move || {
            let mut v = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stderr, &mut v);
            v
        });
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child timed out after {timeout:?}");
            }
            thread::sleep(Duration::from_millis(1));
        };
        Output {
            status,
            stdout: out.join().unwrap_or_default(),
            stderr: err.join().unwrap_or_default(),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The static musl busybox from `cargo xtask fixtures`, or `None` (caller skips) when it has
/// not been built; under `CI` a missing fixture fails.
pub fn busybox() -> Option<PathBuf> {
    let subdir = if cfg!(target_arch = "x86_64") {
        "x86_64-linux-musl"
    } else {
        "aarch64-linux-musl"
    };
    let bin = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/fixtures")
        .join(subdir)
        .join("busybox");
    if bin.is_file() {
        return Some(bin);
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{} missing: CI must run `cargo xtask fixtures` first",
        bin.display()
    );
    eprintln!(
        "SKIPPED: {} not built; run `cargo xtask fixtures`",
        bin.display()
    );
    None
}

pub fn hex(id: &BlobId) -> String {
    id.to_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn s3_store(s3: &MockS3Server) -> S3Store {
    S3Store::new(S3Config::new(
        s3.endpoint(),
        "us-east-1",
        BUCKET,
        "ak",
        "sk",
    ))
    .expect("S3Store")
}

/// Copy every blob of `local` into `dst` with its leaf manifest sidecar, as a registry push
/// would; returns `(blobs, bytes)`.
pub fn publish(local: &LocalDirStore, dst: &dyn PagerBlobStore) -> (usize, u64) {
    let mut bytes = 0;
    let blobs = local.list(None).expect("list local blobs");
    for (id, _) in &blobs {
        let data = local.get(id).expect("read local blob");
        let (computed, manifest) =
            LeafManifest::compute(id.tag.class(), &data, DEFAULT_LEAF_SIZE).expect("manifest");
        assert_eq!(computed, *id, "blob ids use DEFAULT_LEAF_SIZE leaves");
        dst.put(id, &data).expect("put blob");
        dst.put_leaf_manifest_sidecar(id, &manifest)
            .expect("put sidecar");
        bytes += data.len() as u64;
    }
    (blobs.len(), bytes)
}

/// An in-process pager with an empty cache over `store`, listening on a ring socket and an
/// admin socket in `dir`.
pub struct Pager {
    pub daemon: PagerDaemon,
    pub sock: PathBuf,
    pub admin_sock: PathBuf,
}

impl Pager {
    pub fn start(
        dir: &Path,
        store: Arc<dyn PagerBlobStore>,
        max_cache_bytes: u64,
        max_job_bytes: u64,
    ) -> Self {
        let mut cfg = PagerConfig::new(dir.join("cache"));
        cfg.max_cache_bytes = max_cache_bytes;
        cfg.max_job_bytes = Some(max_job_bytes);
        let daemon = PagerDaemon::new(cfg, store).expect("pager daemon");
        let sock = daemon.bind_unix(dir.join("pager.sock")).expect("bind ring");
        let admin_sock = daemon
            .bind_admin_unix(dir.join("admin.sock"))
            .expect("bind admin");
        Self {
            daemon,
            sock,
            admin_sock,
        }
    }

    pub fn admin(&self) -> PagerAdminClient {
        PagerAdminClient::connect(&self.admin_sock).expect("admin connect")
    }

    pub fn register(&self, job: JobId, uid: Option<u32>, pid: Option<i32>) {
        let mut reg = SandboxRegistration::new(job, 1, PlacementEpoch(1));
        reg.expected_peer_uid = uid;
        reg.expected_peer_pid = pid;
        self.admin().register(&reg).expect("register job");
    }

    /// Wait until no job holds a pin (a sandbox's pins go when its ring session closes).
    pub fn wait_unpinned(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.daemon.cache_stats().pinned_blobs != 0 {
            assert!(
                Instant::now() < deadline,
                "pins still held after {timeout:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// `rvisor-warden --image <image> --pager-socket <sock> --job-id <job> -- <argv>`.
pub fn warden_via_pager(
    platform: Option<&str>,
    image: &BlobId,
    sock: &Path,
    job: JobId,
    argv: &[&str],
) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    if let Some(p) = platform {
        cmd.arg(format!("--platform={p}"));
    }
    cmd.arg("--image")
        .arg(hex(image))
        .arg("--pager-socket")
        .arg(sock)
        .arg("--job-id")
        .arg(format!("{}:{}", job.shard, job.sequence))
        .arg("--")
        .args(argv)
        .env_remove("RVISOR_PLATFORM");
    cmd
}

/// `rvisor-warden --image <image> --blob-dir <dir> -- <argv>`.
pub fn warden_via_dir(
    platform: Option<&str>,
    image: &BlobId,
    dir: &Path,
    argv: &[&str],
) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    if let Some(p) = platform {
        cmd.arg(format!("--platform={p}"));
    }
    cmd.arg("--image")
        .arg(hex(image))
        .arg("--blob-dir")
        .arg(dir)
        .arg("--")
        .args(argv)
        .env_remove("RVISOR_PLATFORM");
    cmd
}
