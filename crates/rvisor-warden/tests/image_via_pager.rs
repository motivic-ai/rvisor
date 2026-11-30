#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Sandboxes booted from images whose blobs come only through the worker pager: a
//! `MockS3Server` holds the published image, an in-process `PagerDaemon` with an empty cache
//! fronts it, and `rvisor-warden --image --pager-socket --job-id` boots static busybox and
//! dynamically linked Ubuntu 24.04 glibc `bash` from it.

#[path = "image_pager/mod.rs"]
mod image_pager;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use image_pager::{
    ChildGuard, Pager, TempDir, busybox, publish, s3_store, warden_via_dir, warden_via_pager,
};
use rvisor_blob::{BlobId, LocalDirStore, MockS3Server};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::JobId;
use rvisor_warden::image::resolve_image_boot;
use rvisor_warden::runtime::RunningSandbox;
use rvisor_warden::snapshot::connect_pager_blob_store;

const TIMEOUT: Duration = Duration::from_secs(120);
const BIG_LEN: usize = 3 * 1024 * 1024 + 4321;
const HELLO: &[u8] = b"hello through the pager\n";
const MIB: u64 = 1024 * 1024;

fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3])
        .collect()
}

struct Fixture {
    tmp: TempDir,
    s3: MockS3Server,
    image: BlobId,
    local: std::path::PathBuf,
}

