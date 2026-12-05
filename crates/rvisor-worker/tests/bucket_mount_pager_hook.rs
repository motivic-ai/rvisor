#![forbid(unsafe_code)]

//! End-to-end integration test bridging `rvisor_worker::bucket_mounts`,
//! `rvisor_worker::PagerLifecycleHook`, a real `rvisor_worker_pager::PagerDaemon`,
//! and `rvisor_blob::mock_s3::MockS3Server` (Wave 2B #2898).

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::sync::Arc;

use rvisor_blob::mock_s3::MockS3Server;
use rvisor_blob::{MemoryStore, S3Credentials};
use rvisor_protocol::{Attempt, JobId, JobRuntime, PlacementEpoch};
use rvisor_worker::{
    CloudBucketCredentials, CloudBucketMountSpec, JobLifecycleHook, JobSpawnContext,
    PagerLifecycleHook, StaticBucketCredentialResolver, resolve_bucket_grant,
    resolve_bucket_grants,
};
use rvisor_worker_pager::{PagerClient, PagerConfig, PagerDaemon, PagerError};

fn current_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

#[test]
fn pager_hook_registers_ro_and_rw_bucket_mounts_enforces_prefix_and_revokes_on_exit() {
    let tmp = tempfile::Builder::new()
        .prefix("w2b-bucket-mount-")
        .tempdir()
        .expect("create temp dir");

    // 1. Start mock S3 server on 127.0.0.1:0 with SigV4 authentication enabled.
    let mock_s3 =
        MockS3Server::start_with_bucket("test-bucket", false).expect("start mock S3 server");
    mock_s3.set_require_auth(true);
    mock_s3.add_credentials(S3Credentials::new("AKIA_WORKER_TEST", "SECRET_WORKER_TEST"));

    let dataset_bytes = b"rvisor-byob-dataset-payload-0123456789abcdef".to_vec();
    mock_s3
        .put_raw_object("test-bucket", "datasets/train.bin", dataset_bytes.clone())
        .expect("seed datasets/train.bin");
    mock_s3
        .put_raw_object("test-bucket", "private/secret.txt", b"do-not-read".to_vec())
        .expect("seed private/secret.txt");
    mock_s3
        .put_raw_object("test-bucket", "extra/readme.txt", b"attached-live".to_vec())
        .expect("seed extra/readme.txt");

    // 2. Start a real PagerDaemon with both sandbox and admin Unix sockets.
    let cache_dir = tmp.path().join("pager-cache");
    let sandbox_sock = tmp.path().join("pager.sock");
    let admin_sock = tmp.path().join("pager-admin.sock");

    let daemon = PagerDaemon::new(PagerConfig::new(cache_dir), Arc::new(MemoryStore::new()))
        .expect("create PagerDaemon");
    daemon.bind_unix(&sandbox_sock).expect("bind sandbox sock");
    daemon
        .bind_admin_unix(&admin_sock)
        .expect("bind admin sock");

    // 3. Resolve RO + RW CloudBucketMountSpecs via out-of-guest StaticBucketCredentialResolver.
    let tenant_id = 77u64;
    let job_id = JobId::new(1, 2898);
    let resolver = StaticBucketCredentialResolver::new().with_credentials(
        tenant_id,
        "tenant-s3-creds",
        CloudBucketCredentials::new("AKIA_WORKER_TEST", "SECRET_WORKER_TEST"),
    );

    let specs = vec![
        CloudBucketMountSpec::new("/data", "s3://test-bucket/datasets")
            .with_read_only(true)
            .with_secret_name("tenant-s3-creds")
            .with_endpoint(mock_s3.endpoint()),
        CloudBucketMountSpec::new("/outputs", "s3://test-bucket/outputs")
            .with_read_only(false)
            .with_secret_name("tenant-s3-creds")
            .with_endpoint(mock_s3.endpoint()),
    ];
    let grants = resolve_bucket_grants(tenant_id, &specs, &resolver).expect("resolve grants");
    assert_eq!(grants.len(), 2);
    assert!(grants[0].read_only);
    assert!(!grants[1].read_only);

    // 4. Stage grants on PagerLifecycleHook and run after_spawn.
    let hook = PagerLifecycleHook::new(&admin_sock);
    hook.set_job_bucket_grants(job_id, grants);
    assert_eq!(hook.staged_grant_count(job_id), 2);

    let ctx = JobSpawnContext {
        job_id,
        tenant_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        pid: std::process::id(),
        uid: current_uid(),
        cpu_millis: 1000,
        memory_mib: 256,
        runtime: JobRuntime::Warden,
        is_prestarted_pool: false,
    };
    hook.after_spawn(&ctx)
        .expect("after_spawn must register sandbox and bucket grants");
    assert_eq!(hook.staged_grant_count(job_id), 0);
    assert_eq!(hook.tracked_count(), 1);

    // 5. Connect as the registered sandbox and exercise HeadExternal / ListExternal / ResolveExternal.
    let mut client = PagerClient::connect_unix(job_id, &sandbox_sock).expect("connect pager");

    let head = client
        .head_external(1, "datasets/train.bin")
        .expect("HeadExternal on authorized prefix must succeed");
    assert_eq!(head.size, dataset_bytes.len() as u64);

    let list = client
        .list_external(1, "datasets/", None, None, None)
        .expect("ListExternal on authorized prefix must succeed");
    assert!(
        list.entries.iter().any(|e| e.key == "datasets/train.bin"),
        "expected datasets/train.bin in list: {:?}",
        list.entries
    );

    let mut resolved = client
        .resolve_external(1, "datasets/train.bin", head.pin.clone(), 0, head.size)
        .expect("ResolveExternal must return cached fd");
    assert_eq!(resolved.total_len, dataset_bytes.len() as u64);
    resolved
        .file
        .seek(SeekFrom::Start(0))
        .expect("seek resolved file");
    let mut buf = vec![0u8; dataset_bytes.len()];
    resolved
        .file
        .read_exact(&mut buf)
        .expect("read resolved bytes");
    assert_eq!(buf, dataset_bytes);

    // 6. Unauthorized prefix escape and RO write attempts must be rejected.
    let escape_err = client
        .head_external(1, "private/secret.txt")
        .expect_err("prefix escape must be rejected");
    assert!(
        matches!(escape_err, PagerError::Unauthorized(_)),
        "expected Unauthorized on prefix escape, got {escape_err:?}"
    );

    let ro_delete_err = client
        .delete_external(1, "datasets/train.bin")
        .expect_err("delete on read-only grant must be rejected");
    assert!(
        matches!(ro_delete_err, PagerError::Unauthorized(_)),
        "expected Unauthorized on RO delete, got {ro_delete_err:?}"
    );

    // 7. RW grant (grant_id = 2) allows uploading an object and reading back its metadata.
    let upload_path = tmp.path().join("ckpt.bin");
    let upload_bytes = b"checkpoint-v2-rw-commit";
    fs::write(&upload_path, upload_bytes).expect("write local upload file");
    let upload_file = File::open(&upload_path).expect("open upload file");
    client
        .put_external_fd(
            2,
            "outputs/ckpt.bin",
            upload_file.as_fd(),
            0,
            upload_bytes.len() as u64,
        )
        .expect("PutExternal on RW grant must succeed");

    let uploaded_head = client
        .head_external(2, "outputs/ckpt.bin")
        .expect("HeadExternal on uploaded RW object must succeed");
    assert_eq!(uploaded_head.size, upload_bytes.len() as u64);

    // 8. Dynamically attach a third grant to the live sandbox via add_live_bucket_grant.
    let live_spec = CloudBucketMountSpec::new("/extra", "s3://test-bucket/extra")
        .with_read_only(true)
        .with_secret_name("tenant-s3-creds")
        .with_endpoint(mock_s3.endpoint());
    let live_grant =
        resolve_bucket_grant(tenant_id, 3, &live_spec, &resolver).expect("resolve live grant");
    hook.add_live_bucket_grant(job_id, &live_grant)
        .expect("add_live_bucket_grant must succeed");
    let live_head = client
        .head_external(3, "extra/readme.txt")
        .expect("HeadExternal on dynamically attached grant must succeed");
    assert_eq!(live_head.size, b"attached-live".len() as u64);

    // 9. Stale (attempt, epoch) teardown must be fenced and ignored.
    hook.on_exit_committed(job_id, 99, PlacementEpoch(1));
    assert_eq!(hook.tracked_count(), 1);
    client
        .head_external(1, "datasets/train.bin")
        .expect("fenced stale teardown must not revoke active sandbox");

    // 10. Matching on_exit_committed revokes sandbox registration and grants cleanly.
    hook.on_exit_committed(job_id, 1, PlacementEpoch(1));
    assert_eq!(hook.tracked_count(), 0);

    let post_exit_err = client
        .head_external(1, "datasets/train.bin")
        .expect_err("requests after on_exit_committed must fail");
    assert!(
        matches!(
            post_exit_err,
            PagerError::Unauthorized(_) | PagerError::Closed
        ),
        "expected Unauthorized or Closed after teardown, got {post_exit_err:?}"
    );
    assert!(
        PagerClient::connect_unix(job_id, &sandbox_sock).is_err(),
        "new pager session for unregistered sandbox must be rejected"
    );

    daemon.shutdown();
}
