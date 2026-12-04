use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{FdTable, OpenFlags, S_IFDIR, S_IFMT, TmpFs, TmpFsConfig};
use rvisor_kernel_table::QuiescenceDomain;
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::LeaderTerm;
use rvisor_warden_volume::{
    SessionId, VOLUME_PROTO_VERSION, VolumeClientError, VolumeMessage, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse, WireVolumeError, wire_code,
};
use rvisor_worker_pager::PagerError;

use super::relay::VolumeRelayClient;
use super::*;

fn make_test_vfs(
    q: &Arc<QuiescenceDomain>,
    thread: &RegisteredThread,
) -> (Arc<Vfs>, Handle<FsContext>) {
    let tasks = Arc::new(TaskTables::new(Arc::clone(q)).unwrap());
    let vfs = Vfs::with_tasks(tasks).unwrap();
    let root_fs = TmpFs::new(
        Arc::clone(q),
        thread,
        TmpFsConfig {
            root_mode: 0o755,
            ..TmpFsConfig::with_limits(None, None)
        },
        Arc::clone(vfs.mem_store()),
    )
    .unwrap();
    vfs.mount_root(thread, root_fs.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(thread, 0).unwrap();
    (vfs, fs_ctx)
}

struct FakeRelayStep {
    bump_before: bool,
    bump_after: bool,
    result: Result<Vec<u8>, PagerError>,
}

impl FakeRelayStep {
    fn reply(result: Result<Vec<u8>, PagerError>) -> Self {
        Self {
            bump_before: false,
            bump_after: false,
            result,
        }
    }
}

struct FakeRelayClient {
    reconnects: AtomicU64,
    calls: AtomicUsize,
    responses: Mutex<VecDeque<FakeRelayStep>>,
    during_call: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl FakeRelayClient {
    fn new(responses: Vec<Result<Vec<u8>, PagerError>>) -> Arc<Self> {
        Self::with_steps(responses.into_iter().map(FakeRelayStep::reply).collect())
    }

    fn with_steps(steps: Vec<FakeRelayStep>) -> Arc<Self> {
        Arc::new(Self {
            reconnects: AtomicU64::new(0),
            calls: AtomicUsize::new(0),
            responses: Mutex::new(steps.into()),
            during_call: Mutex::new(None),
        })
    }

    fn bump_reconnect(&self) {
        self.reconnects.fetch_add(1, Ordering::Release);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl VolumeRelayClient for Arc<FakeRelayClient> {
    fn volume_relay_call(
        &self,
        _volume_id: u64,
        _seq: u64,
        _payload: &[u8],
    ) -> Result<(Vec<u8>, u64), PagerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(probe) = self.during_call.lock().unwrap().as_ref() {
            probe();
        }
        let step = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra relay call");
        if step.bump_before {
            self.bump_reconnect();
        }
        let sent_gen = self.reconnect_count();
        if step.bump_after {
            self.bump_reconnect();
        }
        step.result.map(|reply| (reply, sent_gen))
    }

    fn reconnect_count(&self) -> u64 {
        self.reconnects.load(Ordering::Acquire)
    }
}

fn encode_request_frame(session_id: SessionId, seq: u64, req: VolumeRequest) -> Vec<u8> {
    VolumeMessage::Request(VolumeRequestEnvelope {
        session_id,
        seq,
        request: req,
    })
    .encode_frame_version(VOLUME_PROTO_VERSION, 1)
    .unwrap()
}

fn encode_open_session_frame() -> Vec<u8> {
    encode_request_frame(
        0,
        0,
        VolumeRequest::OpenSession {
            volume_id: 1,
            tenant_id: 0,
            job_id: JobId::new(1, 1),
            placement_epoch: PlacementEpoch(1),
            client_instance: 0,
            held_leases: Vec::new(),
        },
    )
}

fn encode_session_op_frame(session_id: SessionId, seq: u64) -> Vec<u8> {
    encode_request_frame(session_id, seq, VolumeRequest::Getattr { inode: 1 })
}

fn encode_session_opened_reply(session_id: SessionId) -> Vec<u8> {
    VolumeMessage::Response(Ok(VolumeResponse::SessionOpened {
        session_id,
        leader_term: LeaderTerm(1),
        revoked_leases: Vec::new(),
    }))
    .encode_frame_version(VOLUME_PROTO_VERSION, 1)
    .unwrap()
}

fn encode_unit_reply() -> Vec<u8> {
    VolumeMessage::Response(Ok(VolumeResponse::Unit))
        .encode_frame_version(VOLUME_PROTO_VERSION, 1)
        .unwrap()
}

fn encode_error_reply(code: u16, msg: &str) -> Vec<u8> {
    VolumeMessage::Response(Err(WireVolumeError {
        code,
        message: msg.into(),
    }))
    .encode_frame_version(VOLUME_PROTO_VERSION, 1)
    .unwrap()
}

#[test]
fn reconnect_aware_relay_concurrent_stale_callers_both_get_disconnected() {
    let open_frame = encode_open_session_frame();
    let s1_op = encode_session_op_frame(11, 1);
    let s2_op = encode_session_op_frame(22, 2);
    let s3_op = encode_session_op_frame(33, 3);

    // Scenario 1a: both stale callers hit Unauthorized before OpenSession succeeds.
    let fake = FakeRelayClient::new(vec![
        Ok(encode_session_opened_reply(11)),
        Err(PagerError::Closed),
        Err(PagerError::Unauthorized("caller 1 stale S1".into())),
        Err(PagerError::Unauthorized("caller 2 stale S1".into())),
        Ok(encode_session_opened_reply(22)),
        Err(PagerError::Unauthorized("denied on confirmed S2".into())),
        // Scenario 1b: caller 1 triggers reopen to S3 first, then caller 2 sends stale S2.
        Err(PagerError::Unauthorized("caller 1 stale S2".into())),
        Ok(encode_session_opened_reply(33)),
        Err(PagerError::Unauthorized("caller 2 stale S2".into())),
        Err(PagerError::Unauthorized("denied on confirmed S3".into())),
    ]);
    let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

    assert!(relay.call(1, 0, &open_frame).is_ok());

    // Transport error is not resent and surfaces Disconnected.
    let err = relay.call(1, 1, &s1_op).unwrap_err();
    assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
    assert_eq!(fake.calls(), 2);

    // Reconnect 0 -> 1: both callers holding S1 get Disconnected before OpenSession runs.
    fake.bump_reconnect();
    let err1 = relay.call(1, 1, &s1_op).unwrap_err();
    let err2 = relay.call(1, 1, &s1_op).unwrap_err();
    assert!(
        matches!(err1, VolumeClientError::Disconnected(_)),
        "{err1:?}"
    );
    assert!(
        matches!(err2, VolumeClientError::Disconnected(_)),
        "{err2:?}"
    );

    // OpenSession confirms (1, 22); Unauthorized on (1, 22) is PermissionDenied.
    assert!(relay.call(1, 0, &open_frame).is_ok());
    let err = relay.call(1, 2, &s2_op).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::PermissionDenied(_)),
        "{err:?}"
    );

    // Reconnect 1 -> 2: caller 1 reopens (2, 33) before caller 2 sends stale S2.
    fake.bump_reconnect();
    let err1 = relay.call(1, 2, &s2_op).unwrap_err();
    assert!(
        matches!(err1, VolumeClientError::Disconnected(_)),
        "{err1:?}"
    );
    assert!(relay.call(1, 0, &open_frame).is_ok());
    let err2 = relay.call(1, 2, &s2_op).unwrap_err();
    assert!(
        matches!(err2, VolumeClientError::Disconnected(_)),
        "{err2:?}"
    );
    let err_confirmed = relay.call(1, 3, &s3_op).unwrap_err();
    assert!(
        matches!(err_confirmed, VolumeClientError::PermissionDenied(_)),
        "{err_confirmed:?}"
    );
    assert_eq!(fake.calls(), 10);
}

#[test]
fn reconnect_aware_relay_failed_open_session_keeps_stale_ops_disconnected() {
    let open_frame = encode_open_session_frame();
    let s1_op = encode_session_op_frame(11, 1);
    let s2_op = encode_session_op_frame(22, 2);

    let fake = FakeRelayClient::new(vec![
        Ok(encode_session_opened_reply(11)),
        Ok(encode_error_reply(wire_code::NOT_LEADER, "not leader")),
        Err(PagerError::Unauthorized("still stale after error".into())),
        Err(PagerError::Closed),
        Err(PagerError::Unauthorized(
            "still stale after transport error".into(),
        )),
        Ok(encode_session_opened_reply(22)),
        Err(PagerError::Unauthorized("denied on new session".into())),
    ]);
    let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

    assert!(relay.call(1, 0, &open_frame).is_ok());
    fake.bump_reconnect();

    // Error response to OpenSession does not confirm the new generation.
    assert!(relay.call(1, 0, &open_frame).is_ok());
    let err = relay.call(1, 1, &s1_op).unwrap_err();
    assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");

    // Transport error on OpenSession does not confirm the new generation.
    let err = relay.call(1, 0, &open_frame).unwrap_err();
    assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
    let err = relay.call(1, 1, &s1_op).unwrap_err();
    assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");

    // Later successful OpenSession confirms S2; Unauthorized on S2 is PermissionDenied.
    assert!(relay.call(1, 0, &open_frame).is_ok());
    let err = relay.call(1, 2, &s2_op).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::PermissionDenied(_)),
        "{err:?}"
    );
    assert_eq!(fake.calls(), 7);
}

