#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    BuildCacheStore, CacheMountKey, CacheMountSpec, CacheSharing, CommandForm, ImageBase,
    ImageOverlay, ImageReader, ImageRecipe, IngestOptions, TargetPlatform, apply_overlay_to_image,
};
use rvisor_infra_registry::{ManifestRegistry, ManualClock, NamedImageEntry, NamedSnapshotEntry};
use rvisor_protocol::JobId;
use rvisor_worker::image_build::{
    ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, NamedRegistryBaseResolver, StepMount,
    StepSandbox, StepSandboxError, StepSandboxExit, StepSandboxRequest,
};
use tempfile::TempDir;

#[derive(Clone, Debug)]
enum SandboxBehavior {
    /// Read/write `cargo-index.txt` inside the mounted `/cache/cargo` directory and export
    /// `/out/build-result.txt` recording whether a prior cache entry was observed.
    ReadWriteCache { marker: String },
    /// Fail with non-zero exit status after observing the cache mount (tests lease release).
    FailAfterMount,
    /// Report `StepSandboxError::Cancelled` after observing the cache mount (tests lease release).
    CancelAfterMount,
}

struct RecordingCacheSandbox {
    shared_store: Arc<dyn BlobStore>,
    behavior: Mutex<SandboxBehavior>,
    observed_host_dirs: Mutex<Vec<PathBuf>>,
}

impl RecordingCacheSandbox {
    fn new(shared_store: Arc<dyn BlobStore>, behavior: SandboxBehavior) -> Self {
        Self {
            shared_store,
            behavior: Mutex::new(behavior),
            observed_host_dirs: Mutex::new(Vec::new()),
        }
    }

    fn set_behavior(&self, behavior: SandboxBehavior) {
        *self.behavior.lock().expect("behavior lock") = behavior;
    }

    fn observed_host_dirs(&self) -> Vec<PathBuf> {
        self.observed_host_dirs
            .lock()
            .expect("host dirs lock")
            .clone()
    }
}

impl StepSandbox for RecordingCacheSandbox {
    fn run(&self, request: &StepSandboxRequest<'_>) -> Result<StepSandboxExit, StepSandboxError> {
        let cache_mount = request
            .mounts
            .iter()
            .find_map(|m| match m {
                StepMount::Cache(c) if c.target == "/cache/cargo" => Some(c),
                _ => None,
            })
            .ok_or_else(|| {
                StepSandboxError::Failed("expected /cache/cargo mount in request.mounts".into())
            })?;

        self.observed_host_dirs
            .lock()
            .expect("host dirs lock")
            .push(cache_mount.host_dir.clone());

        let behavior = self.behavior.lock().expect("behavior lock").clone();
        match behavior {
            SandboxBehavior::FailAfterMount => {
                // Write an uncommitted file that must NOT be persisted on failure.
                let _ = fs::write(cache_mount.host_dir.join("failed.txt"), b"must-not-persist");
                Ok(StepSandboxExit {
                    status: 42,
                    image: None,
                    output_tail: "simulated step failure".into(),
                })
            }
            SandboxBehavior::CancelAfterMount => Err(StepSandboxError::Cancelled),
            SandboxBehavior::ReadWriteCache { marker } => {
                let cache_file = cache_mount.host_dir.join("cargo-index.txt");
                let prior = match fs::read_to_string(&cache_file) {
                    Ok(contents) => contents,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => "EMPTY".to_owned(),
                    Err(err) => {
                        return Err(StepSandboxError::Failed(format!(
                            "failed reading cache file: {err}"
                        )));
                    }
                };
                fs::write(&cache_file, format!("{prior}|{marker}")).map_err(|err| {
                    StepSandboxError::Failed(format!("failed writing cache file: {err}"))
                })?;

                let base_reader = ImageReader::load(self.shared_store.as_ref(), &request.image)
                    .map_err(|err| StepSandboxError::Failed(err.to_string()))?;
                let mut overlay = ImageOverlay::new();
                overlay
                    .write_file(
                        "/out/build-result.txt",
                        format!("prior={prior};marker={marker}").into_bytes(),
                    )
                    .map_err(|err| StepSandboxError::Failed(err.to_string()))?;
                let committed = apply_overlay_to_image(
                    self.shared_store.as_ref(),
                    Some(&base_reader),
                    &overlay,
                    &IngestOptions::default(),
                )
                .map_err(|err| StepSandboxError::Failed(err.to_string()))?;

                Ok(StepSandboxExit {
                    status: 0,
                    image: Some(committed.image_id),
                    output_tail: String::new(),
                })
            }
        }
    }
}

fn commit_image_with_file(store: &dyn BlobStore, path: &str, data: &[u8]) -> BlobId {
    let mut overlay = ImageOverlay::new();
    overlay
        .write_file(path, data.to_vec())
        .expect("write file to overlay");
    apply_overlay_to_image(store, None, &overlay, &IngestOptions::default())
        .expect("commit image")
        .image_id
}

