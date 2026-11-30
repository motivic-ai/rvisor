#![forbid(unsafe_code)]

//! Cost of making `LocalDirStore`'s conditional delete atomic against a `put` from another
//! process (issue #484), measured on the `put` path and on a sweep of conditional deletes.
//!
//! `cargo bench -p rvisor-blob --bench local_dir_lock`
//!
//! Variants, run interleaved in one process on one temp directory per trial:
//! - `mutex`: the in-instance stripe `Mutex` only (`main` before the fix; not atomic across
//!   instances or processes).
//! - `flock-open`: per operation, open `<root>/locks/<digest[0]>` and `flock` it; closing the
//!   file releases it. No in-process state.
//! - `flock-cached`: a stripe `Mutex` holding a lazily opened lock file, `flock` and `unlock`
//!   on that cached descriptor.
//! - `store`: the shipping `LocalDirStore::put` / `delete`.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm};

const TRIALS: usize = 3;
const STRIPES: usize = 256;

#[derive(Clone, Copy, PartialEq)]
enum Variant {
    Mutex,
    FlockOpen,
    FlockCached,
    Store,
}

impl Variant {
    const ALL: [Variant; 4] = [
        Variant::Mutex,
        Variant::FlockOpen,
        Variant::FlockCached,
        Variant::Store,
    ];

    fn name(self) -> &'static str {
        match self {
            Variant::Mutex => "mutex",
            Variant::FlockOpen => "flock-open",
            Variant::FlockCached => "flock-cached",
            Variant::Store => "store",
        }
    }
}

struct Dir {
    root: PathBuf,
    store: LocalDirStore,
    mutexes: Vec<Mutex<()>>,
    cached: Vec<Mutex<Option<File>>>,
}

