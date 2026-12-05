#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration test for cloud-bucket mounts in `rvisor-warden` (Wave 3A D5 #2898).
//!
//! Exercises the full path:
//! guest busybox syscall -> `rvisor_warden_volume::BucketFs` -> `PagerBucketBackend` ->
//! `WardenPagerBlobStore` -> `PagerClient` external-object RPCs over `rvisor-ring` ->
//! `PagerDaemon` -> `MockS3Server` (SigV4 authenticated).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_blob::mock_s3::MockS3Server;
use rvisor_blob::{BlobError, BucketMountGrant, ExternalRangeStore, MemoryStore, S3Credentials};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden::bucket::WardenBucketMountSpec;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::pager_session::{
    WardenPagerBlobStore, WardenPagerBudget, WardenPagerReconnectConfig,
};
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_worker_pager::{PagerAdminClient, PagerConfig, PagerDaemon, SandboxRegistration};

#[path = "common/busybox.rs"]
mod fixture;
use fixture::{RootDir, busybox};

#[test]
fn warden_mounts_ro_and_rw_cloud_buckets_over_pager_ring() {
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh", "cat", "ls", "rm", "echo", "printf", "test"]);

    let tmp = tempfile::Builder::new()
        .prefix("rvisor-warden-bucket-e2e-")
        .tempdir()
        .expect("create temp dir");

    // 1. Start mock S3 server with SigV4 auth and seed datasets/ + outputs/ objects.
    let mock_s3 =
        MockS3Server::start_with_bucket("test-bucket", false).expect("start mock S3 server");
    mock_s3.set_require_auth(true);
    let creds = S3Credentials::new("AKIA_WARDEN_BUCKET", "SECRET_WARDEN_BUCKET");
    mock_s3.add_credentials(creds.clone());

    mock_s3
        .put_raw_object(
            "test-bucket",
            "datasets/hello.txt",
            b"hello from s3\n".to_vec(),
        )
        .expect("seed datasets/hello.txt");
    mock_s3
        .put_raw_object(
            "test-bucket",
            "datasets/sub/nested.txt",
            b"nested payload".to_vec(),
        )
        .expect("seed datasets/sub/nested.txt");
    mock_s3
        .put_raw_object("test-bucket", "outputs/old.txt", b"to-delete".to_vec())
        .expect("seed outputs/old.txt");

    // 2. Start a real PagerDaemon and register RO + RW bucket grants via PagerAdminClient.
    let cache_dir = tmp.path().join("pager-cache");
    let sandbox_sock = tmp.path().join("pager.sock");
    let admin_sock = tmp.path().join("pager-admin.sock");

    let daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), Arc::new(MemoryStore::new()))
        .expect("create PagerDaemon");
    daemon.bind_unix(&sandbox_sock).expect("bind sandbox sock");
    daemon
        .bind_admin_unix(&admin_sock)
        .expect("bind admin sock");

    let tenant_id = 42u64;
    let job_id = JobId::new(1, 2898);
    let ro_grant = BucketMountGrant {
        tenant_id,
        grant_id: 1,
        bucket: "test-bucket".into(),
        prefix: "datasets/".into(),
        endpoint: mock_s3.endpoint(),
        region: "us-east-1".into(),
        credentials: creds.clone(),
        read_only: true,
    };
    let rw_grant = BucketMountGrant {
        tenant_id,
        grant_id: 2,
        bucket: "test-bucket".into(),
        prefix: "outputs/".into(),
        endpoint: mock_s3.endpoint(),
        region: "us-east-1".into(),
        credentials: creds,
        read_only: false,
    };

    let mut admin = PagerAdminClient::connect(&admin_sock).expect("connect PagerAdminClient");
    let reg = SandboxRegistration::new(job_id, tenant_id, PlacementEpoch(1))
        .with_bucket_grants(vec![ro_grant, rw_grant.clone()]);
    admin
        .register(&reg)
        .expect("register sandbox with RO and RW bucket grants");

    // 3. Connect WardenPagerBlobStore and boot a real busybox sandbox with both mounts.
    let pager = Arc::new(
        WardenPagerBlobStore::connect_unix(
            job_id,
            &sandbox_sock,
            WardenPagerBudget::default(),
            WardenPagerReconnectConfig::default(),
        )
        .expect("connect WardenPagerBlobStore"),
    );

    let script = r#"
