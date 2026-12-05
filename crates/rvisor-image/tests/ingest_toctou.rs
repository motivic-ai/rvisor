#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::sync::Mutex;

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LocalDirStore};
use rvisor_image::{ImageConfig, ImageError, ImageReader, IngestOptions, ingest_dir};

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rv-img-toctou-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

/// Wrapper store that fires a one-shot hook the first time a blob of `trigger_len` bytes is put.
struct HookOnPut {
    inner: LocalDirStore,
    trigger_len: usize,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookOnPut {
    fn new(inner: LocalDirStore, trigger_len: usize, hook: impl FnOnce() + Send + 'static) -> Self {
        Self {
            inner,
            trigger_len,
            hook: Mutex::new(Some(Box::new(hook))),
        }
    }
}

impl BlobStore for HookOnPut {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if data.len() == self.trigger_len
            && let Some(hook) = self.hook.lock().unwrap().take()
        {
            hook();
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
fn moved_symlink_on_source_path_during_walk_stays_pinned_to_original_tree() {
    let tmp = temp_dir("moved-parent-link");
    let orig = tmp.path().join("orig");
    let decoy = tmp.path().join("decoy");
    fs::create_dir_all(orig.join("z")).unwrap();
    fs::create_dir_all(decoy.join("z")).unwrap();
    // 65,537 bytes exceeds DEFAULT_SMALL_FILE_THRESHOLD (64 KiB) so `a` triggers `store.put`
    // mid-walk before `z/` is visited.
    fs::write(orig.join("a"), vec![0x11; 65_537]).unwrap();
    fs::write(orig.join("z/payload"), b"original-tree").unwrap();
    fs::write(decoy.join("z/payload"), b"decoy-tree").unwrap();

    let parent_link = tmp.path().join("src-link");
    symlink(&orig, &parent_link).unwrap();

    let link_for_hook = parent_link.clone();
    let decoy_for_hook = decoy.clone();
    let tmp_swap = tmp.path().join("src-link.new");
    let store = HookOnPut::new(
        LocalDirStore::open(tmp.path().join("store")).unwrap(),
        65_537,
        move || {
            symlink(&decoy_for_hook, &tmp_swap).unwrap();
            fs::rename(&tmp_swap, &link_for_hook).unwrap();
        },
    );

    let res = ingest_dir(
        &store,
        &parent_link,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("ingest_dir must finish walking the pinned original directory");

    let reader = ImageReader::load(&store, &res.image_id).unwrap();
    let ino = reader.resolve_path("/z/payload").unwrap().unwrap();
    assert_eq!(
        reader.read_file(&store, ino).unwrap(),
        b"original-tree",
        "walk must stay pinned to the directory opened at start even after parent symlink retargets"
    );
}

#[test]
fn swapped_subdir_to_symlink_mid_walk_is_not_followed() {
    let tmp = temp_dir("swapped-subdir");
    let orig = tmp.path().join("orig");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(orig.join("z")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(orig.join("a"), vec![0x22; 65_537]).unwrap();
    fs::write(orig.join("z/in_orig"), b"orig").unwrap();
    fs::write(outside.join("secret"), b"must-not-read").unwrap();

    let z_path = orig.join("z");
    let z_backup = tmp.path().join("z-moved");
    let outside_for_hook = outside.clone();
    let store = HookOnPut::new(
        LocalDirStore::open(tmp.path().join("store")).unwrap(),
        65_537,
        move || {
            fs::rename(&z_path, &z_backup).unwrap();
            symlink(&outside_for_hook, &z_path).unwrap();
        },
    );

    let res = ingest_dir(
        &store,
        &orig,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("swapped subdir recorded as symlink without traversing outside");

    let reader = ImageReader::load(&store, &res.image_id).unwrap();
    let z_ino = reader.resolve_path("/z").unwrap().unwrap();
    assert_eq!(
        reader.getattr(z_ino).unwrap().kind,
        rvisor_image::InodeKind::Symlink
    );
    assert!(
        reader.resolve_path("/z/secret").unwrap().is_none(),
        "must never follow symlinked subdir into outside tree"
    );
}

#[test]
fn deep_nested_tree_with_siblings_succeeds_under_bounded_dir_fds() {
    let tmp = temp_dir("deep-bounded-fds");
    let root = tmp.path().join("src");
    fs::create_dir(&root).unwrap();

    // 80 levels deep (exceeding MAX_OPEN_DIR_FDS = 64) with a trailing sibling `z.txt` at every
    // level so ancestor frames still have remaining entries and exercise fd eviction + fd-relative
    // reopening with `(dev, ino)` verification.
    let depth = 80usize;
    let mut cur = root.clone();
    for level in 0..depth {
        let next = cur.join("a");
        fs::create_dir(&next).unwrap();
        fs::write(cur.join("z.txt"), format!("level-{level}")).unwrap();
        cur = next;
    }
    fs::write(cur.join("leaf.txt"), b"bottom").unwrap();

    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let res = ingest_dir(
        &store,
        &root,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("deep walk with bounded open dir fds must succeed");

    let reader = ImageReader::load(&store, &res.image_id).unwrap();
    let leaf_path = format!("{}/leaf.txt", "/a".repeat(depth));
    let leaf_ino = reader.resolve_path(&leaf_path).unwrap().unwrap();
    assert_eq!(reader.read_file(&store, leaf_ino).unwrap(), b"bottom");

    let top_sibling = reader.resolve_path("/z.txt").unwrap().unwrap();
    assert_eq!(reader.read_file(&store, top_sibling).unwrap(), b"level-0");

    let mid_sibling_path = format!("{}/z.txt", "/a".repeat(depth / 2));
    let mid_sibling = reader.resolve_path(&mid_sibling_path).unwrap().unwrap();
    assert_eq!(
        reader.read_file(&store, mid_sibling).unwrap(),
        format!("level-{}", depth / 2).as_bytes()
    );
}

#[test]
fn excluded_store_and_spool_dirs_detected_by_dev_ino() {
    let tmp = temp_dir("dev-ino-exclude");
    let src = tmp.path().join("src");
    let nested_store_dir = src.join("sub/store_d");
    fs::create_dir_all(&nested_store_dir).unwrap();
    fs::write(src.join("a"), b"hello").unwrap();

    let meta = fs::metadata(&nested_store_dir).unwrap();
    let excluded_id = (meta.dev(), meta.ino());

    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    let opts = IngestOptions::default().with_excluded_dir_ids([excluded_id]);
    let err = ingest_dir(&store, &src, ImageConfig::default(), &opts).unwrap_err();
    assert!(
        matches!(err, ImageError::InvalidPath(_)),
        "expected InvalidPath for excluded subdir by (dev, ino), got: {err:?}"
    );

    // Root itself matching an excluded `(dev, ino)` is also rejected.
    let root_meta = fs::metadata(&src).unwrap();
    let opts_root =
        IngestOptions::default().with_excluded_dir_ids([(root_meta.dev(), root_meta.ino())]);
    let err_root = ingest_dir(&store, &src, ImageConfig::default(), &opts_root).unwrap_err();
    assert!(
        matches!(err_root, ImageError::InvalidPath(_)),
        "expected InvalidPath for excluded root by (dev, ino), got: {err_root:?}"
    );

    // Spool dir reached through a symlink alias pointing inside `src` is rejected by `(dev, ino)`.
    let alias = tmp.path().join("spool-alias");
    symlink(&nested_store_dir, &alias).unwrap();
    let spool_opts = IngestOptions::default()
        .with_spool_dir(&alias)
        .with_small_file_memory_budget(0);
    let err_spool = ingest_dir(&store, &src, ImageConfig::default(), &spool_opts).unwrap_err();
    assert!(
        matches!(err_spool, ImageError::InvalidPath(_)),
        "expected InvalidPath for symlinked spool inside source, got: {err_spool:?}"
    );
}

#[test]
fn spool_dir_moved_after_spill_leaves_zero_files_and_prevents_reentry() {
    let tmp = temp_dir("spool-pinned");
    let src = tmp.path().join("src");
    let sub = src.join("sub");
    let spool = tmp.path().join("spool");
    let spool_moved = sub.join("moved_spool");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir(&spool).unwrap();

    // `a` spills first (small_file_memory_budget = 0), pinning `spool`'s `(dev, ino)` into
    // `excluded_dir_ids` and creating+unlinking the anonymous spool file via `spool_fd`.
    // `b` (65,537 bytes) then triggers `HookOnPut`, which moves `spool` INTO `src/sub/moved_spool`
    // before `sub/` is opened and enumerated. When the walk descends into `sub/`, it must reject
    // `moved_spool` by `(dev, ino)`!
    fs::write(src.join("a"), b"small-spilled").unwrap();
    fs::write(src.join("b"), vec![0x33; 65_537]).unwrap();

    let spool_for_hook = spool.clone();
    let moved_for_hook = spool_moved.clone();
    let store = HookOnPut::new(
        LocalDirStore::open(tmp.path().join("store")).unwrap(),
        65_537,
        move || {
            fs::rename(&spool_for_hook, &moved_for_hook).unwrap();
        },
    );

    let opts = IngestOptions::default()
        .with_spool_dir(&spool)
        .with_small_file_memory_budget(0);
    let err = ingest_dir(&store, &src, ImageConfig::default(), &opts).unwrap_err();
    assert!(
        matches!(err, ImageError::InvalidPath(_)),
        "expected InvalidPath when spool dir is moved into source mid-walk, got: {err:?}"
    );
    assert_eq!(
        fs::read_dir(&spool_moved).unwrap().count(),
        0,
        "unlinked anonymous spool must leave zero files behind"
    );
}

#[test]
fn spool_file_created_and_unlinked_cleanly_even_when_dir_renamed_outside_source() {
    let tmp = temp_dir("spool-rename-outside");
    let src = tmp.path().join("src");
    let spool = tmp.path().join("spool");
    let spool_renamed = tmp.path().join("spool-renamed");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&spool).unwrap();

    fs::write(src.join("a"), b"first-small").unwrap();
    fs::write(src.join("b"), vec![0x44; 65_537]).unwrap();
    fs::write(src.join("c"), b"second-small").unwrap();

    let spool_for_hook = spool.clone();
    let renamed_for_hook = spool_renamed.clone();
    let store = HookOnPut::new(
        LocalDirStore::open(tmp.path().join("store")).unwrap(),
        65_537,
        move || {
            fs::rename(&spool_for_hook, &renamed_for_hook).unwrap();
        },
    );

    let opts = IngestOptions::default()
        .with_spool_dir(&spool)
        .with_small_file_memory_budget(0);
    let res = ingest_dir(&store, &src, ImageConfig::default(), &opts)
        .expect("spool remains open and valid even if spool directory path is renamed");

    let reader = ImageReader::load(&store, &res.image_id).unwrap();
    for (path, expected) in [("/a", b"first-small".as_slice()), ("/c", b"second-small")] {
        let ino = reader.resolve_path(path).unwrap().unwrap();
        assert_eq!(reader.read_file(&store, ino).unwrap(), expected);
    }
    assert!(
        Path::new(&spool_renamed).is_dir(),
        "renamed spool dir exists"
    );
    assert_eq!(
        fs::read_dir(&spool_renamed).unwrap().count(),
        0,
        "anonymous spool must leave zero files behind"
    );
}