impl Dir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("rvblob-lock-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store = LocalDirStore::open(&root).expect("open store");
        fs::create_dir_all(root.join("locks")).expect("locks dir");
        Self {
            root,
            store,
            mutexes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
            cached: (0..STRIPES).map(|_| Mutex::new(None)).collect(),
        }
    }

    fn path(&self, id: &BlobId) -> PathBuf {
        self.store.blob_path(id).expect("blob path")
    }

    fn lock_path(&self, id: &BlobId) -> PathBuf {
        self.root
            .join("locks")
            .join(format!("{:02x}", id.digest[0]))
    }

    fn open_lock(&self, id: &BlobId) -> File {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.lock_path(id))
            .expect("open lock");
        file.lock().expect("flock");
        file
    }

    fn locked<R>(&self, v: Variant, id: &BlobId, f: impl FnOnce() -> R) -> R {
        let stripe = id.digest[0] as usize;
        match v {
            Variant::Mutex => {
                let _g = self.mutexes[stripe].lock().unwrap();
                f()
            }
            Variant::FlockOpen => {
                let _file = self.open_lock(id);
                f()
            }
            Variant::FlockCached => {
                let mut g = self.cached[stripe].lock().unwrap();
                if g.is_none() {
                    *g = Some(
                        OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(false)
                            .open(self.lock_path(id))
                            .expect("open lock"),
                    );
                }
                let file = g.as_ref().unwrap();
                file.lock().expect("flock");
                let out = f();
                file.unlock().expect("unlock");
                out
            }
            Variant::Store => unreachable!(),
        }
    }

    fn put(&self, v: Variant, id: &BlobId, data: &[u8], seq: u64) {
        if v == Variant::Store {
            self.store.put(id, data).expect("put");
            return;
        }
        let final_path = self.path(id);
        let tmp = final_path
            .parent()
            .unwrap()
            .join(format!(".tmp-{}-b{seq}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .expect("tmp");
        file.write_all(data).expect("write");
        let _meta = version_of(&file.metadata().expect("fstat"));
        drop(file);
        self.locked(v, id, || fs::rename(&tmp, &final_path).expect("rename"));
    }

    fn delete(&self, v: Variant, id: &BlobId, version: &str) -> bool {
        if v == Variant::Store {
            return self.store.delete(id, Some(version)).expect("delete");
        }
        let path = self.path(id);
        let lm = self
            .root
            .join("lm")
            .join(format!("d-{}.lm", hex(&id.digest)));
        self.locked(v, id, || {
            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => return false,
                Err(e) => panic!("stat: {e}"),
            };
            assert_eq!(version_of(&meta), version, "version");
            fs::remove_file(&path).expect("unlink");
            let _ = fs::remove_file(&lm);
            true
        })
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn version_of(meta: &fs::Metadata) -> String {
    let ns = meta
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{ns}-{}", meta.ino())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn id_for(n: u64) -> BlobId {
    let mut digest = [0u8; 32];
    let mut s = n.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5851_f42d_4c95_7f2d;
    for chunk in digest.chunks_mut(8) {
        s ^= s >> 31;
        s = s.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        s ^= s >> 29;
        chunk.copy_from_slice(&s.to_le_bytes());
    }
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        digest,
    )
}

fn put_run(v: Variant, size: usize, count: usize, threads: usize, base: u64) -> Duration {
    let dir = Dir::new("put");
    let data = vec![0xa5u8; size];
    let per = count / threads;
    let start = Instant::now();
    std::thread::scope(|s| {
        for t in 0..threads {
            let dir = &dir;
            let data = &data;
            s.spawn(move || {
                for i in 0..per {
                    let n = base + (t * per + i) as u64;
                    dir.put(v, &id_for(n), data, n);
                }
            });
        }
    });
    start.elapsed()
}

fn sweep_run(v: Variant, count: usize, base: u64) -> Duration {
    let dir = Dir::new("sweep");
    let data = vec![0x5au8; 4096];
    for i in 0..count {
        let n = base + i as u64;
        dir.put(Variant::Mutex, &id_for(n), &data, n);
    }
    let listed = dir.store.list(Some(BlobClass::Data)).expect("list");
    assert_eq!(listed.len(), count);
    let start = Instant::now();
    for (id, meta) in &listed {
        assert!(dir.delete(v, id, meta.version_id.as_deref().unwrap()));
    }
    start.elapsed()
}

fn report(label: &str, per_op: impl Fn(Duration) -> f64, unit: &str, runs: &[(Variant, Duration)]) {
    for v in Variant::ALL {
        let mut xs: Vec<f64> = runs
            .iter()
            .filter(|(rv, _)| *rv == v)
            .map(|(_, d)| per_op(*d))
            .collect();
        xs.sort_by(f64::total_cmp);
        println!(
            "{label:<28} {:<13} median {:>9.2} {unit}  [{:.2} .. {:.2}]",
            v.name(),
            xs[xs.len() / 2],
            xs[0],
            xs[xs.len() - 1]
        );
    }
}

fn loadavg() -> String {
    fs::read_to_string("/proc/loadavg").unwrap_or_default()
}

fn main() {
    println!("load average at start: {}", loadavg().trim());
    let quick = std::env::args().any(|a| a == "--test");
    let scale = if quick { 100 } else { 1 };
    let mut base = 0u64;

    let put_cases: [(usize, usize, usize); 5] = [
        (4096, 20_000, 1),
        (4096, 40_000, 8),
        (65536, 10_000, 1),
        (65536, 20_000, 8),
        (8 << 20, 64, 1),
    ];
    for (size, count, threads) in put_cases {
        let count = (count / scale).max(threads);
        let mut runs = Vec::new();
        for _ in 0..TRIALS {
            for v in Variant::ALL {
                runs.push((v, put_run(v, size, count, threads, base)));
                base += count as u64;
            }
        }
        let ops = (count / threads * threads) as f64;
        let label = format!("put {} KiB x{count} {threads}T", size / 1024);
        report(&label, |d| d.as_secs_f64() * 1e6 / ops, "us/put", &runs);
    }

    let count = 20_000 / scale;
    let mut runs = Vec::new();
    for _ in 0..TRIALS {
        for v in Variant::ALL {
            runs.push((v, sweep_run(v, count, base)));
            base += count as u64;
        }
    }
    let label = format!("sweep delete(Some) x{count}");
    report(
        &label,
        |d| d.as_secs_f64() * 1e6 / count as f64,
        "us/del",
        &runs,
    );
    println!("load average at end: {}", loadavg().trim());
}