fn read_image_file_string(store: &dyn BlobStore, image_id: &BlobId, path: &str) -> String {
    let reader = ImageReader::load(store, image_id).expect("load image");
    let ino = reader
        .resolve_path(path)
        .expect("resolve path")
        .unwrap_or_else(|| panic!("expected file {path} in image"));
    let bytes = reader.read_file(store, ino).expect("read file");
    String::from_utf8(bytes).expect("utf-8 file")
}

#[test]
fn multistage_recipe_persists_build_cache_isolates_tenants_and_releases_leases_on_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let shared_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
    let cache_store =
        Arc::new(BuildCacheStore::open(tmp.path().join("build-caches")).expect("open cache store"));
    let sandbox = Arc::new(RecordingCacheSandbox::new(
        Arc::clone(&shared_store),
        SandboxBehavior::ReadWriteCache {
            marker: "tenant-a-build-1".into(),
        },
    ));

    let runner = ImageBuildJobRunner::new(Arc::clone(&shared_store), ImageBuildConfig::new())
        .with_step_sandbox(Arc::clone(&sandbox) as Arc<dyn StepSandbox>)
        .with_cache_store(Arc::clone(&cache_store));

    let recipe = ImageRecipe::new()
        .stage("builder", ImageBase::Scratch)
        .run_cached(
            CommandForm::Exec(vec!["/bin/cargo".into(), "build".into()]),
            vec![
                CacheMountSpec::new("cargo-cache", "/cache/cargo")
                    .with_sharing(CacheSharing::Locked),
            ],
        )
        .stage("runtime", ImageBase::Scratch)
        .copy_from(
            "builder",
            ["/out/build-result.txt"],
            "/app/build-result.txt",
        );

    let tenant_a = 101;
    let tenant_b = 202;

    // 1. First build for Tenant A: cache starts empty, writes `EMPTY|tenant-a-build-1`.
    let out1 = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 1,
            },
            tenant_a,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("tenant A build 1 must succeed");
    assert_eq!(
        read_image_file_string(
            shared_store.as_ref(),
            &out1.final_image_id,
            "/app/build-result.txt"
        ),
        "prior=EMPTY;marker=tenant-a-build-1"
    );

    // 2. Second build for Tenant A: observes the cache file persisted by Build 1.
    sandbox.set_behavior(SandboxBehavior::ReadWriteCache {
        marker: "tenant-a-build-2".into(),
    });
    let out2 = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 2,
            },
            tenant_a,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("tenant A build 2 must succeed");
    assert_eq!(
        read_image_file_string(
            shared_store.as_ref(),
            &out2.final_image_id,
            "/app/build-result.txt"
        ),
        "prior=EMPTY|tenant-a-build-1;marker=tenant-a-build-2"
    );

    // 3. Tenant B with the same cache id (`cargo-cache`): gets a separate host directory and
    //    empty cache (strict tenant isolation).
    sandbox.set_behavior(SandboxBehavior::ReadWriteCache {
        marker: "tenant-b-build-1".into(),
    });
    let out_b = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 3,
            },
            tenant_b,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("tenant B build 1 must succeed");
    assert_eq!(
        read_image_file_string(
            shared_store.as_ref(),
            &out_b.final_image_id,
            "/app/build-result.txt"
        ),
        "prior=EMPTY;marker=tenant-b-build-1"
    );

    let dirs = sandbox.observed_host_dirs();
    assert_eq!(dirs.len(), 3);
    assert_ne!(
        dirs[0], dirs[2],
        "tenant A and tenant B must receive separate host cache directories"
    );
    assert_ne!(
        dirs[1], dirs[2],
        "tenant A and tenant B must receive separate host cache directories"
    );

    // 4. Step failure releases the Locked cache lease without persisting uncommitted files.
    sandbox.set_behavior(SandboxBehavior::FailAfterMount);
    let err = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 4,
            },
            tenant_a,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("failing step must fail build");
    assert!(matches!(err, ImageBuildError::Execution(_)));

    // 5. Step cancellation also releases the Locked cache lease cleanly.
    sandbox.set_behavior(SandboxBehavior::CancelAfterMount);
    let cancel_err = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 5,
            },
            tenant_a,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("cancelled step must return Cancelled");
    assert!(matches!(cancel_err, ImageBuildError::Cancelled));

    // Prove no lock is leaked by immediately acquiring the Locked key for Tenant A.
    let key = CacheMountKey::new(tenant_a, "cargo-cache", TargetPlatform::host_linux());
    let lease = cache_store
        .acquire(&key, CacheSharing::Locked, false)
        .expect("locked cache lease must be released after failure and cancellation");
    assert!(
        lease.base_blob().is_some(),
        "prior committed cache must remain intact after failed/cancelled steps"
    );
    drop(lease);
}

