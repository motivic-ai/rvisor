#![forbid(unsafe_code)]

//! Compare digest commits and cold ImageReader operations on the same source trees.
//! At full scale, the serial 20-ms rows take many hours. Use --scale for a smaller run.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::hint::black_box;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LeafManifest, LocalDirStore, hash_data,
};
use rvisor_image::ImageReader;
use rvisor_image::context_upload::layout::{ContextLayout, FloorGroups, LayoutReceiver};
use rvisor_image::context_upload::{
    CommitResult, ContextEntry, ContextEntryKind, ContextUploadOptions, missing, put_files,
};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    PagerBlobStore, PagerClient, PagerClientBlobStore, PagerConfig, PagerDaemon,
    SandboxRegistration,
};

const LAYOUTS: [(ContextLayout, &str); 8] = [
    (ContextLayout::Packed, "P"),
    (ContextLayout::Direct, "A"),
    (ContextLayout::Directory, "B-dir"),
    (ContextLayout::DigestPrefix, "B-prefix"),
    (ContextLayout::HybridDirectory, "H-dir"),
    (ContextLayout::HybridFloor { floor: 256 << 10 }, "H-256K"),
    (ContextLayout::HybridFloor { floor: 1 << 20 }, "H-1M"),
    (ContextLayout::HybridFloor { floor: 4 << 20 }, "H-4M"),
];

struct Temp(PathBuf);

impl Temp {
    fn new(parent: &Path) -> Self {
        for i in 0.. {
            let path = parent.join(format!("context-layout-{}-{i}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create work directory: {e}"),
            }
        }
        unreachable!()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    sidecar: u64,
    sidecar_hits: u64,
    sidecar_bytes: u64,
    sidecar_put_bytes: u64,
    head: u64,
    get: u64,
    range: u64,
    put: u64,
    get_bytes: u64,
    range_bytes: u64,
    put_bytes: u64,
}

struct Store {
    inner: LocalDirStore,
    latency: Duration,
    counts: Mutex<Counts>,
}

impl Store {
    fn record(&self, f: impl FnOnce(&mut Counts)) {
        if !self.latency.is_zero() {
            std::thread::sleep(self.latency);
        }
        f(&mut self.counts.lock().unwrap());
    }
    fn reset(&self) -> Counts {
        std::mem::take(&mut *self.counts.lock().unwrap())
    }
}

impl BlobStore for Store {
    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.record(|c| c.head += 1);
        self.inner.head(id)
    }
    fn put(&self, id: &BlobId, bytes: &[u8]) -> Result<BlobMeta, BlobError> {
        self.record(|c| {
            c.put += 1;
            c.put_bytes += bytes.len() as u64;
        });
        self.inner.put(id, bytes)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.record(|c| c.get += 1);
        let bytes = self.inner.get(id)?;
        self.counts.lock().unwrap().get_bytes += bytes.len() as u64;
        Ok(bytes)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.record(|c| {
            c.range += 1;
            c.range_bytes += len as u64;
        });
        self.inner.get_range(id, offset, len)
    }
    fn delete(&self, _: &BlobId, _: Option<&str>) -> Result<bool, BlobError> {
        unreachable!("no deletes in workload")
    }
    fn list(&self, _: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        unreachable!("no store listing in workload")
    }
    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        let len = manifest.encode().len() as u64;
        self.record(|c| {
            c.put += 1;
            c.put_bytes += len;
            c.sidecar_put_bytes += len;
        });
        self.inner.store_leaf_manifest(id, manifest)
    }
}

impl PagerBlobStore for Store {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        self.record(|c| c.sidecar += 1);
        let manifest = self.inner.get_leaf_manifest_sidecar(id)?;
        if let Some(m) = &manifest {
            let mut counts = self.counts.lock().unwrap();
            counts.sidecar_hits += 1;
            counts.sidecar_bytes += m.encode().len() as u64;
        }
        Ok(manifest)
    }
}

// The generated files live on the same tmpfs as the store. A modified source has a second
// backing file so every candidate and repetition sees exactly the same bytes.
struct Source {
    path: String,
    base: PathBuf,
    edit: Option<PathBuf>,
    large: bool,
}

struct Tree {
    files: Vec<Source>,
    dirs: Vec<String>,
}