#[test]
fn reconnect_aware_relay_unauthorized_on_open_and_sessionless_is_permission_denied() {
    let open_frame = encode_open_session_frame();
    let hello_frame = VolumeMessage::Hello {
        min_version: VOLUME_PROTO_VERSION,
        max_version: VOLUME_PROTO_VERSION,
    }
    .encode_frame_version(VOLUME_PROTO_VERSION, 1)
    .unwrap();
    let poll_frame = encode_request_frame(
        11,
        1,
        VolumeRequest::PollRecalls {
            volume_id: 1,
            job_id: JobId::new(1, 1),
        },
    );
    let pause_frame = encode_request_frame(
        11,
        2,
        VolumeRequest::AnnouncePause {
            job_id: JobId::new(1, 1),
            until_unix_ms: 1000,
        },
    );

    let fake = FakeRelayClient::new(vec![
        Err(PagerError::Unauthorized("open denied gen 0".into())),
        Err(PagerError::Unauthorized("open denied gen 1".into())),
        Ok(encode_session_opened_reply(11)),
        Err(PagerError::Unauthorized("open denied gen 2".into())),
        Err(PagerError::Unauthorized("hello denied".into())),
        Err(PagerError::Unauthorized("poll denied".into())),
        Err(PagerError::Unauthorized("pause denied".into())),
    ]);
    let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

    let err = relay.call(1, 0, &open_frame).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::PermissionDenied(_)),
        "{err:?}"
    );

    fake.bump_reconnect();
    let err = relay.call(1, 0, &open_frame).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::PermissionDenied(_)),
        "{err:?}"
    );

    assert!(relay.call(1, 0, &open_frame).is_ok());
    fake.bump_reconnect();
    for (seq, frame) in [
        (0, &open_frame),
        (0, &hello_frame),
        (1, &poll_frame),
        (2, &pause_frame),
    ] {
        let err = relay.call(1, seq, frame).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );
    }
    assert_eq!(fake.calls(), 7);
}

