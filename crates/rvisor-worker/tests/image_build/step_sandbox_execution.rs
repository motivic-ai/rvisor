use std::collections::HashSet;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LocalDirStore};
use rvisor_image::{
    ImageBuildReceipt, ImageBuildSpec, ImageOverlay, ImageReader, IngestOptions,
    ingest_build_context,
};
use rvisor_worker::{
    ImageBuildConfig, ImageBuildJobRunner, StepNetwork, StepSandboxError, StepSandboxExit,
};

use crate::harness::{
    FakeStepSandbox, TempDir, build_base_image, commit_sandbox_overlay, dir_entries, test_job_id,
};

struct LayeredBlobStore<'a> {
    upper: LocalDirStore,
    lower: &'a dyn BlobStore,
}

impl BlobStore for LayeredBlobStore<'_> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.upper.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        match self.upper.get(id) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.lower.get(id),
            Err(err) => Err(err),
        }
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        match self.upper.get_range(id, offset, len) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.lower.get_range(id, offset, len),
            Err(err) => Err(err),
        }
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        match self.upper.head(id)? {
            Some(meta) => Ok(Some(meta)),
            None => self.lower.head(id),
        }
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.upper.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut out = self.upper.list(class)?;
        let seen: HashSet<BlobId> = out.iter().map(|(id, _)| *id).collect();
        for (id, meta) in self.lower.list(class)? {
            if !seen.contains(&id) {
                out.push((id, meta));
            }
        }
        Ok(out)
    }
}

#[test]
fn step_sandbox_request_mapping_shell_exec_workdir_env_and_root_users() {
    let tmp = TempDir::new("sandbox-req-map");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(&ctx_dir).expect("mkdir context");
    let dockerfile = r#"
FROM base:test
ARG BUILD_VER=default
ARG ONLY_ARG=from-arg
ENV APP=1
ENV APP0=2
ENV APP_ENV=prod
WORKDIR /work/sub
USER root:0
RUN echo shell-default
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
USER 0:root
RUN echo custom-shell
USER 0
RUN ["/usr/bin/env", "--flag", "arg1"]
"#;
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write Dockerfile");
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_build_arg("BUILD_VER", "42");
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let step_count = Arc::new(AtomicUsize::new(0));
    let step_count_cb = Arc::clone(&step_count);
    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(move |req, store| {
            let mut ov = ImageOverlay::new();
            let idx = step_count_cb.fetch_add(1, Ordering::SeqCst);
            ov.write_file(format!("/work/sub/step-{idx}.txt"), req.argv.join(" "))
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            let img = commit_sandbox_overlay(store, req.image, &ov)?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));

    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());
    let outcome = runner
        .execute_job(test_job_id(100), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("build with StepSandbox should succeed");

    let reqs = sandbox.requests();
    assert_eq!(reqs.len(), 3);

    assert!(reqs[0].export_blob_dir.is_none());
    assert!(ImageReader::load(shared.as_ref(), &reqs[0].image).is_ok());
    assert_eq!(reqs[0].network, StepNetwork::Default);
    assert_eq!(reqs[0].argv, vec!["/bin/sh", "-c", "echo shell-default"]);
    assert_eq!(reqs[0].cwd, "/work/sub");
    let env_keys: Vec<&str> = reqs[0]
        .env
        .iter()
        .map(|entry| entry.split_once('=').expect("KEY=VALUE").0)
        .collect();
    let mut sorted_keys = env_keys.clone();
    sorted_keys.sort();
    assert_eq!(env_keys, sorted_keys, "env must be sorted by key");
    assert!(reqs[0].env.contains(&"APP=1".to_owned()));
    assert!(reqs[0].env.contains(&"APP0=2".to_owned()));
    assert!(reqs[0].env.contains(&"APP_ENV=prod".to_owned()));
    assert!(reqs[0].env.contains(&"BASE_ENV=from-base".to_owned()));
    assert!(reqs[0].env.contains(&"BUILD_VER=42".to_owned()));
    assert!(reqs[0].env.contains(&"ONLY_ARG=from-arg".to_owned()));

    assert_eq!(
        reqs[1].argv,
        vec!["/bin/bash", "-euo", "pipefail", "-c", "echo custom-shell"]
    );
    assert_eq!(reqs[1].cwd, "/work/sub");

    assert_eq!(reqs[2].argv, vec!["/usr/bin/env", "--flag", "arg1"]);
    assert_eq!(reqs[2].cwd, "/work/sub");

    let final_reader =
        ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load final");
    for idx in 0..3 {
        assert!(
            final_reader
                .resolve_path(&format!("/work/sub/step-{idx}.txt"))
                .unwrap()
                .is_some(),
            "step {idx} artifact missing from final image"
        );
    }
}