// Seed 1 and the size distributions of rvisor-bench/context_upload/trees.py.
// Scale the number of files, retaining full-size large files to exercise the blob cap.
fn sample_size(seed: u64, i: usize, large: bool) -> usize {
    let mut h = Sha256::new();
    h.update(seed.to_le_bytes());
    h.update((i as u64).to_le_bytes());
    h.update(if large { b"large-size" } else { b"small-size" });
    let u = u64::from_le_bytes(h.finalize()[..8].try_into().unwrap());
    let mib = 1 << 20;
    let (base, span) = if large {
        if u % 5 < 3 {
            (4 * mib, 20 * mib + 1)
        } else {
            (24 * mib, 40 * mib + 1)
        }
    } else if u.is_multiple_of(3) {
        (4096, 4097)
    } else {
        (1024, 4096)
    };
    (base + (u >> 8) % span) as usize
}

fn directories(mixed: bool, count: usize) -> (Vec<String>, Vec<String>) {
    if mixed {
        let leaves: Vec<_> = (0..count).map(|i| format!("src/pkg{i:02}")).collect();
        let mut all = vec!["blobs".into(), "src".into()];
        all.extend(leaves.iter().cloned());
        return (all, leaves);
    }
    let tops = (count as f64).sqrt().round() as usize;
    let mut all = Vec::new();
    let mut leaves = Vec::new();
    for i in 0..tops {
        let top = format!("d{i:02}");
        all.push(top.clone());
        let subs = (count - tops) / tops + usize::from(i < (count - tops) % tops);
        if subs == 0 {
            leaves.push(top);
        } else {
            for j in 0..subs {
                let sub = format!("{top}/s{j:02}");
                leaves.push(sub.clone());
                all.push(sub);
            }
        }
    }
    (all, leaves)
}

fn generate(root: &Path, mixed: bool, scale: f64) -> Tree {
    let scaled = |n: usize| ((n as f64 * scale).round() as usize).max(1);
    let nsmall = scaled(if mixed { 2_000 } else { 20_000 });
    let nlarge = if mixed { scaled(40) } else { 0 };
    // Exercise multiple parent directories even on the latency smoke tree.
    let ndir = scaled(if mixed { 39 } else { 400 }).max(4).min(nsmall);
    let (dirs, leaves) = directories(mixed, ndir);
    for dir in &dirs {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let mut files = Vec::new();
    for i in 0..nsmall + nlarge {
        let large = i >= nsmall;
        let (path, bytes) = if large {
            let j = i - nsmall;
            let mut bytes = vec![0; sample_size(1, j, true)];
            let mut state = (j + 1) as u64;
            for word in bytes.chunks_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                word.copy_from_slice(&state.to_le_bytes()[..word.len()]);
            }
            (format!("blobs/blob{j:03}.bin"), bytes)
        } else {
            let line = format!("fn item_{i:05}() {{ /* build context */ }}\n");
            let size = sample_size(if mixed { 1 ^ 0xa5a5 } else { 1 }, i, false);
            let mut bytes = line.repeat(size.div_ceil(line.len())).into_bytes();
            bytes.truncate(size);
            (format!("{}/f{i:05}.txt", leaves[i % leaves.len()]), bytes)
        };
        let base = root.join(&path);
        fs::write(&base, &bytes).unwrap();
        let edit = (i == 0 || i == nsmall).then(|| {
            let edited = root.join(format!("edited-{i}"));
            let mut bytes = bytes;
            let mid = bytes.len() / 2;
            bytes[mid] ^= 1;
            fs::write(&edited, bytes).unwrap();
            edited
        });
        files.push(Source {
            path,
            base,
            edit,
            large,
        });
    }
    Tree { files, dirs }
}

fn print_groups(name: &str, tree: &Tree) {
    let small_files: Vec<_> = tree
        .files
        .iter()
        .filter(|f| !f.large)
        .map(|f| (f.path.as_str(), fs::metadata(&f.base).unwrap().len()))
        .collect();
    for (layout, label) in LAYOUTS {
        let floor = match layout {
            ContextLayout::HybridDirectory => None,
            ContextLayout::HybridFloor { floor } => {
                Some(FloorGroups::new(small_files.iter().copied(), floor))
            }
            _ => continue,
        };
        let mut sizes = HashMap::<_, (u64, u64)>::new();
        for &(path, bytes) in &small_files {
            let dir = match &floor {
                Some(groups) => groups.directory(path),
                None => path.rsplit_once('/').unwrap().0,
            };
            let group = sizes.entry(dir).or_default();
            group.0 += bytes;
            group.1 += 1;
        }
        let distribution = |mut values: Vec<u64>| {
            values.sort_unstable();
            let n = values.len();
            let median = (values[(n - 1) / 2] + values[n / 2]) as f64 / 2.0;
            format!("{},{median},{}", values[0], values[n - 1])
        };
        let (bytes, files) = sizes.values().copied().unzip();
        println!(
            "groups,{label},{name},{},{},{}",
            sizes.len(),
            distribution(bytes),
            distribution(files)
        );
    }
}

