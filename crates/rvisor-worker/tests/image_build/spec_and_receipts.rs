use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, ColdBootSpec, IndexEnvelope, IndexKind,
    LocalDirStore, hash_index,
};
use rvisor_image::{
    IMAGE_BUILD_SPEC_MAGIC, ImageBuildReceipt, ImageBuildSpec, ImageError, ImageReader,
    IngestOptions, ingest_build_context,
};
use rvisor_protocol::ExitReason;
use rvisor_worker::{
    ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, ImageBuildStats,
    MAX_IMAGE_BUILD_SPEC_BYTES,
};

use crate::harness::{
    TempDir, build_base_image, dir_entries, make_spec_for_dockerfile, test_job_id,
};

#[test]
fn non_rvbs_and_invalid_spec_blobs_fail_closed() {
    let tmp = TempDir::new("invalid-specs");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    );

    // 1. Data blob (not an IndexEnvelope at all).
    let (data_blob_id, _) = shared.put_data(b"plain-data-blob").expect("put data");
    let err_data = runner
        .execute_job(
            test_job_id(40),
            data_blob_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("data blob must be rejected");
    assert!(matches!(err_data, ImageBuildError::InvalidSpec(_)));
    assert_eq!(err_data.exit_reason(), ExitReason::Failed);

    // 2. ColdBootSpec (IndexKind::Spec, but NOT RVBS magic).
    let base_id = build_base_image(&shared, tmp.path());
    let cold_boot = ColdBootSpec {
        image: base_id,
        argv: vec!["/bin/true".into()],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (cold_boot_id, _) = shared
        .put_index(&cold_boot.to_envelope().expect("encode cold boot spec"))
        .expect("put cold boot spec");
    let err_cold = runner
        .execute_job(
            test_job_id(41),
            cold_boot_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("ColdBootSpec must be rejected");
    assert!(matches!(err_cold, ImageBuildError::InvalidSpec(_)));

    // 3. ImageIndex blob (IndexKind::ImageIndex, not IndexKind::Spec).
    let err_img = runner
        .execute_job(test_job_id(42), base_id, Arc::new(AtomicBool::new(false)))
        .expect_err("ImageIndex must be rejected");
    assert!(matches!(err_img, ImageBuildError::InvalidSpec(_)));

    // 4. Missing/nonexistent BlobId.
    let missing_id = hash_index(b"nonexistent-spec-blob");
    let err_missing = runner
        .execute_job(
            test_job_id(43),
            missing_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("missing blob must be rejected");
    assert!(matches!(err_missing, ImageBuildError::InvalidSpec(_)));

    // 5. Truncated RVBS payload inside IndexKind::Spec.
    let truncated_env =
        IndexEnvelope::new(IndexKind::Spec, Vec::new(), IMAGE_BUILD_SPEC_MAGIC.to_vec());
    let (truncated_id, _) = shared.put_index(&truncated_env).expect("put truncated");
    let err_trunc = runner
        .execute_job(
            test_job_id(44),
            truncated_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("truncated RVBS must be rejected");
    assert!(matches!(err_trunc, ImageBuildError::InvalidSpec(_)));

    assert!(
        dir_entries(&step_root).is_empty(),
        "invalid specs must never leave behind step store directories"
    );
    assert_eq!(
        runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 5,
            cancelled: 0,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );
}

#[test]
fn default_runner_allows_metadata_and_copy_only_builds_and_rejects_run() {
    let tmp = TempDir::new("default-reject-run");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    // Build 1: metadata + COPY only (no RUN) succeeds with default RejectRunStepRunner.
    let ctx_dir = tmp.path().join("ctx-copy");
    fs::create_dir_all(&ctx_dir).expect("mkdir");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM base:test\nWORKDIR /app\nCOPY hello.txt /app/hello.txt\nENV GREETING=hi\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("hello.txt"), b"copy-only").expect("write hello.txt");

    let ctx =
        ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default()).expect("ingest");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store");

    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default());
    let outcome = runner
        .execute_job(test_job_id(50), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("COPY/metadata-only build should succeed without StepRunner");
    let reader = ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load");
    let ino = reader
        .resolve_path("/app/hello.txt")
        .unwrap()
        .expect("file");
    assert_eq!(
        reader.read_file(shared.as_ref(), ino).unwrap(),
        b"copy-only"
    );

    // Build 2: uncached RUN step fails cleanly when no StepRunner is attached.
    let ctx_run = tmp.path().join("ctx-run");
    fs::create_dir_all(&ctx_run).expect("mkdir");
    fs::write(
        ctx_run.join("Dockerfile"),
        "FROM base:test\nRUN [\"/bin/echo\", \"hi\"]\n",
    )
    .expect("write Dockerfile");
    let ctx2 =
        ingest_build_context(shared.as_ref(), &ctx_run, &IngestOptions::default()).expect("ingest");
    let spec2 = ImageBuildSpec::new(ctx2.image_id).with_stage_base_blob("base:test", base_id);
    let (spec2_id, _) = spec2.store(shared.as_ref()).expect("store");

    let err = runner
        .execute_job(test_job_id(51), spec2_id, Arc::new(AtomicBool::new(false)))
        .expect_err("RUN without StepRunner must fail");
    assert!(matches!(
        err,
        ImageBuildError::Execution(ImageError::BuildPlan(_))
    ));
    assert_eq!(runner.stats().succeeded, 1);
    assert_eq!(runner.stats().failed, 1);
}

/// Wrapper around a [`BlobStore`] that counts `get` / `get_range` calls so tests
/// can prove oversized specs are rejected from `head` before any body read.
struct CountingGetStore<S> {
    inner: S,
    get_calls: AtomicUsize,
}

impl<S> CountingGetStore<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            get_calls: AtomicUsize::new(0),
        }
    }

    fn get_calls(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }
}

