use super::*;
use rvisor_blob::{BlobTag, HashAlgorithm};

fn dummy_blob_id(seed: u8) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [seed; 32],
    )
}

#[test]
fn budget_and_reconnect_defaults_are_sane() {
    let budget = WardenPagerBudget::default();
    assert_eq!(budget.max_pinned_blobs, DEFAULT_MAX_PINNED_BLOBS);
    assert_eq!(budget.max_resident_bytes, DEFAULT_MAX_RESIDENT_BYTES);
    assert_eq!(budget.max_cached_fds, DEFAULT_MAX_CACHED_FDS);

    let reconnect = WardenPagerReconnectConfig::default();
    assert!(reconnect.max_reconnect_attempts > 0);
    assert!(reconnect.initial_backoff <= reconnect.max_backoff);
}

#[test]
fn session_state_lru_skips_protected_and_updates_on_touch() {
    let mut st = SessionState::new(WardenPagerBudget::default(), &HashSet::new());
    let a = dummy_blob_id(1);
    let b = dummy_blob_id(2);
    let c = dummy_blob_id(3);

    st.protect(a);
    st.record_pin(a, 4096);
    st.record_pin(b, 4096);
    st.record_pin(c, 4096);

    // `a` is oldest, but protected -> `b` should be selected first.
    assert_eq!(st.next_eviction_victim(None), Some(b));

    // Touch `b` -> now `c` is oldest unprotected.
    let tick = st.next_tick();
    st.touch_pin(&b, tick);
    assert_eq!(st.next_eviction_victim(None), Some(c));

    // Protect `b` and `c` as well -> no victim remains.
    st.protect(b);
    st.protect(c);
    assert_eq!(st.next_eviction_victim(None), None);

    // Unprotect `a` -> `a` becomes eligible again.
    st.unprotect(a);
    assert_eq!(st.next_eviction_victim(None), Some(a));
}

#[test]
fn session_state_tracks_resident_bytes_across_updates_and_removals() {
    let mut st = SessionState::new(WardenPagerBudget::default(), &HashSet::new());
    let a = dummy_blob_id(10);
    let b = dummy_blob_id(11);

    st.record_pin(a, 8192);
    st.record_pin(b, 4096);
    assert_eq!(st.resident_bytes, 12_288);

    // Updating `a`'s size adjusts resident_bytes cleanly.
    st.record_pin(a, 16_384);
    assert_eq!(st.resident_bytes, 20_480);

    assert!(st.remove_pin_and_fd(&a));
    assert_eq!(st.resident_bytes, 4096);
    assert!(!st.remove_pin_and_fd(&a));
    assert_eq!(st.resident_bytes, 4096);
}

#[test]
fn validate_present_span_accepts_covering_and_rejects_overflow_oob_and_short_spans() {
    // Exact coverage, superset coverage, clamped present_end, and zero-length boundary reads.
    assert_eq!(
        validate_present_span(0, 4096, 0, 4096, 4096).unwrap(),
        (4096, 4096)
    );
    assert_eq!(
        validate_present_span(4096, 4096, 0, 16_384, 16_384).unwrap(),
        (8192, 16_384)
    );
    assert_eq!(
        validate_present_span(4096, 4096, 4096, u64::MAX, 8192).unwrap(),
        (8192, 8192)
    );
    assert_eq!(
        validate_present_span(8192, 0, 0, 0, 8192).unwrap(),
        (8192, 0)
    );

    // req_offset + req_len overflow -> OutOfBounds.
    assert!(matches!(
        validate_present_span(u64::MAX - 15, 32, 0, u64::MAX, u64::MAX),
        Err(BlobError::OutOfBounds {
            offset,
            len: 32,
            total: u64::MAX,
        }) if offset == u64::MAX - 15
    ));

    // req_end > total_len -> OutOfBounds.
    assert!(matches!(
        validate_present_span(4096, 4097, 0, 8192, 8192),
        Err(BlobError::OutOfBounds {
            offset: 4096,
            len: 4097,
            total: 8192,
        })
    ));

    // Misaligned present_offset > req_offset -> InvalidFormat.
    assert!(matches!(
        validate_present_span(4096, 4096, 4097, 4096, 16_384),
        Err(BlobError::InvalidFormat(_))
    ));

    // Short present_end < req_end -> InvalidFormat.
    assert!(matches!(
        validate_present_span(4096, 4096, 4096, 4095, 16_384),
        Err(BlobError::InvalidFormat(_))
    ));

    // Empty present span for non-zero request -> InvalidFormat.
    assert!(matches!(
        validate_present_span(0, 1, 0, 0, 4096),
        Err(BlobError::InvalidFormat(_))
    ));
}