impl Source {
    fn backing(&self, scenario: &str) -> &Path {
        let edited = if self.large {
            scenario == "middle_edit"
        } else {
            matches!(scenario, "small_edit" | "mtimes" | "middle_edit")
        };
        if edited && let Some(path) = &self.edit {
            return path;
        }
        &self.base
    }
}

fn cpu_us() -> u64 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

// Stream the one put_files request without building a buffer the size of the upload.
struct Frames<'a> {
    paths: std::vec::IntoIter<(u32, &'a Path)>,
    current: Option<io::Chain<Cursor<[u8; 4]>, File>>,
}

impl Read for Frames<'_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(file) = &mut self.current {
                let n = file.read(dst)?;
                if n > 0 {
                    return Ok(n);
                }
            }
            let Some((len, path)) = self.paths.next() else {
                return Ok(0);
            };
            self.current = Some(Cursor::new(len.to_le_bytes()).chain(File::open(path)?));
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Measurement {
    wall: u64,
    cpu: u64,
    commit_wall: u64,
    commit_cpu: u64,
    total: Counts,
    commit: Counts,
}

impl Measurement {
    fn fields(self) -> [u64; 18] {
        let t = self.total;
        let c = self.commit;
        [
            self.wall,
            self.cpu,
            self.commit_wall,
            self.commit_cpu,
            t.head,
            t.get,
            t.range,
            t.put,
            t.get_bytes,
            t.range_bytes,
            t.put_bytes,
            c.head,
            c.get,
            c.range,
            c.put,
            c.get_bytes,
            c.range_bytes,
            c.put_bytes,
        ]
    }
}

fn upload(
    tree: &Tree,
    scenario: &str,
    reverse: bool,
    receiver: &mut LayoutReceiver<'_, Store>,
    store: &Store,
    opts: &ContextUploadOptions,
) -> (BlobId, Measurement) {
    store.reset();
    let wall = Instant::now();
    let cpu = cpu_us();
    let mtime = if matches!(scenario, "mtimes" | "middle_edit") {
        2
    } else {
        1
    };
    let mut entries: Vec<_> = tree
        .dirs
        .iter()
        .map(|d| ContextEntry {
            path: d.clone(),
            mode: 0o755,
            mtime,
            kind: ContextEntryKind::Directory,
        })
        .collect();
    let mut frames = Vec::new();
    for file in &tree.files {
        let path = file.backing(scenario);
        let bytes = fs::read(path).unwrap();
        let digest = hash_data(&bytes).digest;
        entries.push(ContextEntry {
            path: file.path.clone(),
            mode: 0o644,
            mtime,
            kind: ContextEntryKind::File {
                size: bytes.len() as u64,
                digest,
            },
        });
        frames.push((digest, bytes.len() as u32, path));
    }
    if reverse {
        entries.reverse();
        frames.reverse();
    }
    let digests: Vec<_> = frames.iter().map(|f| f.0).collect();
    let mut needed: HashSet<_> = missing(store, &digests, opts)
        .unwrap()
        .into_iter()
        .collect();
    let paths: Vec<_> = frames
        .into_iter()
        .filter(|f| needed.remove(&f.0))
        .map(|(_, len, path)| (len, path))
        .collect();
    let sent = put_files(
        store,
        Frames {
            paths: paths.into_iter(),
            current: None,
        },
        opts,
    )
    .unwrap();
    let before = store.reset();
    let start = Instant::now();
    let cpu_start = cpu_us();
    let result = receiver.commit(&entries).unwrap();
    let commit_cpu = cpu_us() - cpu_start;
    let commit_wall = start.elapsed().as_micros() as u64;
    let elapsed_cpu = cpu_us() - cpu;
    let elapsed = wall.elapsed().as_micros() as u64;
    let c = store.reset();
    let CommitResult::Committed {
        context_id,
        store_put_bytes,
        ..
    } = result
    else {
        panic!("missing after upload")
    };
    assert_eq!(c.put_bytes, store_put_bytes);
    assert_eq!(
        before.put_bytes,
        sent.store_put_bytes + before.sidecar_put_bytes
    );
    let total = Counts {
        head: before.head + c.head,
        get: before.get + c.get,
        range: before.range + c.range,
        put: before.put + c.put,
        get_bytes: before.get_bytes + c.get_bytes,
        range_bytes: before.range_bytes + c.range_bytes,
        put_bytes: before.put_bytes + c.put_bytes,
        ..Default::default()
    };
    (
        context_id,
        Measurement {
            wall: elapsed,
            cpu: elapsed_cpu,
            commit_wall,
            commit_cpu,
            total,
            commit: c,
        },
    )
}

