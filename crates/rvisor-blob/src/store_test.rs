use std::cell::RefCell;
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::*;

thread_local! {
    static AFTER_VERSION_CHECK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(super) fn after_version_check() {
    if let Some(hook) = AFTER_VERSION_CHECK.with(|h| h.borrow_mut().take()) {
        hook();
    }
}

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rv-bs-{tag}-"))
        .tempdir()
        .unwrap()
}

#[test]
#[cfg(unix)]
fn a_blob_path_that_is_not_a_regular_file_is_refused_without_waiting() {
    let dir = temp_dir("kind");
    let store = Arc::new(LocalDirStore::open(dir.path()).unwrap());
    let data = b"a blob";
    let id = hash_data(data);
    store.put(&id, data).unwrap();
    let path = store.blob_path(&id).unwrap();
    let key = format_key(&id).unwrap();
    let names_key = |res: Result<(), BlobError>, kind: ErrorKind| {
        matches!(res, Err(BlobError::Io(err))
                if err.to_string().contains(&key) && err.kind() == kind)
    };

    fs::remove_file(&path).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap();
    assert!(made.success());
    let (done_tx, done_rx) = mpsc::channel();
    let reader = {
        let store = Arc::clone(&store);
        thread::spawn(move || {
            let got = [
                store.get(&id).map(drop),
                store.get_range(&id, 0, 1).map(drop),
                store.get_range_into(&id, 0, &mut [0]),
                store.open_file(&id).map(drop),
            ];
            let _ = done_tx.send(());
            got
        })
    };
    // A reader that panicked hangs up and is joined below; one held in an open is left
    // behind when the assertion fails.
    let waited = matches!(
        done_rx.recv_timeout(Duration::from_secs(20)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(!waited, "a read waited on a FIFO");
    let got = reader.join().unwrap();
    assert!(
        got.into_iter()
            .all(|res| names_key(res, ErrorKind::InvalidInput))
    );

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(names_key(store.get(&id).map(drop), ErrorKind::InvalidInput));

    // A socket cannot be opened; the error is the system's, with the key. It is bound
    // under a short name, since a socket's path has a small limit.
    fs::remove_dir(&path).unwrap();
    let short = dir.path().join("s");
    let _socket = std::os::unix::net::UnixListener::bind(&short).unwrap();
    fs::rename(&short, &path).unwrap();
    let system = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
        .unwrap_err()
        .kind();
    assert!(names_key(store.get(&id).map(drop), system));
    assert!(names_key(store.get_range(&id, 0, 1).map(drop), system));
}

#[test]
fn conditional_delete_is_atomic_against_put_from_another_instance() {
    let dir = temp_dir("cond-delete");
    let collector = LocalDirStore::open(dir.path()).unwrap();
    let writer = Arc::new(LocalDirStore::open(dir.path()).unwrap());
    let data: &'static [u8] = b"re-put after the sweep judged the old copy dead";
    let id = hash_data(data);
    let judged = collector.put(&id, data).unwrap().version_id.unwrap();

    let put_slot: Arc<Mutex<Option<JoinHandle<BlobMeta>>>> = Arc::default();
    let slot = Arc::clone(&put_slot);
    AFTER_VERSION_CHECK.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            let (done_tx, done_rx) = mpsc::channel();
            let handle = thread::spawn(move || {
                let meta = writer.put(&id, data).unwrap();
                let _ = done_tx.send(());
                meta
            });
            // On a store whose delete is atomic the put waits for the delete; give a
            // non-atomic one time to land its rename in the window.
            let _ = done_rx.recv_timeout(Duration::from_millis(300));
            *slot.lock().unwrap() = Some(handle);
        }));
    });

    assert!(collector.delete(&id, Some(&judged)).unwrap());
    let put_meta = put_slot.lock().unwrap().take().unwrap().join().unwrap();
    let present = collector.head(&id).unwrap();
    assert_eq!(
        present.and_then(|m| m.version_id),
        put_meta.version_id,
        "a put that returned OK was deleted by a delete conditioned on the older copy"
    );
    assert_eq!(collector.get(&id).unwrap(), data);
}

#[test]
fn store_leaf_manifest_persists_verified_sidecar_on_local_dir_store() {
    let dir = temp_dir("store-leaf-manifest");
    let store = LocalDirStore::open(dir.path()).unwrap();
    let data = vec![0xab; 2 * DEFAULT_LEAF_SIZE as usize + 17];
    let (id, manifest) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();

    // Store only the sidecar via the BlobStore trait method (without putting the blob),
    // proving get_leaf_manifest reads the persisted sidecar rather than hashing the blob.
    BlobStore::store_leaf_manifest(&store, &id, &manifest).unwrap();
    assert!(store.leaf_manifest_path(&id).unwrap().is_file());
    let loaded = store.get_leaf_manifest(&id).unwrap();
    assert_eq!(loaded, manifest);
    loaded.verify_id(&id).unwrap();

    let wrong_id = hash_data(b"mismatched");
    assert!(matches!(
        BlobStore::store_leaf_manifest(&store, &wrong_id, &manifest),
        Err(BlobError::BlobIdMismatch { .. })
    ));

    let concrete = Arc::new(LocalDirStore::open(dir.path().join("dyn")).unwrap());
    let dyn_store: Arc<dyn BlobStore> = Arc::clone(&concrete) as Arc<dyn BlobStore>;
    dyn_store.store_leaf_manifest(&id, &manifest).unwrap();
    assert!(concrete.leaf_manifest_path(&id).unwrap().is_file());
    assert_eq!(concrete.get_leaf_manifest(&id).unwrap(), manifest);
}

