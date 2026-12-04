use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    BuildCacheStore, CacheMountKey, CacheSharing, CommandForm, ImageError, ImageOverlay,
    ImageReader, IngestOptions, RunStepContext, TargetPlatform, apply_overlay_to_image,
};
use tempfile::TempDir;

use super::mounts::{StepMount, StepMountSession};

fn commit_empty_image(store: &dyn BlobStore) -> (BlobId, ImageReader) {
    let committed =
        apply_overlay_to_image(store, None, &ImageOverlay::new(), &IngestOptions::default())
            .expect("commit empty image");
    (committed.image_id, committed.reader)
}

fn make_ctx<'a>(
    store: &'a dyn BlobStore,
    base_image_id: BlobId,
    base_reader: &'a ImageReader,
    command: &'a CommandForm,
    env: &'a BTreeMap<String, String>,
    mounts: &'a [String],
) -> RunStepContext<'a> {
    RunStepContext {
        stage_index: 0,
        step_index: 0,
        base_image_id,
        base_reader,
        store,
        command,
        workdir: "/",
        user: "root",
        shell: &[],
        env,
        heredocs: &[],
        mounts,
        network: None,
        security: None,
    }
}

#[test]
fn cache_mount_fails_closed_without_build_cache_store() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let (base_id, base_reader) = commit_empty_image(&store);
    let cmd = CommandForm::Shell("true".into());
    let env = BTreeMap::new();
    let mounts = vec!["type=cache,id=cargo,target=/cache/cargo".to_owned()];
    let ctx = make_ctx(&store, base_id, &base_reader, &cmd, &env, &mounts);

    let err = StepMountSession::prepare(&ctx, None, 1, "linux/amd64")
        .expect_err("cache mount without BuildCacheStore must fail closed");
    let msg = err.to_string();
    assert!(
        msg.contains("BuildCacheStore"),
        "expected error naming BuildCacheStore, got {msg:?}"
    );
}

#[test]
fn cache_mount_persists_across_sessions_and_isolates_tenants() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let cache_store = BuildCacheStore::open(tmp.path().join("cache")).expect("open cache store");
    let (base_id, base_reader) = commit_empty_image(&store);
    let cmd = CommandForm::Shell("true".into());
    let env = BTreeMap::new();
    let mounts = vec!["type=cache,id=cargo-cache,target=/cache/cargo".to_owned()];
    let ctx = make_ctx(&store, base_id, &base_reader, &cmd, &env, &mounts);

    // Build 1 (tenant 10): write a file into the provisioned cache host_dir and commit.
    let session1 = StepMountSession::prepare(&ctx, Some(&cache_store), 10, "linux/amd64")
        .expect("prepare session1");
    let host_dir_1 = match session1.mounts() {
        [StepMount::Cache(c)] => {
            assert_eq!(c.target, "/cache/cargo");
            assert_eq!(c.id, "cargo-cache");
            assert_eq!(c.sharing, CacheSharing::Shared);
            assert!(!c.read_only);
            c.host_dir.clone()
        }
        other => panic!("expected single cache mount, got {other:?}"),
    };
    fs::write(host_dir_1.join("artifact.txt"), b"compiled-v1").expect("write cache artifact");
    session1
        .commit(&store, &IngestOptions::default())
        .expect("commit session1");
    assert!(
        !host_dir_1.exists(),
        "staging directory must be removed on drop"
    );

    // Build 2 (tenant 10): materialized host_dir must contain the file written by Build 1.
    let session2 = StepMountSession::prepare(&ctx, Some(&cache_store), 10, "linux/amd64")
        .expect("prepare session2");
    let host_dir_2 = match session2.mounts() {
        [StepMount::Cache(c)] => c.host_dir.clone(),
        other => panic!("expected single cache mount, got {other:?}"),
    };
    assert_eq!(
        fs::read(host_dir_2.join("artifact.txt")).expect("read persisted cache file"),
        b"compiled-v1"
    );
    drop(session2);

    // Tenant 20 with the same cache id gets an isolated, empty directory.
    let session_other = StepMountSession::prepare(&ctx, Some(&cache_store), 20, "linux/amd64")
        .expect("prepare other tenant");
    let host_dir_other = match session_other.mounts() {
        [StepMount::Cache(c)] => c.host_dir.clone(),
        other => panic!("expected single cache mount, got {other:?}"),
    };
    assert_ne!(host_dir_other, host_dir_2);
    assert!(
        !host_dir_other.join("artifact.txt").exists(),
        "tenant 20 must not observe tenant 10's cache files"
    );
}