#[test]
fn reconnect_aware_relay_holds_confirmed_across_an_open_session_call() {
    let open_frame = encode_open_session_frame();
    let s2_op = encode_session_op_frame(22, 1);
    let s3_op = encode_session_op_frame(33, 2);

    let fake = FakeRelayClient::new(vec![
        Ok(encode_session_opened_reply(22)),
        Ok(encode_session_opened_reply(33)),
        Ok(encode_unit_reply()),
        Err(PagerError::Unauthorized("evicted by the later open".into())),
        Err(PagerError::Unauthorized("denied".into())),
    ]);
    let relay = Arc::new(ReconnectAwareRelay::new(Arc::clone(&fake)));
    let locked_during_call = Arc::new(Mutex::new(Vec::new()));
    *fake.during_call.lock().unwrap() = Some(Box::new({
        let relay = Arc::downgrade(&relay);
        let locked_during_call = Arc::clone(&locked_during_call);
        move || {
            let relay = relay.upgrade().unwrap();
            locked_during_call
                .lock()
                .unwrap()
                .push(relay.confirmed.try_lock().is_err());
        }
    }));

    assert!(relay.call(1, 0, &open_frame).is_ok());
    assert!(relay.call(1, 0, &open_frame).is_ok());
    assert_eq!(*relay.confirmed.lock().unwrap(), Some((0, 33)));

    assert!(relay.call(1, 2, &s3_op).is_ok());
    let err = relay.call(1, 1, &s2_op).unwrap_err();
    assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
    let err = relay.call(1, 2, &s3_op).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::PermissionDenied(_)),
        "{err:?}"
    );

    assert_eq!(
        *locked_during_call.lock().unwrap(),
        [true, true, false, false, false]
    );
}

