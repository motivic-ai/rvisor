#![forbid(unsafe_code)]

//! Structural memory attribution benchmark for image ingest (Issue #2334).
//!
//! Usage:
//! `cargo bench -p rvisor-image --bench ingest_memory -- [--corpora files-50000,files-2000000] [--seed 1971] [--work <dir>] [--spool <dir>] [--budget-mib 256] [--second-ingest]`

use std::fs::{self, File};
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::LocalDirStore;
use rvisor_image::{
    CorpusSpec, DEFAULT_CORPUS_SEED, ImageConfig, IngestMemoryBreakdown, IngestMemoryProfile,
    IngestOptions, IngestPhaseSample, ProcMemSnapshot, ingest_rootfs_tar_profiled,
};

const USAGE: &str = "usage: ingest_memory [--corpora files-50000,files-2000000] [--seed 1971] [--work <dir>] [--spool <dir>] [--budget-mib 256] [--second-ingest]";
const KIB: f64 = 1024.0;
const MIB_U64: u64 = 1 << 20;
const MIB_F64: f64 = (1u64 << 20) as f64;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(parent: &Path, label: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)
            .map_err(|e| format!("create work parent {}: {e}", parent.display()))?;
        let pid = std::process::id();
        loop {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("rvisor-ingest-mem-{label}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create temp dir {}: {e}", path.display())),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct CliArgs {
    corpora: Vec<String>,
    seed: u64,
    work: PathBuf,
    spool: Option<PathBuf>,
    budget_mib: usize,
    second_ingest: bool,
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let mut corpora: Option<Vec<String>> = None;
    let mut seed = DEFAULT_CORPUS_SEED;
    let mut work = std::env::temp_dir();
    let mut spool: Option<PathBuf> = None;
    let mut budget_mib = 256usize;
    let mut second_ingest = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(None);
            }
            "--bench" => {}
            "--corpora" => {
                let raw = args.next().ok_or_else(|| USAGE.to_owned())?;
                let list: Vec<String> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if list.is_empty() {
                    return Err("--corpora must list at least one corpus name".to_owned());
                }
                corpora = Some(list);
            }
            "--seed" => {
                let raw = args.next().ok_or_else(|| USAGE.to_owned())?;
                seed = raw
                    .parse()
                    .map_err(|_| format!("invalid --seed value: {raw:?}"))?;
            }
            "--work" => {
                work = PathBuf::from(args.next().ok_or_else(|| USAGE.to_owned())?);
            }
            "--spool" => {
                spool = Some(PathBuf::from(args.next().ok_or_else(|| USAGE.to_owned())?));
            }
            "--budget-mib" => {
                let raw = args.next().ok_or_else(|| USAGE.to_owned())?;
                budget_mib = raw
                    .parse()
                    .map_err(|_| format!("invalid --budget-mib value: {raw:?}"))?;
            }
            "--second-ingest" => {
                second_ingest = true;
            }
            other => {
                return Err(format!("unknown argument {other:?}\n{USAGE}"));
            }
        }
    }

    Ok(Some(CliArgs {
        corpora: corpora.unwrap_or_else(|| vec!["files-50000".to_owned()]),
        seed,
        work,
        spool,
        budget_mib,
        second_ingest,
    }))
}

fn fmt_opt_u64(v: Option<u64>) -> String {
    v.map_or_else(|| "n/a".to_owned(), |n| n.to_string())
}

fn print_proc_snapshot(corpus: &str, label: &str, snap: Option<ProcMemSnapshot>) {
    match snap {
        Some(m) => {
            println!(
                "snapshot corpus={corpus} point={label} vm_rss_kib={} vm_hwm_kib={} vm_data_kib={} rss_anon_kib={} vm_size_kib={} smaps_rss_kib={} smaps_anon_kib={} smaps_private_dirty_kib={} vm_rss_mib={:.2} vm_hwm_mib={:.2}",
                m.vm_rss_kib,
                m.vm_hwm_kib,
                m.vm_data_kib,
                m.rss_anon_kib,
                m.vm_size_kib,
                fmt_opt_u64(m.smaps_rss_kib),
                fmt_opt_u64(m.smaps_anon_kib),
                fmt_opt_u64(m.smaps_private_dirty_kib),
                m.vm_rss_kib as f64 / KIB,
                m.vm_hwm_kib as f64 / KIB,
            );
        }
        None => {
            println!("snapshot corpus={corpus} point={label} proc_mem=n/a");
        }
    }
}

