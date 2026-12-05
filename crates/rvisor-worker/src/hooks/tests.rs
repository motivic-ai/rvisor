use std::sync::Arc;

use rvisor_blob::{
    BlobError, BlobStore, ENVELOPE_HEADER_LEN, ENVELOPE_MAGIC, ENVELOPE_VERSION, IndexKind,
    format_key,
};
use rvisor_protocol::{BlobId, JobId, JobRuntime, RefusalReason, SpawnItem, SpawnSource};
use std::io::{self, ErrorKind};

use std::time::Duration;

use super::*;

struct EchoBackend;

impl TlsSignerBackend for EchoBackend {
    fn sign_with_key(
        &self,
        _job_id: JobId,
        key_id: TlsKeyId,
        scheme: TlsSignatureScheme,
        key_material: &[u8],
        verify_payload: &[u8],
    ) -> Result<Vec<u8>, TlsSignError> {
        let mut out = Vec::new();
        out.extend_from_slice(&key_id.0.to_le_bytes());
        out.extend_from_slice(&scheme.wire_id().to_le_bytes());
        out.push(key_material.len() as u8);
        out.push(verify_payload.len() as u8);
        Ok(out)
    }
}

fn valid_sha256_verify_payload() -> Vec<u8> {
    let mut buf = Vec::with_capacity(TLS13_VERIFY_PAYLOAD_LEN_SHA256);
    buf.extend_from_slice(&TLS13_SERVER_VERIFY_PREFIX);
    buf.extend_from_slice(&[0x5Au8; 32]);
    buf
}

#[test]
fn tls_signer_hook_redacts_debug_validates_context_rate_limits_and_revokes() {
    let secret = b"super-secret-pkcs8-private-key-material".to_vec();
    let mat = RedactedKeyMaterial::new(secret);
    let mat_dbg = format!("{mat:?}");
    assert!(mat_dbg.contains("REDACTED"));
    assert!(!mat_dbg.contains("super-secret"));

    let hook = TlsSignerHook::new(
        TlsSignRateLimit {
            burst: 2,
            refill_per_sec: 1,
        },
        Arc::new(EchoBackend),
    );
    let job_a = JobId::new(1, 10);
    let job_b = JobId::new(1, 11);
    hook.register_key(job_a, TlsKeyId(1), TlsSignatureScheme::Ed25519, mat);

    let hook_dbg = format!("{hook:?}");
    assert!(!hook_dbg.contains("super-secret"));
    assert!(hook_dbg.contains("registered_keys: 1"));

    let payload = valid_sha256_verify_payload();
    let t0 = Instant::now();

    // Wrong context rejected.
    assert_eq!(
        hook.sign_certificate_verify_at(
            job_a,
            TlsKeyId(1),
            TlsSignatureScheme::Ed25519,
            b"arbitrary-non-tls-message",
            t0,
        ),
        Err(TlsSignError::InvalidSigningContext)
    );
    // Cross-job access rejected.
    assert_eq!(
        hook.sign_certificate_verify_at(
            job_b,
            TlsKeyId(1),
            TlsSignatureScheme::Ed25519,
            &payload,
            t0,
        ),
        Err(TlsSignError::UnknownKey)
    );
    // Wrong scheme rejected.
    assert_eq!(
        hook.sign_certificate_verify_at(
            job_a,
            TlsKeyId(1),
            TlsSignatureScheme::EcdsaSecp256r1Sha256,
            &payload,
            t0,
        ),
        Err(TlsSignError::SchemeMismatch)
    );

    // Burst of 2 succeeds, 3rd at t0 is rate-limited, then 1s later succeeds.
    assert!(
        hook.sign_certificate_verify_at(
            job_a,
            TlsKeyId(1),
            TlsSignatureScheme::Ed25519,
            &payload,
            t0,
        )
        .is_ok()
    );
    assert!(
        hook.sign_certificate_verify_at(
            job_a,
            TlsKeyId(1),
            TlsSignatureScheme::Ed25519,
            &payload,
            t0,
        )
        .is_ok()
    );
    assert_eq!(
        hook.sign_certificate_verify_at(
            job_a,
            TlsKeyId(1),
            TlsSignatureScheme::Ed25519,
            &payload,
            t0,
        ),
        Err(TlsSignError::RateLimited)
    );
    assert!(
        hook.sign_certificate_verify_at(
            job_a,
            TlsKeyId(1),
            TlsSignatureScheme::Ed25519,
            &payload,
            t0 + Duration::from_secs(1),
        )
        .is_ok()
    );

    // Revoking job_a removes key and blocks subsequent signing.
    assert_eq!(hook.revoke_job_keys(job_a), 1);
    assert_eq!(hook.registered_key_count(), 0);
    assert_eq!(
        hook.sign_certificate_verify_at(
            job_a,
            TlsKeyId(1),
            TlsSignatureScheme::Ed25519,
            &payload,
            t0 + Duration::from_secs(2),
        ),
        Err(TlsSignError::UnknownKey)
    );
}