set -eu
cat /data/hello.txt
cat /data/sub/nested.txt
echo ""
ls /data
if echo blocked > /data/blocked.txt 2>/dev/null; then
    echo "RO_WRITE_UNEXPECTEDLY_SUCCEEDED"
    exit 1
fi
printf '%s' 'written-by-guest' > /outputs/result.txt
cat /outputs/result.txt
echo ""
rm /outputs/old.txt
if test -e /outputs/old.txt; then
    echo "DELETE_UNEXPECTEDLY_PERSISTED"
    exit 1
fi
echo "BUCKET_E2E_OK"
"#;

    let out = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&out);
    set_console_sink(Some(Arc::new(move |b: &[u8]| {
        sink.lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(b);
    })));

    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: Vec::new(),
        argv: vec![
            b"/bin/sh".to_vec(),
            b"-c".to_vec(),
            script.as_bytes().to_vec(),
        ],
        envp: vec![b"PATH=/bin".to_vec(), b"HOME=/".to_vec()],
        execfn: b"/bin/sh".to_vec(),
        tty: false,
    };

    let fs = SandboxFsConfig {
        root: RootSource::HostDir(root.0.clone()),
        volume_pager: Some(pager),
        bucket_mounts: vec![
            WardenBucketMountSpec {
                grant_id: 1,
                path: "/data".into(),
                prefix: "datasets/".into(),
                read_only: true,
                max_object_bytes: None,
            },
            WardenBucketMountSpec {
                grant_id: 2,
                path: "/outputs".into(),
                prefix: "outputs/".into(),
                read_only: false,
                max_object_bytes: None,
            },
        ],
        ..SandboxFsConfig::for_job(job_id)
    };

    let mut sandbox = RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs)
        .expect("launch busybox sandbox with cloud buckets");
    let done = sandbox
        .recv_completion_timeout(Duration::from_secs(60))
        .expect("busybox sandbox finished within 60 s");
    set_console_sink(None);

    let text = String::from_utf8_lossy(&out.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    let exit = done.result.expect("run loop ok");
    assert_eq!(exit, TaskExit::GroupExited(0), "guest output:\n{text}");
    assert_eq!(done.live_frames_after_teardown, 0);
    assert!(text.contains("hello from s3\n"), "stdout:\n{text}");
    assert!(text.contains("nested payload\n"), "stdout:\n{text}");
    assert!(text.contains("hello.txt"), "ls /data stdout:\n{text}");
    assert!(text.contains("sub"), "ls /data stdout:\n{text}");
    assert!(text.contains("written-by-guest\n"), "stdout:\n{text}");
    assert!(text.contains("BUCKET_E2E_OK\n"), "stdout:\n{text}");

    // 4. Verify directly against MockS3Server (bypassing PagerDaemon cache) that
    //    `outputs/result.txt` was uploaded and `outputs/old.txt` was deleted.
    let verify_store = ExternalRangeStore::new();
    verify_store
        .register_grant(rw_grant)
        .expect("register verify grant");

    let (result_ref, result_meta) = verify_store
        .head_and_pin(tenant_id, 2, "outputs/result.txt")
        .expect("outputs/result.txt must exist in S3");
    assert_eq!(result_meta.size, b"written-by-guest".len() as u64);
    let result_bytes = verify_store
        .get_range(tenant_id, &result_ref, 0, b"written-by-guest".len())
        .expect("read outputs/result.txt from S3");
    assert_eq!(result_bytes, b"written-by-guest");

    let old_err = verify_store
        .head_and_pin(tenant_id, 2, "outputs/old.txt")
        .expect_err("outputs/old.txt must be deleted from S3");
    assert!(
        matches!(old_err, BlobError::ExternalNotFound { .. }),
        "expected ExternalNotFound for deleted object, got {old_err:?}"
    );

    daemon.shutdown();
}