/// `/bin/busybox`, `/bin/sh -> busybox`, `/etc/hello`, a 3 MiB `/data/big`, ingested into a
/// local blob directory and published (with leaf manifests) to a mock S3 bucket.
fn fixture() -> Option<Fixture> {
    let busybox = busybox()?;
    let tmp = TempDir::new("test");
    let root = tmp.path().join("root");
    for dir in ["bin", "etc", "data", "proc", "dev", "tmp"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::copy(&busybox, root.join("bin/busybox")).unwrap();
    fs::set_permissions(root.join("bin/busybox"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("busybox", root.join("bin/sh")).unwrap();
    fs::write(root.join("etc/hello"), HELLO).unwrap();
    fs::write(root.join("data/big"), pattern(BIG_LEN)).unwrap();

    let local = tmp.path().join("local");
    let store = LocalDirStore::open(&local).unwrap();
    let config = ImageConfig {
        env: vec!["PATH=/bin".into()],
        ..ImageConfig::default()
    };
    let image = ingest_dir(&store, &root, config, &IngestOptions::default())
        .unwrap()
        .image_id;
    let s3 = MockS3Server::start_with_bucket(image_pager::BUCKET, false).unwrap();
    publish(&store, &s3_store(&s3));
    Some(Fixture {
        tmp,
        s3,
        image,
        local,
    })
}

const ARGV: [&str; 3] = [
    "/bin/sh",
    "-c",
    "/bin/busybox cat /data/big /etc/hello && echo done",
];

fn expected_stdout() -> Vec<u8> {
    [pattern(BIG_LEN).as_slice(), HELLO, b"done\n"].concat()
}

fn start_pager(fx: &Fixture, name: &str) -> Pager {
    let dir = fx.tmp.path().join(name);
    fs::create_dir_all(&dir).unwrap();
    Pager::start(&dir, Arc::new(s3_store(&fx.s3)), |cfg| {
        cfg.max_cache_bytes = 64 * MIB;
        cfg.max_job_bytes = Some(32 * MIB);
    })
}

fn boot(pager: &Pager, fx: &Fixture, job: JobId) -> std::process::Output {
    ChildGuard::spawn(warden_via_pager(None, &fx.image, &pager.sock, job, &ARGV))
        .wait_output(TIMEOUT)
}

fn assert_booted(out: &std::process::Output) {
    assert!(
        out.status.success(),
        "status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout == expected_stdout(),
        "stdout differs ({} bytes, expected {}); stderr={}",
        out.stdout.len(),
        expected_stdout().len(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The warden reads every byte through the pager from S3; a second job's boot is served from
/// the pager's cache with no request to S3; an unregistered job and a job whose `SO_PEERCRED`
/// expectation does not match are refused; the pins go with the session and the charge with
/// the unregistration.
#[test]
fn warden_boots_an_image_through_the_pager() {
    let Some(fx) = fixture() else { return };
    let pager = start_pager(&fx, "pager");
    let uid = fx.tmp.uid();

    let unregistered = boot(&pager, &fx, JobId::new(7, 9));
    assert!(!unregistered.status.success());
    assert!(
        String::from_utf8_lossy(&unregistered.stderr).contains("not registered"),
        "{}",
        String::from_utf8_lossy(&unregistered.stderr)
    );
    for (seq, peer_uid, peer_pid) in [(3, Some(uid + 1), None), (4, Some(uid), Some(1))] {
        let job = JobId::new(7, seq);
        pager.register(job, peer_uid, peer_pid);
        let refused = boot(&pager, &fx, job);
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("SO_PEERCRED"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
    }
    let before = pager.daemon.cache_stats();
    assert_eq!(before.upstream_fetches, 0, "a refused job fetched nothing");
    assert_eq!(before.cached_blobs, 0);

    let first = JobId::new(7, 1);
    pager.register(first, Some(uid), None);
    let s3_before = fx.s3.request_count();
    assert_booted(&boot(&pager, &fx, first));
    let cold = pager.daemon.cache_stats();
    let cold_requests = fx.s3.request_count() - s3_before;
    assert!(
        cold.cache_misses > 0 && cold.upstream_fetches > 0,
        "{cold:?}"
    );
    assert!(
        cold.upstream_bytes_fetched >= BIG_LEN as u64,
        "the file's bytes came from S3 through the pager: {cold:?}"
    );
    assert!(
        cold_requests >= cold.upstream_fetches,
        "{cold_requests} {cold:?}"
    );
    assert!(pager.daemon.cache().job_charged_bytes(first) > 0);

    pager.wait_unpinned(Duration::from_secs(10));
    pager.admin().unregister_sandbox(first).unwrap();
    assert_eq!(pager.daemon.cache().job_charged_bytes(first), 0);

    let second = JobId::new(7, 2);
    pager.register(second, Some(uid), None);
    let s3_before = fx.s3.request_count();
    assert_booted(&boot(&pager, &fx, second));
    let warm = pager.daemon.cache_stats();
    assert_eq!(
        fx.s3.request_count(),
        s3_before,
        "second boot made no S3 request"
    );
    assert_eq!(warm.upstream_fetches, cold.upstream_fetches);
    assert_eq!(warm.cache_misses, cold.cache_misses);
    assert!(warm.cache_hits > cold.cache_hits);
    pager.wait_unpinned(Duration::from_secs(10));
    pager.admin().unregister_sandbox(second).unwrap();
    assert_eq!(pager.daemon.cache().job_charged_bytes(second), 0);

    let local = ChildGuard::spawn(warden_via_dir(None, &fx.image, &fx.local, &ARGV));
    assert_booted(&local.wait_output(TIMEOUT));
}

/// The ranges the first boot resolved, saved through the admin socket, prefetched into a
/// second worker's empty cache make that worker's boot of the image need no S3 request.
#[test]
fn recorded_working_set_prefetches_a_cold_boot() {
    let Some(fx) = fixture() else { return };
    let uid = fx.tmp.uid();
    let recorder = start_pager(&fx, "recorder");
    let job = JobId::new(8, 1);
    recorder.register(job, Some(uid), None);
    recorder.admin().start_recording(job).unwrap();
    assert_booted(&boot(&recorder, &fx, job));
    let (ws, ranges) = recorder.admin().save_recording(job).unwrap();
    assert!(ranges > 0);
    let recorded = recorder.daemon.cache_stats();
    drop(recorder);

    let fresh = start_pager(&fx, "fresh");
    assert_eq!(fresh.admin().prefetch_working_set(&ws).unwrap(), ranges);
    fresh.daemon.wait_prefetch_idle();
    let prefetched = fresh.daemon.cache_stats();
    assert_eq!(prefetched.upstream_fetches, recorded.upstream_fetches);
    assert_eq!(
        prefetched.upstream_bytes_fetched,
        recorded.upstream_bytes_fetched
    );

    let job = JobId::new(8, 2);
    fresh.register(job, Some(uid), None);
    let s3_before = fx.s3.request_count();
    assert_booted(&boot(&fresh, &fx, job));
    assert_eq!(
        fx.s3.request_count(),
        s3_before,
        "prefetched boot made no S3 request"
    );
    assert_eq!(
        fresh.daemon.cache_stats().upstream_fetches,
        prefetched.upstream_fetches
    );
}

/// In process: a pager session whose `SO_PEERCRED` pid and uid are this process boots the
/// image; teardown leaves no frames; the job's pins go when its store is dropped and its
/// charge when it is unregistered.
#[test]
fn in_process_boot_tears_down_clean() {
    let Some(fx) = fixture() else { return };
    let pager = start_pager(&fx, "inproc");
    let job = JobId::new(9, 1);
    pager.register(job, Some(fx.tmp.uid()), Some(std::process::id() as i32));

    let store = connect_pager_blob_store(job, &pager.sock).expect("connect as this pid");
    let store: Arc<dyn rvisor_blob::BlobStore> = store;
    let argv = ["/bin/sh", "-c", "/bin/busybox cat /data/big > /dev/null"]
        .map(String::from)
        .to_vec();
    let boot = resolve_image_boot(&store, &fx.image, argv, &[]).unwrap();
    let mut sandbox = RunningSandbox::launch_native(boot).expect("launch");
    let done = sandbox
        .recv_completion_timeout(TIMEOUT)
        .expect("guest finished");
    assert_eq!(done.result.ok(), Some(TaskExit::GroupExited(0)));
    assert_eq!(done.live_frames_after_teardown, 0);
    assert!(pager.daemon.cache_stats().pinned_blobs > 0);

    drop(sandbox);
    drop(store);
    pager.wait_unpinned(Duration::from_secs(10));
    assert!(pager.daemon.cache().job_charged_bytes(job) > 0);
    pager.admin().unregister_sandbox(job).unwrap();
    assert_eq!(pager.daemon.cache().job_charged_bytes(job), 0);
}

const UBUNTU_SCRIPT: &str =
    ". /etc/os-release; echo \"$VERSION_ID $((6 * 7))\"; ls /usr/bin/bash; exit 5";
const UBUNTU_ARGV: [&str; 3] = ["/bin/bash", "-c", UBUNTU_SCRIPT];
const UBUNTU_EXPECTED_STDOUT: &str = "24.04 42\n/usr/bin/bash\n";
const UBUNTU_EXPECTED_EXIT: i32 = 5;

/// `target/fixtures/<arch>-linux-gnu/`, where `cargo xtask fixtures --ubuntu` installs.
fn ubuntu_fixture_dir() -> PathBuf {
    match std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(format!("{}-linux-gnu", std::env::consts::ARCH)),
    }
}

/// A root that is configured but missing fails the test; only an unconfigured one skips.
fn ubuntu_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RVISOR_UBUNTU_ROOTFS") {
        let dir = PathBuf::from(dir);
        assert!(
            dir.join("bin/bash").exists(),
            "RVISOR_UBUNTU_ROOTFS={} has no /bin/bash",
            dir.display()
        );
        return Some(dir);
    }
    let dir = ubuntu_fixture_dir();
    if dir.join("ubuntu-rootfs.sha256").is_file() {
        return Some(dir.join("ubuntu-rootfs"));
    }
    assert!(
        std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR").is_none(),
        "RVISOR_UBUNTU_FIXTURE_DIR={} has no unpacked Ubuntu root",
        dir.display()
    );
    eprintln!(
        "SKIP: no Ubuntu root in {}: run `cargo xtask fixtures --ubuntu` or set RVISOR_UBUNTU_ROOTFS",
        dir.display()
    );
    None
}

fn assert_ubuntu_booted(out: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(UBUNTU_EXPECTED_EXIT),
        "status={} stderr={stderr}",
        out.status
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        UBUNTU_EXPECTED_STDOUT,
        "stderr={stderr}"
    );
}

fn start_ubuntu_pager(tmp: &TempDir, s3: &MockS3Server, name: &str) -> Pager {
    let dir = tmp.path().join(name);
    fs::create_dir_all(&dir).unwrap();
    Pager::start(&dir, Arc::new(s3_store(s3)), |cfg| {
        cfg.max_cache_bytes = 256 * MIB;
        cfg.max_job_bytes = Some(256 * MIB);
    })
}

/// Dynamically linked glibc `bash` in an Ubuntu 24.04 `RVIM` image boots cleanly through
/// `rvisor-worker-pager`: cold demand paging from S3, warm zero-S3 cache reuse, and
/// zero-S3 boot after prefetching the recorded working set into a fresh pager.
#[test]
fn ubuntu_dynamic_bash_boots_through_pager() {
    let Some(root) = ubuntu_root() else { return };
    let tmp = TempDir::new("ubuntu");
    let local = tmp.path().join("local");
    let store = LocalDirStore::open(&local).unwrap();
    let config = ImageConfig {
        env: vec![
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
            "HOME=/root".into(),
        ],
        ..ImageConfig::default()
    };
    let image = ingest_dir(&store, &root, config, &IngestOptions::default())
        .expect("ingest the Ubuntu root")
        .image_id;
    let s3 = MockS3Server::start_with_bucket(image_pager::BUCKET, false).unwrap();
    publish(&store, &s3_store(&s3));

    let uid = tmp.uid();
    let pager = start_ubuntu_pager(&tmp, &s3, "pager");

    // Cold boot (Job 1): demand-page from S3 and record the working set.
    let job1 = JobId::new(10, 1);
    pager.register(job1, Some(uid), None);
    pager.admin().start_recording(job1).unwrap();
    let s3_before = s3.request_count();
    let out = ChildGuard::spawn(warden_via_pager(
        None,
        &image,
        &pager.sock,
        job1,
        &UBUNTU_ARGV,
    ))
    .wait_output(TIMEOUT);
    assert_ubuntu_booted(&out);
    let cold = pager.daemon.cache_stats();
    let cold_s3_requests = s3.request_count() - s3_before;
    assert!(
        cold.cache_misses > 0 && cold.upstream_fetches > 0,
        "{cold:?}"
    );
    assert!(
        cold_s3_requests >= cold.upstream_fetches,
        "{cold_s3_requests} {cold:?}"
    );
    assert!(pager.daemon.cache().job_charged_bytes(job1) > 0);

    let (ws, ranges) = pager.admin().save_recording(job1).unwrap();
    assert!(ranges > 0);

    pager.wait_unpinned(Duration::from_secs(10));
    pager.admin().unregister_sandbox(job1).unwrap();
    assert_eq!(pager.daemon.cache().job_charged_bytes(job1), 0);

    // Warm boot (Job 2): served entirely from the pager cache with zero S3 requests.
    let job2 = JobId::new(10, 2);
    pager.register(job2, Some(uid), None);
    let s3_before = s3.request_count();
    let out = ChildGuard::spawn(warden_via_pager(
        None,
        &image,
        &pager.sock,
        job2,
        &UBUNTU_ARGV,
    ))
    .wait_output(TIMEOUT);
    assert_ubuntu_booted(&out);
    let warm = pager.daemon.cache_stats();
    assert_eq!(
        s3.request_count(),
        s3_before,
        "warm Ubuntu boot made no S3 request"
    );
    assert_eq!(warm.upstream_fetches, cold.upstream_fetches);
    assert_eq!(warm.cache_misses, cold.cache_misses);
    assert!(warm.cache_hits > cold.cache_hits);

    pager.wait_unpinned(Duration::from_secs(10));
    pager.admin().unregister_sandbox(job2).unwrap();
    assert_eq!(pager.daemon.cache().job_charged_bytes(job2), 0);
    drop(pager);

    // Prefetched cold boot (Job 3): fresh empty pager prefetches the recorded working set,
    // then boots with zero S3 requests during boot.
    let fresh = start_ubuntu_pager(&tmp, &s3, "fresh");
    assert_eq!(fresh.admin().prefetch_working_set(&ws).unwrap(), ranges);
    fresh.daemon.wait_prefetch_idle();
    let prefetched = fresh.daemon.cache_stats();
    assert!(prefetched.upstream_fetches > 0, "{prefetched:?}");

    let job3 = JobId::new(10, 3);
    fresh.register(job3, Some(uid), None);
    let s3_before = s3.request_count();
    let out = ChildGuard::spawn(warden_via_pager(
        None,
        &image,
        &fresh.sock,
        job3,
        &UBUNTU_ARGV,
    ))
    .wait_output(TIMEOUT);
    assert_ubuntu_booted(&out);
    assert_eq!(
        s3.request_count(),
        s3_before,
        "prefetched Ubuntu boot made no S3 request"
    );
    assert_eq!(
        fresh.daemon.cache_stats().upstream_fetches,
        prefetched.upstream_fetches
    );

    fresh.wait_unpinned(Duration::from_secs(10));
    fresh.admin().unregister_sandbox(job3).unwrap();
    assert_eq!(fresh.daemon.cache().job_charged_bytes(job3), 0);
}