#[test]
fn quota_exceeded_maps_to_io_quota_exceeded_error_kind() {
    match quota_exceeded("pager resident-byte budget exhausted") {
        BlobError::Io(err) => {
            assert_eq!(err.kind(), io::ErrorKind::QuotaExceeded);
            assert!(err.to_string().contains("resident-byte budget exhausted"));
        }
        other => panic!("expected BlobError::Io(QuotaExceeded), got {other:?}"),
    }

    let id = dummy_blob_id(42);
    match pager_err_to_blob_err(
        PagerError::QuotaExceeded("pin budget exceeded".into()),
        id,
        Some((0, 4096)),
    ) {
        BlobError::Io(err) => {
            assert_eq!(err.kind(), io::ErrorKind::QuotaExceeded);
            assert!(err.to_string().contains("pin budget exceeded"));
        }
        other => panic!("expected BlobError::Io(QuotaExceeded), got {other:?}"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn volume_relay_call_reconnects_without_resending_on_transport_error() {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use rvisor_blob::LocalDirStore;
    use rvisor_protocol::{PlacementEpoch, ProjectId};
    use rvisor_worker_pager::{PagerConfig, PagerDaemon, SandboxRegistration, VolumeRelayBackend};

    struct CountingRelay {
        calls: Arc<AtomicUsize>,
    }

    impl VolumeRelayBackend for CountingRelay {
        fn forward(
            &self,
            _job_id: JobId,
            _tenant_id: ProjectId,
            _epoch: PlacementEpoch,
            _volume_id: u64,
            _seq: u64,
            payload: &[u8],
        ) -> Result<Vec<u8>, PagerError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(payload.to_vec())
        }
    }

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-warden-ps-relay-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _dir_guard = TempDirGuard(dir.clone());
    let blob_dir = dir.join("blobs");
    let cache_dir = dir.join("cache");
    let sock = dir.join("pager.sock");
    fs::create_dir_all(&blob_dir).unwrap();
    let backing = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let job = JobId::new(1, 9001);
    let vol_id = 77;

    let calls1 = Arc::new(AtomicUsize::new(0));
    let daemon1 = PagerDaemon::new(
        PagerConfig::new(&cache_dir),
        Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
    )
    .unwrap()
    .with_volume_relay(Arc::new(CountingRelay {
        calls: Arc::clone(&calls1),
    }));
    daemon1
        .register_sandbox(
            SandboxRegistration::new(job, 1, PlacementEpoch(1)).with_volume_allowlist(vec![vol_id]),
        )
        .unwrap();
    daemon1.bind_unix(&sock).unwrap();

    let store = WardenPagerBlobStore::connect_unix(
        job,
        &sock,
        WardenPagerBudget::default(),
        WardenPagerReconnectConfig {
            max_reconnect_attempts: 20,
            initial_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(20),
        },
    )
    .unwrap();

    let (ok1, gen1) = store.volume_relay_call(vol_id, 1, b"first").unwrap();
    assert_eq!(ok1, b"first");
    assert_eq!(gen1, 0);
    assert_eq!(calls1.load(Ordering::SeqCst), 1);
    assert_eq!(store.reconnect_count(), 0);

    // Restart the pager daemon on the same socket.
    daemon1.shutdown();
    drop(daemon1);

    let calls2 = Arc::new(AtomicUsize::new(0));
    let daemon2 = PagerDaemon::new(
        PagerConfig::new(&cache_dir),
        Arc::clone(&backing) as Arc<dyn PagerBlobStore>,
    )
    .unwrap()
    .with_volume_relay(Arc::new(CountingRelay {
        calls: Arc::clone(&calls2),
    }));
    daemon2
        .register_sandbox(
            SandboxRegistration::new(job, 1, PlacementEpoch(1)).with_volume_allowlist(vec![vol_id]),
        )
        .unwrap();
    daemon2.bind_unix(&sock).unwrap();

    // Transport error must reconnect without resending the frame to daemon2.
    let err = store
        .volume_relay_call(vol_id, 2, b"non-idempotent")
        .unwrap_err();
    assert!(
        matches!(err, PagerError::Closed),
        "expected PagerError::Closed, got {err:?}"
    );
    assert_eq!(store.reconnect_count(), 1);
    assert_eq!(
        calls2.load(Ordering::SeqCst),
        0,
        "volume_relay_call must not resend frame after reconnect"
    );

    // Subsequent call uses the reconnected session cleanly.
    let (ok2, gen2) = store.volume_relay_call(vol_id, 3, b"reopen").unwrap();
    assert_eq!(ok2, b"reopen");
    assert_eq!(gen2, 1);
    assert_eq!(calls2.load(Ordering::SeqCst), 1);

    drop(store);
    daemon2.shutdown();
}
