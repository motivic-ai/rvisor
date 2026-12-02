#![forbid(unsafe_code)]

//! Writes one corpus of the root-disk comparison as a root filesystem tar and its manifest.
//!
//! `cargo run --release -p rvisor-image --example root-disk-corpus -- <name> --out <dir> [--seed <n>]`
//!
//! `<name>` is `files-<n>` or `payload`. Writes `<dir>/<name>.tar` and
//! `<dir>/<name>.manifest.json`, and prints the `rvisor-image import` line that turns the tar
//! into an image, with the budgets a corpus of that size needs.

use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use rvisor_image::{CorpusSpec, DEFAULT_CORPUS_SEED};

const USAGE: &str = "usage: root-disk-corpus <files-N|payload> --out <dir> [--seed <n>]";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let (mut name, mut out, mut seed) = (None, None, DEFAULT_CORPUS_SEED);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(args.next().ok_or(USAGE)?)),
            "--seed" => seed = args.next().and_then(|s| s.parse().ok()).ok_or(USAGE)?,
            _ if name.is_none() && !arg.starts_with('-') => name = Some(arg),
            _ => return Err(USAGE.to_owned()),
        }
    }
    let (name, out) = (name.ok_or(USAGE)?, out.ok_or(USAGE)?);
    let spec = CorpusSpec::parse(&name, seed).ok_or(USAGE)?;

    let io = |what: &str, e: std::io::Error| format!("{what}: {e}");
    fs::create_dir_all(&out).map_err(|e| io("create output directory", e))?;
    let tar_path = out.join(format!("{name}.tar"));
    let started = Instant::now();
    let mut tar = BufWriter::with_capacity(
        1 << 20,
        File::create(&tar_path).map_err(|e| io("create tar", e))?,
    );
    let manifest = spec.write_tar(&mut tar).map_err(|e| io("write tar", e))?;
    tar.flush().map_err(|e| io("write tar", e))?;
    fs::write(
        out.join(format!("{name}.manifest.json")),
        manifest.to_json(),
    )
    .map_err(|e| io("write manifest", e))?;

    println!(
        "{name} seed={seed} files={} directories={} symlinks={} hard_link_names={} file_bytes={} tar_bytes={} tar_sha256={} seconds={:.1}",
        manifest.regular_files,
        manifest.directories,
        manifest.symlinks,
        manifest.hard_link_names,
        manifest.total_file_bytes,
        manifest.tar_bytes,
        manifest.tar_sha256,
        started.elapsed().as_secs_f64(),
    );
    let entries = manifest.regular_files
        + manifest.directories
        + manifest.symlinks
        + manifest.hard_link_names;
    println!(
        "rvisor-image import {} --format rootfs --blob-dir <dir> --max-archive-bytes {} --max-layer-uncompressed-bytes {} --max-total-uncompressed-bytes {} --max-layer-entries {} --max-total-inodes {} -- /bin/true",
        tar_path.display(),
        manifest.tar_bytes,
        manifest.tar_bytes,
        manifest.tar_bytes,
        2 * entries,
        2 * entries,
    );
    Ok(())
}
