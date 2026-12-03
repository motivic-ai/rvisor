#![forbid(unsafe_code)]

//! Commit latency of the Raft WAL under `fdatasync`, by how the file is grown (issue #1957).
//!
//! `cargo bench -p rvisor-infra-log --bench wal_growth -- [--dir DIR] [--appends N] [--rounds R]`
//!
//! Each append is one group commit: one `write_all` and one `fdatasync`. Candidates run in one
//! process on one directory, in an order that rotates every round:
//! - `per-append`: the file is as long as its records, so every append extends it.
//! - `set_len`: the length is raised to the next extent boundary (a hole), at 1, 8 and 64 MiB.
//! - `zero-fill`: the next extent is written as zeros and synced once, at 1, 8 and 64 MiB.
//!
//! Two shapes: one record of 200 bytes per commit, and sixteen. Opening the file (which makes
//! the first reservation) is outside the timed loop; growth after that is inside it.
//!
//! The directory is `--dir`, else `TMPDIR`, else the system temporary directory. A result from
//! a memory-backed filesystem decides nothing: the output names the filesystem it ran on.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    EntryKind, LogEntry, PersistRequest, RaftWal, WalDurability, WalGrowth,
};
use rvisor_protocol::LeaderTerm;

const MIB: u64 = 1 << 20;
const CANDIDATES: [(&str, WalGrowth); 7] = [
    ("per-append", WalGrowth::PerAppend),
    ("set_len 1 MiB", WalGrowth::SetLen(MIB)),
    ("set_len 8 MiB", WalGrowth::SetLen(8 * MIB)),
    ("set_len 64 MiB", WalGrowth::SetLen(64 * MIB)),
    ("zero-fill 1 MiB", WalGrowth::ZeroFill(MIB)),
    ("zero-fill 8 MiB", WalGrowth::ZeroFill(8 * MIB)),
    ("zero-fill 64 MiB", WalGrowth::ZeroFill(64 * MIB)),
];
const SHAPES: [(&str, usize); 2] = [("1 x 200 B", 1), ("16 x 200 B", 16)];
const WARM_UP: usize = 50;

struct Sample {
    mean_us: f64,
    p50_us: f64,
    p99_us: f64,
    per_sec: f64,
}

fn group(first_index: u64, records: usize) -> PersistRequest {
    PersistRequest {
        persist_id: first_index,
        hard_state: None,
        truncate_after: None,
        entries: (0..records as u64)
            .map(|i| LogEntry {
                index: first_index + i,
                term: LeaderTerm(1),
                kind: EntryKind::Normal,
                payload: vec![0xA5; 200],
            })
            .collect(),
        snapshot: None,
        snapshot_suffix: Vec::new(),
    }
}

fn run(dir: &Path, growth: WalGrowth, records: usize, appends: usize) -> Sample {
    fs::create_dir_all(dir).expect("create bench dir");
    let (mut wal, _) =
        RaftWal::open_with_growth(dir, WalDurability::Fdatasync, growth).expect("open the WAL");
    let mut next = 1u64;
    let mut commit = |wal: &mut RaftWal| {
        let req = group(next, records);
        next += records as u64;
        let begun = Instant::now();
        wal.apply_persist_group(std::slice::from_ref(&req))
            .expect("append");
        begun.elapsed()
    };
    for _ in 0..WARM_UP {
        commit(&mut wal);
    }
    let mut times: Vec<Duration> = (0..appends).map(|_| commit(&mut wal)).collect();
    drop(wal);
    fs::remove_dir_all(dir).expect("remove bench dir");

    let total: Duration = times.iter().sum();
    times.sort_unstable();
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    Sample {
        mean_us: us(total) / appends as f64,
        p50_us: us(times[appends / 2]),
        p99_us: us(times[(appends * 99).div_ceil(100) - 1]),
        per_sec: appends as f64 / total.as_secs_f64(),
    }
}

/// The filesystem type and device of the mount that holds `dir`, from `/proc/mounts`.
fn filesystem_of(dir: &Path) -> String {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return "unknown (no /proc/mounts)".to_owned();
    };
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let device = fields.next()?;
            let mount = fields.next()?;
            let fstype = fields.next()?;
            dir.starts_with(mount)
                .then(|| (mount.len(), format!("{fstype} ({device} on {mount})")))
        })
        .max_by_key(|(len, _)| *len)
        .map_or_else(|| "unknown".to_owned(), |(_, found)| found)
}

fn spread(values: &mut [f64]) -> String {
    values.sort_by(f64::total_cmp);
    format!(
        "{:>9.1} ({:.1}-{:.1})",
        values[values.len() / 2],
        values[0],
        values[values.len() - 1]
    )
}

fn main() {
    let mut dir = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let mut appends = 3_000usize;
    let mut rounds = 5usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("flag needs a value");
        match arg.as_str() {
            "--dir" => dir = PathBuf::from(value()),
            "--appends" => appends = value().parse().expect("--appends N"),
            "--rounds" => rounds = value().parse().expect("--rounds R"),
            // `cargo bench` passes this to every bench target.
            "--bench" => {}
            other => panic!("unknown argument {other}"),
        }
    }
    fs::create_dir_all(&dir).expect("create --dir");
    let dir = dir.canonicalize().expect("canonical --dir");
    let work = dir.join(format!("rvisor-wal-growth-{}", std::process::id()));

    println!("wal_growth: {appends} timed appends after {WARM_UP}, {rounds} rounds, fdatasync");
    println!("filesystem: {}", filesystem_of(&dir));

    for (shape, records) in SHAPES {
        let mut results: Vec<Vec<Sample>> = CANDIDATES.iter().map(|_| Vec::new()).collect();
        println!("\nshape {shape} per commit; per round: mean / p50 / p99 us, commits/s");
        for round in 0..rounds {
            for step in 0..CANDIDATES.len() {
                let which = (step + round) % CANDIDATES.len();
                let (name, growth) = CANDIDATES[which];
                let sample = run(&work, growth, records, appends);
                println!(
                    "  round {round} {name:<17} {:>9.1} {:>9.1} {:>9.1} {:>9.0}",
                    sample.mean_us, sample.p50_us, sample.p99_us, sample.per_sec
                );
                results[which].push(sample);
            }
        }
        println!("summary {shape}: median of rounds (min-max)");
        println!(
            "  {:<17} {:>26} {:>26} {:>26} {:>26}",
            "growth", "mean us", "p50 us", "p99 us", "commits/s"
        );
        for ((name, _), samples) in CANDIDATES.iter().zip(&results) {
            let column = |f: fn(&Sample) -> f64| {
                let mut values: Vec<f64> = samples.iter().map(f).collect();
                spread(&mut values)
            };
            println!(
                "  {name:<17} {:>26} {:>26} {:>26} {:>26}",
                column(|s| s.mean_us),
                column(|s| s.p50_us),
                column(|s| s.p99_us),
                column(|s| s.per_sec),
            );
        }
    }
}
