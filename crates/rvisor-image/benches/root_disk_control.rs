#![forbid(unsafe_code)]

//! The host half of the control row of the root-disk comparison: one corpus from its tar to a
//! private disk per job, by the path a Vivid job takes today.
//!
//! `cargo bench -p rvisor-image --bench root_disk_control -- <files-N|payload> --work <dir> [--spool <dir>] [--seed <n>] [--jobs <n>] [--mkfs-erofs <path>] [--keep]`
//!
//! Phases, one line each: the corpus as a tar, ingest into a local store, the image as an ext4
//! disk by this crate's own writer and then by `mke2fs` and `debugfs`, each with `e2fsck` and
//! three files read back, the tool-built disk as an extent tree in the store, the base file on a
//! worker with an empty cache, a private copy per job, and a capture after a few pages are
//! written. With `--mkfs-erofs <path>`, upstream `mkfs.erofs` builds a lower from the same tar
//! right after ingest (`--quiet --preserve-mtime -Enoinline_data --tar`; `tool_peak_rss_kib` is
//! its peak memory from `/usr/bin/time -f %M -o`, or `unavailable` where that does not run) and
//! `fsck.erofs` checks it: the time to set beside `ingest` plus `image_to_erofs`.
//! Then the other shape of root: the image as one read-only EROFS lower, the same build once
//! more in a fresh process of this benchmark (`image_to_erofs_alone`: the writer's own peak
//! memory, which the line before it cannot show, since a phase's peak starts from what the
//! process already holds), `fsck.erofs` over the lower where erofs-utils is installed, the
//! lower as an extent tree in the store, its file on a worker with an empty cache, and an empty
//! ext4 upper per job in place of a copy. Each line has the wall and CPU time, this process's
//! peak memory and the bytes read from and written to a block device (the tools are child
//! processes: their CPU time and device bytes are counted, their memory is not).
//! Everything is under a new directory in `--work`, removed at the end unless `--keep` is given.
//! Nothing here boots a guest.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("root_disk_control needs Linux (e2fsprogs, sparse files)");
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match linux::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File};
    use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Write as _};
    use std::os::unix::fs::MetadataExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use rvisor_blob::{BlobId, ExtentTree, LocalDirStore};
    use rvisor_image::{
        CorpusDigest, CorpusSpec, DEFAULT_CORPUS_SEED, ImageConfig, ImageReader, IngestOptions,
        RootDiskOptions, RootDiskWriter, build_root_disk, build_root_lower, build_root_upper,
        ingest_rootfs_tar, min_root_disk_size, root_disk_tools,
    };
    use rvisor_worker_pager::{
        BaseDiskCache, BlobRangeSource, DiskTreeWriteOptions, JobDisk, PagerError, ResolvedRange,
        write_disk_tree,
    };
    use sha2::{Digest as _, Sha256};

    const USAGE: &str = "usage: root_disk_control <files-N|payload> --work <dir> [--spool <dir>] [--seed <n>] [--jobs <n>] [--mkfs-erofs <path>] [--keep]";
    const MIB: u64 = 1 << 20;
    const PAGE: u64 = 4096;
    const WRITTEN_PAGES: u64 = 1024;
    /// Clock ticks per second in `/proc/<pid>/stat`, fixed by the Linux ABI.
    const USER_HZ: f64 = 100.0;

    struct StoreSource<'a>(&'a LocalDirStore);

    impl StoreSource<'_> {
        fn whole(&self, blob_id: BlobId) -> io::Result<ResolvedRange> {
            let path = self.0.blob_path(&blob_id).map_err(io::Error::other)?;
            let file = File::open(path)?;
            let total_len = file.metadata()?.len();
            Ok(ResolvedRange {
                file,
                present_offset: 0,
                present_len: total_len,
                total_len,
            })
        }
    }

    impl BlobRangeSource for StoreSource<'_> {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            match self.whole(blob_id) {
                Ok(range) => Ok(Some(range)),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(PagerError::Io(err)),
            }
        }

        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            Ok(self.whole(blob_id)?)
        }
    }

    /// Removes the run's directory unless told to keep it.
    struct RunDir {
        path: PathBuf,
        keep: bool,
    }

    impl Drop for RunDir {
        fn drop(&mut self) {
            if !self.keep {
                let _ = fs::remove_dir_all(&self.path);
            }
        }
    }

    /// CPU seconds of this process and of the children it has waited for.
    fn cpu_seconds() -> f64 {
        let stat = fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .map_or("", |(_, rest)| rest)
            .split_whitespace()
            .collect();
        // After the command name: state is field 0, utime 11, stime 12, cutime 13, cstime 14.
        (11..=14)
            .filter_map(|i| fields.get(i)?.parse::<f64>().ok())
            .sum::<f64>()
            / USER_HZ
    }

    /// Peak resident memory of this process, without the tools it runs.
    fn peak_rss_kib() -> u64 {
        let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
        status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.split_whitespace().next()?.parse().ok())
            .unwrap_or(0)
    }

    /// Bytes this process, and the children it has waited for (the tools), have had read from
    /// and written to a block device: what a phase read back from the disk instead of the page
    /// cache.
    fn device_bytes() -> (u64, u64) {
        let io = fs::read_to_string("/proc/self/io").unwrap_or_default();
        let field = |name: &str| {
            io.lines()
                .find_map(|l| l.strip_prefix(name)?.trim().parse().ok())
                .unwrap_or(0)
        };
        (field("read_bytes:"), field("write_bytes:"))
    }

    /// Times one phase and prints its line; `detail` comes from the phase's result.
    fn phase<T>(
        name: &str,
        f: impl FnOnce() -> Result<T, String>,
        detail: impl FnOnce(&T) -> String,
    ) -> Result<T, String> {
        // Writing 5 resets the peak, so each phase reports its own.
        let _ = fs::write("/proc/self/clear_refs", "5");
        let (started, cpu, device) = (Instant::now(), cpu_seconds(), device_bytes());
        let value = f().map_err(|e| format!("{name}: {e}"))?;
        let now = device_bytes();
        println!(
            "phase={name} seconds={:.3} cpu_seconds={:.2} peak_rss_kib={} device_read_bytes={} device_write_bytes={} {}",
            started.elapsed().as_secs_f64(),
            cpu_seconds() - cpu,
            peak_rss_kib(),
            now.0 - device.0,
            now.1 - device.1,
            detail(&value)
        );
        Ok(value)
    }

    /// `(apparent bytes, allocated bytes, files)` under `path`.
    fn tree_bytes(path: &Path) -> io::Result<(u64, u64, u64)> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() {
            return Ok((meta.len(), meta.blocks() * 512, 1));
        }
        let mut total = (0, 0, 0);
        for entry in fs::read_dir(path)? {
            let (len, allocated, files) = tree_bytes(&entry?.path())?;
            total = (total.0 + len, total.1 + allocated, total.2 + files);
        }
        Ok(total)
    }

    fn allocated(path: &Path) -> io::Result<u64> {
        Ok(fs::metadata(path)?.blocks() * 512)
    }

    fn sha256_of(mut reader: impl Read) -> io::Result<String> {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; MIB as usize];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    }

    /// The SHA-256 of one file of the disk, read with `debugfs`.
    fn disk_file_sha256(debugfs: &Path, disk: &Path, path: &str) -> Result<String, String> {
        let mut child = Command::new(debugfs)
            .arg("-R")
            .arg(format!("cat \"/{path}\""))
            .arg(disk)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let digest = sha256_of(child.stdout.take().expect("piped")).map_err(|e| e.to_string());
        let status = child.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("debugfs cat /{path}: {status}"));
        }
        digest
    }

    fn checked_output(cmd: &mut Command) -> Result<Vec<u8>, String> {
        let output = cmd.output();
        let program = cmd.get_program().to_string_lossy();
        let output = output.map_err(|e| format!("{program}: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "{program}: {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim_end()
            ));
        }
        Ok(output.stdout)
    }

    fn check_lower(name: &str, path: &Path) -> Result<(), String> {
        phase(
            name,
            || match Command::new("fsck.erofs").arg(path).output() {
                Ok(out) if out.status.success() => Ok("clean"),
                Ok(out) => Err(format!(
                    "fsck.erofs: {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim_end()
                )),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok("not_installed"),
                Err(err) => Err(format!("fsck.erofs: {err}")),
            },
            |fsck| format!("fsck_erofs={fsck}"),
        )?;
        Ok(())
    }

    fn mkfs_lower(tool: &Path, tar: &Path, dir: &RunDir) -> Result<(), String> {
        let version = checked_output(Command::new(tool).arg("--version"))?;
        let version = String::from_utf8_lossy(&version);
        let version = version
            .lines()
            .next()
            .ok_or("mkfs.erofs --version gave no version")?
            .replace(char::is_whitespace, "_");
        let path = dir.path.join("root-lower-mkfs.erofs");
        let time = Path::new("/usr/bin/time");
        let rss = dir.path.join("mkfs-rss");
        // Whether this `time` takes the two options, asked before the phase.
        let timed = Command::new(time)
            .args(["-f", "%M", "-o"])
            .arg(&rss)
            .arg("true")
            .output()
            .is_ok_and(|out| out.status.success());
        let mut cmd = if timed {
            let mut cmd = Command::new(time);
            cmd.args(["-f", "%M", "-o"]).arg(&rss).arg(tool);
            cmd
        } else {
            Command::new(tool)
        };
        cmd.args(["--quiet", "--preserve-mtime", "-Enoinline_data", "--tar"])
            .arg(&path)
            .arg(tar);
        phase(
            "tar_to_lower_mkfs",
            || {
                checked_output(&mut cmd)?;
                let peak = if timed {
                    fs::read_to_string(&rss).map_err(|e| e.to_string())?
                } else {
                    "unavailable".to_owned()
                };
                Ok((fs::metadata(&path).map_err(|e| e.to_string())?, peak))
            },
            |(meta, peak)| {
                format!(
                    "size_bytes={} allocated_bytes={} tool_version={version} tool_peak_rss_kib={}",
                    meta.len(),
                    meta.blocks() * 512,
                    peak.trim()
                )
            },
        )?;
        check_lower("check_lower_mkfs", &path)?;
        if !dir.keep {
            fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn lower_alone(store: &str, key: &str, path: &str) -> Result<(), String> {
        let store = LocalDirStore::open(store).map_err(|e| e.to_string())?;
        let image_id = rvisor_blob::parse_key(key).map_err(|e| e.to_string())?;
        phase(
            "image_to_erofs_alone",
            || build_root_lower(&store, &image_id, Path::new(path)).map_err(|e| e.to_string()),
            |s| format!("size_bytes={}", s.size_bytes),
        )?;
        Ok(())
    }

    pub fn run() -> Result<(), String> {
        let mut args = std::env::args().skip(1);
        let mut mkfs_erofs = None;
        let (mut name, mut work, mut seed, mut jobs, mut keep) =
            (None, None, DEFAULT_CORPUS_SEED, 4u32, false);
        let mut spool = std::env::temp_dir();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--lower-alone" => {
                    let store = args.next().ok_or(USAGE)?;
                    let key = args.next().ok_or(USAGE)?;
                    let path = args.next().ok_or(USAGE)?;
                    return lower_alone(&store, &key, &path);
                }
                "--mkfs-erofs" => mkfs_erofs = Some(PathBuf::from(args.next().ok_or(USAGE)?)),
                "--work" => work = Some(PathBuf::from(args.next().ok_or(USAGE)?)),
                "--spool" => spool = PathBuf::from(args.next().ok_or(USAGE)?),
                "--seed" => seed = args.next().and_then(|s| s.parse().ok()).ok_or(USAGE)?,
                "--jobs" => jobs = args.next().and_then(|s| s.parse().ok()).ok_or(USAGE)?,
                "--keep" => keep = true,
                // Cargo passes this to every bench target.
                "--bench" => {}
                _ if name.is_none() && !arg.starts_with('-') => name = Some(arg),
                _ => return Err(USAGE.to_owned()),
            }
        }
        let (name, work) = (name.ok_or(USAGE)?, work.ok_or(USAGE)?);
        let spec = CorpusSpec::parse(&name, seed).ok_or(USAGE)?;
        let tools = root_disk_tools().map_err(|e| e.to_string())?;
        let text = |e: &dyn std::fmt::Display| e.to_string();

        fs::create_dir_all(&work).map_err(|e| text(&e))?;
        let path = work.join(format!("rdc-{}-{name}", std::process::id()));
        // Never a directory that was already there: the guard removes what it is given.
        fs::create_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let dir = RunDir { path, keep };
        fs::create_dir(dir.path.join("jobs")).map_err(|e| text(&e))?;
        let store_dir = dir.path.join("store");
        let store = LocalDirStore::open(&store_dir).map_err(|e| text(&e))?;
        println!(
            "corpus={name} seed={seed} jobs={jobs} mke2fs={} debugfs={}",
            tools.mke2fs.display(),
            tools.debugfs.display()
        );

        let tar_path = dir.path.join("corpus.tar");
        let manifest = phase(
            "corpus_tar",
            || {
                let file = File::create(&tar_path).map_err(|e| text(&e))?;
                let mut tar = BufWriter::with_capacity(MIB as usize, file);
                let manifest = spec.write_tar(&mut tar).map_err(|e| text(&e))?;
                tar.flush().map_err(|e| text(&e))?;
                Ok(manifest)
            },
            |m| {
                format!(
                    "files={} directories={} symlinks={} hard_link_names={} file_bytes={} tar_bytes={} tar_sha256={}",
                    m.regular_files,
                    m.directories,
                    m.symlinks,
                    m.hard_link_names,
                    m.total_file_bytes,
                    m.tar_bytes,
                    m.tar_sha256
                )
            },
        )?;
        let entries = manifest.regular_files
            + manifest.directories
            + manifest.symlinks
            + manifest.hard_link_names;
        let inode_budget = u32::try_from(2 * entries).map_err(|e| text(&e))?;

        let ingested = phase(
            "ingest",
            || {
                let opts = IngestOptions {
                    spool_dir: spool,
                    max_archive_bytes: manifest.tar_bytes,
                    max_layer_uncompressed_bytes: manifest.tar_bytes,
                    max_total_uncompressed_bytes: manifest.tar_bytes,
                    max_layer_entries: 2 * entries,
                    max_total_inodes: inode_budget,
                    ..IngestOptions::default()
                };
                let tar = BufReader::with_capacity(
                    MIB as usize,
                    File::open(&tar_path).map_err(|e| text(&e))?,
                );
                let result = ingest_rootfs_tar(&store, tar, ImageConfig::default(), &opts)
                    .map_err(|e| text(&e))?;
                Ok((result, tree_bytes(&store_dir).map_err(|e| text(&e))?))
            },
            |(r, store)| {
                format!(
                    "inodes={} files={} logical_bytes={} unique_blob_bytes={} data_blobs={} store_bytes={} store_files={} image_id={}",
                    r.stats.inode_count,
                    r.stats.file_count,
                    r.stats.logical_bytes,
                    r.stats.unique_blob_bytes,
                    r.stats.blob_count,
                    store.0,
                    store.2,
                    rvisor_blob::hex_encode(&r.image_id.to_bytes())
                )
            },
        )?;
        let (image_id, store_after_ingest) = (ingested.0.image_id, ingested.1.0);
        if let Some(tool) = mkfs_erofs {
            mkfs_lower(&tool, &tar_path, &dir)?;
        }
        fs::remove_file(&tar_path).map_err(|e| text(&e))?;

        // A quarter more than the builder's minimum, to the next 64 MiB: room for a job to write.
        let min_size = {
            let reader = ImageReader::load(&store, &image_id).map_err(|e| text(&e))?;
            min_root_disk_size(reader.index(), &[]).map_err(|e| text(&e))?
        };
        let size_bytes = (min_size + min_size / 4).div_ceil(64 * MIB) * 64 * MIB;
        let disk_path = dir.path.join("root.ext4");
        let build = |writer, out: &Path| {
            let mut opts = RootDiskOptions::new(size_bytes, dir.path.clone());
            opts.tool_timeout = Duration::from_secs(6 * 3600);
            opts.max_inodes = inode_budget;
            opts.max_staged_bytes = manifest.tar_bytes;
            opts.writer = writer;
            build_root_disk(&store, &image_id, &opts, out).map_err(|e| text(&e))
        };
        let check = |disk: &Path| {
            let fsck = tools.mke2fs.with_file_name("e2fsck");
            let fsck_status = Command::new(&fsck)
                .args(["-f", "-n"])
                .arg(disk)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("{}: {e}", fsck.display()))?;
            if !fsck_status.success() {
                return Err(format!("e2fsck -fn: {fsck_status}"));
            }
            let described: [&CorpusDigest; 3] = [&manifest.first, &manifest.middle, &manifest.last];
            for digest in described {
                let got = disk_file_sha256(&tools.debugfs, disk, &digest.file.path)?;
                if got != digest.sha256 {
                    return Err(format!("/{} differs from the manifest", digest.file.path));
                }
            }
            Ok(())
        };
        fn checked(_: &()) -> String {
            "e2fsck=clean first_middle_last=match".to_owned()
        }

        // The same image by this crate's own writer, checked the same way and then dropped: the
        // rest of the row runs on the tool-built disk.
        let native_path = dir.path.join("root-native.ext4");
        phase(
            "image_to_ext4_native",
            || build(RootDiskWriter::Native, &native_path),
            |s| {
                format!(
                    "size_bytes={} allocated_bytes={} inodes={} xattrs={}",
                    s.size_bytes, s.allocated_bytes, s.inode_count, s.xattr_count
                )
            },
        )?;
        phase("check_native_disk", || check(&native_path), checked)?;
        if !keep {
            fs::remove_file(&native_path).map_err(|e| text(&e))?;
        }

        phase(
            "image_to_ext4",
            || build(RootDiskWriter::Tools, &disk_path),
            |s| {
                format!(
                    "stage_seconds={:.3} mke2fs_seconds={:.3} debugfs_seconds={:.3} min_size_bytes={min_size} size_bytes={} allocated_bytes={} inodes={} staged_bytes={} xattrs={}",
                    s.stage_duration.as_secs_f64(),
                    s.mke2fs_duration.as_secs_f64(),
                    s.debugfs_duration.as_secs_f64(),
                    s.size_bytes,
                    s.allocated_bytes,
                    s.inode_count,
                    s.staged_bytes,
                    s.xattr_count
                )
            },
        )?;

        phase("check_disk", || check(&disk_path), checked)?;

        let disk_file = File::open(&disk_path).map_err(|e| text(&e))?;
        let (tree, store_after_publish) = phase(
            "disk_to_tree",
            || {
                let (tree, stats) =
                    write_disk_tree(&store, &disk_file, DiskTreeWriteOptions::default())
                        .map_err(|e| text(&e))?;
                Ok((tree, stats, tree_bytes(&store_dir).map_err(|e| text(&e))?))
            },
            |(_, s, store)| {
                format!(
                    "data_bytes_read={} hole_bytes_skipped={} zero_bytes_skipped={} data_bytes_written={} index_bytes_written={} data_blobs={} index_nodes={} store_bytes_added={}",
                    s.data_bytes_read, s.hole_bytes_skipped, s.zero_data_bytes_skipped,
                    s.extent.data_bytes_written, s.extent.index_bytes_written,
                    s.extent.data_blobs_written, s.extent.index_nodes_written,
                    store.0 - store_after_ingest
                )
            },
        )
        .map(|(tree, _, store)| (tree, store.0))?;

        let cache = BaseDiskCache::new(dir.path.join("base"));
        let base_path = cache
            .path_for(tree.root_blob(), tree.total_size())
            .map_err(|e| text(&e))?;
        let ensure = |tree: &ExtentTree| {
            cache
                .ensure(tree.root_blob(), tree, &mut StoreSource(&store))
                .map_err(|e| text(&e))
        };
        // The store is a local directory: this is the copy, not a fetch over a network.
        phase(
            "base_on_empty_cache",
            || ensure(&tree),
            |_| format!("allocated_bytes={}", allocated(&base_path).unwrap_or(0)),
        )?;
        let base = phase("base_cached", || ensure(&tree), |_| String::new())?;

        let mut job_disks = Vec::new();
        for job in 0..jobs {
            let path = dir.path.join("jobs").join(format!("job-{job}.img"));
            let disk = phase(
                "job_copy",
                || JobDisk::create(&base, tree.clone(), &path).map_err(|e| text(&e)),
                |d| {
                    format!(
                        "job={job} reflinked={} allocated_bytes={}",
                        d.was_reflinked(),
                        allocated(&path).unwrap_or(0)
                    )
                },
            )?;
            job_disks.push((disk, path));
        }

        if let Some((job, job_path)) = job_disks.first() {
            phase(
                "same_bytes",
                || {
                    let built = sha256_of(File::open(&disk_path).map_err(|e| text(&e))?);
                    let based = sha256_of(File::open(&base_path).map_err(|e| text(&e))?);
                    let copied = sha256_of(File::open(job_path).map_err(|e| text(&e))?);
                    let built = built.map_err(|e| text(&e))?;
                    if based.map_err(|e| text(&e))? != built
                        || copied.map_err(|e| text(&e))? != built
                    {
                        return Err("the base file or the job's copy differs from the disk".into());
                    }
                    Ok(built)
                },
                |digest| format!("disk_sha256={digest}"),
            )?;

            // Pages spread over the disk, each written once with bytes that are not there.
            let pages = job.len() / PAGE;
            phase(
                "job_writes",
                || {
                    let mut buf = [0u8; PAGE as usize];
                    for i in 0..WRITTEN_PAGES.min(pages) {
                        let page = (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 1) % pages;
                        job.read_at(page * PAGE, &mut buf).map_err(|e| text(&e))?;
                        for b in &mut buf {
                            *b = !*b;
                        }
                        buf[0] |= 1;
                        job.write_at(page * PAGE, &buf).map_err(|e| text(&e))?;
                    }
                    job.flush().map_err(|e| text(&e))
                },
                |()| format!("dirty_pages={}", job.dirty_page_count()),
            )?;
            phase(
                "job_capture",
                || {
                    let (_, stats) = job.capture(&store).map_err(|e| text(&e))?;
                    Ok((stats, tree_bytes(&store_dir).map_err(|e| text(&e))?))
                },
                |(s, store)| {
                    format!(
                        "data_bytes_written={} index_bytes_written={} subtrees_reused={} store_bytes_added={}",
                        s.data_bytes_written,
                        s.index_bytes_written,
                        s.subtrees_reused,
                        store.0 - store_after_publish
                    )
                },
            )?;
        }
        // The lower's phases use none of the copies, and a large corpus would not fit beside them.
        for (disk, path) in job_disks {
            drop(disk);
            if !keep {
                let _ = fs::remove_file(&path);
            }
        }
        if !keep {
            let _ = fs::remove_file(&disk_path);
        }

        // The other shape: one read-only EROFS lower for every job of the image, and an empty
        // ext4 upper per job in place of a copy.
        let lower_path = dir.path.join("root-lower.erofs");
        phase(
            "image_to_erofs",
            || build_root_lower(&store, &image_id, &lower_path).map_err(|e| text(&e)),
            |s| {
                format!(
                    "size_bytes={} allocated_bytes={} meta_bytes={} inodes={} xattrs={}",
                    s.size_bytes, s.allocated_bytes, s.meta_bytes, s.inode_count, s.xattr_count
                )
            },
        )?;
        let this_exe = std::env::current_exe().map_err(|e| text(&e))?;
        let image_key = rvisor_blob::format_key(&image_id).map_err(|e| text(&e))?;
        // The child's lower and its temporary sibling: removed whatever became of the child.
        let alone_dir = dir.path.join("lower-alone");
        fs::create_dir(&alone_dir).map_err(|e| text(&e))?;
        let line = checked_output(
            Command::new(this_exe)
                .arg("--lower-alone")
                .arg(&store_dir)
                .arg(image_key)
                .arg(alone_dir.join("root-lower.erofs")),
        );
        fs::remove_dir_all(&alone_dir).map_err(|e| text(&e))?;
        print!("{}", String::from_utf8_lossy(&line?));
        check_lower("check_lower", &lower_path)?;
        let store_before_lower = tree_bytes(&store_dir).map_err(|e| text(&e))?.0;
        let lower_file = File::open(&lower_path).map_err(|e| text(&e))?;
        let lower_tree = phase(
            "lower_to_tree",
            || {
                let (tree, stats) =
                    write_disk_tree(&store, &lower_file, DiskTreeWriteOptions::default())
                        .map_err(|e| text(&e))?;
                Ok((tree, stats, tree_bytes(&store_dir).map_err(|e| text(&e))?))
            },
            |(_, s, store)| {
                format!(
                    "data_bytes_read={} hole_bytes_skipped={} zero_bytes_skipped={} data_bytes_written={} index_bytes_written={} data_blobs={} index_nodes={} store_bytes_added={}",
                    s.data_bytes_read, s.hole_bytes_skipped, s.zero_data_bytes_skipped,
                    s.extent.data_bytes_written, s.extent.index_bytes_written,
                    s.extent.data_blobs_written, s.extent.index_nodes_written,
                    store.0 - store_before_lower
                )
            },
        )
        .map(|(tree, _, _)| tree)?;
        let lower_base = cache
            .path_for(lower_tree.root_blob(), lower_tree.total_size())
            .map_err(|e| text(&e))?;
        phase(
            "lower_on_empty_cache",
            || ensure(&lower_tree),
            |_| format!("allocated_bytes={}", allocated(&lower_base).unwrap_or(0)),
        )?;
        for job in 0..jobs {
            let path = dir.path.join("jobs").join(format!("upper-{job}.ext4"));
            phase(
                "job_upper",
                || build_root_upper(size_bytes, &path).map_err(|e| text(&e)),
                |()| {
                    format!(
                        "job={job} size_bytes={size_bytes} allocated_bytes={}",
                        allocated(&path).unwrap_or(0)
                    )
                },
            )?;
        }

        Ok(())
    }
}