#[test]
fn resolves_tenant_named_image_and_named_snapshot_as_recipe_bases_with_isolation() {
    let tmp = TempDir::new().expect("tempdir");
    let shared_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
    let clock = Arc::new(ManualClock::new(50_000));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(tmp.path().join("registry"), clock)
            .expect("open manifest registry"),
    );

    let tenant_a = 11;
    let tenant_b = 22;

    let named_img_blob = commit_image_with_file(
        shared_store.as_ref(),
        "/etc/base-img.txt",
        b"tenant-a-named-image",
    );
    let named_snap_blob = commit_image_with_file(
        shared_store.as_ref(),
        "/var/snap-state.txt",
        b"tenant-a-named-snapshot",
    );

    registry
        .put_named_image(NamedImageEntry {
            tenant_id: tenant_a,
            name: "rust-toolchain".into(),
            image_blob: named_img_blob,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: Some("Tenant A Rust base".into()),
            labels: BTreeMap::new(),
        })
        .expect("register named image");
    registry
        .put_named_snapshot(NamedSnapshotEntry {
            tenant_id: tenant_a,
            name: "warm-deps".into(),
            manifest: named_snap_blob,
            snapshot_id: Some("snap-001".into()),
            created_unix_ms: 0,
            updated_unix_ms: 0,
            expires_unix_ms: Some(100_000),
            labels: BTreeMap::new(),
        })
        .expect("register named snapshot");

    // Multi-stage recipe using Tenant A's named image AND Tenant A's named snapshot as bases.
    let recipe = ImageRecipe::new()
        .stage("from-img", ImageBase::NamedImage("rust-toolchain".into()))
        .stage("from-snap", ImageBase::SnapshotName("warm-deps".into()))
        .copy_from("from-img", ["/etc/base-img.txt"], "/combined/base-img.txt");

    let runner_a = ImageBuildJobRunner::new(Arc::clone(&shared_store), ImageBuildConfig::new())
        .with_base_resolver(Arc::new(NamedRegistryBaseResolver::new(
            Arc::clone(&registry),
            tenant_a,
        )));

    let outcome_a = runner_a
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 10,
            },
            tenant_a,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("tenant A must resolve both named image and named snapshot bases");

    assert_eq!(
        read_image_file_string(
            shared_store.as_ref(),
            &outcome_a.final_image_id,
            "/combined/base-img.txt"
        ),
        "tenant-a-named-image"
    );
    assert_eq!(
        read_image_file_string(
            shared_store.as_ref(),
            &outcome_a.final_image_id,
            "/var/snap-state.txt"
        ),
        "tenant-a-named-snapshot"
    );

    // Tenant B MUST NOT be able to resolve Tenant A's named image or named snapshot.
    let runner_b = ImageBuildJobRunner::new(Arc::clone(&shared_store), ImageBuildConfig::new())
        .with_base_resolver(Arc::new(NamedRegistryBaseResolver::new(
            Arc::clone(&registry),
            tenant_b,
        )));

    let img_only_recipe =
        ImageRecipe::new().stage("s", ImageBase::NamedImage("rust-toolchain".into()));
    assert!(
        runner_b
            .execute_recipe(
                JobId {
                    shard: 0,
                    sequence: 11,
                },
                tenant_b,
                &img_only_recipe,
                None,
                Arc::new(AtomicBool::new(false)),
            )
            .is_err(),
        "tenant B must not resolve tenant A's named image"
    );

    let snap_only_recipe =
        ImageRecipe::new().stage("s", ImageBase::SnapshotName("warm-deps".into()));
    assert!(
        runner_b
            .execute_recipe(
                JobId {
                    shard: 0,
                    sequence: 12,
                },
                tenant_b,
                &snap_only_recipe,
                None,
                Arc::new(AtomicBool::new(false)),
            )
            .is_err(),
        "tenant B must not resolve tenant A's named snapshot"
    );
}

#[test]
fn cache_mount_fails_closed_when_build_cache_store_is_unconfigured() {
    let tmp = TempDir::new().expect("tempdir");
    let shared_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
    let sandbox = Arc::new(RecordingCacheSandbox::new(
        Arc::clone(&shared_store),
        SandboxBehavior::ReadWriteCache {
            marker: "should-never-run".into(),
        },
    ));

    // Deliberately omit `.with_cache_store(...)`.
    let runner = ImageBuildJobRunner::new(Arc::clone(&shared_store), ImageBuildConfig::new())
        .with_step_sandbox(Arc::clone(&sandbox) as Arc<dyn StepSandbox>);

    let recipe = ImageRecipe::new()
        .stage("builder", ImageBase::Scratch)
        .run_cached(
            CommandForm::Shell("echo hi".into()),
            vec![CacheMountSpec::new("cargo-cache", "/cache/cargo")],
        );

    let err = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 20,
            },
            1,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("RUN --mount=type=cache without BuildCacheStore must fail closed");

    match err {
        ImageBuildError::Execution(inner) => {
            let msg = inner.to_string();
            assert!(
                msg.contains("BuildCacheStore"),
                "expected error mentioning BuildCacheStore, got {msg:?}"
            );
        }
        other => panic!("expected Execution error, got {other:?}"),
    }
    assert!(
        sandbox.observed_host_dirs().is_empty(),
        "sandbox must not be invoked when BuildCacheStore is missing"
    );
}