#[test]
fn reconnect_aware_relay_non_open_replies_never_update_confirmed_session() {
    let open_frame = encode_open_session_frame();
    let s1_op = encode_session_op_frame(11, 1);
    let poll_frame = encode_request_frame(
        11,
        2,
        VolumeRequest::PollRecalls {
            volume_id: 1,
            job_id: JobId::new(1, 1),
        },
    );
    let pause_frame = encode_request_frame(
        11,
        3,
        VolumeRequest::AnnouncePause {
            job_id: JobId::new(1, 1),
            until_unix_ms: 1000,
        },
    );
    let recalls_reply = VolumeMessage::Response(Ok(VolumeResponse::Recalls {
        notices: Vec::new(),
    }))
    .encode_frame_version(VOLUME_PROTO_VERSION, 1)
    .unwrap();

    let fake = FakeRelayClient::new(vec![
        Ok(encode_session_opened_reply(11)),
        Ok(recalls_reply),
        Ok(encode_unit_reply()),
        Ok(encode_session_opened_reply(11)),
        Ok(encode_unit_reply()),
        Err(PagerError::Unauthorized(
            "stale after non-open replies".into(),
        )),
    ]);
    let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

    assert!(relay.call(1, 0, &open_frame).is_ok());
    fake.bump_reconnect();

    assert!(relay.call(1, 2, &poll_frame).is_ok());
    assert!(relay.call(1, 1, &s1_op).is_ok());
    assert!(relay.call(1, 1, &s1_op).is_ok());
    assert!(relay.call(1, 3, &pause_frame).is_ok());

    let err = relay.call(1, 1, &s1_op).unwrap_err();
    assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
    assert_eq!(fake.calls(), 6);
}