fn verify(tree: &Tree, scenario: &str, store: &LocalDirStore, id: BlobId) {
    let reader = ImageReader::load(store, &id).unwrap();
    assert_eq!(reader.inode_count(), tree.dirs.len() + tree.files.len() + 1);
    for file in &tree.files {
        let ino = reader.resolve_path(&file.path).unwrap().unwrap();
        assert_eq!(
            reader.read_file(store, ino).unwrap().as_slice(),
            fs::read(file.backing(scenario)).unwrap().as_slice(),
            "{}",
            file.path
        );
    }
}

fn read(tree: &Tree, op: &str, store: &Store, id: BlobId) -> Measurement {
    store.reset();
    let wall = Instant::now();
    let cpu = cpu_us();
    let reader = ImageReader::load(store, &id).unwrap();
    if op == "list" {
        let mut dirs = vec![reader.root_inode()];
        let mut count = 0;
        while let Some(dir) = dirs.pop() {
            for entry in reader.readdir(dir).unwrap() {
                count += 1;
                if entry.kind.is_dir() {
                    dirs.push(entry.inode);
                }
            }
        }
        assert_eq!(count, tree.dirs.len() + tree.files.len());
    } else {
        for file in &tree.files {
            if op != "whole" && (op == "one_large") != file.large {
                continue;
            }
            let ino = reader.resolve_path(&file.path).unwrap().unwrap();
            black_box(reader.read_file(store, ino).unwrap());
            if op != "whole" {
                break;
            }
        }
    }
    Measurement {
        cpu: cpu_us() - cpu,
        wall: wall.elapsed().as_micros() as u64,
        total: store.reset(),
        ..Default::default()
    }
}

// Construct the access orders once per tree. Keep the oracle in memory so checking every
// returned byte needs no source I/O during a timed read.
struct PagerWorkload<'a> {
    tree: &'a Tree,
    expected: Vec<Vec<u8>>,
    operations: Vec<(&'static str, Vec<usize>, Option<usize>)>,
}