#[test]
fn gpu_cleanup_hook_marks_freed_slots_dirty_until_scrubbed() {
    let adapter = Arc::new(DefaultGpuCleanupAdapter::new(2));
    let hook = GpuCleanupHook::new(Arc::clone(&adapter) as Arc<dyn GpuScrubAdapter>);
    let job = JobId::new(2, 5);
    let next_job = JobId::new(2, 6);

    hook.on_job_assign(job, &[0]).unwrap();
    hook.register_gpuio_broker(job, PathBuf::from("/nonexistent/gpuio-test.sock"));
    assert_eq!(adapter.slot_state(0), Some(GpuSlotState::Assigned(job)));
    assert_eq!(adapter.slot_state(1), Some(GpuSlotState::Clean));

    // Slot 0 cannot be double-assigned, and the refusal names the job by its text.
    let refused = hook.on_job_assign(next_job, &[0]).unwrap_err();
    assert!(
        refused.starts_with("GPU minor 0 cannot be assigned to job-0010000000000006 in state"),
        "{refused}"
    );

    // Cleanup marks slot 0 dirty and detaches broker tracking.
    let report = hook.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    assert_eq!(report.slots_marked_dirty, 1);
    assert_eq!(report.brokers_detached, 1);
    assert_eq!(adapter.dirty_slots(), vec![0]);

    // Dirty slot 0 cannot be reassigned until scrubbed clean.
    assert!(hook.on_job_assign(next_job, &[0]).is_err());
    assert_eq!(hook.on_worker_drain(), 1);
    assert_eq!(adapter.drains_notified(), 1);

    adapter.complete_scrub(0).unwrap();
    assert!(adapter.dirty_slots().is_empty());
    hook.on_job_assign(next_job, &[0]).unwrap();
}

