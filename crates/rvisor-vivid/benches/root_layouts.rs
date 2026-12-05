//! Boot root-filesystem layouts of one corpus image and drive the guest agent on each.
//! RVISOR_VIVID_FIXTURE=<dir> cargo bench -p rvisor-vivid --bench root_layouts --
//! files-N --work <dir> [--arms ext4-copy,lower-upper,lazy-64k,lazy-8m,lazy-8m-prefetch]
//! [--seed N] [--trials N] [--guest-mib N] [--drop-caches] [--keep]
#![forbid(unsafe_code)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("SKIP root_layouts needs x86-64 Linux with KVM");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> std::process::ExitCode {
    if let Err(error) = bench::run() {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::collections::BTreeMap;
    use std::env;
    use std::error::Error;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
    use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use rvisor_blob::{
        BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_FILL_UNIT, ExtentTree,
        LeafManifest, LocalDirStore, hex_encode,
    };
    use rvisor_image::{
        CorpusManifest, CorpusSpec, DEFAULT_CORPUS_SEED, ImageReader, IngestOptions,
        RootDiskOptions, RootDiskWriter, build_root_disk, build_root_lower, build_root_upper,
        ingest_rootfs_tar, min_root_disk_size, root_disk_tools,
    };
    use rvisor_protocol::vivid_agent::Client;
    use rvisor_protocol::{JobId, PlacementEpoch, RuntimeExec, RuntimeExecResult};
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::x86_64::{
        ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
    };
    use rvisor_worker_pager::{
        DiskTreeWriteOptions, LazyJobDisk, PagerBlobStore, PagerClient, PagerConfig, PagerDaemon,
        SandboxRegistration, WorkingSetList, write_disk_tree,
    };
    use sha2::{Digest, Sha256};

    type Result<T> = std::result::Result<T, Box<dyn Error>>;
    type Metrics = BTreeMap<&'static str, f64>;
    const MIB: u64 = 1 << 20;
    const USAGE: &str = "root_layouts files-N --work <dir> [--arms <list>] [--seed N] [--trials N] [--guest-mib N] [--drop-caches] [--keep]";
    const EXEC_SECONDS: u64 = 1800;

    struct Options {
        corpus: CorpusSpec,
        work: PathBuf,
        arms: Vec<Arm>,
        trials: usize,
        ram_bytes: u64,
        drop_caches: bool,
        keep: bool,
    }

    fn parse_arms(spec: &str) -> Result<Vec<Arm>> {
        if spec.is_empty() {
            return Err(USAGE.into());
        }
        let mut arms = Vec::new();
        for item in spec.split(',') {
            let arm = Arm::parse(item).ok_or(USAGE)?;
            if arms.contains(&arm) {
                return Err(USAGE.into());
            }
            arms.push(arm);
        }
        if arms.is_empty() {
            return Err(USAGE.into());
        }
        Ok(arms)
    }

    fn options() -> Result<Options> {
        let mut args = env::args().skip(1);
        let name = args
            .next()
            .filter(|s| s.starts_with("files-"))
            .ok_or(USAGE)?;
        let (mut seed, mut trials, mut guest_mib) = (DEFAULT_CORPUS_SEED, 5, 1024_u64);
        let (mut work, mut arms, mut drop_caches, mut keep) = (None, None, false, false);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--work" => work = Some(PathBuf::from(args.next().ok_or(USAGE)?)),
                "--arms" => arms = Some(parse_arms(&args.next().ok_or(USAGE)?)?),
                "--seed" => seed = args.next().ok_or(USAGE)?.parse()?,
                "--trials" => trials = args.next().ok_or(USAGE)?.parse()?,
                "--guest-mib" => guest_mib = args.next().ok_or(USAGE)?.parse()?,
                "--drop-caches" => drop_caches = true,
                "--keep" => keep = true,
                "--bench" => {}
                _ => return Err(USAGE.into()),
            }
        }
        if trials == 0 || guest_mib == 0 {
            return Err(USAGE.into());
        }
        Ok(Options {
            corpus: CorpusSpec::parse(&name, seed).ok_or(USAGE)?,
            work: work.ok_or(USAGE)?,
            arms: arms.unwrap_or_else(|| vec![Arm::Copy, Arm::Overlay]),
            trials,
            ram_bytes: guest_mib.checked_mul(MIB).ok_or(USAGE)?,
            drop_caches,
            keep,
        })
    }

    struct WorkDir {
        path: PathBuf,
        keep: bool,
    }
    impl Drop for WorkDir {
        fn drop(&mut self) {
            if !self.keep
                && let Err(e) = fs::remove_dir_all(&self.path)
            {
                eprintln!("remove {}: {e}", self.path.display());
            }
        }
    }

    fn output(cmd: &mut Command) -> Result<Vec<u8>> {
        let out = cmd.output()?;
        if !out.status.success() {
            return Err(format!(
                "{cmd:?}: {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        Ok(out.stdout)
    }

    fn ms(start: Instant) -> f64 {
        start.elapsed().as_secs_f64() * 1000.
    }

    // Use GNU tar to append to the corpus archive. Fix the added entries' metadata so rerunning
    // the same fixture and seed produces the same image id, independent of the host's umask.
    fn archive(
        spec: CorpusSpec,
        fixture: &Path,
        dir: &Path,
        path: &Path,
    ) -> Result<CorpusManifest> {
        let mut file = BufWriter::with_capacity(MIB as usize, File::create(path)?);
        let manifest = spec.write_tar(&mut file)?;
        file.flush()?;
        drop(file);
        let tools = root_disk_tools()?;
        let stage = dir.join("programs");
        fs::create_dir_all(stage.join("sbin"))?;
        for (src, dest) in [
            ("/bin/busybox", "busybox"),
            ("/sbin/rvisor-vivid-agent", "sbin/rvisor-vivid-agent"),
        ] {
            let bytes = output(
                Command::new(&tools.debugfs)
                    .args(["-R", &format!("cat {src}")])
                    .arg(fixture.join("rootfs.ext4")),
            )?;
            if !bytes.starts_with(b"\x7fELF") {
                return Err(format!("missing ELF binary {src} in fixture").into());
            }
            fs::write(stage.join(dest), bytes)?;
        }
        output(
            Command::new("tar")
                .args(["--append", "--file"])
                .arg(path)
                .args([
                    "--format=gnu",
                    "--mtime=@0",
                    "--owner=0",
                    "--group=0",
                    "--mode=0755",
                    "-C",
                ])
                .arg(&stage)
                .args(["busybox", "sbin/rvisor-vivid-agent"]),
        )?;
        Ok(manifest)
    }

    struct LazySource {
        store: Arc<LocalDirStore>,
        tree: ExtentTree,
    }

    struct Image {
        kernel: PathBuf,
        initrd: Vec<u8>,
        ext4: Option<PathBuf>,
        lower: Option<PathBuf>,
        lazy: Option<LazySource>,
        size: u64,
        read_args: Vec<String>,
        checksums: Vec<u8>,
        entries: u64,
        tree: Tree,
    }

    struct Tree {
        enumerate: String,
        verify: String,
        listing: Vec<u8>,
        files: u64,
        bytes: u64,
    }

    struct Listed {
        group: usize,
        path: String,
        dir_len: usize,
        sha256: String,
    }

    // The guest hashes every regular file, group by group, directories and then names in the
    // shell's sorted order, and hashes that listing. Build the same listing from the corpus.
    fn tree(spec: CorpusSpec) -> Result<Tree> {
        let mut roots = vec!["empty".to_owned(), "links".to_owned()];
        let mut groups: Vec<(String, &str)> = Vec::new();
        let mut files = Vec::new();
        let mut bytes = 0;
        let mut buf = vec![0; 64 << 10];
        for index in 0..spec.file_count() {
            let file = spec.file(index);
            let mut content = spec.content(&file);
            let mut hash = Sha256::new();
            loop {
                let len = content.read(&mut buf)?;
                if len == 0 {
                    break;
                }
                hash.update(&buf[..len]);
                bytes += len as u64;
            }
            let path = format!("/{}", file.path);
            let dir_len = path.rfind('/').ok_or("corpus path")? + 1;
            let mut parts = path[1..dir_len].split('/');
            let root = parts
                .next()
                .filter(|s| !s.is_empty())
                .ok_or("corpus file in /")?;
            if !roots.iter().any(|r| r == root) {
                roots.push(root.to_owned());
            }
            let dirs = format!("/{root}/{}", "*/".repeat(parts.count() - 1));
            let name = &path.as_bytes()[dir_len..];
            let names = if name[0] == b'f' && name.get(1).is_some_and(u8::is_ascii_digit) {
                "f[0-9]*"
            } else {
                "*"
            };
            let group = match groups.iter().position(|g| g.0 == dirs) {
                Some(group) if groups[group].1 == names => group,
                Some(_) => return Err(format!("mixed file names under {dirs}").into()),
                None => {
                    groups.push((dirs, names));
                    groups.len() - 1
                }
            };
            files.push(Listed {
                group,
                path,
                dir_len,
                sha256: hex_encode(&hash.finalize()),
            });
        }
        fn key(f: &Listed) -> (usize, (&str, &str)) {
            (f.group, f.path.split_at(f.dir_len))
        }
        files.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
        let mut listing = Sha256::new();
        for file in &files {
            listing.update(format!("{}  {}\n", file.sha256, file.path));
        }
        let loops: String = groups
            .iter()
            .map(|(dirs, names)| {
                format!(r#"for d in {dirs}; do printf '%s\0' "$d"{names}; done; "#)
            })
            .collect();
        Ok(Tree {
            enumerate: format!(
                "set -o pipefail; /busybox find /{} | /busybox wc -l",
                roots.join(" /")
            ),
            verify: format!(
                "set -o pipefail; {{ {loops}}} | /busybox xargs -0 /busybox sha256sum | /busybox sha256sum"
            ),
            listing: format!("{}  -\n", hex_encode(&listing.finalize())).into_bytes(),
            files: spec.file_count(),
            bytes,
        })
    }

    fn setup(opts: &Options, fixture: &Path, dir: &Path) -> Result<Image> {
        let start = Instant::now();
        let tar = dir.join("corpus.tar");
        let manifest = archive(opts.corpus, fixture, dir, &tar)?;
        let tar_bytes = tar.metadata()?.len();
        println!(
            "phase=corpus_tar ms={:.3} tar_bytes={tar_bytes} corpus_tar_sha256={}",
            ms(start),
            manifest.tar_sha256
        );

        let start = Instant::now();
        let entries = manifest.regular_files
            + manifest.directories
            + manifest.symlinks
            + manifest.hard_link_names;
        let budget = 2 * (entries + 3);
        let store_dir = dir.join("store");
        let store = LocalDirStore::open(&store_dir)?;
        let ingest = IngestOptions {
            spool_dir: dir.to_owned(),
            max_archive_bytes: tar_bytes,
            max_layer_uncompressed_bytes: tar_bytes,
            max_total_uncompressed_bytes: tar_bytes,
            max_layer_entries: budget,
            max_total_inodes: budget.try_into()?,
            ..Default::default()
        };
        let image = ingest_rootfs_tar(
            &store,
            BufReader::with_capacity(MIB as usize, File::open(&tar)?),
            Default::default(),
            &ingest,
        )?;
        println!(
            "phase=ingest ms={:.3} image_id={}",
            ms(start),
            hex_encode(&image.image_id.to_bytes())
        );
        if !opts.keep {
            fs::remove_file(tar)?;
        }

        let min = min_root_disk_size(ImageReader::load(&store, &image.image_id)?.index(), &[])?;
        let size = (min + min / 4).next_multiple_of(64 * MIB);
        let need_ext4 = opts.arms.contains(&Arm::Copy);
        let need_lower = opts.arms.iter().any(|&a| a == Arm::Overlay || a.is_lazy());
        let need_lazy = opts.arms.iter().any(|a| a.is_lazy());

        let ext4 = if need_ext4 {
            let start = Instant::now();
            let mut disk_opts = RootDiskOptions::new(size, dir.to_owned());
            disk_opts.writer = RootDiskWriter::Native;
            disk_opts.max_inodes = ingest.max_total_inodes;
            disk_opts.max_staged_bytes = tar_bytes;
            let path = dir.join("root.ext4");
            build_root_disk(&store, &image.image_id, &disk_opts, &path)?;
            println!(
                "phase=build_ext4 ms={:.3} size_bytes={size} allocated_bytes={}",
                ms(start),
                allocated(&path)?
            );
            Some(path)
        } else {
            None
        };
        let lower = if need_lower {
            let start = Instant::now();
            let path = dir.join("lower.erofs");
            let stats = build_root_lower(&store, &image.image_id, &path)?;
            println!(
                "phase=build_lower ms={:.3} size_bytes={} allocated_bytes={}",
                ms(start),
                stats.size_bytes,
                stats.allocated_bytes
            );
            Some(path)
        } else {
            None
        };
        if !opts.keep {
            fs::remove_dir_all(store_dir)?;
        }
        let lazy = if need_lazy {
            let lower_path = lower.as_ref().ok_or("missing lower.erofs")?;
            let start = Instant::now();
            let disk_tree_dir = dir.join("disk-tree-store");
            let disk_tree_store = Arc::new(LocalDirStore::open(&disk_tree_dir)?);
            let lower_file = File::open(lower_path)?;
            let (disk_tree, tree_stats) = write_disk_tree(
                disk_tree_store.as_ref(),
                &lower_file,
                DiskTreeWriteOptions::default(),
            )?;
            println!(
                "phase=disk_tree ms={:.3} blob_store=local-dir data_blobs={} index_nodes={} data_bytes={} index_bytes={} logical_bytes={} root_blob={}",
                ms(start),
                tree_stats.extent.data_blobs_written,
                tree_stats.extent.index_nodes_written,
                tree_stats.extent.data_bytes_written,
                tree_stats.extent.index_bytes_written,
                disk_tree.total_size(),
                hex_encode(&disk_tree.root_blob().to_bytes()),
            );
            Some(LazySource {
                store: disk_tree_store,
                tree: disk_tree,
            })
        } else {
            None
        };

        // write_tar supplies the digests computed from the actual content at sample_indices().
        let mut read_args = args(&["/busybox", "sha256sum"]);
        let mut checksums = Vec::new();
        let mut sample_bytes = 0;
        for sample in &manifest.sample {
            let path = format!("/{}", sample.file.path);
            writeln!(checksums, "{}  {path}", sample.sha256)?;
            read_args.push(path);
            sample_bytes += sample.file.size;
        }
        println!(
            "phase=sample files={} bytes={sample_bytes}",
            manifest.sample.len()
        );
        let start = Instant::now();
        let tree = tree(opts.corpus)?;
        if tree.bytes != manifest.total_file_bytes {
            return Err("corpus content and manifest disagree on bytes".into());
        }
        println!(
            "phase=tree ms={:.3} entries={entries} files={} bytes={} listing_sha256={}",
            ms(start),
            tree.files,
            tree.bytes,
            String::from_utf8_lossy(&tree.listing[..64])
        );
        println!("enumerate: {}", tree.enumerate);
        println!("verify: {}", tree.verify);
        Ok(Image {
            kernel: fixture.join("vmlinux"),
            initrd: fs::read(fixture.join("initrd.cpio"))?,
            ext4,
            lower,
            lazy,
            size,
            read_args,
            checksums,
            entries,
            tree,
        })
    }

    fn allocated(path: &Path) -> io::Result<u64> {
        Ok(path.metadata()?.blocks() * 512)
    }

    // Both native builders use a fixed ext4 feature set. Read the resulting s_feature_ro_compat
    // (superblock offset 0x64) so the report follows any future change to the builder options.
    fn has_quota(path: &Path) -> io::Result<bool> {
        let mut flags = [0; 4];
        File::open(path)?.read_exact_at(&mut flags, 1024 + 0x64)?;
        Ok(u32::from_le_bytes(flags) & 0x100 != 0)
    }

    fn sha256(path: &Path) -> Result<String> {
        let mut hash = Sha256::new();
        let mut file = BufReader::with_capacity(MIB as usize, File::open(path)?);
        loop {
            let bytes = file.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            hash.update(bytes);
            let len = bytes.len();
            file.consume(len);
        }
        Ok(hex_encode(&hash.finalize()))
    }

    fn disk(path: &Path, ro: bool) -> Result<Block<Box<dyn BlockBackend>>> {
        let file = OpenOptions::new().read(true).write(!ro).open(path)?;
        let backend: Box<dyn BlockBackend> = Box::new(FileBlockBackend::new(file)?);
        Ok(Block::new(backend, ro, 256)?)
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    fn console(vm: &X86_64Machine) -> String {
        let bytes = vm.console_output().snapshot();
        String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(8192)..]).into_owned()
    }

    fn exec(
        vm: &X86_64Machine,
        client: &mut Client<UnixStream, UnixStream>,
        label: &str,
        argv: Vec<String>,
    ) -> Result<(f64, Vec<u8>)> {
        let request = RuntimeExec {
            argv,
            env: Vec::new(),
            workdir: None,
            timeout_ms: EXEC_SECONDS * 1000,
        };
        let start = Instant::now();
        let result = client.exec(request);
        let elapsed = ms(start);
        match result {
            Ok(RuntimeExecResult::Exited {
                exit_code: 0,
                stdout,
                stderr,
            }) if stderr.is_empty() => Ok((elapsed, stdout)),
            other => Err(format!("{label} failed: {other:?}\n{}", console(vm)).into()),
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Arm {
        Copy,
        Overlay,
        Lazy64k,
        Lazy8m,
        Lazy8mPrefetch,
    }
    impl Arm {
        fn parse(name: &str) -> Option<Self> {
            match name {
                "ext4-copy" => Some(Self::Copy),
                "lower-upper" => Some(Self::Overlay),
                "lazy-64k" => Some(Self::Lazy64k),
                "lazy-8m" => Some(Self::Lazy8m),
                "lazy-8m-prefetch" => Some(Self::Lazy8mPrefetch),
                _ => None,
            }
        }

        fn name(self) -> &'static str {
            match self {
                Self::Copy => "ext4-copy",
                Self::Overlay => "lower-upper",
                Self::Lazy64k => "lazy-64k",
                Self::Lazy8m => "lazy-8m",
                Self::Lazy8mPrefetch => "lazy-8m-prefetch",
            }
        }

        fn is_lazy(self) -> bool {
            matches!(self, Self::Lazy64k | Self::Lazy8m | Self::Lazy8mPrefetch)
        }

        fn fetch_unit_bytes(self) -> Option<usize> {
            match self {
                Self::Lazy64k => Some(64 * 1024),
                Self::Lazy8m | Self::Lazy8mPrefetch => Some(DEFAULT_FILL_UNIT),
                Self::Copy | Self::Overlay => None,
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Workload {
        Enumerate,
        Verify,
    }
    impl Workload {
        fn name(self) -> &'static str {
            match self {
                Self::Enumerate => "enumerate",
                Self::Verify => "verify",
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct StoreCounts {
        sidecar: u64,
        sidecar_bytes: u64,
        head: u64,
        get: u64,
        get_bytes: u64,
        range: u64,
        range_bytes: u64,
    }

    impl StoreCounts {
        fn reqs(self) -> u64 {
            self.sidecar + self.head + self.get + self.range
        }

        fn bytes(self) -> u64 {
            self.sidecar_bytes + self.get_bytes + self.range_bytes
        }

        fn delta(self, earlier: Self) -> Self {
            Self {
                sidecar: self.sidecar.saturating_sub(earlier.sidecar),
                sidecar_bytes: self.sidecar_bytes.saturating_sub(earlier.sidecar_bytes),
                head: self.head.saturating_sub(earlier.head),
                get: self.get.saturating_sub(earlier.get),
                get_bytes: self.get_bytes.saturating_sub(earlier.get_bytes),
                range: self.range.saturating_sub(earlier.range),
                range_bytes: self.range_bytes.saturating_sub(earlier.range_bytes),
            }
        }
    }

    struct CountingStore {
        inner: Arc<LocalDirStore>,
        sidecar: AtomicU64,
        sidecar_bytes: AtomicU64,
        head: AtomicU64,
        get: AtomicU64,
        get_bytes: AtomicU64,
        range: AtomicU64,
        range_bytes: AtomicU64,
    }

    impl CountingStore {
        fn new(inner: Arc<LocalDirStore>) -> Self {
            Self {
                inner,
                sidecar: AtomicU64::new(0),
                sidecar_bytes: AtomicU64::new(0),
                head: AtomicU64::new(0),
                get: AtomicU64::new(0),
                get_bytes: AtomicU64::new(0),
                range: AtomicU64::new(0),
                range_bytes: AtomicU64::new(0),
            }
        }

        fn snapshot(&self) -> StoreCounts {
            StoreCounts {
                sidecar: self.sidecar.load(Ordering::Relaxed),
                sidecar_bytes: self.sidecar_bytes.load(Ordering::Relaxed),
                head: self.head.load(Ordering::Relaxed),
                get: self.get.load(Ordering::Relaxed),
                get_bytes: self.get_bytes.load(Ordering::Relaxed),
                range: self.range.load(Ordering::Relaxed),
                range_bytes: self.range_bytes.load(Ordering::Relaxed),
            }
        }
    }

    impl BlobStore for CountingStore {
        fn put(&self, id: &BlobId, data: &[u8]) -> std::result::Result<BlobMeta, BlobError> {
            self.inner.put(id, data)
        }

        fn head(&self, id: &BlobId) -> std::result::Result<Option<BlobMeta>, BlobError> {
            self.head.fetch_add(1, Ordering::Relaxed);
            self.inner.head(id)
        }

        fn get(&self, id: &BlobId) -> std::result::Result<Vec<u8>, BlobError> {
            let bytes = self.inner.get(id)?;
            self.get.fetch_add(1, Ordering::Relaxed);
            self.get_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            Ok(bytes)
        }

        fn get_range(
            &self,
            id: &BlobId,
            offset: u64,
            len: usize,
        ) -> std::result::Result<Vec<u8>, BlobError> {
            let bytes = self.inner.get_range(id, offset, len)?;
            self.range.fetch_add(1, Ordering::Relaxed);
            self.range_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            Ok(bytes)
        }

        fn delete(
            &self,
            id: &BlobId,
            version: Option<&str>,
        ) -> std::result::Result<bool, BlobError> {
            self.inner.delete(id, version)
        }

        fn list(
            &self,
            class: Option<BlobClass>,
        ) -> std::result::Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            self.inner.list(class)
        }
    }

    impl PagerBlobStore for CountingStore {
        fn get_leaf_manifest_sidecar(
            &self,
            id: &BlobId,
        ) -> std::result::Result<Option<LeafManifest>, BlobError> {
            let manifest = self.inner.get_leaf_manifest_sidecar(id)?;
            self.sidecar.fetch_add(1, Ordering::Relaxed);
            if let Some(m) = &manifest {
                self.sidecar_bytes
                    .fetch_add(m.encode().len() as u64, Ordering::Relaxed);
            }
            Ok(manifest)
        }

        fn put_leaf_manifest_sidecar(
            &self,
            id: &BlobId,
            manifest: &LeafManifest,
        ) -> std::result::Result<(), BlobError> {
            self.inner.put_leaf_manifest_sidecar(id, manifest)
        }
    }

    struct LazyBackend(Arc<LazyJobDisk<PagerClient>>);

    impl BlockBackend for LazyBackend {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.0.read_at(offset, buf)
        }

        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.0.write_at(offset, buf)
        }

        fn flush(&self) -> io::Result<()> {
            self.0.flush()
        }
    }

    fn pager_config(cache_dir: PathBuf, tree_bytes: u64, fetch_unit_bytes: usize) -> PagerConfig {
        let mut cfg = PagerConfig::new(cache_dir);
        cfg.max_cache_bytes = tree_bytes.saturating_mul(2).max(8 << 30);
        cfg.fetch_unit_bytes = fetch_unit_bytes;
        cfg
    }

    fn next_job_id() -> JobId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        JobId::new(1, NEXT.fetch_add(1, Ordering::Relaxed))
    }

    enum LazyMode {
        Standard,
        Prefetch(BlobId),
        Record,
    }

    struct TrialPaths<'a> {
        private: &'a Path,
        pager_dir: Option<PathBuf>,
    }

    // Fields drop in declaration order: close PagerClient (disk), then shut down the daemon,
    // then remove the short Unix socket path and the per-trial pager directory.
    struct SocketFile(PathBuf);
    impl Drop for SocketFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn next_pager_socket_path() -> PathBuf {
        static NEXT_SOCK: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_SOCK.fetch_add(1, Ordering::Relaxed);
        env::temp_dir().join(format!("rv-p-{}-{id}.sock", std::process::id()))
    }

    // Fields drop in declaration order: shut down daemon before unlinking the Unix socket and
    // removing the per-trial pager directory.
    struct LazySetup<'a> {
        daemon: PagerDaemon,
        store: Arc<CountingStore>,
        src: &'a LazySource,
        pager_path: PathBuf,
        sock: PathBuf,
        socket_file: SocketFile,
        pager_dir: WorkDir,
    }

    struct LazyRun {
        disk: Option<Arc<LazyJobDisk<PagerClient>>>,
        daemon: PagerDaemon,
        store: Arc<CountingStore>,
        job: JobId,
        record: bool,
        _socket: SocketFile,
        _dir: WorkDir,
    }

    fn trial(
        arm: Arm,
        workload: Workload,
        image: &Image,
        opts: &Options,
        paths: TrialPaths<'_>,
        lazy_mode: LazyMode,
    ) -> Result<(Metrics, Option<WorkingSetList>)> {
        let mut row = Metrics::new();

        // Per-trial fresh pager daemon isolation setup (not charged to prepare_ms, matching a
        // worker where the pager daemon is already running and per-job preparation registers the
        // sandbox, creates the upper, connects, opens the lazy disk, and triggers prefetch).
        let mut lazy_setup = if arm.is_lazy() {
            let src = image.lazy.as_ref().ok_or("missing lazy disk tree")?;
            let pager_path = paths.pager_dir.ok_or("missing pager dir")?;
            fs::DirBuilder::new().mode(0o700).create(&pager_path)?;
            let pager_dir = WorkDir {
                path: pager_path.clone(),
                keep: opts.keep,
            };
            let fetch_unit = arm.fetch_unit_bytes().ok_or("missing fetch unit")?;
            let cfg = pager_config(pager_path.join("cache"), src.tree.total_size(), fetch_unit);
            let store = Arc::new(CountingStore::new(Arc::clone(&src.store)));
            let daemon = PagerDaemon::new(cfg, store.clone())?;
            let sock_path = next_pager_socket_path();
            let sock = daemon.bind_unix(&sock_path)?;
            Some(LazySetup {
                daemon,
                store,
                src,
                pager_path,
                sock,
                socket_file: SocketFile(sock_path),
                pager_dir,
            })
        } else {
            None
        };

        // For lazy arms, prepare_ms covers creating the ext4 upper, registering the sandbox with
        // the pager, triggering working-set prefetch (for lazy-8m-prefetch), connecting the pager
        // client, and creating the LazyJobDisk over the extent tree.
        let start = Instant::now();
        let mut lazy = match arm {
            Arm::Copy => {
                let ext4 = image.ext4.as_ref().ok_or("missing root.ext4")?;
                fs::copy(ext4, paths.private)?;
                None
            }
            Arm::Overlay => {
                build_root_upper(image.size, paths.private)?;
                None
            }
            Arm::Lazy64k | Arm::Lazy8m | Arm::Lazy8mPrefetch => {
                let setup = lazy_setup.take().ok_or("missing lazy setup")?;
                build_root_upper(image.size, paths.private)?;
                let job = next_job_id();
                setup.daemon.register_sandbox(SandboxRegistration::new(
                    job,
                    1,
                    PlacementEpoch(1),
                ))?;
                if let LazyMode::Prefetch(ws_blob_id) = lazy_mode {
                    setup.daemon.apply_working_set_prefetch(&ws_blob_id)?;
                }
                let client = PagerClient::connect_unix(job, &setup.sock)?;
                let lazy_upper = setup.pager_path.join("lazy-base-upper.img");
                let lazy_disk = Arc::new(LazyJobDisk::create(
                    setup.src.tree.clone(),
                    client,
                    lazy_upper,
                )?);
                if opts.keep {
                    lazy_disk.keep();
                }
                Some(LazyRun {
                    disk: Some(lazy_disk),
                    daemon: setup.daemon,
                    store: setup.store,
                    job,
                    record: matches!(lazy_mode, LazyMode::Record),
                    _socket: setup.socket_file,
                    _dir: setup.pager_dir,
                })
            }
        };
        row.insert("prepare_ms", ms(start));
        let after_prepare = lazy.as_ref().map(|l| l.store.snapshot());

        let (root, disks, initrd, cmdline) = match arm {
            Arm::Copy => (
                disk(paths.private, false)?,
                vec![],
                None,
                "init=/sbin/rvisor-vivid-agent rvisor.agent=/dev/hvc1",
            ),
            Arm::Overlay => (
                disk(image.lower.as_ref().ok_or("missing lower.erofs")?, true)?,
                vec![disk(paths.private, false)?],
                Some(image.initrd.clone()),
                "rvisor.lower=/dev/vda rvisor.upper=/dev/vdb rvisor.agent=/dev/hvc1",
            ),
            Arm::Lazy64k | Arm::Lazy8m | Arm::Lazy8mPrefetch => {
                let lazy_disk = lazy
                    .as_ref()
                    .and_then(|l| l.disk.as_ref())
                    .ok_or("missing lazy disk")?;
                let backend: Box<dyn BlockBackend> = Box::new(LazyBackend(Arc::clone(lazy_disk)));
                (
                    Block::new(backend, true, 256)?,
                    vec![disk(paths.private, false)?],
                    Some(image.initrd.clone()),
                    "rvisor.lower=/dev/vda rvisor.upper=/dev/vdb rvisor.agent=/dev/hvc1",
                )
            }
        };
        let config = MachineConfig {
            ram_bytes: opts.ram_bytes,
            vcpus: 1,
            initrd,
            extra_cmdline: cmdline.into(),
            console: ConsoleConfig {
                output_capacity: 64 << 10,
                input_capacity: 4096,
                input_queue_size: rvisor_vivid::console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(root),
            output_capacity: 64 << 10,
            agent_channel: Some(Default::default()),
            extra: ExtraDevices {
                disks,
                ..Default::default()
            },
        };
        let mut kernel = File::open(&image.kernel)?;
        let start = Instant::now();
        let prepared = X86_64Machine::build(config, &mut kernel)?;
        row.insert("build_ms", ms(start));
        let socket = prepared
            .take_agent_channel()
            .ok_or("missing agent channel")?;
        if let Some(l) = &lazy
            && l.record
        {
            l.daemon.start_recording(l.job);
        }
        let mut vm = prepared.start()?;
        row.insert("start_ms", ms(start));
        let timeout = Some(Duration::from_secs(60));
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)?;
        if !vm.wait_console(b"serving on /dev/hvc1", start + Duration::from_secs(90)) {
            return Err(format!("waiting for agent: {}", console(&vm)).into());
        }
        let reader = socket.try_clone()?;
        let mut client = Client::hello(reader, socket.try_clone()?)
            .map_err(|e| format!("hello: {e}\n{}", console(&vm)))?;
        row.insert("ready_ms", ms(start));
        let after_ready = lazy.as_ref().map(|l| l.store.snapshot());
        let timeout = Some(Duration::from_secs(EXEC_SECONDS + 10));
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)?;

        let (elapsed, _) = exec(&vm, &mut client, "true", args(&["/busybox", "true"]))?;
        row.insert("exec_ms", elapsed);
        let (elapsed, digests) = exec(&vm, &mut client, "sample", image.read_args.clone())?;
        row.insert("read_ms", elapsed);
        if digests != image.checksums {
            return Err(format!("sample SHA-256 mismatch\n{}", console(&vm)).into());
        }
        let after_read = lazy.as_ref().map(|l| l.store.snapshot());
        match workload {
            // find reads every directory and stats every entry; nothing but the corpus is
            // under these directories. pipefail propagates find failures (including OOM).
            Workload::Enumerate => {
                let (elapsed, count) = exec(
                    &vm,
                    &mut client,
                    "enumerate",
                    args(&["/busybox", "sh", "-c", &image.tree.enumerate]),
                )?;
                row.insert("enumerate_ms", elapsed);
                let count: u64 = std::str::from_utf8(&count)?.trim().parse()?;
                if count != image.entries {
                    return Err(format!(
                        "enumerated {count}, corpus entries {}\n{}",
                        image.entries,
                        console(&vm)
                    )
                    .into());
                }
            }
            Workload::Verify => {
                let (elapsed, listing) = exec(
                    &vm,
                    &mut client,
                    "verify",
                    args(&["/busybox", "sh", "-c", &image.tree.verify]),
                )?;
                row.insert("verify_ms", elapsed);
                if listing != image.tree.listing {
                    return Err(format!(
                        "verify: listing {}, expected {}\n{}",
                        String::from_utf8_lossy(&listing).trim(),
                        String::from_utf8_lossy(&image.tree.listing).trim(),
                        console(&vm)
                    )
                    .into());
                }
            }
        }
        let after_work = lazy.as_ref().map(|l| l.store.snapshot());
        let recorded = if let Some(l) = &lazy
            && l.record
        {
            l.daemon.stop_recording(l.job)
        } else {
            None
        };
        let data = "0123456789abcdef".repeat(256);
        let write = r#"printf '%s' "$1" > /written && /busybox sync && /busybox cat /written"#;
        let (elapsed, readback) = exec(
            &vm,
            &mut client,
            "write",
            args(&["/busybox", "sh", "-c", write, "sh", &data]),
        )?;
        row.insert("write_ms", elapsed);
        if readback != data.as_bytes() {
            return Err(format!("write readback mismatch\n{}", console(&vm)).into());
        }
        let mount = match arm {
            Arm::Copy => " / ext4 rw,",
            Arm::Overlay | Arm::Lazy64k | Arm::Lazy8m | Arm::Lazy8mPrefetch => {
                "^overlay / overlay rw,"
            }
        };
        exec(
            &vm,
            &mut client,
            "check root mount",
            args(&["/busybox", "grep", "-q", mount, "/proc/1/mounts"]),
        )?;
        let start = Instant::now();
        let exit = vm.stop();
        row.insert("stop_ms", ms(start));
        if exit != MachineExit::Stopped {
            return Err(format!("stop: {exit:?}\n{}", console(&vm)).into());
        }
        drop(vm);
        if let Some(mut l) = lazy.take() {
            let disk_stats = l.disk.as_ref().ok_or("missing lazy disk")?.stats();
            l.disk = None;
            l.daemon.shutdown();
            let after_stop = l.store.snapshot();
            let cache = l.daemon.cache_stats();
            let prep = after_prepare.unwrap_or_default();
            let ready = after_ready.unwrap_or_default().delta(prep);
            let read = after_read
                .unwrap_or_default()
                .delta(after_ready.unwrap_or_default());
            let work = after_work
                .unwrap_or_default()
                .delta(after_read.unwrap_or_default());
            row.insert("store_reqs_prepare", prep.reqs() as f64);
            row.insert("store_bytes_prepare", prep.bytes() as f64);
            row.insert("store_reqs_ready", ready.reqs() as f64);
            row.insert("store_bytes_ready", ready.bytes() as f64);
            row.insert("store_reqs_read", read.reqs() as f64);
            row.insert("store_bytes_read", read.bytes() as f64);
            row.insert("store_reqs_work", work.reqs() as f64);
            row.insert("store_bytes_work", work.bytes() as f64);
            row.insert("store_reqs_total", after_stop.reqs() as f64);
            row.insert("store_bytes_total", after_stop.bytes() as f64);
            row.insert("store_gets_total", after_stop.get as f64);
            row.insert("store_get_bytes_total", after_stop.get_bytes as f64);
            row.insert("store_ranges_total", after_stop.range as f64);
            row.insert("store_range_bytes_total", after_stop.range_bytes as f64);
            row.insert("store_sidecars_total", after_stop.sidecar as f64);
            row.insert("store_sidecar_bytes_total", after_stop.sidecar_bytes as f64);
            row.insert("store_heads_total", after_stop.head as f64);
            row.insert("pager_hits", cache.cache_hits as f64);
            row.insert("pager_misses", cache.cache_misses as f64);
            row.insert("pager_coalesced", cache.inflight_coalesced as f64);
            row.insert("pager_upstream_fetches", cache.upstream_fetches as f64);
            row.insert("pager_upstream_bytes", cache.upstream_bytes_fetched as f64);
            row.insert("pager_evictions", cache.evictions as f64);
            row.insert("lazy_base_resolves", disk_stats.base_resolves as f64);
            row.insert("lazy_base_bytes_read", disk_stats.base_bytes_read as f64);
            row.insert(
                "lazy_base_bytes_touched",
                disk_stats.base_bytes_touched as f64,
            );
        }
        row.insert("private_allocated_bytes", allocated(paths.private)? as f64);
        Ok((row, recorded))
    }

    fn fields(row: &Metrics) -> String {
        row.iter()
            .map(|(k, v)| format!("{k}={v:.3}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn summary(arm: Arm, workload: Workload, samples: &[Metrics]) {
        let mut rows = [Metrics::new(), Metrics::new(), Metrics::new()];
        for key in samples[0].keys() {
            let mut v: Vec<_> = samples.iter().map(|s| s[key]).collect();
            v.sort_unstable_by(f64::total_cmp);
            let n = v.len();
            let stats = [v[0], (v[(n - 1) / 2] + v[n / 2]) / 2., v[n - 1]];
            for (row, value) in rows.iter_mut().zip(stats) {
                row.insert(key, value);
            }
        }
        for (stat, row) in ["min", "median", "max"].into_iter().zip(rows) {
            println!(
                "summary arm={} workload={} stat={stat} {}",
                arm.name(),
                workload.name(),
                fields(&row)
            );
        }
    }

    pub fn run() -> Result<()> {
        let opts = options()?;
        let fixture =
            PathBuf::from(env::var_os("RVISOR_VIVID_FIXTURE").ok_or("set RVISOR_VIVID_FIXTURE")?);
        OpenOptions::new().read(true).write(true).open("/dev/kvm")?;
        fs::create_dir_all(&opts.work)?;
        let path = opts
            .work
            .canonicalize()?
            .join(format!("layouts-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let dir = WorkDir {
            path,
            keep: opts.keep,
        };
        let filesystem = String::from_utf8(output(
            Command::new("findmnt")
                .args(["-no", "FSTYPE", "-T"])
                .arg(&dir.path),
        )?)?;
        let arm_names: Vec<&str> = opts.arms.iter().map(|a| a.name()).collect();
        println!(
            "corpus={} seed={} files={} trials={} guest_mib={} vcpus=1 filesystem={} arms={}",
            opts.corpus.name(),
            opts.corpus.seed,
            opts.corpus.file_count(),
            opts.trials,
            opts.ram_bytes / MIB,
            filesystem.trim(),
            arm_names.join(","),
        );
        let image = setup(&opts, &fixture, &dir.path)?;
        let lower_before = match &image.lower {
            Some(lower) => {
                let before = sha256(lower)?;
                println!("phase=lower_before sha256={before}");
                Some(before)
            }
            None => None,
        };
        if let Some(lazy_src) = &image.lazy {
            let tree_bytes = lazy_src.tree.total_size();
            for &arm in &opts.arms {
                if let Some(fetch_unit_bytes) = arm.fetch_unit_bytes() {
                    let cfg = pager_config(PathBuf::new(), tree_bytes, fetch_unit_bytes);
                    println!(
                        "phase=pager_config arm={} blob_store=local-dir fetch_unit_bytes={} prefetch_workers={} max_cache_bytes={}",
                        arm.name(),
                        cfg.fetch_unit_bytes,
                        cfg.prefetch_workers,
                        cfg.max_cache_bytes,
                    );
                }
            }
        }

        let workloads = [Workload::Enumerate, Workload::Verify];
        let mut prefetch_blobs: [Option<BlobId>; 2] = [None, None];
        if opts.arms.contains(&Arm::Lazy8mPrefetch) {
            let lazy_src = image.lazy.as_ref().ok_or("missing lazy disk tree")?;
            for (work_idx, &workload) in workloads.iter().enumerate() {
                let start = Instant::now();
                let rec_private = dir.path.join(format!("record-{}.ext4", workload.name()));
                let rec_pager_dir = dir.path.join(format!("record-pager-{}", workload.name()));
                let (_, recorded) = trial(
                    Arm::Lazy8m,
                    workload,
                    &image,
                    &opts,
                    TrialPaths {
                        private: &rec_private,
                        pager_dir: Some(rec_pager_dir),
                    },
                    LazyMode::Record,
                )?;
                if !opts.keep {
                    fs::remove_file(&rec_private)?;
                }
                let ws = recorded.ok_or("missing recorded working set")?;
                let entries = ws.entries.len();
                let (ws_blob_id, _) = ws.store_to(lazy_src.store.as_ref())?;
                println!(
                    "phase=record workload={} ms={:.3} ws_blob={} entries={entries}",
                    workload.name(),
                    ms(start),
                    hex_encode(&ws_blob_id.to_bytes()),
                );
                prefetch_blobs[work_idx] = Some(ws_blob_id);
            }
        }

        let knob = "/proc/sys/vm/drop_caches";
        let probe = OpenOptions::new().write(true).open(knob);
        println!(
            "drop_caches_requested={} drop_caches_open={}",
            opts.drop_caches,
            if probe.is_ok() {
                "writable"
            } else {
                "unavailable"
            }
        );
        let mut drop_caches = opts.drop_caches && probe.is_ok();
        drop(probe);
        let mut samples: Vec<Vec<Metrics>> =
            vec![Vec::with_capacity(opts.trials); opts.arms.len() * workloads.len()];
        for round in 1..=opts.trials {
            // A machine for each arm and workload. Which arm goes first rotates every round, and
            // which workload goes first within an arm swaps every round.
            for pos in 0..(opts.arms.len() * workloads.len()) {
                let arm_idx = (round - 1 + pos / workloads.len()) % opts.arms.len();
                let work_idx = (round - 1 + pos) % workloads.len();
                let (arm, workload) = (opts.arms[arm_idx], workloads[work_idx]);
                let (name, work) = (arm.name(), workload.name());
                let path = dir.path.join(format!("{round}-{name}-{work}.ext4"));
                if drop_caches {
                    output(&mut Command::new("sync"))?;
                    if let Err(e) = fs::write(knob, b"3\n") {
                        if round != 1 || pos != 0 {
                            return Err(e.into());
                        }
                        eprintln!("drop_caches unavailable: {e}");
                        drop_caches = false;
                    }
                }
                let cache = if drop_caches {
                    "dropped_before_prepare"
                } else {
                    "as_left_by_setup_and_prior_runs"
                };
                println!("phase=begin trial={round} arm={name} workload={work} host_cache={cache}");
                let pager_dir = arm
                    .is_lazy()
                    .then(|| dir.path.join(format!("pager-{round}-{name}-{work}")));
                let lazy_mode = match arm {
                    Arm::Lazy8mPrefetch => {
                        LazyMode::Prefetch(prefetch_blobs[work_idx].ok_or("missing working set")?)
                    }
                    _ => LazyMode::Standard,
                };
                let (row, _) = trial(
                    arm,
                    workload,
                    &image,
                    &opts,
                    TrialPaths {
                        private: &path,
                        pager_dir,
                    },
                    lazy_mode,
                )?;
                let reflink = match arm {
                    Arm::Copy => copy_sharing(&path),
                    Arm::Overlay | Arm::Lazy64k | Arm::Lazy8m | Arm::Lazy8mPrefetch => "na",
                };
                let verified = match workload {
                    Workload::Enumerate => format!("enumerate_entries={}", image.entries),
                    Workload::Verify => format!(
                        "verify_files={} verify_bytes={}",
                        image.tree.files, image.tree.bytes
                    ),
                };
                println!(
                    "run trial={round} arm={name} workload={work} host_cache={cache} {verified} private_quota={} reflink={reflink} {}",
                    has_quota(&path)?,
                    fields(&row)
                );
                samples[arm_idx * workloads.len() + work_idx].push(row);
                if !opts.keep {
                    fs::remove_file(path)?;
                }
            }
        }
        if let (Some(lower), Some(before)) = (&image.lower, &lower_before) {
            let after = sha256(lower)?;
            println!("phase=lower_after sha256={after}");
            if before != &after {
                return Err("shared lower changed".into());
            }
        }
        for (index, rows) in samples.iter().enumerate() {
            summary(
                opts.arms[index / workloads.len()],
                workloads[index % workloads.len()],
                rows,
            );
        }
        Ok(())
    }

    // filefrag uses FIEMAP. A shared extent proves cloning; incomplete maps cannot exclude it.
    fn copy_sharing(path: &Path) -> &'static str {
        let Ok(bytes) = output(Command::new("filefrag").args(["-v"]).arg(path)) else {
            return "unknown";
        };
        let map = String::from_utf8_lossy(&bytes);
        // Match flags on extent rows only. The file name is also printed and may contain
        // any of these words, including when the work directory is called "shared".
        let flags: Vec<_> = map
            .lines()
            .filter_map(|line| {
                let (index, extent) = line.split_once(':')?;
                index.trim().parse::<u64>().ok()?;
                Some(extent.rsplit(':').next()?.trim())
            })
            .flat_map(|flags| flags.split(','))
            .collect();
        if flags.contains(&"shared") {
            "true"
        } else if flags.contains(&"last")
            && !flags.contains(&"unknown_loc")
            && !flags.contains(&"delalloc")
        {
            "false"
        } else {
            "unknown"
        }
    }
}