#[test]
fn step_sandbox_isolated_step_store_export_blob_dir() {
    let tmp = TempDir::new("sandbox-export-dir");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let step_root = tmp.path().join("step-stores");
    fs::create_dir_all(&step_root).expect("mkdir step_root");
    let base_id = build_base_image(&shared, tmp.path());

    let ctx_dir = tmp.path().join("context");
    fs::create_dir_all(ctx_dir.join("src")).expect("mkdir context");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM base:test\nCOPY src/input.txt /app/input.txt\nRUN use-copied-file\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("src/input.txt"), b"from-copy-step").expect("write input.txt");

    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &IngestOptions::default())
        .expect("ingest context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let step_root_cb = step_root.clone();
    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(move |req, shared_store| {
            let export_dir = req
                .export_blob_dir
                .expect("export_blob_dir must be Some when step_store_root is set");
            assert!(
                export_dir.is_dir(),
                "export_blob_dir must exist during sandbox call: {}",
                export_dir.display()
            );
            assert!(
                export_dir.starts_with(&step_root_cb),
                "export_blob_dir {} must live under step_store_root {}",
                export_dir.display(),
                step_root_cb.display()
            );
            assert!(
                shared_store
                    .head(&req.image)
                    .expect("head shared store")
                    .is_none(),
                "COPY step image must exist only in isolated step store"
            );

            let step_store = LocalDirStore::open(export_dir)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            assert!(
                step_store
                    .head(&req.image)
                    .expect("head step store")
                    .is_some(),
                "COPY step image must be readable from export_blob_dir"
            );

            let layered = LayeredBlobStore {
                upper: step_store,
                lower: shared_store,
            };
            let reader = ImageReader::load(&layered, &req.image)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            let os_ino = reader
                .resolve_path("/etc/os-release")
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?
                .expect("/etc/os-release present in base image");
            let os_bytes = reader
                .read_file(&layered, os_ino)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            assert_eq!(os_bytes, b"NAME=rvisor-test-base\n");

            let copy_ino = reader
                .resolve_path("/app/input.txt")
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?
                .expect("/app/input.txt present from COPY step");
            let copy_bytes = reader
                .read_file(&layered, copy_ino)
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            assert_eq!(copy_bytes, b"from-copy-step");

            let mut ov = ImageOverlay::new();
            ov.write_file("/app/output.txt", b"processed:from-copy-step")
                .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            let img = commit_sandbox_overlay(&layered, req.image, &ov)?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));

    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_step_store_root(&step_root),
    )
    .with_step_sandbox(sandbox.clone());

    let outcome = runner
        .execute_job(test_job_id(105), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("isolated build with StepSandbox should succeed");

    let reqs = sandbox.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].export_blob_dir.is_some());
    assert!(
        dir_entries(&step_root).is_empty(),
        "per-build step store directory must be cleaned up after build"
    );

    let final_reader =
        ImageReader::load(shared.as_ref(), &outcome.final_image_id).expect("load final image");
    let out_ino = final_reader
        .resolve_path("/app/output.txt")
        .unwrap()
        .expect("/app/output.txt present");
    assert_eq!(
        final_reader.read_file(shared.as_ref(), out_ino).unwrap(),
        b"processed:from-copy-step"
    );
}

