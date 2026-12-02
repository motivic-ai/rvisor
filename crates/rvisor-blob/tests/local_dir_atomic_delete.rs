//! `LocalDirStore`'s conditional delete against `put`s from other instances and other
//! processes (issue #484). Child processes are this test binary re-executed with
//! `CHILD_ROLE` set; each is reaped by a drop guard.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobError, BlobStore, FamilyArenaStore, LocalDirStore, hash_data};
use rvisor_protocol::{BlobClass, BlobId};

const CHILD_ROLE: &str = "RVISOR_BLOB_ATOMIC_DELETE_CHILD";
const CHILD_ROOT: &str = "RVISOR_BLOB_ATOMIC_DELETE_ROOT";
const MARK: &str = "RVBLOB-CHILD";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-blob-atomic-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl ChildGuard {
    fn spawn(role: &str, root: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_ROLE, role)
            .env(CHILD_ROOT, root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> String {
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(self.stdout.read_line(&mut line).unwrap(), 0, "child exited");
            if let Some(rest) = line.trim_end().strip_prefix(MARK) {
                return rest.trim().to_owned();
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn child_payload() -> &'static [u8] {
    b"blob that a child process re-puts while the parent sweeps"
}

fn lock_path(root: &Path, id: &BlobId) -> PathBuf {
    root.join("locks").join(format!("{:02x}", id.digest[0]))
}

/// Entry point of the child processes; a no-op in a normal test run.
#[test]
fn child_entry() {
    let Ok(role) = std::env::var(CHILD_ROLE) else {
        return;
    };
    let root = PathBuf::from(std::env::var(CHILD_ROOT).unwrap());
    let store = LocalDirStore::open(&root).unwrap();
    let id = hash_data(child_payload());
    let stdin = std::io::stdin();
    match role.as_str() {
        "writer" => {
            for line in stdin.lock().lines() {
                let line = line.unwrap();
                if line != "put" {
                    break;
                }
                let meta = store.put(&id, child_payload()).unwrap();
                println!("\n{MARK} {}", meta.version_id.unwrap());
                std::io::stdout().flush().unwrap();
            }
        }
        "lock-holder" => {
            let file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_path(&root, &id))
                .unwrap();
            file.lock().unwrap();
            println!("\n{MARK} held");
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            let _ = stdin.lock().read_line(&mut line);
        }
        other => panic!("unknown child role {other}"),
    }
}

fn spin(ns: u64) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_nanos(ns) {
        std::hint::spin_loop();
    }
}

#[test]
fn put_from_another_process_survives_conditional_delete() {
    let dir = TempDir::new("xproc");
    let store = LocalDirStore::open(dir.path()).unwrap();
    let id = hash_data(child_payload());
    let mut child = ChildGuard::spawn("writer", dir.path());
    child.send("put");
    child.recv();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut rounds = 0u64;
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    while rounds < 4000 && Instant::now() < deadline {
        rounds += 1;
        let _pin = store.open_file(&id).unwrap();
        let judged = store.head(&id).unwrap().unwrap().version_id.unwrap();
        child.send("put");
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        spin(rng % 60_000);
        match store.delete(&id, Some(&judged)) {
            Ok(_) | Err(BlobError::VersionMismatch { .. }) => {}
            Err(err) => panic!("delete: {err}"),
        }
        let put_version = child.recv();
        let present = store.head(&id).unwrap().and_then(|m| m.version_id);
        assert_eq!(
            present.as_deref(),
            Some(put_version.as_str()),
            "round {rounds}: the child's put returned OK and a delete of the older copy removed it"
        );
    }
    child.send("stop");
}

#[test]
fn writers_and_deleters_on_separate_instances_lose_no_put() {
    const WRITERS: usize = 3;
    const DELETERS: usize = 3;
    const IDS: usize = 8;
    let dir = TempDir::new("stress");
    let open = || LocalDirStore::open(dir.path()).unwrap();
    let payloads: Vec<Vec<u8>> = (0..IDS)
        .map(|i| format!("stress payload {i}").into_bytes())
        .collect();
    let ids: Vec<BlobId> = payloads.iter().map(|p| hash_data(p)).collect();
    let main = open();
    for (id, p) in ids.iter().zip(&payloads) {
        main.put(id, p).unwrap();
    }

    let start = Arc::new(Barrier::new(WRITERS + DELETERS + 1));
    let end = Arc::new(Barrier::new(WRITERS + DELETERS + 1));
    let (judged_tx, judged_rxs): (Vec<_>, Vec<_>) = (0..DELETERS)
        .map(|_| mpsc::channel::<Option<Vec<String>>>())
        .unzip();
    let (put_tx, put_rx) = mpsc::channel::<Vec<(usize, String)>>();
    let mut handles = Vec::new();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    for w in 0..WRITERS {
        let (store, start, end, stop) = (open(), start.clone(), end.clone(), stop.clone());
        let (ids, payloads, put_tx) = (ids.clone(), payloads.clone(), put_tx.clone());
        handles.push(thread::spawn(move || {
            loop {
                start.wait();
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let mut puts = Vec::new();
                for k in 0..IDS {
                    let k = (k + w) % IDS;
                    let meta = store.put(&ids[k], &payloads[k]).unwrap();
                    puts.push((k, meta.version_id.unwrap()));
                }
                put_tx.send(puts).unwrap();
                end.wait();
            }
        }));
    }
    for (d, judged_rx) in judged_rxs.into_iter().enumerate() {
        let (store, start, end, ids) = (open(), start.clone(), end.clone(), ids.clone());
        handles.push(thread::spawn(move || {
            while let Some(judged) = judged_rx.recv().unwrap() {
                start.wait();
                for k in (0..IDS).rev() {
                    let k = (k + d) % IDS;
                    spin(((k * 7 + d * 3) % 11) as u64 * 2_000);
                    match store.delete(&ids[k], Some(&judged[k])) {
                        Ok(_) | Err(BlobError::VersionMismatch { .. }) => {}
                        Err(err) => panic!("delete: {err}"),
                    }
                }
                end.wait();
            }
            start.wait();
        }));
    }
    drop(put_tx);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut rounds = 0;
    while rounds < 400 && Instant::now() < deadline {
        rounds += 1;
        let _pins: Vec<fs::File> = ids.iter().map(|id| main.open_file(id).unwrap()).collect();
        let judged: Vec<String> = ids
            .iter()
            .map(|id| main.head(id).unwrap().unwrap().version_id.unwrap())
            .collect();
        for tx in &judged_tx {
            tx.send(Some(judged.clone())).unwrap();
        }
        start.wait();
        let mut put_versions: Vec<Vec<String>> = vec![Vec::new(); IDS];
        for _ in 0..WRITERS {
            for (k, v) in put_rx.recv().unwrap() {
                put_versions[k].push(v);
            }
        }
        end.wait();
        for (k, id) in ids.iter().enumerate() {
            let present = main.head(id).unwrap().and_then(|m| m.version_id);
            assert!(
                present
                    .as_ref()
                    .is_some_and(|v| put_versions[k].contains(v)),
                "round {rounds}, blob {k}: every put returned OK after the deleters judged \
                 {:?}, yet the store holds {present:?} (puts {:?})",
                judged[k],
                put_versions[k]
            );
        }
    }
    stop.store(true, Ordering::SeqCst);
    for tx in &judged_tx {
        tx.send(None).unwrap();
    }
    start.wait();
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn a_crashed_lock_holder_does_not_block_puts() {
    let dir = TempDir::new("crash");
    let store = Arc::new(LocalDirStore::open(dir.path()).unwrap());
    let id = hash_data(child_payload());
    let mut holder = ChildGuard::spawn("lock-holder", dir.path());
    assert_eq!(holder.recv(), "held");

    let (done_tx, done_rx) = mpsc::channel();
    let writer = Arc::clone(&store);
    let put = thread::spawn(move || {
        let meta = writer.put(&id, child_payload()).unwrap();
        done_tx.send(()).unwrap();
        meta
    });
    assert!(
        done_rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "put renamed while another process held the stripe lock"
    );
    holder.child.kill().unwrap();
    holder.child.wait().unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("put still blocked after the lock holder died");
    let meta = put.join().unwrap();
    assert_eq!(
        store.head(&id).unwrap().unwrap().version_id,
        meta.version_id
    );
    assert!(store.delete(&id, meta.version_id.as_deref()).unwrap());
}

#[test]
fn lock_files_and_leftover_temps_are_not_blobs() {
    let dir = TempDir::new("leftovers");
    let arena = FamilyArenaStore::open(dir.path()).unwrap();
    let store = arena.shared_store();
    let kept = store.put_data(b"kept").unwrap().0;
    let gone = store.put_data(b"gone").unwrap().0;
    let version = store.head(&gone).unwrap().unwrap().version_id;
    assert!(store.delete(&gone, version.as_deref()).unwrap());
    assert!(lock_path(store.root(), &gone).is_file());
    fs::write(store.root().join("d").join(".tmp-1-1"), b"torn").unwrap();
    fs::write(store.root().join("locks").join("zz"), b"").unwrap();

    let listed: Vec<BlobId> = store
        .list(None)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(listed, vec![kept]);
    assert_eq!(store.list(Some(BlobClass::Index)).unwrap(), Vec::new());
    assert!(store.head(&gone).unwrap().is_none());
    assert!(!store.delete(&gone, version.as_deref()).unwrap());

    let reopened = LocalDirStore::open(store.root()).unwrap();
    assert_eq!(reopened.list(None).unwrap().len(), 1);
    reopened.put(&gone, b"gone").unwrap();
    assert_eq!(reopened.get(&gone).unwrap(), b"gone");
}

#[cfg(unix)]
#[test]
fn a_symlinked_stripe_lock_is_refused_and_its_target_is_not_created() {
    let dir = TempDir::new("lock-link");
    let id = LocalDirStore::open(dir.path().join("other"))
        .unwrap()
        .put_data(b"data")
        .unwrap()
        .0;
    let store = LocalDirStore::open(dir.path().join("store")).unwrap();
    let outside = dir.path().join("outside");
    std::os::unix::fs::symlink(&outside, lock_path(store.root(), &id)).unwrap();

    let err = store.put_data(b"data").unwrap_err();
    assert!(
        matches!(err, BlobError::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidInput),
        "{err:?}"
    );
    assert!(!outside.exists());
    assert!(store.head(&id).unwrap().is_none());
}
