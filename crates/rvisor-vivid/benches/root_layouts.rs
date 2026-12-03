//! Boot two layouts of one corpus image and drive the guest agent on each.
//! RVISOR_VIVID_FIXTURE=<dir> cargo bench -p rvisor-vivid --bench root_layouts --
//! files-N --work <dir> [--seed N] [--trials N] [--guest-mib N] [--drop-caches] [--keep]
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
    use std::time::{Duration, Instant};

    use rvisor_blob::{LocalDirStore, hex_encode};
    use rvisor_guest::agent::Client;
    use rvisor_image::{
        CorpusManifest, CorpusSpec, DEFAULT_CORPUS_SEED, ImageReader, IngestOptions,
        RootDiskOptions, RootDiskWriter, build_root_disk, build_root_lower, build_root_upper,
        ingest_rootfs_tar, min_root_disk_size, root_disk_tools,
    };
    use rvisor_protocol::{WardenExec, WardenExecResult};
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::x86_64::{
        ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
    };
    use sha2::{Digest, Sha256};

    type Result<T> = std::result::Result<T, Box<dyn Error>>;
    type Metrics = BTreeMap<&'static str, f64>;
    const MIB: u64 = 1 << 20;
    const USAGE: &str = "root_layouts files-N --work <dir> [--seed N] [--trials N] [--guest-mib N] [--drop-caches] [--keep]";
    const EXEC_SECONDS: u64 = 1800;

    struct Options {
        corpus: CorpusSpec,
        work: PathBuf,
        trials: usize,
        ram_bytes: u64,
        drop_caches: bool,
        keep: bool,
    }

    fn options() -> Result<Options> {
        let mut args = env::args().skip(1);
        let name = args
            .next()
            .filter(|s| s.starts_with("files-"))
            .ok_or(USAGE)?;
        let (mut seed, mut trials, mut guest_mib) = (DEFAULT_CORPUS_SEED, 5, 1024_u64);
        let (mut work, mut drop_caches, mut keep) = (None, false, false);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--work" => work = Some(PathBuf::from(args.next().ok_or(USAGE)?)),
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

    struct Image {
        kernel: PathBuf,
        initrd: Vec<u8>,
        ext4: PathBuf,
        lower: PathBuf,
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

        let start = Instant::now();
        let min = min_root_disk_size(ImageReader::load(&store, &image.image_id)?.index(), &[])?;
        let size = (min + min / 4).next_multiple_of(64 * MIB);
        let mut disk_opts = RootDiskOptions::new(size, dir.to_owned());
        disk_opts.writer = RootDiskWriter::Native;
        disk_opts.max_inodes = ingest.max_total_inodes;
        disk_opts.max_staged_bytes = tar_bytes;
        let ext4 = dir.join("root.ext4");
        build_root_disk(&store, &image.image_id, &disk_opts, &ext4)?;
        println!(
            "phase=build_ext4 ms={:.3} size_bytes={size} allocated_bytes={}",
            ms(start),
            allocated(&ext4)?
        );
        let start = Instant::now();
        let lower = dir.join("lower.erofs");
        let stats = build_root_lower(&store, &image.image_id, &lower)?;
        println!(
            "phase=build_lower ms={:.3} size_bytes={} allocated_bytes={}",
            ms(start),
            stats.size_bytes,
            stats.allocated_bytes
        );
        if !opts.keep {
            fs::remove_dir_all(store_dir)?;
        }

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
        let request = WardenExec {
            argv,
            env: Vec::new(),
            workdir: None,
            timeout_ms: EXEC_SECONDS * 1000,
        };
        let start = Instant::now();
        let result = client.exec(request);
        let elapsed = ms(start);
        match result {
            Ok(WardenExecResult::Exited {
                exit_code: 0,
                stdout,
                stderr,
            }) if stderr.is_empty() => Ok((elapsed, stdout)),
            other => Err(format!("{label} failed: {other:?}\n{}", console(vm)).into()),
        }
    }

    #[derive(Clone, Copy)]
    enum Arm {
        Copy,
        Overlay,
    }
    impl Arm {
        fn name(self) -> &'static str {
            match self {
                Self::Copy => "ext4-copy",
                Self::Overlay => "lower-upper",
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

    fn trial(
        arm: Arm,
        workload: Workload,
        image: &Image,
        opts: &Options,
        private: &Path,
    ) -> Result<Metrics> {
        let mut row = Metrics::new();
        let start = Instant::now();
        match arm {
            Arm::Copy => {
                fs::copy(&image.ext4, private)?;
            }
            Arm::Overlay => build_root_upper(image.size, private)?,
        }
        row.insert("prepare_ms", ms(start));
        let (root, disks, initrd, cmdline) = match arm {
            Arm::Copy => (
                disk(private, false)?,
                vec![],
                None,
                "init=/sbin/rvisor-vivid-agent rvisor.agent=/dev/hvc1",
            ),
            Arm::Overlay => (
                disk(&image.lower, true)?,
                vec![disk(private, false)?],
                Some(image.initrd.clone()),
                "rvisor.lower=/dev/vda rvisor.upper=/dev/vdb rvisor.agent=/dev/hvc1",
            ),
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
            Arm::Overlay => "^overlay / overlay rw,",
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
        row.insert("private_allocated_bytes", allocated(private)? as f64);
        Ok(row)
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
        println!(
            "corpus={} seed={} files={} trials={} guest_mib={} vcpus=1 filesystem={}",
            opts.corpus.name(),
            opts.corpus.seed,
            opts.corpus.file_count(),
            opts.trials,
            opts.ram_bytes / MIB,
            filesystem.trim()
        );
        let image = setup(&opts, &fixture, &dir.path)?;
        let before = sha256(&image.lower)?;
        println!("phase=lower_before sha256={before}");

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
        let arms = [Arm::Copy, Arm::Overlay];
        let workloads = [Workload::Enumerate, Workload::Verify];
        let mut samples = [const { Vec::new() }; 4];
        for round in 1..=opts.trials {
            // A machine for each arm and workload. Which arm goes first swaps every round, and
            // so does which workload goes first within an arm.
            for pos in 0..4 {
                let index = ((round - 1 + pos / 2) % 2, (round - 1 + pos) % 2);
                let (arm, workload) = (arms[index.0], workloads[index.1]);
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
                let row = trial(arm, workload, &image, &opts, &path)?;
                let reflink = match arm {
                    Arm::Overlay => "na",
                    Arm::Copy => copy_sharing(&path),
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
                samples[index.0 * 2 + index.1].push(row);
                if !opts.keep {
                    fs::remove_file(path)?;
                }
            }
        }
        let after = sha256(&image.lower)?;
        println!("phase=lower_after sha256={after}");
        if before != after {
            return Err("shared lower changed".into());
        }
        for (index, rows) in samples.iter().enumerate() {
            summary(arms[index / 2], workloads[index % 2], rows);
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