#[test]
fn step_sandbox_two_stage_build_cache_reuse_and_receipt() {
    let tmp = TempDir::new("sandbox-two-stage");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, store| {
            let cmd = req.argv.last().map(String::as_str).unwrap_or("");
            let mut ov = ImageOverlay::new();
            if cmd == "build-artifact" {
                ov.write_file("/out/artifact.txt", b"compiled-by-stage-0")
                    .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            } else if let Some(ver) = cmd.strip_prefix("finalize ") {
                ov.write_file("/app/version.txt", ver.as_bytes())
                    .map_err(|e| StepSandboxError::Failed(e.to_string()))?;
            } else {
                return Err(StepSandboxError::Failed(format!(
                    "unexpected command: {cmd:?}"
                )));
            }
            let img = commit_sandbox_overlay(store, req.image, &ov)?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let df_v1 = r#"
FROM base:test AS builder
RUN build-artifact

FROM base:test
COPY --from=builder /out/artifact.txt /app/artifact.txt
RUN finalize v1
"#;
    let ctx1_dir = tmp.path().join("ctx-v1");
    fs::create_dir_all(&ctx1_dir).expect("mkdir ctx1");
    fs::write(ctx1_dir.join("Dockerfile"), df_v1).expect("write df_v1");
    let ctx1 = ingest_build_context(shared.as_ref(), &ctx1_dir, &IngestOptions::default())
        .expect("ingest ctx1");

    // 1. Cold two-stage build: 3 misses (stage 0 RUN, stage 1 COPY --from, stage 1 RUN).
    let spec1 = ImageBuildSpec::new(ctx1.image_id).with_stage_base_blob("base:test", base_id);
    let (spec1_id, _) = spec1.store(shared.as_ref()).expect("store spec1");
    let out1 = runner
        .execute_job(test_job_id(300), spec1_id, Arc::new(AtomicBool::new(false)))
        .expect("cold two-stage build should succeed");

    assert_eq!(sandbox.requests().len(), 2);
    assert_eq!(out1.cache_hits, 0);
    assert_eq!(out1.cache_misses, 3);
    assert_eq!(out1.step_snapshots_written, 3);

    let reader1 = ImageReader::load(shared.as_ref(), &out1.final_image_id).expect("load final1");
    let art_ino = reader1
        .resolve_path("/app/artifact.txt")
        .unwrap()
        .expect("copied artifact present");
    assert_eq!(
        reader1.read_file(shared.as_ref(), art_ino).unwrap(),
        b"compiled-by-stage-0"
    );
    let ver_ino = reader1
        .resolve_path("/app/version.txt")
        .unwrap()
        .expect("version.txt present");
    assert_eq!(reader1.read_file(shared.as_ref(), ver_ino).unwrap(), b"v1");

    // Verify receipt from shared store.
    let env1 = shared
        .get_index(&out1.receipt_id)
        .expect("get receipt1 env");
    assert_eq!(
        env1.refs,
        vec![out1.final_image_id, out1.updated_cache_index]
    );
    let receipt1 =
        ImageBuildReceipt::load(shared.as_ref(), &out1.receipt_id).expect("load receipt1");
    assert_eq!(
        receipt1,
        ImageBuildReceipt {
            image: out1.final_image_id,
            build_index: out1.updated_cache_index,
            cache_hits: 0,
            cache_misses: 3,
            step_snapshots_written: 3,
        }
    );

    // 2. Unchanged rebuild chained through receipt1.build_index: 0 sandbox calls, 3 hits.
    sandbox.clear_requests();
    let spec2 = ImageBuildSpec::new(ctx1.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_cache_index(receipt1.build_index);
    let (spec2_id, _) = spec2.store(shared.as_ref()).expect("store spec2");
    let out2 = runner
        .execute_job(test_job_id(301), spec2_id, Arc::new(AtomicBool::new(false)))
        .expect("unchanged warm rebuild should succeed");

    assert!(sandbox.requests().is_empty());
    assert_eq!(out2.final_image_id, out1.final_image_id);
    assert_eq!(out2.cache_hits, 3);
    assert_eq!(out2.cache_misses, 0);
    assert_eq!(out2.step_snapshots_written, 0);

    let receipt2 =
        ImageBuildReceipt::load(shared.as_ref(), &out2.receipt_id).expect("load receipt2");
    assert_eq!(
        receipt2,
        ImageBuildReceipt {
            image: out2.final_image_id,
            build_index: out2.updated_cache_index,
            cache_hits: 3,
            cache_misses: 0,
            step_snapshots_written: 0,
        }
    );

    // 3. Edit only the last step's command, chained through receipt2.build_index:
    //    2 hits, 1 miss, sandbox called once.
    sandbox.clear_requests();
    let df_v2 = df_v1.replace("RUN finalize v1", "RUN finalize v2");
    let ctx2_dir = tmp.path().join("ctx-v2");
    fs::create_dir_all(&ctx2_dir).expect("mkdir ctx2");
    fs::write(ctx2_dir.join("Dockerfile"), df_v2).expect("write df_v2");
    let ctx2 = ingest_build_context(shared.as_ref(), &ctx2_dir, &IngestOptions::default())
        .expect("ingest ctx2");
    let spec3 = ImageBuildSpec::new(ctx2.image_id)
        .with_stage_base_blob("base:test", base_id)
        .with_cache_index(receipt2.build_index);
    let (spec3_id, _) = spec3.store(shared.as_ref()).expect("store spec3");
    let out3 = runner
        .execute_job(test_job_id(302), spec3_id, Arc::new(AtomicBool::new(false)))
        .expect("edited last step rebuild should succeed");

    let reqs3 = sandbox.requests();
    assert_eq!(reqs3.len(), 1);
    assert_eq!(reqs3[0].argv, vec!["/bin/sh", "-c", "finalize v2"]);
    assert_eq!(out3.cache_hits, 2);
    assert_eq!(out3.cache_misses, 1);
    assert_eq!(out3.step_snapshots_written, 1);

    let reader3 = ImageReader::load(shared.as_ref(), &out3.final_image_id).expect("load final3");
    let art3_ino = reader3.resolve_path("/app/artifact.txt").unwrap().unwrap();
    assert_eq!(
        reader3.read_file(shared.as_ref(), art3_ino).unwrap(),
        b"compiled-by-stage-0"
    );
    let ver3_ino = reader3.resolve_path("/app/version.txt").unwrap().unwrap();
    assert_eq!(reader3.read_file(shared.as_ref(), ver3_ino).unwrap(), b"v2");

    let env3 = shared
        .get_index(&out3.receipt_id)
        .expect("get receipt3 env");
    assert_eq!(
        env3.refs,
        vec![out3.final_image_id, out3.updated_cache_index]
    );
    let receipt3 =
        ImageBuildReceipt::load(shared.as_ref(), &out3.receipt_id).expect("load receipt3");
    assert_eq!(
        receipt3,
        ImageBuildReceipt {
            image: out3.final_image_id,
            build_index: out3.updated_cache_index,
            cache_hits: 2,
            cache_misses: 1,
            step_snapshots_written: 1,
        }
    );
}
