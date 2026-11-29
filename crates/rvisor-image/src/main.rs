#![forbid(unsafe_code)]

//! `rvisor-image`: put an image into a blob directory as `RVIM` and write its cold-boot spec.

use std::env;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
use rvisor_image::{
    ImageConfig, ImageReader, IngestOptions, IngestStats, InodeKind, PullOptions, ROOT_INODE_ID,
    TargetPlatform, ingest_dir, ingest_docker_save, ingest_oci_dir, ingest_oci_tar,
    ingest_rootfs_tar, pull_oci_image,
};
use sha2::{Digest, Sha256};

const USAGE: &str = "\
Usage:
  rvisor-image pull <ref> --blob-dir <dir> [--platform <os/arch>] [--insecure-http] [--env K=V]... [-- <argv>...]
  rvisor-image import <path> --blob-dir <dir> [--format <f>] [--tag <repo:tag>] [--env K=V]... [-- <argv>...]
  rvisor-image spec <image-id> --blob-dir <dir> [--env K=V]... [-- <argv>...]
  rvisor-image inspect <image-id> --blob-dir <dir>
  rvisor-image ls <image-id> --blob-dir <dir> [--hash]

pull     fetches <ref> (e.g. ubuntu:24.04) from its OCI registry.
import   reads <path> as --format says: docker-save (the default for a file), oci (an OCI layout
         directory or tarball; the default for a directory holding `oci-layout`), rootfs (one
         tarball of a root filesystem) or dir (a directory tree; the default for a directory).
spec     writes a cold-boot spec for an image already in the blob directory.
inspect  prints the image's config and sizes.
ls       prints one line per inode: mode uid gid size nlink sha256 path [-> target]
         (sha256 is `-` unless --hash is given, and for anything but a regular file).

pull, import and spec print three lines on stdout:
  image_id=<66 hex>      for `rvisor-warden --image`
  image_digest=<64 hex>
  spec_digest=<64 hex>   for a create request's `spec_digest`
An empty <argv> boots the image's entrypoint and cmd.";

struct Args {
    command: String,
    target: String,
    blob_dir: PathBuf,
    platform: Option<String>,
    tag: Option<String>,
    format: Option<String>,
    insecure_http: bool,
    hash: bool,
    env: Vec<String>,
    argv: Vec<String>,
}