#[test]
fn locked_cache_lease_is_released_on_drop_without_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let cache_store = BuildCacheStore::in_memory();
    let (base_id, base_reader) = commit_empty_image(&store);
    let cmd = CommandForm::Shell("true".into());
    let env = BTreeMap::new();
    let mounts = vec!["type=cache,id=locked-cache,target=/cache,sharing=locked".to_owned()];
    let ctx = make_ctx(&store, base_id, &base_reader, &cmd, &env, &mounts);

    let session = StepMountSession::prepare(&ctx, Some(&cache_store), 7, "linux/arm64")
        .expect("acquire locked cache");
    let host_dir = match session.mounts() {
        [StepMount::Cache(c)] => {
            assert_eq!(c.sharing, CacheSharing::Locked);
            c.host_dir.clone()
        }
        other => panic!("expected locked cache mount, got {other:?}"),
    };
    fs::write(host_dir.join("uncommitted.txt"), b"discarded").expect("write uncommitted");
    // Drop without commit (simulating step failure / cancellation / panic).
    drop(session);

    // Subsequent locked acquire must succeed immediately without deadlocking and without
    // persisting the uncommitted file.
    let key = CacheMountKey::new(
        7,
        "locked-cache",
        TargetPlatform::parse("linux/arm64").unwrap(),
    );
    let lease = cache_store
        .acquire(&key, CacheSharing::Locked, false)
        .expect("re-acquire locked lease after drop");
    assert_eq!(lease.base_blob(), None);
}

#[test]
fn read_only_cache_mount_does_not_commit_mutations() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let cache_store = BuildCacheStore::in_memory();
    let (base_id, base_reader) = commit_empty_image(&store);
    let cmd = CommandForm::Shell("true".into());
    let env = BTreeMap::new();
    let mounts = vec!["type=cache,id=ro-cache,target=/cache,ro".to_owned()];
    let ctx = make_ctx(&store, base_id, &base_reader, &cmd, &env, &mounts);

    let session =
        StepMountSession::prepare(&ctx, Some(&cache_store), 9, "linux/amd64").expect("prepare ro");
    let host_dir = match session.mounts() {
        [StepMount::Cache(c)] => {
            assert!(c.read_only);
            c.host_dir.clone()
        }
        other => panic!("expected ro cache mount, got {other:?}"),
    };
    fs::write(host_dir.join("ignored.txt"), b"should-not-commit").expect("write");
    session
        .commit(&store, &IngestOptions::default())
        .expect("commit ro session should be a no-op");

    let key = CacheMountKey::new(9, "ro-cache", TargetPlatform::parse("linux/amd64").unwrap());
    assert_eq!(cache_store.get(&key), None);
}

