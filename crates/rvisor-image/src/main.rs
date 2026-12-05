#![forbid(unsafe_code)]

//! `rvisor-image`: put an image into a blob directory as `RVIM` and write its cold-boot spec.

use std::env;
use std::fs::File;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
use rvisor_image::{
    ImageConfig, ImageReader, IngestOptions, IngestStats, InodeKind, PullOptions, ROOT_INODE_ID,
    TargetPlatform, ingest_dir, ingest_docker_save, ingest_oci_dir, ingest_oci_tar,
    ingest_rootfs_tar, pull_oci_image,
};
use rvisor_protocol::BINARY_VERSION_TAG;
use sha2::{Digest, Sha256};

const USAGE: &str = "\
Usage:
  rvisor-image pull <ref> --blob-dir <dir> [--platform <os/arch>] [--insecure-http] [--max-layer-uncompressed-bytes <n>] [--max-layer-entries <n>] [--max-total-uncompressed-bytes <n>] [--max-total-inodes <n>] [--env K=V]... [-- <argv>...]
  rvisor-image import <path> --blob-dir <dir> [--format <f>] [--tag <repo:tag>] [--platform <os/arch>] [--max-archive-bytes <n>] [--max-layer-uncompressed-bytes <n>] [--max-layer-entries <n>] [--max-total-uncompressed-bytes <n>] [--max-total-inodes <n>] [--env K=V]... [-- <argv>...]
  rvisor-image spec <image-id> --blob-dir <dir> [--env K=V]... [-- <argv>...]
  rvisor-image inspect <image-id> --blob-dir <dir>
  rvisor-image ls <image-id> --blob-dir <dir> [--hash]
  rvisor-image version | -V | --version

pull     fetches <ref> (e.g. ubuntu:24.04) from its OCI registry.
import   reads <path> as --format says: docker-save (the default for a file), oci (an OCI layout
         directory or tarball; the default for a directory holding `oci-layout`), rootfs (one
         tarball of a root filesystem) or dir (a directory tree; the default for a directory).
spec     writes a cold-boot spec for an image already in the blob directory.
inspect  prints the image's config and sizes.
ls       prints one line per path, its fields separated by single spaces:
           mode uid gid size nlink sha256 path [-> target] [dev=maj:min]
         sha256 is `-` unless --hash is given, and for anything but a regular file. A byte up to
         and including space, a backslash or DEL in a path or target is written as \\xNN, so
         neither holds a space: a line splits on spaces into 7 fields, 9 for a symlink (7 if its
         target is empty) and 8 for a device.