impl<S: BlobStore> BlobStore for CountingGetStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn oversized_spec_blob_rejected_before_read() {
    let tmp = TempDir::new("oversized-spec");
    let raw_store = LocalDirStore::open(tmp.path().join("shared")).expect("open shared");
    let shared = Arc::new(CountingGetStore::new(raw_store));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");

    // Store an index blob strictly larger than MAX_IMAGE_BUILD_SPEC_BYTES.
    let mut payload = Vec::with_capacity(MAX_IMAGE_BUILD_SPEC_BYTES as usize + 64);
    payload.extend_from_slice(&IMAGE_BUILD_SPEC_MAGIC);
    payload.resize(MAX_IMAGE_BUILD_SPEC_BYTES as usize + 1, b'A');
    let oversized_env = IndexEnvelope::new(IndexKind::Spec, Vec::new(), payload);
    let (oversized_id, meta) = shared
        .put_index(&oversized_env)
        .expect("put oversized spec blob");
    assert!(
        meta.size > MAX_IMAGE_BUILD_SPEC_BYTES,
        "encoded envelope size {} must exceed cap {}",
        meta.size,
        MAX_IMAGE_BUILD_SPEC_BYTES
    );

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    );
    let err = runner
        .execute_job(
            test_job_id(60),
            oversized_id,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("oversized spec blob must be rejected");

    assert!(matches!(err, ImageBuildError::InvalidSpec(_)));
    assert_eq!(err.exit_reason(), ExitReason::Failed);
    assert_eq!(
        shared.get_calls(),
        0,
        "oversized spec blob must be rejected via head() before reading body"
    );
    assert_eq!(runner.stats().failed, 1);
    assert!(dir_entries(&step_root).is_empty());
}

struct FailReceiptPutStore<S> {
    inner: S,
}

impl<S: BlobStore> BlobStore for FailReceiptPutStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if id.tag.class() == BlobClass::Index
            && let Ok(env) = IndexEnvelope::decode(data)
            && ImageBuildReceipt::is_image_build_receipt(&env)
        {
            return Err(BlobError::Io(std::io::Error::other(
                "simulated receipt store failure",
            )));
        }
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn receipt_write_failure_fails_build_and_counts_failed() {
    let tmp = TempDir::new("receipt-write-fail");
    let raw = LocalDirStore::open(tmp.path().join("shared")).expect("open shared");
    let base_id = build_base_image(&raw, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &raw,
        &tmp.path().join("ctx"),
        "FROM base:test\nENV OK=1\n",
        base_id,
    );

    let failing_store = Arc::new(FailReceiptPutStore { inner: raw });
    let runner = ImageBuildJobRunner::new(failing_store, ImageBuildConfig::default());
    let err = runner
        .execute_job(test_job_id(410), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("receipt write failure must fail the build");
    assert!(matches!(
        err,
        ImageBuildError::Execution(ImageError::Blob(_))
    ));
    assert_eq!(runner.stats().failed, 1);
    assert_eq!(runner.stats().succeeded, 0);
}