impl<'a> PagerWorkload<'a> {
    fn new(tree: &'a Tree) -> Self {
        let files = &tree.files;
        let mut sorted: Vec<_> = (0..files.len()).collect();
        sorted.sort_unstable_by_key(|&i| &files[i].path);
        let mut shuffled = sorted.clone();
        let mut state = 1u64;
        for i in (1..shuffled.len()).rev() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            shuffled.swap(i, (state % (i as u64 + 1)) as usize);
        }
        let small = sorted.iter().copied().find(|&i| !files[i].large).unwrap();
        let parent = |i: usize| files[i].path.rsplit_once('/').unwrap().0;
        let directory = sorted
            .iter()
            .copied()
            .filter(|&i| parent(i) == parent(small))
            .collect();
        let large = sorted.iter().copied().find(|&i| files[i].large);
        let mut operations = vec![
            ("whole_path", sorted, None),
            ("whole_shuffled", shuffled, None),
            ("directory", directory, None),
            ("one_small", vec![small], None),
        ];
        if let Some(i) = large {
            operations.push(("one_large", vec![i], None));
            operations.push(("one_large_partial", vec![i], Some(4096)));
        }
        Self {
            tree,
            expected: files.iter().map(|f| fs::read(&f.base).unwrap()).collect(),
            operations,
        }
    }

    fn measure(
        &self,
        store: &Arc<Store>,
        id: BlobId,
        key: (&'static str, &'static str, u64),
        rep: usize,
        fetch_unit: Option<usize>,
        results: &mut Results,
    ) {
        let (layout, tree, ms) = key;
        for (op, files, prefix_len) in &self.operations {
            let dir = Temp::new(store.inner.root().parent().unwrap());
            let mut config = PagerConfig::new(dir.0.join("cache"));
            // Covers even 20,000 separate tiny files at the default rounded per-job charge.
            config.max_cache_bytes = 8 << 30;
            if let Some(bytes) = fetch_unit {
                config.fetch_unit_bytes = bytes;
            }
            let unit = config.fetch_unit_bytes;
            let daemon = PagerDaemon::new(config, store.clone()).unwrap();
            let job = JobId::new(1, 1);
            daemon
                .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
                .unwrap();
            let socket = daemon.bind_unix(dir.0.join("pager.sock")).unwrap();
            let pager = PagerClientBlobStore::new(PagerClient::connect_unix(job, socket).unwrap());
            for pass in ["cold", "warm"] {
                store.reset();
                let before = pager.stats();
                let cache_before = daemon.cache_stats();
                let start = Instant::now();
                let cpu = cpu_us();
                let reader = ImageReader::load(&pager, &id).unwrap();
                let mut requested = 0;
                for &i in files {
                    let path = &self.tree.files[i].path;
                    let ino = reader.resolve_path(path).unwrap().unwrap();
                    let (bytes, expected) = match *prefix_len {
                        Some(len) => (
                            reader.read_file_range(&pager, ino, 0, len).unwrap(),
                            &self.expected[i][..len],
                        ),
                        None => (
                            reader.read_file(&pager, ino).unwrap(),
                            self.expected[i].as_slice(),
                        ),
                    };
                    assert!(bytes == expected, "pager bytes differ for {path}");
                    requested += expected.len() as u64;
                }
                let cpu = cpu_us() - cpu;
                let wall = start.elapsed().as_micros() as u64;
                let c = store.reset();
                let after = pager.stats();
                let cache = daemon.cache_stats();
                assert_eq!(cache.evictions, 0);
                let fields = [
                    wall,
                    cpu,
                    c.sidecar,
                    c.sidecar_hits,
                    c.head,
                    c.get,
                    c.range,
                    c.sidecar_bytes,
                    c.get_bytes,
                    c.range_bytes,
                    cache.upstream_fetches - cache_before.upstream_fetches,
                    cache.upstream_bytes_fetched - cache_before.upstream_bytes_fetched,
                    after.pager_resolves - before.pager_resolves,
                    after.local_span_hits - before.local_span_hits,
                    after.bytes_read - before.bytes_read,
                    cache.cached_blobs as u64,
                    cache.accounted_bytes,
                    requested,
                ];
                println!(
                    "pager_raw,{layout},{tree},{op},{ms},{rep},{pass},{unit},{}",
                    fields.map(|v| v.to_string()).join(",")
                );
                results
                    .pager_rows
                    .entry(((layout, tree, op, ms), pass, unit))
                    .or_default()
                    .push(fields);
            }
        }
    }
}

