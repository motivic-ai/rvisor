//! A Vivid machine restored while its RAM image is only partly on the host, through the worker
//! pager's planner and resolver over an in-process daemon, beside the local warm restore. The
//! `partial-prefetch` arm starts as `partial-cold` and, before it plans, fetches the ranges
//! `restore_touched_ranges` gives for the state; `partial-async-prefetch` overlaps that fetch on
//! a background worker thread concurrently with planning, restore, and start.
//!
//! `RVISOR_VIVID_FIXTURE=<dir> cargo bench -p rvisor-vivid --bench restore_partial`
//!
//! Settings, all `RVISOR_VIVID_*`: `TRIALS` (5), `RAM_MIB` (256), `VCPUS` (1), `HELD_MIB` (4,
//! random bytes the guest holds in its tmpfs across the save), `ORIGIN_DELAY_MS` (20, for every
//! read of the origin store), `FETCH_UNIT_KIB` (the pager's default), `WORKDIR` (the system's
//! temporary directory).

#![forbid(unsafe_code)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("SKIP restore_partial needs x86-64 Linux; no measurements");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::collections::BTreeMap;
    use std::env;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    };
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::{
        BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_BLOB_CAP, DEFAULT_LEAF_SIZE,
        ExtentSource, ExtentTree, ExtentTreeWriter, LeafManifest, LocalDirStore,
    };
    use rvisor_kernel_platform::kvm::missing::probe_userfaultfd;
    use rvisor_protocol::{JobId, PlacementEpoch};
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::console::DEFAULT_INPUT_QUEUE_SIZE;
    use rvisor_vivid::monitor::probe_kvm;
    use rvisor_vivid::ram_image::{RamImage, RamPiece};
    use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};
    use rvisor_worker_pager::{
        PagerBlobStore, PagerClient, PagerConfig, PagerDaemon, RamRegion, RamRestoreCounters,
        RamRestorePlan, RamRestoreResolver, SandboxRegistration, fetch_image_ranges,
    };

    const MIB: u64 = 1 << 20;
    const TIMEOUT: Duration = Duration::from_secs(120);
    const HASH: &str = "value=$(/bin/busybox sha256sum /tmp/held)";
    const ARMS: [&str; 6] = [
        "mapped",
        "partial-cold",
        "partial-replay",
        "partial-resident",
        "partial-prefetch",
        "partial-async-prefetch",
    ];
    type Span = (u64, u64);

    struct Dir(PathBuf);

    impl Dir {
        fn new(parent: &Path) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let p = parent.join(format!(
                    "rp-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Relaxed)
                ));
                match fs::DirBuilder::new().mode(0o700).create(&p) {
                    Ok(()) => return Self(p),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create work directory: {e}"),
                }
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setting(name: &str, default: u64) -> u64 {
        env::var_os(format!("RVISOR_VIVID_{name}")).map_or(default, |v| {
            v.to_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| panic!("invalid RVISOR_VIVID_{name}"))
        })
    }

    struct Store {
        inner: LocalDirStore,
        delay: Duration,
        calls: AtomicU64,
        bytes: AtomicU64,
        heads: AtomicU64,
        manifests: AtomicU64,
    }

    impl Store {
        fn payload(
            &self,
            read: impl FnOnce() -> Result<Vec<u8>, BlobError>,
        ) -> Result<Vec<u8>, BlobError> {
            self.calls.fetch_add(1, Relaxed);
            thread::sleep(self.delay);
            let data = read()?;
            self.bytes.fetch_add(data.len() as u64, Relaxed);
            Ok(data)
        }

        fn counts(&self) -> [u64; 4] {
            [&self.calls, &self.bytes, &self.heads, &self.manifests].map(|n| n.load(Relaxed))
        }
    }

    impl BlobStore for Store {
        fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
            self.payload(|| self.inner.get(id))
        }
        fn get_range(&self, id: &BlobId, off: u64, len: usize) -> Result<Vec<u8>, BlobError> {
            self.payload(|| self.inner.get_range(id, off, len))
        }
        fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
            self.heads.fetch_add(1, Relaxed);
            thread::sleep(self.delay);
            self.inner.head(id)
        }
        fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            self.inner.list(class)
        }
        fn put(&self, id: &BlobId, bytes: &[u8]) -> Result<BlobMeta, BlobError> {
            self.inner.put(id, bytes)
        }
        fn delete(&self, id: &BlobId, version: Option<&str>) -> Result<bool, BlobError> {
            self.inner.delete(id, version)
        }
    }

    impl PagerBlobStore for Store {
        fn get_leaf_manifest_sidecar(
            &self,
            id: &BlobId,
        ) -> Result<Option<LeafManifest>, BlobError> {
            self.manifests.fetch_add(1, Relaxed);
            thread::sleep(self.delay);
            self.inner.get_leaf_manifest_sidecar(id)
        }
        fn put_leaf_manifest_sidecar(
            &self,
            id: &BlobId,
            manifest: &LeafManifest,
        ) -> Result<(), BlobError> {
            self.inner.put_leaf_manifest_sidecar(id, manifest)
        }
    }

    struct Pager {
        daemon: PagerDaemon,
        dir: Dir,
        job: JobId,
    }

    impl Pager {
        fn new(s: &Snapshot) -> Self {
            let dir = Dir::new(&s.dir.0);
            let mut cfg = PagerConfig::new(dir.0.join("cache"));
            cfg.fetch_unit_bytes = s.unit;
            cfg.max_cache_bytes = s.tree.total_size();
            let daemon = PagerDaemon::new(cfg, s.store.clone()).unwrap();
            daemon.bind_unix(dir.0.join("sock")).unwrap();
            let job = JobId::new(1, 1);
            daemon
                .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
                .unwrap();
            Self { daemon, dir, job }
        }

        fn client(&self) -> PagerClient {
            PagerClient::connect_unix(self.job, self.dir.0.join("sock")).unwrap()
        }
    }

    struct Region {
        image: RamImage,
        placements: Option<Mutex<Vec<Span>>>,
    }

    impl Region {
        fn placed(&self, off: u64, len: u64) {
            if let Some(spans) = &self.placements {
                spans.lock().unwrap().push((off, len));
            }
        }
    }

    impl RamRegion for Region {
        fn map_piece(
            &self,
            off: u64,
            fd: BorrowedFd<'_>,
            file_off: u64,
            len: u64,
        ) -> io::Result<()> {
            self.image
                .map_piece(off, fd, file_off, len)
                .map_err(io::Error::other)?;
            self.placed(off, len);
            Ok(())
        }
        fn fill(&self, off: u64, bytes: &[u8]) -> io::Result<()> {
            self.image.fill(off, bytes).map_err(io::Error::other)?;
            self.placed(off, bytes.len() as u64);
            Ok(())
        }
        fn host_page_size(&self) -> u64 {
            self.image.host_page_size()
        }
    }

    fn config(ram_bytes: u64, vcpus: u8, path: &Path) -> MachineConfig {
        let file = File::options().read(true).write(true).open(path).unwrap();
        let backend: Box<dyn BlockBackend> = Box::new(FileBlockBackend::new(file).unwrap());
        MachineConfig {
            ram_bytes,
            vcpus,
            initrd: None,
            extra_cmdline: "init=/sbin/vivid-init".into(),
            console: ConsoleConfig {
                output_capacity: 65536,
                input_capacity: 4096,
                input_queue_size: DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(Block::new(backend, false, 256).unwrap()),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        }
    }

    fn wait(m: &mut X86_64Machine, marker: &str) {
        if !m.wait_console(marker.as_bytes(), Instant::now() + TIMEOUT) {
            let exit = m.stop();
            panic!(
                "missing {marker:?}; guest exit {exit:?}\n{}",
                String::from_utf8_lossy(&m.console_output().snapshot())
            );
        }
    }

    fn command(m: &mut X86_64Machine, tag: &str, cmd: &str) -> String {
        // The shell's input echo contains neither the expanded status nor the end marker.
        let line = format!(
            "value=ok; {cmd}; rc=$?; printf '\\nRP-%s %s %s END-%s\\n' {tag} \"$rc\" \"${{value%% *}}\" {tag}\n"
        );
        let mut pending = line.as_bytes();
        let deadline = Instant::now() + TIMEOUT;
        while !pending.is_empty() {
            let sent = m.write_console_input(pending);
            pending = &pending[sent..];
            if sent == 0 {
                assert!(Instant::now() < deadline, "queueing {tag}");
                thread::sleep(Duration::from_millis(1));
            }
        }
        wait(m, &format!("END-{tag}"));
        let output = m.console_output().snapshot();
        let text = String::from_utf8_lossy(&output);
        let prefix = format!("RP-{tag} ");
        let reply = text
            .lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing {tag} reply: {text}"));
        let mut words = reply.split_whitespace();
        assert_eq!(words.next(), Some("0"), "{tag}: {reply}");
        words.next().expect("guest reply value").into()
    }

    struct Snapshot {
        dir: Dir,
        state: Vec<u8>,
        hash: String,
        vcpus: u8,
        tree: ExtentTree,
        blobs: Vec<(BlobId, BlobMeta)>,
        data_bytes: u64,
        store: Arc<Store>,
        unit: usize,
    }

    impl Snapshot {
        fn new(fixture: &Path, dir: Dir, ram_bytes: u64, vcpus: u8, held_mib: u64) -> Self {
            let held = held_mib * MIB;
            let disk = dir.0.join("root");
            fs::copy(fixture.join("rootfs.ext4"), &disk).unwrap();
            let ram = dir.0.join("ram");
            let (state, hash) = {
                let mut guest = X86_64Machine::start(
                    config(ram_bytes, vcpus, &disk),
                    &mut File::open(fixture.join("vmlinux")).unwrap(),
                )
                .unwrap();
                wait(&mut guest, "VIVID-FIXTURE-READY");
                wait(&mut guest, "# ");
                let hash = command(
                    &mut guest,
                    "save",
                    &format!(
                        "dd if=/dev/urandom of=/tmp/held bs=1048576 count={held_mib} 2>/dev/null && [ \"$(wc -c < /tmp/held)\" -eq {held} ] && {HASH}"
                    ),
                );
                assert!(
                    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                    "bad SHA-256 {hash}"
                );
                guest.pause().unwrap();
                let state = guest.save_state().unwrap();
                guest.save_ram(&mut File::create(&ram).unwrap()).unwrap();
                assert_eq!(guest.stop(), MachineExit::Stopped);
                (state, hash)
            };
            let inner = LocalDirStore::open(dir.0.join("store")).unwrap();
            let mut input = File::open(&ram).unwrap();
            assert_eq!(input.metadata().unwrap().len(), ram_bytes);
            let mut writer = ExtentTreeWriter::new(&inner, ram_bytes, DEFAULT_BLOB_CAP).unwrap();
            let mut chunk = vec![0; MIB as usize];
            for off in (0..ram_bytes).step_by(chunk.len()) {
                input.read_exact(&mut chunk).unwrap();
                writer.write_range(off, &chunk).unwrap();
            }
            let (tree, _) = writer.finish().unwrap();
            let blobs = inner.list(Some(BlobClass::Data)).unwrap();
            let mut sizes = BTreeMap::new();
            for (id, meta) in &blobs {
                let bytes = inner.get(id).unwrap();
                let (actual, manifest) =
                    LeafManifest::compute(BlobClass::Data, &bytes, DEFAULT_LEAF_SIZE).unwrap();
                assert_eq!(*id, actual);
                inner.put_leaf_manifest_sidecar(id, &manifest).unwrap();
                *sizes.entry(meta.size).or_insert(0usize) += 1;
            }
            let data_bytes: u64 = tree
                .all_runs()
                .iter()
                .filter(|r| matches!(r.source, ExtentSource::Blob { .. }))
                .map(|r| r.len)
                .sum();
            let unit = usize::try_from(setting(
                "FETCH_UNIT_KIB",
                (PagerConfig::new(&dir.0).fetch_unit_bytes / 1024) as u64,
            ))
            .unwrap()
            .checked_mul(1024)
            .unwrap();
            let delay_ms = setting("ORIGIN_DELAY_MS", 20);
            println!(
                "image ram_bytes={ram_bytes} zero_bytes={} data_bytes={data_bytes} blobs={} blob_cap_bytes={DEFAULT_BLOB_CAP} fetch_unit_bytes={unit} origin_delay_ms={delay_ms} vcpus={vcpus} held_bytes={held} sha256={hash}",
                ram_bytes - data_bytes,
                blobs.len()
            );
            for (size, count) in sizes {
                println!("blobs size_bytes={size} count={count}");
            }
            let store = Arc::new(Store {
                inner,
                delay: Duration::from_millis(delay_ms),
                calls: 0.into(),
                bytes: 0.into(),
                heads: 0.into(),
                manifests: 0.into(),
            });
            Self {
                dir,
                state,
                hash,
                vcpus,
                tree,
                blobs,
                data_bytes,
                store,
                unit,
            }
        }

        fn residency(&self, when: &str) {
            let ram = self.dir.0.join("ram");
            let files = std::iter::once(ram).chain(
                self.blobs
                    .iter()
                    .map(|(id, _)| self.store.inner.blob_path(id).unwrap()),
            );
            let result = Command::new("fincore")
                .args(["--bytes", "--noheadings", "--output", "RES"])
                .args(files)
                .output();
            match result {
                Ok(out) if out.status.success() => {
                    let text = String::from_utf8(out.stdout).unwrap();
                    let bytes: Vec<u64> = text
                        .split_whitespace()
                        .map(|n| n.parse().unwrap())
                        .collect();
                    assert_eq!(bytes.len(), self.blobs.len() + 1);
                    println!(
                        "residency when={when} method=fincore ram_resident_bytes={} data_blob_resident_bytes={} data_blob_bytes={}",
                        bytes[0],
                        bytes[1..].iter().sum::<u64>(),
                        self.blobs.iter().map(|(_, m)| m.size).sum::<u64>()
                    );
                }
                _ => {
                    println!("residency when={when} status=not_sampled reason=fincore_unavailable")
                }
            }
        }
    }

    #[derive(Default)]
    struct Profile {
        order: Vec<Span>,
        placed: Vec<Span>,
    }

    // A file mapping installed in prepare cannot also be registered with userfaultfd.
    // First-touch requests are pages, but the resolver installs clipped blob spans.
    fn watch_ranges(missing: &[Span], placed: &[Span]) -> Vec<Span> {
        let mut watch = Vec::new();
        let mut placed = placed.iter().copied().peekable();
        for &(start, len) in missing {
            let end = start + len;
            let mut cursor = start;
            while let Some((off, size)) = placed.next_if(|&(off, _)| off < end) {
                assert!(cursor <= off && off + size <= end);
                if cursor < off {
                    watch.push((cursor, off - cursor));
                }
                cursor = off + size;
            }
            if cursor < end {
                watch.push((cursor, end - cursor));
            }
        }
        assert!(placed.next().is_none());
        watch
    }

    type Resolver = RamRestoreResolver<PagerClient, Region>;
    type Live = Arc<Mutex<Resolver>>;
    type Metrics = BTreeMap<String, Option<f64>>;

    fn profile(r: &Resolver) -> Profile {
        let mut placed =
            std::mem::take(&mut *r.region().placements.as_ref().unwrap().lock().unwrap());
        placed.sort_unstable();
        Profile {
            order: r.first_touch_order(),
            placed,
        }
    }

    fn counters(
        live: Option<&Live>,
        store: &Store,
        baseline: [u64; 4],
        replay_calls: u64,
    ) -> Metrics {
        let guard = live.map(|r| r.lock().unwrap());
        let c = guard
            .as_ref()
            .map_or_else(RamRestoreCounters::default, |r| r.counters());
        let totals = store.counts();
        let [calls, bytes, heads, manifests] = std::array::from_fn(|i| totals[i] - baseline[i]);
        assert_eq!(
            c.bytes_mapped + c.bytes_filled,
            c.resident_bytes_at_plan + c.bytes_fetched_by_faults
        );
        [
            ("resident_pieces_at_plan", c.resident_pieces_at_plan),
            ("resident_bytes_at_plan", c.resident_bytes_at_plan),
            ("bytes_mapped", c.bytes_mapped),
            ("bytes_filled", c.bytes_filled),
            ("faults_resolved", c.faults_resolved),
            ("replay_calls", replay_calls),
            ("demand_faults", c.faults_resolved - replay_calls),
            ("bytes_fetched_by_faults", c.bytes_fetched_by_faults),
            ("pager_requests", c.pager_requests),
            ("retries", c.retries),
            (
                "total_blocked_ns",
                c.total_blocked.as_nanos().try_into().unwrap(),
            ),
            ("upstream_fetches", calls),
            ("upstream_bytes", bytes),
            ("upstream_heads", heads),
            ("upstream_manifests", manifests),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), live.map(|_| v as f64)))
        .collect()
    }

    fn fields(values: &Metrics) -> String {
        values
            .iter()
            .map(|(k, v)| format!("{k}={}", v.map_or_else(|| "-".into(), |n| n.to_string())))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn ms(d: Duration) -> f64 {
        d.as_nanos() as f64 / 1_000_000.
    }

    fn trial(
        s: &Snapshot,
        arm: &str,
        trial: u64,
        pager: Option<&Pager>,
        replay: &Profile,
    ) -> (Metrics, Profile) {
        let dir = Dir::new(&s.dir.0);
        let disk = dir.0.join("root");
        fs::copy(s.dir.0.join("root"), &disk).unwrap();
        let ram_bytes = s.tree.total_size();
        let cfg = config(ram_bytes, s.vcpus, &disk);
        let image = File::open(s.dir.0.join("ram")).unwrap();
        let client = pager.map(Pager::client);
        let prefetch_client = (arm == "partial-async-prefetch")
            .then(|| pager.expect("async prefetch pager").client());
        let baseline = s.store.counts();
        let mut live = None;
        let mut replay_calls = 0;
        let asked = Arc::new(AtomicU64::new(0));
        let (mut plan_ms, mut prepare_ms) = (None, None);
        let (mut prefetch_ms, mut prefetch_fetches) = (None, None);
        let start = Instant::now();
        let mut async_prefetch = prefetch_client.map(|mut prefetch_client| {
            let state = s.state.clone();
            let tree = s.tree.clone();
            let store = s.store.clone();
            let start_calls = baseline[0];
            thread::spawn(move || {
                let touched = X86_64Machine::restore_touched_ranges(&state).unwrap();
                fetch_image_ranges(&tree, &touched, &mut prefetch_client).unwrap();
                let elapsed = ms(start.elapsed());
                let fetches = (store.counts()[0] - start_calls) as f64;
                (elapsed, fetches)
            })
        });
        let prepared = if let Some(mut client) = client {
            if arm == "partial-prefetch" {
                let touched = X86_64Machine::restore_touched_ranges(&s.state).unwrap();
                fetch_image_ranges(&s.tree, &touched, &mut client).unwrap();
                prefetch_ms = Some(ms(start.elapsed()));
                prefetch_fetches = Some((s.store.counts()[0] - baseline[0]) as f64);
            }
            let t = Instant::now();
            let mut plan = RamRestorePlan::build(&s.tree, ram_bytes, &mut client).unwrap();
            plan_ms = Some(ms(t.elapsed()));
            let resident = plan.resident_bytes();
            assert_eq!(resident + plan.missing_bytes(), s.data_bytes);
            match arm {
                "partial-resident" => assert_eq!(resident, s.data_bytes),
                "partial-prefetch" => assert!(0 < resident && resident < s.data_bytes),
                "partial-async-prefetch" => assert!(resident < s.data_bytes),
                _ => assert_eq!(resident, 0),
            }
            let missing = watch_ranges(&plan.missing_ranges(), &replay.placed);
            X86_64Machine::restore_partial(cfg, &s.state, &missing, |image| {
                let t = Instant::now();
                let record = trial == 0 || arm == "partial-replay";
                let region = Region {
                    image,
                    placements: record.then(Mutex::default),
                };
                plan.apply_resident(&region).unwrap();
                let r = RamRestoreResolver::from_plan(
                    s.tree.clone(),
                    &plan,
                    client,
                    region,
                    if trial == 0 { usize::MAX } else { 0 },
                )
                .unwrap();
                if arm == "partial-replay" {
                    r.resolve_in_order(&replay.order).unwrap();
                    assert_eq!(
                        profile(&r).placed,
                        replay.placed,
                        "replay installed different spans"
                    );
                    replay_calls = r.counters().faults_resolved;
                }
                let r = Arc::new(Mutex::new(r));
                live = Some(r.clone());
                prepare_ms = Some(ms(t.elapsed()));
                let asked = asked.clone();
                Ok(move |off, len| {
                    asked.fetch_add(1, Relaxed);
                    r.lock()
                        .unwrap()
                        .on_missing(off, len)
                        .map_err(io::Error::other)
                })
            })
            .unwrap()
        } else {
            X86_64Machine::restore_mapped(
                cfg,
                &s.state,
                &[RamPiece {
                    image_offset: 0,
                    file: image.as_fd(),
                    file_offset: 0,
                    len: ram_bytes,
                }],
            )
            .unwrap()
        };
        let restore = ms(start.elapsed());
        let restored = counters(live.as_ref(), &s.store, baseline, replay_calls);
        if arm == "partial-prefetch" {
            // A resolve that fails is not counted as a fault resolved: count the asks too.
            assert_eq!(
                asked.load(Relaxed),
                0,
                "prefetched restore asked its resolver"
            );
            assert_eq!(
                restored["demand_faults"],
                Some(0.),
                "prefetched restore faulted"
            );
            assert_eq!(restored["upstream_fetches"], prefetch_fetches);
        }
        let mut guest = prepared.start().unwrap();
        assert_eq!(command(&mut guest, "reply", "value=$((20+22))"), "42");
        let reply = ms(start.elapsed());
        if let Some(handle) = async_prefetch.take() {
            let (elapsed, fetches) = handle.join().unwrap();
            prefetch_ms = Some(elapsed);
            prefetch_fetches = Some(fetches);
        }
        if trial == 0 {
            let trained = profile(&live.unwrap().lock().unwrap());
            assert!(!trained.order.is_empty());
            assert_eq!(guest.stop(), MachineExit::Stopped);
            return (Metrics::new(), trained);
        }
        let first = counters(live.as_ref(), &s.store, baseline, replay_calls);
        let times: Metrics = [
            ("restore_ms", Some(restore)),
            ("prefetch_ms", prefetch_ms),
            ("prefetch_upstream_fetches", prefetch_fetches),
            ("plan_ms", plan_ms),
            ("prepare_ms", prepare_ms),
            ("first_reply_ms", Some(reply)),
            ("restore_demand_faults", restored["demand_faults"]),
            ("restore_upstream_fetches", restored["upstream_fetches"]),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v))
        .collect();
        println!(
            "run arm={arm} trial={trial} {} reply=42 {}",
            fields(&times),
            fields(&first)
        );
        let t = Instant::now();
        assert_eq!(command(&mut guest, "walk", "ls -lR /bin >/dev/null"), "ok");
        let walk = ms(t.elapsed());
        println!("work arm={arm} trial={trial} name=walk_bin ms={walk} rc=0");
        let t = Instant::now();
        let hash = command(&mut guest, "hash", HASH);
        let hash_ms = ms(t.elapsed());
        assert_eq!(
            hash, s.hash,
            "restored tmpfs SHA-256, arm={arm} trial={trial}"
        );
        let end = counters(live.as_ref(), &s.store, baseline, replay_calls);
        println!(
            "work arm={arm} trial={trial} name=hash_tmpfs ms={hash_ms} rc=0 sha256={hash} {}",
            fields(&end)
        );
        assert_eq!(guest.stop(), MachineExit::Stopped);
        if arm == "partial-resident" {
            for k in [
                "upstream_fetches",
                "upstream_bytes",
                "faults_resolved",
                "bytes_fetched_by_faults",
            ] {
                assert_eq!(end[k], Some(0.), "resident {k}");
            }
        } else if pager.is_some() {
            assert!(
                end["upstream_bytes"].unwrap() > 0. && end["upstream_fetches"].unwrap() > 0.,
                "empty cold cache must read a payload"
            );
        }
        let mut metrics = times;
        metrics.insert("walk_ms".into(), Some(walk));
        metrics.insert("hash_ms".into(), Some(hash_ms));
        for (phase, counts) in [("first", first), ("end", end)] {
            metrics.extend(counts.into_iter().map(|(k, v)| (format!("{phase}_{k}"), v)));
        }
        (metrics, Profile::default())
    }

    fn summary(arm: &str, samples: &[Metrics]) {
        let mut rows = [Metrics::new(), Metrics::new(), Metrics::new()];
        for key in samples[0].keys() {
            let mut v: Vec<_> = samples.iter().filter_map(|s| s[key]).collect();
            let n = v.len();
            let stats = if n == 0 {
                [None; 3]
            } else {
                assert_eq!(n, samples.len());
                v.sort_unstable_by(f64::total_cmp);
                [v[0], (v[(n - 1) / 2] + v[n / 2]) / 2., v[n - 1]].map(Some)
            };
            for (row, val) in rows.iter_mut().zip(stats) {
                row.insert(key.clone(), val);
            }
        }
        for (stat, row) in ["min", "median", "max"].into_iter().zip(rows) {
            println!("summary arm={arm} stat={stat} {}", fields(&row));
        }
    }

    pub fn run() {
        if let Err(e) = probe_kvm() {
            println!("SKIP restore_partial needs KVM ({e:?}); no measurements");
            return;
        }
        if let Err(e) = probe_userfaultfd() {
            println!("SKIP restore_partial needs kernel-mode userfaultfd ({e:?}); no measurements");
            return;
        }
        let Some(fixture) = env::var_os("RVISOR_VIVID_FIXTURE")
            .map(PathBuf::from)
            .filter(|p| p.join("vmlinux").is_file() && p.join("rootfs.ext4").is_file())
        else {
            println!(
                "SKIP restore_partial needs RVISOR_VIVID_FIXTURE with vmlinux and rootfs.ext4; no measurements"
            );
            return;
        };
        let trials = setting("TRIALS", 5);
        assert!(trials > 0);
        let root = env::var_os("RVISOR_VIVID_WORKDIR").map_or_else(env::temp_dir, PathBuf::from);
        let dir = Dir::new(&root);
        let fs_type = Command::new("findmnt")
            .args(["-no", "FSTYPE", "-T"])
            .arg(&dir.0)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map_or_else(
                || "unknown".into(),
                |o| String::from_utf8_lossy(&o.stdout).trim().to_owned(),
            );
        let held_mib = setting("HELD_MIB", 4);
        println!(
            "setup trials={trials} filesystem={fs_type} guest_setup={held_mib}MiB_urandom_in_tmpfs guest_work=ls_-lR_/bin,sha256_tmpfs"
        );
        let s = Snapshot::new(
            &fixture,
            dir,
            setting("RAM_MIB", 256).checked_mul(MIB).unwrap(),
            setting("VCPUS", 1).try_into().unwrap(),
            held_mib,
        );
        let empty = Profile::default();
        let (_, replay) = trial(&s, "partial-cold", 0, Some(&Pager::new(&s)), &empty);
        println!(
            "profile ranges={} bytes={} installed_bytes={}",
            replay.order.len(),
            replay.order.iter().map(|r| r.1).sum::<u64>(),
            replay.placed.iter().map(|r| r.1).sum::<u64>()
        );
        let resident = Pager::new(&s);
        for (id, meta) in &s.blobs {
            resident
                .daemon
                .cache()
                .prefetch_range(*id, 0, meta.size)
                .unwrap();
        }
        let mut samples: [Vec<Metrics>; ARMS.len()] = Default::default();
        s.residency("before");
        for round in 0..trials {
            for pos in 0..ARMS.len() {
                let idx = (round as usize + pos) % ARMS.len();
                let fresh = matches!(idx, 1 | 2 | 4 | 5).then(|| Pager::new(&s));
                let pager = if idx == 3 {
                    Some(&resident)
                } else {
                    fresh.as_ref()
                };
                let (row, _) = trial(
                    &s,
                    ARMS[idx],
                    round + 1,
                    pager,
                    if idx == 2 { &replay } else { &empty },
                );
                samples[idx].push(row);
            }
        }
        s.residency("after");
        for (arm, rows) in ARMS.into_iter().zip(samples) {
            summary(arm, &rows);
        }
    }
}