#[test]
fn is_image_build_spec_envelope_distinguishes_rvbs_from_cold_boot_and_other_kinds() {
    use rvisor_blob::{ColdBootSpec, IndexEnvelope, MemoryStore};
    use rvisor_protocol::{
        Attempt, BlobClass, BlobTag, HashAlgorithm, JobLimits, PlacementEpoch, SpawnMode,
    };

    let image_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x44; 32],
    );

    // 1. Real encoded RVBS ImageBuildSpec envelope -> true.
    let mut rvbs_payload = Vec::new();
    rvbs_payload.extend_from_slice(&IMAGE_BUILD_SPEC_MAGIC);
    rvbs_payload.extend_from_slice(&1u16.to_le_bytes());
    rvbs_payload.extend_from_slice(&[0u8; 14]);
    let rvbs_env = IndexEnvelope::new(IndexKind::Spec, vec![image_id], rvbs_payload.clone());
    let rvbs_bytes = rvbs_env.encode().expect("encode rvbs envelope");
    assert!(is_image_build_spec_envelope(&rvbs_bytes));

    // 2. Real encoded ColdBootSpec envelope ([0x03, 0x00, ...]) -> false.
    let cold_spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/sh".into()],
        env: vec!["PATH=/bin".into()],
        tty: false,
        options: Default::default(),
    };
    let cold_bytes = cold_spec.encode().expect("encode cold boot spec");
    assert!(!is_image_build_spec_envelope(&cold_bytes));

    // 3. Non-Spec IndexEnvelope carrying RVBS bytes in payload -> false.
    for non_spec_kind in [
        IndexKind::Manifest,
        IndexKind::ImageIndex,
        IndexKind::BuildIndex,
    ] {
        let env = IndexEnvelope::new(non_spec_kind, vec![image_id], rvbs_payload.clone());
        let encoded = env.encode().expect("encode non-spec envelope");
        assert!(
            !is_image_build_spec_envelope(&encoded),
            "non-Spec envelope {non_spec_kind:?} must not match RVBS spec guard"
        );
    }

    // 4. Corrupt / truncated / wrong-magic bytes -> false.
    assert!(!is_image_build_spec_envelope(&[]));
    assert!(!is_image_build_spec_envelope(b"RVBS"));
    assert!(!is_image_build_spec_envelope(b"BAD!garbage-envelope-bytes"));

    // 5. BlobSpecValidator rejects RVBS on ColdBoot and non-zero Manifest spec,
    //    accepts ImageBuild, ColdBootSpec, absent spec, and zero Manifest spec.
    let store = Arc::new(MemoryStore::new());
    let (rvbs_id, _) = store.put_index(&rvbs_env).expect("store rvbs");
    let (cold_id, _) = store
        .put_cold_boot_spec(&cold_spec)
        .expect("store cold boot spec");
    let validator = BlobSpecValidator::new(Arc::clone(&store) as Arc<dyn BlobStore>);

    let mk_item = |source: SpawnSource| SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [0x11; 16],
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source,
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };

    assert_eq!(
        validator.validate_spawn(&mk_item(SpawnSource::ColdBoot { spec: rvbs_id })),
        Err(RefusalReason::InvalidSpec)
    );
    assert_eq!(
        validator.validate_spawn(&mk_item(SpawnSource::Manifest {
            manifest: image_id,
            spec: rvbs_id,
        })),
        Err(RefusalReason::InvalidSpec)
    );
    assert_eq!(
        validator.validate_spawn(&mk_item(SpawnSource::ColdBoot { spec: cold_id })),
        Ok(())
    );
    assert_eq!(
        validator.validate_spawn(&mk_item(SpawnSource::Manifest {
            manifest: image_id,
            spec: BlobId::ZERO,
        })),
        Ok(())
    );
    let missing_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xEE; 32],
    );
    assert_eq!(
        validator.validate_spawn(&mk_item(SpawnSource::ColdBoot { spec: missing_id })),
        Ok(())
    );
    assert_eq!(
        validator.validate_spawn(&mk_item(SpawnSource::ImageBuild { spec: rvbs_id })),
        Ok(())
    );
}