type Key = (&'static str, &'static str, &'static str, u64);

#[derive(Default)]
struct Results {
    rows: BTreeMap<Key, Vec<[u64; 18]>>,
    pager_rows: BTreeMap<(Key, &'static str, usize), Vec<[u64; 18]>>,
    ids: HashMap<(&'static str, &'static str, &'static str), BlobId>,
}

impl Results {
    fn add(&mut self, key: Key, rep: usize, m: Measurement) {
        let (layout, tree, op, ms) = key;
        let fields = m.fields();
        println!(
            "raw,{layout},{tree},{op},{ms},{rep},{}",
            fields.map(|v| v.to_string()).join(",")
        );
        self.rows.entry(key).or_default().push(fields);
    }
    fn summarize(self) {
        for ((layout, tree, op, ms), rows) in self.rows {
            println!("median,{layout},{tree},{op},{ms},3,{}", summary(&rows));
        }
        for (((layout, tree, op, ms), pass, unit), rows) in self.pager_rows {
            println!(
                "pager_median,{layout},{tree},{op},{ms},3,{pass},{unit},{}",
                summary(&rows)
            );
        }
    }
}

fn summary<const N: usize>(rows: &[[u64; N]]) -> String {
    assert_eq!(rows.len(), 3);
    let fields: [String; N] = std::array::from_fn(|i| {
        let mut v = [rows[0][i], rows[1][i], rows[2][i]];
        v.sort_unstable();
        if v[0] == v[2] {
            v[1].to_string()
        } else {
            format!("{}[{}..{}]", v[1], v[0], v[2])
        }
    });
    fields.join(",")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut scale = 1.0f64;
    let mut full_zero = false;
    let mut groups = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scale" => scale = args.next().unwrap().parse().unwrap(),
            "--full-zero" => full_zero = true,
            "--groups" => groups = true,
            "--bench" => {}
            other => panic!("unknown argument {other}"),
        }
    }
    assert!(scale > 0.0 && scale <= 1.0);
    let parent = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    let work = Temp::new(&parent);
    if groups {
        println!("record,layout,tree,groups,min_B,median_B,max_B,min_files,median_files,max_files");
        for (name, mixed) in [("small-full", false), ("mixed-full", true)] {
            print_groups(name, &generate(&work.0.join(name), mixed, 1.0));
        }
        return;
    }
    let mut results = Results::default();
    let start = Instant::now();
    let load = || {
        fs::read_to_string("/proc/loadavg")
            .unwrap_or_default()
            .split_whitespace()
            .next()
            .unwrap_or("unavailable")
            .to_string()
    };
    println!("start scale={scale} full_zero={full_zero} load1={}", load());
    println!(
        "record,layout,tree,op,latency_ms,rep,wall_us,cpu_us,commit_wall_us,commit_cpu_us,head,get,range,put,get_B,range_B,put_B,commit_head,commit_get,commit_range,commit_put,commit_get_B,commit_range_B,commit_put_B"
    );
    println!(
        "pager_record,layout,tree,op,latency_ms,rep,pass,unit_B,wall_us,cpu_us,sidecar,sidecar_hits,head,get,range,sidecar_B,get_B,range_B,fill,fill_B,resolves,local_span_hits,pager_read_B,cache_blob_files,cache_accounted_B,file_requested_B"
    );
    let opts = ContextUploadOptions::default();
    let mut cases = vec![
        ("small", false, scale, &[0, 1, 20][..]),
        ("mixed", true, scale, &[0, 1, 20][..]),
    ];
    if full_zero && scale < 1.0 {
        cases.extend([
            ("small-full", false, 1.0, &[0][..]),
            ("mixed-full", true, 1.0, &[0][..]),
        ]);
    }
    for (name, mixed, tree_scale, latencies) in cases {
        let tree = generate(&work.0.join(name), mixed, tree_scale);
        let pager_workload = PagerWorkload::new(&tree);
        for rep in 0..3 {
            for &latency in latencies {
                for offset in 0..LAYOUTS.len() {
                    let (layout, label) = LAYOUTS[(offset + rep) % LAYOUTS.len()];
                    let dir = Temp::new(&work.0);
                    let store = Arc::new(Store {
                        inner: LocalDirStore::open(&dir.0).unwrap(),
                        latency: Duration::from_millis(latency),
                        counts: Mutex::default(),
                    });
                    let mut receiver = LayoutReceiver::new(store.as_ref(), &opts, layout);
                    for op in ["cold", "unchanged", "small_edit", "mtimes", "middle_edit"] {
                        if !mixed && op == "middle_edit" {
                            continue;
                        }
                        let (id, m) = upload(
                            &tree,
                            op,
                            (rep % 2 == 1) ^ (op == "unchanged"),
                            &mut receiver,
                            &store,
                            &opts,
                        );
                        let id_key = (label, name, if op == "unchanged" { "cold" } else { op });
                        if let Some(previous) = results.ids.insert(id_key, id) {
                            assert_eq!(previous, id, "unstable id for {id_key:?}");
                        }
                        results.add((label, name, op, latency), rep + 1, m);
                        if op == "cold" {
                            for read_op in ["whole", "one_small", "one_large", "list"] {
                                if !mixed && read_op == "one_large" {
                                    continue;
                                }
                                results.add(
                                    (label, name, read_op, latency),
                                    rep + 1,
                                    read(&tree, read_op, &store, id),
                                );
                            }
                            let mut units = [None, Some(256 * 1024)];
                            units.rotate_left(rep % 2);
                            for unit in units {
                                pager_workload.measure(
                                    &store,
                                    id,
                                    (label, name, latency),
                                    rep + 1,
                                    unit,
                                    &mut results,
                                );
                            }
                        }
                        verify(&tree, op, &store.inner, id);
                    }
                }
            }
        }
    }
    results.summarize();
    println!(
        "end elapsed_s={:.3} load1={}",
        start.elapsed().as_secs_f64(),
        load()
    );
}