fn print_phase_sample(corpus: &str, sample: &IngestPhaseSample, inodes: u64) {
    let denom = inodes.max(1) as f64;
    let b = &sample.breakdown;
    let accounted = b.total_accounted_bytes();
    let accounted_mib = accounted as f64 / MIB_F64;
    let accounted_b_per_ino = accounted as f64 / denom;

    match sample.proc_mem {
        Some(m) => {
            let rss_bytes = m.vm_rss_kib * 1024;
            let rss_mib = rss_bytes as f64 / MIB_F64;
            let rss_b_per_ino = rss_bytes as f64 / denom;
            let unattributed_bytes = rss_bytes as f64 - accounted as f64;
            let rss_minus_accounted_mib = unattributed_bytes / MIB_F64;
            let rss_minus_accounted_b_per_ino = unattributed_bytes / denom;
            println!(
                "phase corpus={corpus} phase={} elapsed_ms={:.1} vm_rss_kib={} vm_hwm_kib={} vm_data_kib={} rss_anon_kib={} vm_size_kib={} smaps_rss_kib={} smaps_anon_kib={} smaps_private_dirty_kib={} rss_mib={:.2} rss_b_per_inode={:.1} accounted_bytes={} accounted_mib={:.2} accounted_b_per_inode={:.1} rss_minus_accounted_mib={:.2} rss_minus_accounted_b_per_inode={:.1}",
                sample.phase,
                sample.elapsed_ms,
                m.vm_rss_kib,
                m.vm_hwm_kib,
                m.vm_data_kib,
                m.rss_anon_kib,
                m.vm_size_kib,
                fmt_opt_u64(m.smaps_rss_kib),
                fmt_opt_u64(m.smaps_anon_kib),
                fmt_opt_u64(m.smaps_private_dirty_kib),
                rss_mib,
                rss_b_per_ino,
                accounted,
                accounted_mib,
                accounted_b_per_ino,
                rss_minus_accounted_mib,
                rss_minus_accounted_b_per_ino,
            );
        }
        None => {
            println!(
                "phase corpus={corpus} phase={} elapsed_ms={:.1} proc_mem=n/a accounted_bytes={} accounted_mib={:.2} accounted_b_per_inode={:.1}",
                sample.phase, sample.elapsed_ms, accounted, accounted_mib, accounted_b_per_ino,
            );
        }
    }

    print_breakdown(corpus, sample.phase, b, denom);
}

fn print_breakdown(corpus: &str, phase: &str, b: &IngestMemoryBreakdown, denom: f64) {
    println!(
        "  counts corpus={corpus} phase={phase} nodes_len={} nodes_cap={} dir_count={} dirent_count={} in_memory_files={} spooled_files={} spooled_logical_mib={:.2} stored_files={} small_dedupe_entries={} packed_runs_count={} file_extents_count={}",
        b.nodes_len,
        b.nodes_cap,
        b.dir_count,
        b.dirent_count,
        b.in_memory_files,
        b.spooled_files,
        b.spooled_logical_bytes as f64 / MIB_F64,
        b.stored_files,
        b.small_dedupe_entries,
        b.packed_runs_count,
        b.file_extents_count,
    );

    let rows: [(&str, u64); 29] = [
        ("nodes_vec_bytes", b.nodes_vec_bytes),
        ("dir_name_heap_bytes", b.dir_name_heap_bytes),
        ("dir_btree_est_bytes", b.dir_btree_est_bytes),
        ("in_memory_payload_bytes", b.in_memory_payload_bytes),
        (
            "in_memory_arc_overhead_bytes",
            b.in_memory_arc_overhead_bytes,
        ),
        ("stored_slices_bytes", b.stored_slices_bytes),
        ("symlink_bytes", b.symlink_bytes),
        ("xattr_bytes", b.xattr_bytes),
        ("spool_buf_bytes", b.spool_buf_bytes),
        ("dfs_node_to_ino_bytes", b.dfs_node_to_ino_bytes),
        ("dfs_ordered_nodes_bytes", b.dfs_ordered_nodes_bytes),
        ("dfs_nlinks_bytes", b.dfs_nlinks_bytes),
        ("small_dedupe_bytes", b.small_dedupe_bytes),
        ("small_file_runs_bytes", b.small_file_runs_bytes),
        ("packed_runs_outer_bytes", b.packed_runs_outer_bytes),
        ("packed_runs_inner_bytes", b.packed_runs_inner_bytes),
        ("file_extents_outer_bytes", b.file_extents_outer_bytes),
        ("file_extents_inner_bytes", b.file_extents_inner_bytes),
        ("small_blob_dedupe_bytes", b.small_blob_dedupe_bytes),
        ("split_blob_dedupe_bytes", b.split_blob_dedupe_bytes),
        ("index_inodes_bytes", b.index_inodes_bytes),
        ("index_dirents_bytes", b.index_dirents_bytes),
        ("index_extents_bytes", b.index_extents_bytes),
        ("index_string_pool_bytes", b.index_string_pool_bytes),
        ("index_string_intern_bytes", b.index_string_intern_bytes),
        ("index_refs_bytes", b.index_refs_bytes),
        ("index_ref_map_bytes", b.index_ref_map_bytes),
        ("index_xattrs_bytes", b.index_xattrs_bytes),
        ("envelope_bytes", b.envelope_bytes),
    ];

    for (name, bytes) in rows {
        if bytes > 0 {
            println!(
                "  mem corpus={corpus} phase={phase} field={name:<30} bytes={bytes:>12} mib={:>8.2} b_per_inode={:>7.1}",
                bytes as f64 / MIB_F64,
                bytes as f64 / denom,
            );
        }
    }
}