#[test]
fn reconnect_aware_relay_blob_reconnect_during_open_session_keeps_send_generation() {
    let open_frame = encode_open_session_frame();
    let s1_op = encode_session_op_frame(11, 1);
    let s2_op = encode_session_op_frame(22, 2);

    // Interleaving pinned:
    // 1) OpenSession runs on gen 0 (sent_gen = 0) and returns SessionOpened(11), while a
    //    concurrent blob-read reconnect bumps reconnect_count 0 -> 1 before confirmed is stored.
    //    Confirmed must record (0, 11), so S1 hitting Unauthorized on gen 1 is Disconnected.
    // 2) Next OpenSession waits behind a blob-read reconnect (1 -> 2) before acquiring the
    //    client lock, so it runs on sent_gen = 2 and confirms (2, 22); Unauthorized on S2 at
    //    gen 2 is then PermissionDenied.
    let fake = FakeRelayClient::with_steps(vec![
        FakeRelayStep {
            bump_before: false,
            bump_after: true,
            result: Ok(encode_session_opened_reply(11)),
        },
        FakeRelayStep::reply(Err(PagerError::Unauthorized(
            "S1 lost on gen 1 after blob reconnect".into(),
        ))),
        FakeRelayStep {
            bump_before: true,
            bump_after: false,
            result: Ok(encode_session_opened_reply(22)),
        },
        FakeRelayStep::reply(Err(PagerError::Unauthorized(
            "genuinely denied on confirmed (2, 22)".into(),
        ))),
    ]);
    let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

    assert!(relay.call(1, 0, &open_frame).is_ok());
    assert_eq!(fake.reconnect_count(), 1);

    let err = relay.call(1, 1, &s1_op).unwrap_err();
    assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");

    assert!(relay.call(1, 0, &open_frame).is_ok());
    assert_eq!(fake.reconnect_count(), 2);

    let err = relay.call(1, 2, &s2_op).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::PermissionDenied(_)),
        "{err:?}"
    );
    assert_eq!(fake.calls(), 4);
}

#[test]
fn validate_volume_mount_specs_rejects_overlapping_paths() {
    let spec = |id, path: &str| VolumeMountSpec {
        volume_id: id,
        path: path.into(),
        read_only: false,
    };

    let parent_child =
        validate_volume_mount_specs(&[spec(1, "/mnt/v"), spec(2, "/mnt/v/sub")]).unwrap_err();
    assert!(parent_child.contains("overlapping"), "{parent_child}");

    let child_parent =
        validate_volume_mount_specs(&[spec(1, "/mnt/v/sub"), spec(2, "/mnt/v")]).unwrap_err();
    assert!(child_parent.contains("overlapping"), "{child_parent}");

    let dup = validate_volume_mount_specs(&[spec(1, "/mnt/v"), spec(2, "/mnt/v")]).unwrap_err();
    assert!(dup.contains("duplicate"), "{dup}");

    assert!(validate_volume_mount_specs(&[spec(1, "/mnt/v"), spec(2, "/mnt/v2")]).is_ok());
    assert!(validate_volume_mount_specs(&[spec(1, "/mnt/v2"), spec(2, "/mnt/v")]).is_ok());
}

#[test]
fn prepare_mountpoint_refuses_symlink_without_creating_under_target() {
    let _ = crate::runtime::ensure_host_initialized();
    let q = QuiescenceDomain::new();
    let thread = q.register();
    let (vfs, fs_ctx) = make_test_vfs(&q, &thread);

    vfs.mkdir(&thread, fs_ctx, b"/mnt", 0o755).unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/run", 0o755).unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/run/rvisor", 0o755).unwrap();
    vfs.symlink(&thread, fs_ctx, b"/run/rvisor", b"/mnt/safe")
        .unwrap();
    let fd_table = FdTable::with_default_limit();
    let fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/mnt/reg",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .unwrap();
    vfs.close(&thread, &fd_table, fd).unwrap();

    // Direct mount on symlink is refused.
    let err = prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/safe").unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err}");

    // Mount under symlink is refused and creates nothing under /run/rvisor.
    let err = prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/safe/sub").unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err}");
    assert_eq!(
        vfs.lstat(&thread, fs_ctx, b"/run/rvisor/sub").unwrap_err(),
        Errno::ENOENT
    );

    // Existing regular file fails with ENOTDIR.
    let err = prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/reg").unwrap_err();
    assert!(err.to_string().contains("not a directory"), "{err}");

    // Missing nested directories are created cleanly.
    prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/new/sub").unwrap();
    let st = vfs.lstat(&thread, fs_ctx, b"/mnt/new/sub").unwrap();
    assert_eq!(st.mode & S_IFMT, S_IFDIR);

    vfs.unpin_fs_context(&thread, fs_ctx);
}