--platform picks one image of a multi-platform index or OCI layout (default: the host's).
pull, import and spec print three lines on stdout:
  image_id=<66 hex>      for `rvisor-warden --image`
  image_digest=<64 hex>
  spec_digest=<64 hex>   for a create request's `spec_digest`
An empty <argv> boots the image's entrypoint and cmd. If the image has neither, no spec is
written and the command fails, naming the stored image_id for a later `spec <id> -- <argv>`.
Exit status: 0, 1 for a failure, 2 for a bad command line.";

const FORMATS: [&str; 4] = ["docker-save", "oci", "rootfs", "dir"];
const HASH_CHUNK: usize = 1 << 20;

struct Args {
    command: String,
    target: String,
    image_id: Option<BlobId>,
    blob_dir: PathBuf,
    platform: Option<TargetPlatform>,
    tag: Option<String>,
    format: Option<String>,
    insecure_http: bool,
    hash: bool,
    max_archive_bytes: Option<u64>,
    max_layer_uncompressed_bytes: Option<u64>,
    max_layer_entries: Option<u64>,
    max_total_uncompressed_bytes: Option<u64>,
    max_total_inodes: Option<u32>,
    env: Vec<String>,
    argv: Vec<String>,
}

fn main() -> ExitCode {
    let raw: Result<Vec<String>, _> = env::args_os().skip(1).map(|a| a.into_string()).collect();
    let parsed = match raw {
        Ok(raw) if raw.first().is_some_and(|a| a == "--help" || a == "-h") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(raw) if raw.len() == 1 && matches!(raw[0].as_str(), "-V" | "--version" | "version") => {
            println!(
                "{}",
                rvisor_common::cli::format_version("rvisor-image", BINARY_VERSION_TAG)
            );
            return ExitCode::SUCCESS;
        }
        Ok(raw) => parse_args(raw.into_iter()),
        Err(_) => Err("arguments must be UTF-8".to_owned()),
    };
    let args = match parsed {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("rvisor-image: {msg}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("rvisor-image: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let command = it.next().ok_or("missing command")?;
    if !matches!(
        command.as_str(),
        "pull" | "import" | "spec" | "inspect" | "ls"
    ) {
        return Err(format!("unknown command `{command}`"));
    }
    let allowed: &[&str] = match command.as_str() {
        "pull" => &[
            "--platform",
            "--insecure-http",
            "--max-layer-uncompressed-bytes",
            "--max-layer-entries",
            "--max-total-uncompressed-bytes",
            "--max-total-inodes",
            "--env",
            "--",
        ],
        "import" => &[
            "--format",
            "--tag",
            "--platform",
            "--max-archive-bytes",
            "--max-layer-uncompressed-bytes",
            "--max-layer-entries",
            "--max-total-uncompressed-bytes",
            "--max-total-inodes",
            "--env",
            "--",
        ],
        "spec" => &["--env", "--"],
        "ls" => &["--hash"],
        _ => &[],
    };
    let mut target = None;
    let mut blob_dir = None;
    let mut platform = None;
    let mut tag = None;
    let mut format = None;
    let mut insecure_http = false;
    let mut hash = false;
    let mut max_archive_bytes = None;
    let mut max_layer_uncompressed_bytes = None;
    let mut max_layer_entries = None;
    let mut max_total_uncompressed_bytes = None;
    let mut max_total_inodes = None;
    let mut env = Vec::new();
    let mut argv = Vec::new();
    while let Some(arg) = it.next() {
        let (flag_name, inline_val) = if arg.starts_with("--") && arg != "--" {
            match arg.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (arg.as_str(), None),
            }
        } else {
            (arg.as_str(), None)
        };
        let mut value = |flag: &str| match inline_val {
            Some(v) => Ok(v.to_owned()),
            None => it.next().ok_or(format!("`{flag}` requires a value")),
        };
        match flag_name {
            flag if flag.starts_with("--") && flag != "--blob-dir" && !allowed.contains(&flag) => {
                return Err(format!("`{command}` does not take `{flag}`"));
            }
            "--" => {
                argv.extend(it);
                break;
            }
            "--blob-dir" => blob_dir = Some(PathBuf::from(value("--blob-dir")?)),
            "--platform" => platform = Some(value("--platform")?),
            "--tag" => tag = Some(value("--tag")?),
            "--format" => format = Some(value("--format")?),
            "--max-archive-bytes" => {
                max_archive_bytes = Some(parse_pos_u64(
                    "--max-archive-bytes",
                    &value("--max-archive-bytes")?,
                )?);
            }
            "--max-layer-uncompressed-bytes" => {
                max_layer_uncompressed_bytes = Some(parse_pos_u64(
                    "--max-layer-uncompressed-bytes",
                    &value("--max-layer-uncompressed-bytes")?,
                )?);
            }
            "--max-layer-entries" => {
                max_layer_entries = Some(parse_pos_u64(
                    "--max-layer-entries",
                    &value("--max-layer-entries")?,
                )?);
            }
            "--max-total-uncompressed-bytes" => {
                max_total_uncompressed_bytes = Some(parse_pos_u64(
                    "--max-total-uncompressed-bytes",
                    &value("--max-total-uncompressed-bytes")?,
                )?);
            }
            "--max-total-inodes" => {
                max_total_inodes = Some(parse_pos_u32(
                    "--max-total-inodes",
                    &value("--max-total-inodes")?,
                )?);
            }
            "--env" => env.push(value("--env")?),
            "--insecure-http" => {
                if inline_val.is_some() {
                    return Err("`--insecure-http` does not take a value".to_owned());
                }
                insecure_http = true;
            }
            "--hash" => {
                if inline_val.is_some() {
                    return Err("`--hash` does not take a value".to_owned());
                }
                hash = true;
            }
            _ if target.is_none() => target = Some(arg),
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    if let Some(bad) = env.iter().find(|e| !e.contains('=') || e.starts_with('=')) {
        return Err(format!("`--env {bad}` is not KEY=VALUE"));
    }
    if let Some(f) = &format
        && !FORMATS.contains(&f.as_str())
    {
        return Err(format!("unknown --format `{f}`"));
    }
    let platform = platform
        .map(|p| TargetPlatform::parse(&p).map_err(err))
        .transpose()?;
    let target = target.ok_or("missing image argument")?;
    let image_id = match command.as_str() {
        "spec" | "inspect" | "ls" => Some(
            rvisor_blob::parse_blob_id_hex(&target)
                .map_err(|_| "<image-id> must be a 66-hex-digit blob id (tag byte + digest)")?,
        ),
        _ => None,
    };
    Ok(Args {
        command,
        target,
        image_id,
        blob_dir: blob_dir.ok_or("missing required option `--blob-dir <dir>`")?,
        platform,
        tag,
        format,
        insecure_http,
        hash,
        max_archive_bytes,
        max_layer_uncompressed_bytes,
        max_layer_entries,
        max_total_uncompressed_bytes,
        max_total_inodes,
        env,
        argv,
    })
}

fn parse_pos_u64(flag: &str, raw: &str) -> Result<u64, String> {
    let v = raw
        .parse::<u64>()
        .map_err(|_| format!("`{flag} {raw}` must be a positive integer"))?;
    if v == 0 {
        return Err(format!("`{flag}` must be at least 1"));
    }
    Ok(v)
}

fn parse_pos_u32(flag: &str, raw: &str) -> Result<u32, String> {
    let v = raw
        .parse::<u32>()
        .map_err(|_| format!("`{flag} {raw}` must be a positive 32-bit integer"))?;
    if v == 0 {
        return Err(format!("`{flag}` must be at least 1"));
    }
    Ok(v)
}

fn apply_budget_args(mut opts: IngestOptions, args: &Args) -> IngestOptions {
    if let Some(v) = args.max_archive_bytes {
        opts = opts.with_max_archive_bytes(v);
    }
    if let Some(v) = args.max_layer_uncompressed_bytes {
        opts = opts.with_max_layer_uncompressed_bytes(v);
    }
    if let Some(v) = args.max_layer_entries {
        opts = opts.with_max_layer_entries(v);
    }
    if let Some(v) = args.max_total_uncompressed_bytes {
        opts = opts.with_max_total_uncompressed_bytes(v);
    }
    if let Some(v) = args.max_total_inodes {
        opts = opts.with_max_total_inodes(v);
    }
    opts
}

fn run(args: &Args) -> Result<(), String> {
    let open_store = || {
        LocalDirStore::open(&args.blob_dir)
            .map_err(|e| format!("cannot open blob dir `{}`: {e}", args.blob_dir.display()))
    };
    let started = Instant::now();
    let (store, image_id) = match args.command.as_str() {
        "pull" => {
            let store = open_store()?;
            let mut opts = PullOptions::default()
                .with_insecure_http(args.insecure_http)
                .with_ingest(apply_budget_args(IngestOptions::default(), args));
            if let Some(v) = args.max_layer_uncompressed_bytes {
                opts = opts.with_max_layer_uncompressed_bytes(v);
            }
            if let Some(v) = args.max_layer_entries {
                opts = opts.with_max_layer_entries(v);
            }
            if let Some(platform) = &args.platform {
                opts = opts.with_platform(platform.clone());
            }
            let pulled = pull_oci_image(&store, &args.target, &opts).map_err(err)?;
            eprintln!(
                "pulled {} manifest={} layers={} downloaded_bytes={} blobs_written={} blobs_reused={}",
                args.target,
                pulled.manifest_digest,
                pulled.pull_stats.layers_total,
                pulled.pull_stats.bytes_downloaded,
                pulled.pull_stats.blobs_written,
                pulled.pull_stats.blobs_reused,
            );
            print_stats(&pulled.ingest_stats, started);
            (store, pulled.image_id)
        }
        "import" => {
            let path = Path::new(&args.target);
            let format = args
                .format
                .as_deref()
                .unwrap_or_else(|| match path.is_dir() {
                    true if path.join("oci-layout").is_file() => "oci",
                    true => "dir",
                    false => "docker-save",
                });
            if format == "dir" {
                check_blob_dir(path, &args.blob_dir)?;
            }
            let store = open_store()?;
            let mut opts = apply_budget_args(IngestOptions::default(), args);
            #[cfg(unix)]
            if format == "dir" {
                opts = opts.with_excluded_dir_ids(store_write_dir_ids(&args.blob_dir)?);
            }
            if let Some(tag) = &args.tag {
                opts = opts.with_repo_tag(tag);
            }
            if let Some(platform) = &args.platform {
                opts = opts.with_platform(platform.clone());
            }
            let ingested = import(&store, path, format, &opts)?;
            print_stats(&ingested.stats, started);
            (store, ingested.image_id)
        }
        _ => (
            open_store()?,
            args.image_id.expect("parsed with the command"),
        ),
    };
    let reader = ImageReader::load(&store, &image_id).map_err(err)?;
    let config = reader.config();
    let mut out = std::io::stdout().lock();
    if args.command == "inspect" {
        return writeln!(
            out,
            "entrypoint={:?}\ncmd={:?}\nenv={:?}\nworking_dir={:?}\nuser={:?}\ninodes={}\ndata_blobs={}",
            config.entrypoint,
            config.cmd,
            config.env,
            config.working_dir,
            config.user,
            reader.inode_count(),
            reader.refs().len(),
        )
        .map_err(err);
    }
    if args.command == "ls" {
        return list(&mut out, &store, &reader, args.hash);
    }
    if args.argv.is_empty() && config.entrypoint.is_empty() && config.cmd.is_empty() {
        return Err(format!(
            "image {} is stored but has no entrypoint or cmd, so no spec was written: \
             run `rvisor-image spec {0} --blob-dir <dir> -- <argv>...`",
            hex_encode(&image_id.to_bytes())
        ));
    }
    let spec = ColdBootSpec {
        image: image_id,
        argv: args.argv.clone(),
        env: args.env.clone(),
        tty: false,
        options: Default::default(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).map_err(err)?;
    writeln!(
        out,
        "image_id={}\nimage_digest={}\nspec_digest={}",
        hex_encode(&image_id.to_bytes()),
        hex_encode(&image_id.digest),
        hex_encode(&spec_id.digest),
    )
    .map_err(err)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn stat_dev_ino(stat: &rustix::fs::Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

#[cfg(unix)]
fn dir_walk_flags() -> rustix::fs::OFlags {
    use rustix::fs::OFlags;
    #[cfg(target_os = "linux")]
    {
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
    #[cfg(not(target_os = "linux"))]
    {
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
}

#[cfg(unix)]
fn dir_fd_is_within(
    dir_fd: std::os::fd::BorrowedFd<'_>,
    target_dev_ino: (u64, u64),
) -> std::io::Result<bool> {
    use rustix::fs::{Mode, fstat, openat};
    use std::os::fd::{AsFd, OwnedFd};

    let walk_flags = dir_walk_flags();
    let mut cur_id = stat_dev_ino(&fstat(dir_fd).map_err(std::io::Error::from)?);
    if cur_id == target_dev_ino {
        return Ok(true);
    }
    let mut owned_cur: Option<OwnedFd> = None;
    loop {
        let parent_fd = {
            let cur_borrow = owned_cur.as_ref().map_or(dir_fd, AsFd::as_fd);
            openat(cur_borrow, "..", walk_flags, Mode::empty()).map_err(std::io::Error::from)?
        };
        let parent_id = stat_dev_ino(&fstat(&parent_fd).map_err(std::io::Error::from)?);
        if parent_id == target_dev_ino {
            return Ok(true);
        }
        if parent_id == cur_id {
            return Ok(false);
        }
        cur_id = parent_id;
        owned_cur = Some(parent_fd);
    }
}

#[cfg(unix)]
fn check_blob_dir(source: &Path, blob_dir: &Path) -> Result<(), String> {
    use rustix::fs::{CWD, Mode, OFlags, fstat, openat};

    let source_fd = openat(
        CWD,
        source,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| err(std::io::Error::from(e)))?;
    let source_id = stat_dev_ino(&fstat(&source_fd).map_err(|e| err(std::io::Error::from(e)))?);
    let root = std::path::absolute(blob_dir).map_err(err)?;
    check_store_path_unix(source_id, &root)?;
    for dir in LocalDirStore::write_dirs(&root) {
        check_store_path_unix(source_id, &dir)?;
    }
    Ok(())
}

#[cfg(unix)]
fn check_store_path_unix(source_id: (u64, u64), path: &Path) -> Result<(), String> {
    use rustix::fs::{CWD, Mode, openat};
    use std::ffi::OsString;
    use std::os::fd::{AsFd, OwnedFd};

    let message = "--blob-dir must be outside the source directory";
    let walk_flags = dir_walk_flags();
    let mut cur_fd: Option<OwnedFd> = None;
    let mut missing_tail: Vec<OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => {
                cur_fd = Some(
                    openat(CWD, "/", walk_flags, Mode::empty())
                        .map_err(|e| err(std::io::Error::from(e)))?,
                );
                missing_tail.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if missing_tail.pop().is_none()
                    && let Some(fd) = cur_fd.as_ref()
                {
                    let parent = openat(fd.as_fd(), "..", walk_flags, Mode::empty())
                        .map_err(|e| err(std::io::Error::from(e)))?;
                    cur_fd = Some(parent);
                }
            }
            Component::Normal(name) => {
                if !missing_tail.is_empty() {
                    missing_tail.push(name.to_os_string());
                    continue;
                }
                let next = match cur_fd.as_ref() {
                    Some(fd) => openat(fd.as_fd(), name, walk_flags, Mode::empty()),
                    None => openat(CWD, name, walk_flags, Mode::empty()),
                };
                match next {
                    Ok(next_fd) => cur_fd = Some(next_fd),
                    Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {
                        // Opening the store would create this directory inside `cur_fd`,
                        // even before a later `..`.
                        if let Some(fd) = cur_fd.as_ref()
                            && dir_fd_is_within(fd.as_fd(), source_id).map_err(err)?
                        {
                            return Err(message.into());
                        }
                        missing_tail.push(name.to_os_string());
                    }
                    Err(e) => return Err(err(std::io::Error::from(e))),
                }
            }
            Component::Prefix(_) => {}
        }
    }
    if let Some(fd) = cur_fd.as_ref()
        && dir_fd_is_within(fd.as_fd(), source_id).map_err(err)?
    {
        return Err(message.into());
    }
    Ok(())
}

#[cfg(unix)]
fn store_write_dir_ids(blob_dir: &Path) -> Result<Vec<(u64, u64)>, String> {
    use rustix::fs::{CWD, Mode, fstat, openat};

    let walk_flags = dir_walk_flags();
    let mut ids = Vec::with_capacity(3);
    for dir in LocalDirStore::write_dirs(blob_dir) {
        let fd = openat(CWD, &dir, walk_flags, Mode::empty())
            .map_err(|e| err(std::io::Error::from(e)))?;
        let st = fstat(&fd).map_err(|e| err(std::io::Error::from(e)))?;
        ids.push(stat_dev_ino(&st));
    }
    Ok(ids)
}

#[cfg(not(unix))]
fn check_blob_dir(source: &Path, blob_dir: &Path) -> Result<(), String> {
    let source = source.canonicalize().map_err(err)?;
    let root = std::path::absolute(blob_dir).map_err(err)?;
    check_store_path(&source, &root)?;
    for dir in LocalDirStore::write_dirs(&root) {
        check_store_path(&source, &dir)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_store_path(source: &Path, path: &Path) -> Result<(), String> {
    let message = "--blob-dir must be outside the source directory";
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            resolved.pop();
            continue;
        }
        resolved.push(component);
        match resolved.canonicalize() {
            Ok(path) => resolved = path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Opening the store would create this directory, even before a later `..`.
                if resolved.starts_with(source) {
                    return Err(message.into());
                }
            }
            Err(e) => return Err(err(e)),
        }
    }
    if resolved.starts_with(source) {
        return Err(message.into());
    }
    Ok(())
}

fn import(
    store: &LocalDirStore,
    path: &Path,
    format: &str,
    opts: &IngestOptions,
) -> Result<rvisor_image::IngestResult, String> {
    let open = || File::open(path).map_err(|e| format!("`{}`: {e}", path.display()));
    match format {
        "dir" => ingest_dir(store, path, ImageConfig::default(), opts),
        "oci" if path.is_dir() => ingest_oci_dir(store, path, opts),
        "oci" => ingest_oci_tar(store, open()?, opts),
        "docker-save" => ingest_docker_save(store, open()?, opts),
        _ => ingest_rootfs_tar(store, open()?, ImageConfig::default(), opts),
    }
    .map_err(err)
}

fn list(
    out: &mut impl Write,
    store: &LocalDirStore,
    reader: &ImageReader,
    hash: bool,
) -> Result<(), String> {
    let mut stack = vec![(ROOT_INODE_ID, Vec::new())];
    while let Some((ino, path)) = stack.pop() {
        let inode = *reader.getattr(ino).map_err(err)?;
        let mut line = format!(
            "{:06o} {} {} {} {} ",
            inode.full_mode(),
            inode.uid,
            inode.gid,
            inode.size,
            inode.nlink
        )
        .into_bytes();
        if hash && inode.kind == InodeKind::Regular {
            let mut hasher = Sha256::new();
            let mut offset = 0;
            while offset < inode.size {
                let chunk = reader
                    .read_file_range(store, ino, offset, HASH_CHUNK)
                    .map_err(err)?;
                hasher.update(&chunk);
                offset += chunk.len() as u64;
            }
            line.extend_from_slice(hex_encode(&hasher.finalize()).as_bytes());
        } else {
            line.push(b'-');
        }
        line.push(b' ');
        push_escaped(&mut line, if path.is_empty() { b"/" } else { &path });
        match inode.kind {
            InodeKind::Symlink => {
                let target = reader.readlink(ino).map_err(err)?;
                if !target.is_empty() {
                    line.extend_from_slice(b" -> ");
                    push_escaped(&mut line, target);
                }
            }
            InodeKind::CharDevice | InodeKind::BlockDevice => line.extend_from_slice(
                format!(" dev={}:{}", inode.rdev_major, inode.rdev_minor).as_bytes(),
            ),
            _ => {}
        }
        line.push(b'\n');
        out.write_all(&line).map_err(err)?;
        if inode.kind == InodeKind::Directory {
            for entry in reader.readdir(ino).map_err(err)?.into_iter().rev() {
                let mut child = path.clone();
                child.push(b'/');
                child.extend_from_slice(entry.name);
                stack.push((entry.inode, child));
            }
        }
    }
    Ok(())
}

fn push_escaped(line: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        if b <= b' ' || b == b'\\' || b == 0x7f {
            line.extend_from_slice(format!("\\x{b:02x}").as_bytes());
        } else {
            line.push(b);
        }
    }
}

fn print_stats(stats: &IngestStats, started: Instant) {
    eprintln!(
        "ingested inodes={} files={} logical_bytes={} unique_blob_bytes={} data_blobs={} layers={} elapsed_ms={}",
        stats.inode_count,
        stats.file_count,
        stats.logical_bytes,
        stats.unique_blob_bytes,
        stats.blob_count,
        stats.layers_applied,
        started.elapsed().as_millis(),
    );
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[cfg(test)]
#[path = "main_test.rs"]
mod tests;