fn run_corpus(cli: &CliArgs, corpus_name: &str) -> Result<(), String> {
    let spec = CorpusSpec::parse(corpus_name, cli.seed)
        .ok_or_else(|| format!("invalid corpus name: {corpus_name:?}"))?;
    let run_dir = TempDir::new(&cli.work, corpus_name)?;
    let tar_path = run_dir.path.join("corpus.tar");

    let tar_started = Instant::now();
    let manifest = {
        let file =
            File::create(&tar_path).map_err(|e| format!("create {}: {e}", tar_path.display()))?;
        let mut writer = BufWriter::with_capacity(MIB_U64 as usize, file);
        let manifest = spec
            .write_tar(&mut writer)
            .map_err(|e| format!("write corpus {corpus_name}: {e}"))?;
        writer
            .flush()
            .map_err(|e| format!("flush corpus {corpus_name}: {e}"))?;
        manifest
    };
    let tar_seconds = tar_started.elapsed().as_secs_f64();

    println!(
        "corpus name={corpus_name} seed={} files={} directories={} symlinks={} hard_link_names={} file_bytes={} tar_bytes={} tar_seconds={tar_seconds:.3}",
        cli.seed,
        manifest.regular_files,
        manifest.directories,
        manifest.symlinks,
        manifest.hard_link_names,
        manifest.total_file_bytes,
        manifest.tar_bytes,
    );

    let spool_dir = match &cli.spool {
        Some(dir) => {
            fs::create_dir_all(dir)
                .map_err(|e| format!("create spool dir {}: {e}", dir.display()))?;
            dir.clone()
        }
        None => {
            let dir = run_dir.path.join("spool");
            fs::create_dir_all(&dir)
                .map_err(|e| format!("create spool dir {}: {e}", dir.display()))?;
            dir
        }
    };

    let entries = manifest.regular_files
        + manifest.directories
        + manifest.symlinks
        + manifest.hard_link_names;
    let inode_budget =
        u32::try_from(2 * entries).map_err(|e| format!("inode budget overflow: {e}"))?;
    let budget_bytes = cli
        .budget_mib
        .checked_mul(MIB_U64 as usize)
        .ok_or_else(|| format!("--budget-mib {} overflows usize", cli.budget_mib))?;
    let opts = IngestOptions {
        small_file_memory_budget: budget_bytes,
        spool_dir,
        max_archive_bytes: manifest.tar_bytes,
        max_layer_uncompressed_bytes: manifest.tar_bytes,
        max_total_uncompressed_bytes: manifest.tar_bytes,
        max_layer_entries: 2 * entries,
        max_total_inodes: inode_budget,
        ..IngestOptions::default()
    };

    print_proc_snapshot(corpus_name, "before_ingest", ProcMemSnapshot::capture());

    let store_dir = run_dir.path.join("store-1");
    let store = LocalDirStore::open(&store_dir).map_err(|e| format!("open store-1: {e}"))?;

    let (image_id, stats) = {
        let (result, profile) =
            ingest_rootfs_tar_profiled(&store, &tar_path, ImageConfig::default(), &opts)
                .map_err(|e| format!("ingest {corpus_name}: {e}"))?;
        println!(
            "ingest_result corpus={corpus_name} inodes={} files={} logical_bytes={} unique_blob_bytes={} data_blobs={} image_id={}",
            result.stats.inode_count,
            result.stats.file_count,
            result.stats.logical_bytes,
            result.stats.unique_blob_bytes,
            result.stats.blob_count,
            rvisor_blob::hex_encode(&result.image_id.to_bytes()),
        );
        let inodes = u64::from(result.stats.inode_count);
        for sample in &profile.phases {
            print_phase_sample(corpus_name, sample, inodes);
        }
        (result.image_id, result.stats)
    };
    print_proc_snapshot(corpus_name, "after_return", ProcMemSnapshot::capture());

    drop(store);
    print_proc_snapshot(corpus_name, "after_drop_store", ProcMemSnapshot::capture());

    if cli.second_ingest {
        let store_dir_2 = run_dir.path.join("store-2");
        let store2 = LocalDirStore::open(&store_dir_2).map_err(|e| format!("open store-2: {e}"))?;
        {
            let (result2, profile2) =
                ingest_rootfs_tar_profiled(&store2, &tar_path, ImageConfig::default(), &opts)
                    .map_err(|e| format!("second ingest {corpus_name}: {e}"))?;
            if result2.image_id != image_id || result2.stats != stats {
                return Err(format!(
                    "second ingest mismatch for {corpus_name}: got {:?} vs {:?}",
                    result2.stats, stats
                ));
            }
            if let Some(after_encode) = profile2.phases.iter().find(|s| s.phase == "after_encode") {
                let inodes = u64::from(result2.stats.inode_count).max(1) as f64;
                let accounted = after_encode.breakdown.total_accounted_bytes();
                let accounted_mib = accounted as f64 / MIB_F64;
                match after_encode.proc_mem {
                    Some(m) => {
                        let rss_bytes = m.vm_rss_kib * 1024;
                        let rss_minus_accounted_mib =
                            (rss_bytes as f64 - accounted as f64) / MIB_F64;
                        println!(
                            "snapshot corpus={corpus_name} point=second_ingest_after_encode vm_rss_kib={} vm_hwm_kib={} vm_data_kib={} rss_anon_kib={} vm_size_kib={} smaps_rss_kib={} smaps_anon_kib={} smaps_private_dirty_kib={} vm_rss_mib={:.2} vm_hwm_mib={:.2} accounted_mib={:.2} rss_minus_accounted_mib={:.2} rss_b_per_inode={:.1}",
                            m.vm_rss_kib,
                            m.vm_hwm_kib,
                            m.vm_data_kib,
                            m.rss_anon_kib,
                            m.vm_size_kib,
                            fmt_opt_u64(m.smaps_rss_kib),
                            fmt_opt_u64(m.smaps_anon_kib),
                            fmt_opt_u64(m.smaps_private_dirty_kib),
                            m.vm_rss_kib as f64 / KIB,
                            m.vm_hwm_kib as f64 / KIB,
                            accounted_mib,
                            rss_minus_accounted_mib,
                            rss_bytes as f64 / inodes,
                        );
                    }
                    None => {
                        println!(
                            "snapshot corpus={corpus_name} point=second_ingest_after_encode proc_mem=n/a accounted_mib={accounted_mib:.2}"
                        );
                    }
                }
            }
        }
        drop(store2);
        print_proc_snapshot(
            corpus_name,
            "second_ingest_after_return",
            ProcMemSnapshot::capture(),
        );
    }

    Ok(())
}

fn run() -> Result<(), String> {
    let Some(cli) = parse_args()? else {
        return Ok(());
    };

    let sizes = IngestMemoryProfile::new(Vec::new());
    println!(
        "env arch={} os={} budget_mib={} seed={} corpora={} second_ingest={} size_of_node={} size_of_dir_slot={} size_of_file_content={} size_of_blob_slice={} size_of_resolved_extent={} size_of_image_inode={} size_of_image_dirent={} size_of_image_extent={}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        cli.budget_mib,
        cli.seed,
        cli.corpora.join(","),
        cli.second_ingest,
        sizes.size_of_node,
        sizes.size_of_dir_slot,
        sizes.size_of_file_content,
        sizes.size_of_blob_slice,
        sizes.size_of_resolved_extent,
        sizes.size_of_image_inode,
        sizes.size_of_image_dirent,
        sizes.size_of_image_extent,
    );

    for corpus in &cli.corpora {
        run_corpus(&cli, corpus)?;
    }

    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}