#[cfg(target_os = "linux")]
#[test]
fn mount_all_rejects_overlapping_paths() {
    use std::path::PathBuf;

    use rvisor_blob::LocalDirStore;
    use rvisor_worker_pager::{PagerConfig, PagerDaemon, SandboxRegistration};

    use crate::pager_session::{WardenPagerBudget, WardenPagerReconnectConfig};

    struct TestDaemonGuard {
        daemon: Option<PagerDaemon>,
        dir: PathBuf,
    }

    impl Drop for TestDaemonGuard {
        fn drop(&mut self) {
            if let Some(daemon) = self.daemon.take() {
                daemon.shutdown();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-warden-vol-overlap-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut guard = TestDaemonGuard {
        daemon: None,
        dir: dir.clone(),
    };
    let blob_dir = dir.join("blobs");
    let cache_dir = dir.join("cache");
    let sock = dir.join("pager.sock");
    std::fs::create_dir_all(&blob_dir).unwrap();
    let backing = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let job = JobId::new(1, 9002);
    let daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), backing).unwrap();
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    daemon.bind_unix(&sock).unwrap();
    guard.daemon = Some(daemon);

    let pager = Arc::new(
        WardenPagerBlobStore::connect_unix(
            job,
            &sock,
            WardenPagerBudget::default(),
            WardenPagerReconnectConfig::default(),
        )
        .unwrap(),
    );

    let _ = crate::runtime::ensure_host_initialized();
    let q = QuiescenceDomain::new();
    let thread = q.register();
    let (vfs, fs_ctx) = make_test_vfs(&q, &thread);

    let spec = |id, path: &str| VolumeMountSpec {
        volume_id: id,
        path: path.into(),
        read_only: false,
    };

    for specs in [
        vec![spec(1, "/mnt/v"), spec(2, "/mnt/v/sub")],
        vec![spec(1, "/mnt/v/sub"), spec(2, "/mnt/v")],
    ] {
        let err = MountedVolumes::mount_all(
            &vfs,
            &thread,
            fs_ctx,
            &specs,
            job,
            PlacementEpoch(1),
            Arc::clone(&pager),
        )
        .err()
        .expect("overlapping specs must fail in mount_all");
        assert!(err.to_string().contains("overlapping"), "{err}");
    }

    vfs.unpin_fs_context(&thread, fs_ctx);
    drop(pager);
    drop(guard);
}

#[cfg(target_os = "linux")]
#[test]
fn publish_and_release_clean_flushes_dir_lease_and_publishes_dirty_file() {
    use std::path::PathBuf;

    use rvisor_blob::{BlobStore, LocalDirStore};
    use rvisor_infra_volume::{
        ListenEndpoint, LocalWalVolumeLog, VolumeConfig, VolumeServer, VolumeServerHandle,
        VolumeService,
    };
    use rvisor_warden_volume::{OpenFlags, ROOT_INODE};
    use rvisor_worker_pager::{
        PagerConfig, PagerDaemon, SandboxRegistration, SocketVolumeRelayBackend,
    };

    use crate::pager_session::{WardenPagerBudget, WardenPagerReconnectConfig};

    struct Cleanup {
        pager: Option<PagerDaemon>,
        server: Option<VolumeServerHandle>,
        dir: PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(p) = self.pager.take() {
                p.shutdown();
            }
            if let Some(s) = self.server.take() {
                s.shutdown();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-warden-vol-publish-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut cleanup = Cleanup {
        pager: None,
        server: None,
        dir: dir.clone(),
    };
    let blob_dir = dir.join("blobs");
    let vol_state = dir.join("vol-state");
    let cache_dir = dir.join("pager-cache");
    let sock = dir.join("pager.sock");
    std::fs::create_dir_all(&blob_dir).unwrap();
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let log = Arc::new(LocalWalVolumeLog::open(&vol_state).unwrap());
    let service = Arc::new(
        VolumeService::with_system_clock(Arc::clone(&store) as Arc<dyn BlobStore>, log).unwrap(),
    );
    let volume_id = 42u64;
    service
        .create_volume(
            volume_id,
            VolumeConfig {
                tenant_id: 1,
                ..VolumeConfig::default()
            },
        )
        .unwrap();
    let server = VolumeServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&service),
    )
    .unwrap()
    .spawn();
    let vol_addr = server.bound_addr().to_string();
    cleanup.server = Some(server);

    let job = JobId::new(1, 9003);
    let pager_daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
        .unwrap()
        .with_volume_relay(Arc::new(
            SocketVolumeRelayBackend::parse(&vol_addr).unwrap(),
        ));
    pager_daemon
        .register_sandbox(
            SandboxRegistration::new(job, 1, PlacementEpoch(1))
                .with_volume_allowlist(vec![volume_id]),
        )
        .unwrap();
    pager_daemon.bind_unix(&sock).unwrap();
    cleanup.pager = Some(pager_daemon);

    let pager = Arc::new(
        WardenPagerBlobStore::connect_unix(
            job,
            &sock,
            WardenPagerBudget::default(),
            WardenPagerReconnectConfig::default(),
        )
        .unwrap(),
    );
    let bridge = Arc::new(PagerVolumeBridge {
        pager: Arc::clone(&pager),
    });
    let relay = ReconnectAwareRelay::new(Arc::clone(&pager));
    let transport = Arc::new(RelayVolumeTransport::new(
        volume_id,
        move |vid, seq, frame| relay.call(vid, seq, frame),
    ));
    transport.handshake().unwrap();

    let shared_mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(volume_id, job, PlacementEpoch(1)),
            transport,
            Arc::clone(&bridge),
            Arc::clone(&bridge),
        )
        .unwrap(),
    );

    let _ = crate::runtime::ensure_host_initialized();
    let q = QuiescenceDomain::new();
    let thread = q.register();
    let (vfs, fs_ctx) = make_test_vfs(&q, &thread);
    prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/vol").unwrap();
    let registry = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &vfs,
        &thread,
        fs_ctx,
        b"/mnt/vol",
        Arc::clone(&shared_mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        registry,
    )
    .unwrap();

    // Acquire a directory lease and create+write+close a file locally: zero open handles,
    // but an unpublished dirty inode and a held directory lease remain until quiesced.
    shared_mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let attr = shared_mount
        .create(ROOT_INODE, "batched.bin", 0o644, 0, 0)
        .unwrap();
    let h = shared_mount
        .open(attr.inode, OpenFlags::READ_WRITE)
        .unwrap();
    shared_mount.write(h, 0, b"unpublished-until-stop").unwrap();
    shared_mount.close(h).unwrap();

    let before = shared_mount.export_mount_state();
    assert!(before.open_handles.is_empty());
    assert!(!before.held_dir_leases.is_empty());
    assert!(!before.dirty_inodes.is_empty());

    let volume_fs = Arc::clone(handle.volume_fs());
    let fs_id = volume_fs.filesystem().id().raw();
    let inner = MountedVolumesInner {
        mounts: vec![MountedVolumeInfo {
            volume_id,
            path: "/mnt/vol".into(),
            read_only: false,
            mount_handle: handle.mount_handle(),
            fs_id,
            volume_fs,
        }],
        recall_ctrl: Arc::new(RecallControl::new()),
        quiesced_after_commit: AtomicBool::new(false),
    };

    let entries = inner
        .publish_and_release_clean()
        .expect("publish_and_release_clean must flush dir lease and publish dirty inode");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].volume_id, volume_id);
    assert_eq!(entries[0].mount_path, "/mnt/vol");

    let after = shared_mount.export_mount_state();
    assert!(after.open_handles.is_empty());
    assert!(after.dirty_inodes.is_empty());
    assert!(after.held_file_leases.is_empty());
    assert!(after.held_dir_leases.is_empty());

    let remote = service
        .read_file_bytes(volume_id, attr.inode)
        .expect("published file must be readable on the volume service");
    assert_eq!(remote, b"unpublished-until-stop");

    let _ = handle.unmount(&vfs, &thread, fs_ctx);
    vfs.unpin_fs_context(&thread, fs_ctx);
    drop(inner);
    drop(shared_mount);
    drop(pager);
    drop(cleanup);
}