fn main() -> ExitCode {
    let args = match parse_args(env::args().skip(1)) {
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
    let mut target = None;
    let mut blob_dir = None;
    let mut platform = None;
    let mut tag = None;
    let mut format = None;
    let mut insecure_http = false;
    let mut hash = false;
    let mut env = Vec::new();
    let mut argv = Vec::new();
    while let Some(arg) = it.next() {
        let mut value = |flag: &str| it.next().ok_or(format!("`{flag}` requires a value"));
        match arg.as_str() {
            "--" => {
                argv.extend(it);
                break;
            }
            "--blob-dir" => blob_dir = Some(PathBuf::from(value("--blob-dir")?)),
            "--platform" => platform = Some(value("--platform")?),
            "--tag" => tag = Some(value("--tag")?),
            "--format" => format = Some(value("--format")?),
            "--env" => env.push(value("--env")?),
            "--insecure-http" => insecure_http = true,
            "--hash" => hash = true,
            flag if flag.starts_with("--") => return Err(format!("unknown option `{flag}`")),
            _ if target.is_none() => target = Some(arg),
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    if let Some(bad) = env.iter().find(|e| !e.contains('=')) {
        return Err(format!("`--env {bad}` is not KEY=VALUE"));
    }
    Ok(Args {
        command,
        target: target.ok_or("missing image argument")?,
        blob_dir: blob_dir.ok_or("missing required option `--blob-dir <dir>`")?,
        platform,
        tag,
        format,
        insecure_http,
        hash,
        env,
        argv,
    })
}

fn run(args: &Args) -> Result<(), String> {
    let store = LocalDirStore::open(&args.blob_dir)
        .map_err(|e| format!("cannot open blob dir `{}`: {e}", args.blob_dir.display()))?;
    let started = Instant::now();
    let image_id = match args.command.as_str() {
        "pull" => {
            let mut opts = PullOptions::default().with_insecure_http(args.insecure_http);
            if let Some(platform) = &args.platform {
                opts = opts.with_platform(TargetPlatform::parse(platform).map_err(err)?);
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
            pulled.image_id
        }
        "import" => {
            let mut opts = IngestOptions::default();
            if let Some(tag) = &args.tag {
                opts = opts.with_repo_tag(tag);
            }
            let ingested = import(
                &store,
                Path::new(&args.target),
                args.format.as_deref(),
                &opts,
            )?;
            print_stats(&ingested.stats, started);
            ingested.image_id
        }
        _ => parse_blob_id_hex(&args.target)
            .ok_or("<image-id> must be a 66-hex-digit blob id (tag byte + digest)")?,
    };
    let reader = ImageReader::load(&store, &image_id).map_err(err)?;
    if args.command == "inspect" {
        print_config(reader.config());
        println!("inodes={}", reader.inode_count());
        println!("data_blobs={}", reader.refs().len());
        return Ok(());
    }
    if args.command == "ls" {
        return list(&store, &reader, args.hash);
    }
    let spec = ColdBootSpec {
        image: image_id,
        argv: args.argv.clone(),
        env: args.env.clone(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).map_err(err)?;
    println!("image_id={}", hex_encode(&image_id.to_bytes()));
    println!("image_digest={}", hex_encode(&image_id.digest));
    println!("spec_digest={}", hex_encode(&spec_id.digest));
    Ok(())
}

fn import(
    store: &LocalDirStore,
    path: &Path,
    format: Option<&str>,
    opts: &IngestOptions,
) -> Result<rvisor_image::IngestResult, String> {
    let is_dir = path.is_dir();
    let format = format.unwrap_or(match is_dir {
        true if path.join("oci-layout").is_file() => "oci",
        true => "dir",
        false => "docker-save",
    });
    let open = || File::open(path).map_err(|e| format!("`{}`: {e}", path.display()));
    match format {
        "dir" => ingest_dir(store, path, ImageConfig::default(), opts),
        "oci" if is_dir => ingest_oci_dir(store, path, opts),
        "oci" => ingest_oci_tar(store, open()?, opts),
        "docker-save" => ingest_docker_save(store, open()?, opts),
        "rootfs" => ingest_rootfs_tar(store, open()?, ImageConfig::default(), opts),
        other => return Err(format!("unknown --format `{other}`")),
    }
    .map_err(err)
}

fn list(store: &LocalDirStore, reader: &ImageReader, hash: bool) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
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
            let data = reader.read_file(store, ino).map_err(err)?;
            line.extend_from_slice(hex_encode(&Sha256::digest(&data)).as_bytes());
        } else {
            line.push(b'-');
        }
        line.push(b' ');
        line.extend_from_slice(if path.is_empty() { b"/" } else { &path });
        if inode.kind == InodeKind::Symlink {
            line.extend_from_slice(b" -> ");
            line.extend_from_slice(reader.readlink(ino).map_err(err)?);
        }
        line.push(b'\n');
        out.write_all(&line).map_err(err)?;
        if inode.kind == InodeKind::Directory {
            let mut entries = reader.readdir(ino).map_err(err)?;
            entries.sort_by(|a, b| b.name.cmp(a.name));
            for entry in entries {
                let mut child = path.clone();
                child.push(b'/');
                child.extend_from_slice(entry.name);
                stack.push((entry.inode, child));
            }
        }
    }
    Ok(())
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

fn print_config(config: &ImageConfig) {
    println!("entrypoint={:?}", config.entrypoint);
    println!("cmd={:?}", config.cmd);
    println!("env={:?}", config.env);
    println!("working_dir={:?}", config.working_dir);
    println!("user={:?}", config.user);
}

fn parse_blob_id_hex(s: &str) -> Option<BlobId> {
    if s.len() != BlobId::WIRE_LEN * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; BlobId::WIRE_LEN];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(BlobId::from_bytes(out))
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