#[test]
fn store_leaf_manifest_persists_verified_sidecar_on_memory_store_and_dyn_arc() {
    let mem = Arc::new(crate::tiered::MemoryStore::new());
    let data = vec![0xcd; 3 * DEFAULT_LEAF_SIZE as usize];
    let (id, manifest) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();

    assert!(matches!(
        mem.get_leaf_manifest(&id),
        Err(BlobError::NotFound(_))
    ));

    let dyn_store: Arc<dyn BlobStore> = Arc::clone(&mem) as Arc<dyn BlobStore>;
    dyn_store.store_leaf_manifest(&id, &manifest).unwrap();
    let loaded = mem.get_leaf_manifest(&id).unwrap();
    assert_eq!(loaded, manifest);
    loaded.verify_id(&id).unwrap();

    let boxed: Box<dyn BlobStore> = Box::new(Arc::clone(&mem));
    let data2 = vec![0xef; DEFAULT_LEAF_SIZE as usize + 1];
    let (id2, manifest2) =
        LeafManifest::compute(BlobClass::Data, &data2, DEFAULT_LEAF_SIZE).unwrap();
    boxed.store_leaf_manifest(&id2, &manifest2).unwrap();
    assert_eq!(mem.get_leaf_manifest(&id2).unwrap(), manifest2);
}

#[test]
#[cfg(unix)]
fn acquire_stripe_lock_rejects_symlinks_directories_and_fifos() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("stripe-lock-hardening");
    let store = LocalDirStore::open(dir.path()).unwrap();
    let id = hash_data(b"stripe lock test payload");
    let lock_path = store.stripe_lock_path(&id);

    // 1. Dangling symlink: rejected via O_NOFOLLOW (ELOOP) and target must not be created.
    let dangling_target = dir.path().join("outside-dangling");
    symlink(&dangling_target, &lock_path).unwrap();
    let err = acquire_stripe_lock(&lock_path).unwrap_err();
    assert!(
        matches!(
            &err,
            BlobError::Io(io_err)
                if io_err.kind() == ErrorKind::InvalidInput
                    && io_err.to_string().contains("symbolic link")
        ),
        "expected InvalidInput symbolic link error for dangling symlink, got: {err:?}"
    );
    assert!(
        !dangling_target.exists(),
        "O_NOFOLLOW must not create the target of a dangling symlink"
    );
    fs::remove_file(&lock_path).unwrap();

    // 2. Symlink to an existing regular file: rejected via O_NOFOLLOW (ELOOP).
    let real_target = dir.path().join("outside-real");
    fs::write(&real_target, b"preserve").unwrap();
    symlink(&real_target, &lock_path).unwrap();
    let err = acquire_stripe_lock(&lock_path).unwrap_err();
    assert!(
        matches!(
            &err,
            BlobError::Io(io_err)
                if io_err.kind() == ErrorKind::InvalidInput
                    && io_err.to_string().contains("symbolic link")
        ),
        "expected InvalidInput symbolic link error for live symlink, got: {err:?}"
    );
    assert_eq!(fs::read(&real_target).unwrap(), b"preserve");
    fs::remove_file(&lock_path).unwrap();

    // 3. Directory at stripe lock path: rejected cleanly.
    fs::create_dir(&lock_path).unwrap();
    let err = acquire_stripe_lock(&lock_path).unwrap_err();
    assert!(
        matches!(err, BlobError::Io(_)),
        "expected IO error for directory stripe lock, got: {err:?}"
    );
    fs::remove_dir(&lock_path).unwrap();

    // 4. FIFO at stripe lock path: rejected via O_NONBLOCK + fstat without blocking.
    let status = std::process::Command::new("mkfifo")
        .arg(&lock_path)
        .status()
        .unwrap();
    assert!(status.success());
    let err = acquire_stripe_lock(&lock_path).unwrap_err();
    assert!(
        matches!(
            &err,
            BlobError::Io(io_err)
                if io_err.kind() == ErrorKind::InvalidInput
                    && io_err.to_string().contains("not a regular file")
        ),
        "expected InvalidInput non-regular-file error for FIFO stripe lock, got: {err:?}"
    );
    fs::remove_file(&lock_path).unwrap();

    // 5. Regular file stripe lock succeeds normally.
    let guard = acquire_stripe_lock(&lock_path).unwrap();
    assert!(guard.metadata().unwrap().is_file());
}