#[test]
fn bind_and_tmpfs_mounts_resolve_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let (base_id, base_reader) = commit_empty_image(&store);
    let cmd = CommandForm::Shell("true".into());
    let env = BTreeMap::new();
    let mounts = vec![
        "type=bind,source=src,target=/mnt/src".to_owned(),
        "type=bind,from=builder,source=/out,target=/mnt/out,rw".to_owned(),
        "type=tmpfs,target=/tmp/scratch,size=64m".to_owned(),
    ];
    let ctx = make_ctx(&store, base_id, &base_reader, &cmd, &env, &mounts);
    let mut stage_bases = BTreeMap::new();
    stage_bases.insert("builder".to_owned(), base_id);

    let session = StepMountSession::prepare_with_context(
        &ctx,
        None,
        &store,
        1,
        "linux/amd64",
        Some(base_id),
        Some(&stage_bases),
    )
    .expect("prepare bind and tmpfs mounts without cache store");

    assert_eq!(session.mounts().len(), 3);
    match &session.mounts()[0] {
        StepMount::Bind(b) => {
            assert_eq!(b.target, "/mnt/src");
            assert_eq!(b.source, "src");
            assert_eq!(b.from, None);
            assert_eq!(b.source_image, Some(base_id));
            assert!(b.read_only);
        }
        other => panic!("expected bind mount 0, got {other:?}"),
    }
    match &session.mounts()[1] {
        StepMount::Bind(b) => {
            assert_eq!(b.target, "/mnt/out");
            assert_eq!(b.source, "/out");
            assert_eq!(b.from.as_deref(), Some("builder"));
            assert_eq!(b.source_image, Some(base_id));
            assert!(!b.read_only);
        }
        other => panic!("expected bind mount 1, got {other:?}"),
    }
    match &session.mounts()[2] {
        StepMount::Tmpfs(t) => {
            assert_eq!(t.target, "/tmp/scratch");
            assert_eq!(t.size_bytes, Some(64 * 1024 * 1024));
        }
        other => panic!("expected tmpfs mount 2, got {other:?}"),
    }
}

#[test]
fn duplicate_locked_cache_id_in_single_run_step_fails_closed_without_deadlock() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let (base_id, base_reader) = commit_empty_image(&store);
    let cache_store = Arc::new(BuildCacheStore::in_memory());
    let cmd = CommandForm::Shell("true".into());
    let env = BTreeMap::new();
    let mounts = vec![
        "type=cache,id=same-lock,target=/cache/a,sharing=locked".to_owned(),
        "type=cache,id=same-lock,target=/cache/b,sharing=locked".to_owned(),
    ];
    let ctx = make_ctx(&store, base_id, &base_reader, &cmd, &env, &mounts);

    let err = StepMountSession::prepare(&ctx, Some(&cache_store), 7, "linux/amd64")
        .expect_err("duplicate cache mount key in one step must fail closed");
    assert!(
        matches!(err, ImageError::BuildPlan(ref msg) if msg.contains("duplicate cache mount id")),
        "unexpected error: {err:?}"
    );
}

#[test]
fn concurrent_opposite_order_locked_cache_mounts_preserve_order_without_deadlock() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
    let (base_id, _) = commit_empty_image(store.as_ref());
    let cache_store = Arc::new(BuildCacheStore::in_memory());

    let run_pair = |first: &'static str, second: &'static str| {
        let store = Arc::clone(&store);
        let cache_store = Arc::clone(&cache_store);
        std::thread::spawn(move || {
            let base_reader = ImageReader::load(store.as_ref(), &base_id).expect("load base");
            let cmd = CommandForm::Shell("true".into());
            let env = BTreeMap::new();
            let mounts = vec![
                format!("type=cache,id={first},target=/cache/{first},sharing=locked"),
                format!("type=cache,id={second},target=/cache/{second},sharing=locked"),
            ];
            let ctx = make_ctx(store.as_ref(), base_id, &base_reader, &cmd, &env, &mounts);
            for _ in 0..8 {
                let session = StepMountSession::prepare(&ctx, Some(&cache_store), 3, "linux/amd64")
                    .expect("prepare locked pair");
                assert_eq!(session.mounts().len(), 2);
                match (&session.mounts()[0], &session.mounts()[1]) {
                    (StepMount::Cache(m0), StepMount::Cache(m1)) => {
                        assert_eq!(m0.id, first);
                        assert_eq!(m1.id, second);
                    }
                    other => panic!("expected two cache mounts, got {other:?}"),
                }
            }
        })
    };

    let t1 = run_pair("alpha", "beta");
    let t2 = run_pair("beta", "alpha");
    t1.join().expect("thread 1 completed without deadlock");
    t2.join().expect("thread 2 completed without deadlock");
}