#[test]
fn blob_spec_validator_fails_closed_on_non_not_found_errors_and_uses_bounded_reads() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rvisor_blob::{BlobMeta, MemoryStore};
    use rvisor_protocol::{
        Attempt, BlobClass, BlobTag, HashAlgorithm, JobLimits, PlacementEpoch, SpawnMode,
    };

    enum ErrorMode {
        IoOnHead,
        DigestMismatchOnRange,
        BlobIdMismatchOnRange,
        OversizedRefCountHeader,
        CorruptMagicHeader,
    }

    struct FaultyStore {
        mode: ErrorMode,
        full_get_calls: AtomicUsize,
        range_bytes_requested: AtomicUsize,
    }

    impl BlobStore for FaultyStore {
        fn put(&self, _id: &BlobId, _data: &[u8]) -> Result<BlobMeta, BlobError> {
            unimplemented!()
        }

        fn get(&self, _id: &BlobId) -> Result<Vec<u8>, BlobError> {
            self.full_get_calls.fetch_add(1, Ordering::Relaxed);
            panic!("BlobSpecValidator must use bounded head + get_range, never full get()");
        }

        fn get_range(&self, id: &BlobId, _offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
            self.range_bytes_requested.fetch_add(len, Ordering::Relaxed);
            match self.mode {
                ErrorMode::IoOnHead => unreachable!("head fails first"),
                ErrorMode::DigestMismatchOnRange => Err(BlobError::DigestMismatch {
                    expected: id.digest,
                    actual: [0xFF; 32],
                }),
                ErrorMode::BlobIdMismatchOnRange => Err(BlobError::BlobIdMismatch {
                    expected: *id,
                    actual: BlobId::new(id.tag, [0xEE; 32]),
                }),
                ErrorMode::OversizedRefCountHeader => {
                    let mut hdr = Vec::with_capacity(ENVELOPE_HEADER_LEN);
                    hdr.extend_from_slice(&ENVELOPE_MAGIC);
                    hdr.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
                    hdr.extend_from_slice(&(IndexKind::Spec as u16).to_le_bytes());
                    hdr.extend_from_slice(&(MAX_SPEC_ENVELOPE_REFS + 1).to_le_bytes());
                    hdr.extend_from_slice(&0u32.to_le_bytes());
                    Ok(hdr)
                }
                ErrorMode::CorruptMagicHeader => Ok(b"BAD!000000000000".to_vec()),
            }
        }

        fn head(&self, _id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
            match self.mode {
                ErrorMode::IoOnHead => Err(BlobError::Io(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "permission denied",
                ))),
                ErrorMode::OversizedRefCountHeader => Ok(Some(BlobMeta {
                    // Pretend blob is 100 MiB to ensure validator never allocates it.
                    size: 100 * 1024 * 1024,
                    last_written_unix_ms: 0,
                    version_id: None,
                })),
                _ => Ok(Some(BlobMeta {
                    size: 64,
                    last_written_unix_ms: 0,
                    version_id: None,
                })),
            }
        }

        fn delete(&self, _id: &BlobId, _expected_version: Option<&str>) -> Result<bool, BlobError> {
            unimplemented!()
        }

        fn list(&self, _class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            unimplemented!()
        }
    }

    let spec_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x55; 32],
    );
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [0x22; 16],
        job_id: JobId::new(1, 7),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot { spec: spec_id },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };

    for mode in [
        ErrorMode::IoOnHead,
        ErrorMode::DigestMismatchOnRange,
        ErrorMode::BlobIdMismatchOnRange,
        ErrorMode::OversizedRefCountHeader,
        ErrorMode::CorruptMagicHeader,
    ] {
        let store = Arc::new(FaultyStore {
            mode,
            full_get_calls: AtomicUsize::new(0),
            range_bytes_requested: AtomicUsize::new(0),
        });
        let validator = BlobSpecValidator::new(Arc::clone(&store) as Arc<dyn BlobStore>);
        assert_eq!(
            validator.validate_spawn(&item),
            Err(RefusalReason::InvalidSpec),
            "non-NotFound error or malformed header must fail closed with InvalidSpec"
        );
        assert_eq!(store.full_get_calls.load(Ordering::Relaxed), 0);
        assert!(
            store.range_bytes_requested.load(Ordering::Relaxed) <= ENVELOPE_HEADER_LEN,
            "header inspection must stay strictly bounded"
        );
    }

    // Verify ReadOnlyLocalDirSpecValidator does not create subdirectories on a fresh dir,
    // accepts NotFound, rejects RVBS and corrupt/non-NotFound I/O errors.
    let pid = std::process::id();
    static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("rvisor-ro-spec-{pid}-{seq}"));
    std::fs::create_dir_all(&root).unwrap();
    struct CleanDir(PathBuf);
    impl Drop for CleanDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _clean = CleanDir(root.clone());

    let ro = ReadOnlyLocalDirSpecValidator::new(&root);
    // 1. Missing file returns Ok(()) WITHOUT creating `d/` or `i/` subdirectories.
    assert_eq!(ro.validate_spawn(&item), Ok(()));
    assert!(!root.join("i").exists());
    assert!(!root.join("d").exists());

    // 2. A directory at the blob path triggers a non-NotFound I/O error -> fails closed.
    let blob_path = root.join(format_key(&spec_id).unwrap());
    std::fs::create_dir_all(&blob_path).unwrap();
    assert_eq!(ro.validate_spawn(&item), Err(RefusalReason::InvalidSpec));
    std::fs::remove_dir(&blob_path).unwrap();

    // 3. Truncated / corrupt blob fails closed.
    std::fs::write(&blob_path, b"short").unwrap();
    assert_eq!(ro.validate_spawn(&item), Err(RefusalReason::InvalidSpec));

    // 4. Valid RVBS envelope fails closed with InvalidSpec.
    let mem = MemoryStore::new();
    let mut rvbs_payload = Vec::from(IMAGE_BUILD_SPEC_MAGIC);
    rvbs_payload.extend_from_slice(&[1, 0, 0, 0]);
    let rvbs_env = rvisor_blob::IndexEnvelope::new(IndexKind::Spec, vec![], rvbs_payload);
    let (rvbs_id, _) = mem.put_index(&rvbs_env).unwrap();
    let rvbs_path = root.join(format_key(&rvbs_id).unwrap());
    std::fs::write(&rvbs_path, rvbs_env.encode().unwrap()).unwrap();
    let mut rvbs_item = item;
    rvbs_item.source = SpawnSource::ColdBoot { spec: rvbs_id };
    assert_eq!(
        ro.validate_spawn(&rvbs_item),
        Err(RefusalReason::InvalidSpec)
    );
}
