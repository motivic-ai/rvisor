//! Reproducible format-decision benchmarks for `rvisor-blob`.
//!
//! Run in release mode for accurate numbers:
//! ```sh
//! cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Marked `#[ignore]` so default `cargo test --workspace` stays fast. Under `debug_assertions`,
//! buffer sizes and iteration counts scale down so `cargo xtask test rvisor-blob` (`--include-ignored`)
//! verifies all benchmark paths cleanly in < 1 second without bitrot.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, Codec, DEFAULT_LEAF_SIZE, FramedBlob, LocalDirStore};
use rvisor_protocol::BlobClass;
use sha2::{Digest, Sha256};

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn gib_per_sec(bytes: usize, dur: Duration) -> f64 {
    (bytes as f64) / (1024.0 * 1024.0 * 1024.0) / dur.as_secs_f64()
}

fn fill_pseudo_random(buf: &mut [u8], seed: u64) {
    let mut s = seed;
    let (chunks, _) = buf.as_chunks_mut::<8>();
    for chunk in chunks {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        *chunk = z.to_le_bytes();
    }
}

fn build_mixed_guest_memory(len: usize) -> Vec<u8> {
    // Representative guest sandbox memory mix:
    // ~45% zero pages, ~25% structured pointer/table rows, ~20% ELF/code pages, ~10% random.
    let mut buf = vec![0u8; len];
    let page = 4096;
    let mut prng = 0x1234_5678_9abc_def0u64;
    let mut next_u64 = || {
        prng = prng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = prng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };

    let elf_sample = fs::read("/usr/bin/git")
        .or_else(|_| fs::read("/bin/bash"))
        .unwrap_or_else(|_| vec![0x90; 65536]);

    let num_pages = len / page;
    for p in 0..num_pages {
        let off = p * page;
        let bucket = p % 20;
        if bucket < 9 {
            // 45% zero pages
        } else if bucket < 14 {
            // 25% structured heap/table rows
            for slot in 0..(page / 64) {
                let s = off + slot * 64;
                buf[s..s + 8].copy_from_slice(&((p as u64) * 64 + slot as u64).to_le_bytes());
                buf[s + 8..s + 16].copy_from_slice(&0x0000_7fff_0000_1000u64.to_le_bytes());
                buf[s + 16..s + 24].copy_from_slice(&((slot as u64) & 0x3).to_le_bytes());
                buf[s + 24..s + 32].copy_from_slice(b"rvisor00");
            }
        } else if bucket < 18 {
            // 20% ELF/binary code
            let src_off = (p * page) % elf_sample.len().saturating_sub(page).max(1);
            let copy_len = page.min(elf_sample.len() - src_off);
            buf[off..off + copy_len].copy_from_slice(&elf_sample[src_off..src_off + copy_len]);
        } else {
            // 10% incompressible random
            let (chunks, _) = buf[off..off + page].as_chunks_mut::<8>();
            for chunk in chunks {
                *chunk = next_u64().to_le_bytes();
            }
        }
    }
    buf
}

fn with_safe_stack<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    #[cfg(debug_assertions)]
    {
        thread::scope(|s| {
            thread::Builder::new()
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(s, f)
                .expect("spawn rotary helper")
                .join()
                .expect("join rotary helper")
        })
    }
    #[cfg(not(debug_assertions))]
    {
        f()
    }
}

fn rotary_hash_many(chunks: &[&[u8]], out: &mut [[u8; 32]]) {
    with_safe_stack(|| rotary_sha256::hash_many(chunks, out));
}

fn rotary_hash_many_on(backend: &str, chunks: &[&[u8]], out: &mut [[u8; 32]]) {
    with_safe_stack(|| rotary_sha256::hash_many_on(backend, chunks, out));
}

#[test]
#[ignore = "benchmark: run with `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1`"]
fn bench_hashing_rotary_vs_sha2() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let total_bytes = if cfg!(debug_assertions) {
        1024 * 1024 // 1 MiB in debug
    } else {
        256 * 1024 * 1024 // 256 MiB in release
    };
    let repeats = if cfg!(debug_assertions) {
        1usize
    } else {
        3usize
    };
    let verify_iters = if cfg!(debug_assertions) {
        10usize
    } else {
        1000usize
    };

    println!("\n=== 1. HASHING: rotary-sha256 vs sha2 ({mode}) ===");
    let (auto_backend, auto_lanes, supported) = with_safe_stack(|| {
        (
            rotary_sha256::backend(),
            rotary_sha256::lane_width(),
            rotary_sha256::backends(),
        )
    });
    println!(
        "rotary-sha256 auto backend: {} ({} lanes); supported: {:?}",
        auto_backend, auto_lanes, supported
    );

    let mut data = vec![0u8; total_bytes];
    fill_pseudo_random(&mut data, 0xdead_beef_cafe_babe);
    let data = Arc::new(data);

    let leaf_sizes: &[usize] = if cfg!(debug_assertions) {
        &[16 * 1024, 64 * 1024, 256 * 1024]
    } else {
        &[
            4 * 1024,
            16 * 1024,
            32 * 1024,
            64 * 1024,
            128 * 1024,
            256 * 1024,
            1024 * 1024,
        ]
    };

    let has_shani_x4 = supported.contains(&"shani-x4");

    println!(
        "\n--- 1a. Single-threaded throughput over {} MiB (best of {repeats}) ---",
        total_bytes / (1024 * 1024)
    );
    println!(
        "{:>10} | {:>14} | {:>12} | {:>12} | {:>14}",
        "leaf_size", "rotary(auto)", "rotary(alt)", "sha2(0.11)", "digests/8MiB"
    );

    for &leaf in leaf_sizes {
        let chunks: Vec<&[u8]> = data.chunks(leaf).collect();
        let n = chunks.len();
        let mut out_rot = vec![[0u8; 32]; n];
        let mut out_alt = vec![[0u8; 32]; n];
        let mut out_sha2 = vec![[0u8; 32]; n];

        let mut best_rot = Duration::MAX;
        let mut best_alt = Duration::MAX;
        let mut best_sha2 = Duration::MAX;

        for _ in 0..repeats {
            let t0 = Instant::now();
            rotary_hash_many(&chunks, &mut out_rot);
            best_rot = best_rot.min(t0.elapsed());

            if has_shani_x4 {
                let t0 = Instant::now();
                rotary_hash_many_on("shani-x4", &chunks, &mut out_alt);
                best_alt = best_alt.min(t0.elapsed());
            }

            let t0 = Instant::now();
            for (c, o) in chunks.iter().zip(out_sha2.iter_mut()) {
                o.copy_from_slice(&Sha256::digest(c));
            }
            best_sha2 = best_sha2.min(t0.elapsed());
        }

        assert_eq!(out_rot, out_sha2, "rotary-sha256 auto mismatch vs sha2");
        if has_shani_x4 {
            assert_eq!(out_alt, out_sha2, "rotary-sha256 shani-x4 mismatch vs sha2");
        }

        let digest_bytes = (8 * 1024 * 1024 / leaf) * 32;
        let alt_str = if has_shani_x4 {
            format!("{:>8.2} G/s", gib_per_sec(total_bytes, best_alt))
        } else {
            "         n/a".to_owned()
        };
        println!(
            "{:>8} K | {:>10.2} G/s | {alt_str} | {:>8.2} G/s | {:>6} B ({:.3}%)",
            leaf / 1024,
            gib_per_sec(total_bytes, best_rot),
            gib_per_sec(total_bytes, best_sha2),
            digest_bytes,
            (digest_bytes as f64) * 100.0 / (8.0 * 1024.0 * 1024.0)
        );
    }

    println!("\n--- 1b. Single-leaf verification latency (mean of {verify_iters}) ---");
    println!(
        "{:>10} | {:>14} | {:>14}",
        "leaf_size", "sha2 (us)", "rotary-1 (us)"
    );
    for &leaf in leaf_sizes {
        let slice = &data[..leaf];

        let t0 = Instant::now();
        for _ in 0..verify_iters {
            std::hint::black_box(Sha256::digest(slice));
        }
        let sha2_us = t0.elapsed().as_secs_f64() * 1e6 / verify_iters as f64;

        let mut one = [[0u8; 32]; 1];
        let t0 = Instant::now();
        for _ in 0..verify_iters {
            rotary_hash_many(&[slice], &mut one);
            std::hint::black_box(&one);
        }
        let rot_us = t0.elapsed().as_secs_f64() * 1e6 / verify_iters as f64;

        println!(
            "{:>8} K | {:>11.2} us | {:>11.2} us",
            leaf / 1024,
            sha2_us,
            rot_us
        );
    }

    let mt_passes = if cfg!(debug_assertions) {
        1usize
    } else {
        4usize
    };
    let thread_counts: &[usize] = if cfg!(debug_assertions) {
        &[1, 2]
    } else {
        &[1, 4, 8, 16, 32]
    };
    println!(
        "\n--- 1c. Multi-threaded scaling ({} MiB total, 64 KiB leaves, best of {repeats}) ---",
        (total_bytes * mt_passes) / (1024 * 1024)
    );
    println!(
        "{:>8} | {:>15} | {:>15}",
        "threads", "rotary-sha256", "sha2(0.11)"
    );
    for &threads in thread_counts {
        let measure = |use_rotary: bool| -> f64 {
            let mut best = Duration::MAX;
            for _ in 0..repeats {
                let t0 = Instant::now();
                thread::scope(|s| {
                    let per_t = total_bytes / threads;
                    for ti in 0..threads {
                        let slice = &data[ti * per_t..(ti + 1) * per_t];
                        s.spawn(move || {
                            let chunks: Vec<&[u8]> =
                                slice.chunks(DEFAULT_LEAF_SIZE as usize).collect();
                            let mut out = vec![[0u8; 32]; chunks.len()];
                            for _ in 0..mt_passes {
                                if use_rotary {
                                    rotary_hash_many(&chunks, &mut out);
                                } else {
                                    for (c, o) in chunks.iter().zip(out.iter_mut()) {
                                        o.copy_from_slice(&Sha256::digest(c));
                                    }
                                }
                                std::hint::black_box(&out);
                            }
                        });
                    }
                });
                best = best.min(t0.elapsed());
            }
            gib_per_sec(total_bytes * mt_passes, best)
        };
        println!(
            "{:>8} | {:>11.2} G/s | {:>11.2} G/s",
            threads,
            measure(true),
            measure(false)
        );
    }
}

fn build_elf_corpus(size: usize) -> Vec<u8> {
    let mut elf_buf = Vec::with_capacity(size);
    if let Ok(entries) = fs::read_dir("/usr/bin") {
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        for p in paths {
            if elf_buf.len() >= size {
                break;
            }
            if let Ok(meta) = fs::metadata(&p)
                && meta.is_file()
                && meta.len() >= 16384
                && let Ok(mut f) = File::open(&p)
            {
                let mut hdr = [0u8; 4];
                if f.read_exact(&mut hdr).is_ok() && &hdr == b"\x7fELF" {
                    let mut rest = Vec::new();
                    if f.read_to_end(&mut rest).is_ok() {
                        elf_buf.extend_from_slice(&hdr);
                        elf_buf.extend_from_slice(&rest);
                    }
                }
            }
        }
    }
    if elf_buf.len() < size {
        elf_buf.resize(size, 0x90);
    } else {
        elf_buf.truncate(size);
    }
    elf_buf
}

fn build_text_like_corpus(len: usize) -> Vec<u8> {
    const LEVELS: &[&str] = &["INFO", "INFO", "INFO", "WARN", "DEBUG", "ERROR"];
    const SERVICES: &[&str] = &["worker", "pager", "warden", "registry", "scheduler", "edge"];
    const OPS: &[&str] = &[
        "blob.fetch",
        "leaf.decode",
        "snapshot.put",
        "job.place",
        "vol.sync",
        "lease.renew",
    ];
    const MSGS: &[&str] = &[
        "completed request",
        "cache hit on local store",
        "streamed leaf batch",
        "retrying upstream peer",
        "updated state digest",
        "flushed write buffer",
    ];

    let mut s = 0x517c_c1b7_2722_0a95u64;
    let mut next_u64 = || {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };

    let mut buf = Vec::with_capacity(len + 256);
    let mut ts = 1_764_568_800_000u64;
    while buf.len() < len {
        let r = next_u64();
        ts = ts.wrapping_add((r & 0x3f) + 1);
        let level = LEVELS[(r as usize) % LEVELS.len()];
        let service = SERVICES[((r >> 8) as usize) % SERVICES.len()];
        let op = OPS[((r >> 16) as usize) % OPS.len()];
        let msg = MSGS[((r >> 24) as usize) % MSGS.len()];
        let job_id = (r >> 32) & 0xffff_ffff;
        let status = if level == "ERROR" { 503 } else { 200 };
        let latency_us = ((r >> 48) & 0x3fff) + 12;
        let bytes = (((r >> 20) & 0x7ff) + 1) * 64;
        let _ = writeln!(
            buf,
            r#"{{"ts":{ts},"level":"{level}","svc":"{service}","job":"{job_id:08x}","op":"{op}","status":{status},"lat_us":{latency_us},"bytes":{bytes},"msg":"{msg}"}}"#
        );
    }
    buf.truncate(len);
    buf
}

fn faulted_buf(len: usize, fill: u8) -> Vec<u8> {
    let mut buf = vec![fill; len];
    std::hint::black_box(&mut buf);
    buf
}

/// Copy `src` into a freshly faulted private buffer so untouched zero pages cannot
/// alias the OS shared zero page during benchmarking.
fn materialize_private_pages(src: &[u8]) -> Vec<u8> {
    let mut buf = faulted_buf(src.len(), 0x5A);
    buf.copy_from_slice(src);
    std::hint::black_box(&buf);
    buf
}

struct ExternalCorpus {
    name: String,
    data: Vec<u8>,
    truncated: bool,
}

struct ExternalCorpora {
    loaded: Vec<ExternalCorpus>,
    skipped: Vec<(String, String)>,
}

fn load_external_corpora(max_len: usize) -> Option<ExternalCorpora> {
    let dir = std::env::var_os("RVISOR_CODEC_CORPUS_DIR")?;
    if dir.is_empty() {
        return None;
    }
    let dir_path = PathBuf::from(&dir);
    let mut entries: Vec<(OsString, PathBuf)> = fs::read_dir(&dir_path)
        .unwrap_or_else(|e| panic!("read RVISOR_CODEC_CORPUS_DIR {}: {e}", dir_path.display()))
        .map(|res| res.expect("read dir entry"))
        .filter_map(|e| {
            let path = e.path();
            let meta = fs::metadata(&path).ok()?;
            if meta.is_file() && meta.len() > 0 {
                Some((e.file_name(), path))
            } else {
                None
            }
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut loaded = Vec::with_capacity(entries.len());
    let mut skipped = Vec::new();
    let read_limit = (max_len as u64).saturating_add(1);
    for (os_name, path) in entries {
        let name = os_name.to_string_lossy().into_owned();
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                skipped.push((name, e.to_string()));
                continue;
            }
        };
        let mut buf = Vec::new();
        if let Err(e) = file.take(read_limit).read_to_end(&mut buf) {
            skipped.push((name, e.to_string()));
            continue;
        }
        let truncated = buf.len() > max_len;
        if truncated {
            buf.truncate(max_len);
        }
        if !buf.is_empty() {
            loaded.push(ExternalCorpus {
                name,
                data: buf,
                truncated,
            });
        }
    }
    Some(ExternalCorpora { loaded, skipped })
}

#[derive(Copy, Clone)]
enum LeafCodec {
    None,
    Lz4,
    Snappy,
    Zstd(i32),
}

impl LeafCodec {
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Lz4 => "lz4",
            Self::Snappy => "snappy",
            Self::Zstd(-5) => "zstd(-5)",
            Self::Zstd(1) => "zstd(1)",
            Self::Zstd(3) => "zstd(3)",
            Self::Zstd(_) => "zstd",
        }
    }
}

#[derive(Copy, Clone)]
struct LeafFrame {
    offset: usize,
    stored_len: usize,
    raw_len: usize,
    is_raw: bool,
}

enum LeafEncoder {
    None,
    Lz4 {
        scratch: Vec<u8>,
    },
    Snappy {
        enc: Box<snap::raw::Encoder>,
        scratch: Vec<u8>,
    },
    Zstd {
        ctx: zstd::bulk::Compressor<'static>,
        scratch: Vec<u8>,
    },
}

impl LeafEncoder {
    fn new(codec: LeafCodec, leaf_size: usize) -> Self {
        match codec {
            LeafCodec::None => Self::None,
            LeafCodec::Lz4 => Self::Lz4 {
                scratch: faulted_buf(lz4_flex::block::get_maximum_output_size(leaf_size), 0x5A),
            },
            LeafCodec::Snappy => Self::Snappy {
                enc: Box::new(snap::raw::Encoder::new()),
                scratch: faulted_buf(snap::raw::max_compress_len(leaf_size), 0x5A),
            },
            LeafCodec::Zstd(level) => Self::Zstd {
                ctx: zstd::bulk::Compressor::new(level).expect("create zstd compressor"),
                scratch: faulted_buf(zstd::zstd_safe::compress_bound(leaf_size), 0x5A),
            },
        }
    }

    fn encode_leaf(&mut self, leaf: &[u8], stored: &mut Vec<u8>) -> LeafFrame {
        let offset = stored.len();
        let raw_len = leaf.len();
        match self {
            Self::None => {
                stored.extend_from_slice(leaf);
                LeafFrame {
                    offset,
                    stored_len: raw_len,
                    raw_len,
                    is_raw: true,
                }
            }
            Self::Lz4 { scratch } => {
                let n = lz4_flex::block::compress_into(leaf, scratch).expect("lz4 compress");
                push_with_passthrough(leaf, &scratch[..n], stored, offset)
            }
            Self::Snappy { enc, scratch } => {
                let n = enc.compress(leaf, scratch).expect("snappy compress");
                push_with_passthrough(leaf, &scratch[..n], stored, offset)
            }
            Self::Zstd { ctx, scratch } => {
                let n = ctx
                    .compress_to_buffer(leaf, scratch.as_mut_slice())
                    .expect("zstd compress");
                push_with_passthrough(leaf, &scratch[..n], stored, offset)
            }
        }
    }
}

fn push_with_passthrough(
    leaf: &[u8],
    compressed: &[u8],
    stored: &mut Vec<u8>,
    offset: usize,
) -> LeafFrame {
    // Match RVFB's passthrough rule: store compressed only when strictly smaller than raw.
    if compressed.len() < leaf.len() {
        stored.extend_from_slice(compressed);
        LeafFrame {
            offset,
            stored_len: compressed.len(),
            raw_len: leaf.len(),
            is_raw: false,
        }
    } else {
        stored.extend_from_slice(leaf);
        LeafFrame {
            offset,
            stored_len: leaf.len(),
            raw_len: leaf.len(),
            is_raw: true,
        }
    }
}

enum LeafDecoder {
    None,
    Lz4,
    Snappy(snap::raw::Decoder),
    Zstd(zstd::bulk::Decompressor<'static>),
}

impl LeafDecoder {
    fn new(codec: LeafCodec) -> Self {
        match codec {
            LeafCodec::None => Self::None,
            LeafCodec::Lz4 => Self::Lz4,
            LeafCodec::Snappy => Self::Snappy(snap::raw::Decoder::new()),
            LeafCodec::Zstd(_) => {
                Self::Zstd(zstd::bulk::Decompressor::new().expect("create zstd decompressor"))
            }
        }
    }

    fn decode_leaf(&mut self, frame: LeafFrame, stored: &[u8], dst: &mut [u8]) {
        let src = &stored[frame.offset..frame.offset + frame.stored_len];
        if frame.is_raw {
            dst.copy_from_slice(src);
            return;
        }
        let n = match self {
            Self::None => unreachable!("none frames are always raw"),
            Self::Lz4 => lz4_flex::block::decompress_into(src, dst).expect("lz4 decompress"),
            Self::Snappy(dec) => dec.decompress(src, dst).expect("snappy decompress"),
            Self::Zstd(ctx) => ctx.decompress_to_buffer(src, dst).expect("zstd decompress"),
        };
        assert_eq!(n, frame.raw_len, "decoded leaf length mismatch");
    }
}

fn summarize_gibs(mut vals: Vec<f64>) -> (f64, f64, f64) {
    vals.sort_by(f64::total_cmp);
    (vals[vals.len() / 2], vals[0], vals[vals.len() - 1])
}

#[test]
#[ignore = "benchmark: run with `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1`"]
fn bench_per_leaf_lz4_framing() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let size = if cfg!(debug_assertions) {
        512 * 1024
    } else {
        32 * 1024 * 1024
    };
    println!("\n=== 2. PER-LEAF FRAMING: RVFB Codec::Lz4 vs Codec::None ({mode}) ===");

    let guest_mem = build_mixed_guest_memory(size);
    let mut random_buf = vec![0u8; size];
    fill_pseudo_random(&mut random_buf, 0x1111_2222_3333_4444);
    let elf_buf = build_elf_corpus(size);

    let corpora: &[(&str, &[u8])] = &[
        ("guest_mem_mix", &guest_mem),
        ("real_elf_bins", &elf_buf),
        ("incompress_rnd", &random_buf),
    ];

    let leaf_sizes: &[u32] = if cfg!(debug_assertions) {
        &[DEFAULT_LEAF_SIZE]
    } else {
        &[16 * 1024, DEFAULT_LEAF_SIZE, 256 * 1024]
    };

    for &leaf in leaf_sizes {
        println!("\n--- Leaf size: {} KiB ---", leaf / 1024);
        println!(
            "{:<15} | {:<8} | {:>7} | {:>11} | {:>11} | {:>12}",
            "corpus", "codec", "ratio", "enc G/s", "dec G/s", "1-leaf dec"
        );
        for &(name, data) in corpora {
            for codec in [Codec::None, Codec::Lz4] {
                let t0 = Instant::now();
                let (_id, framed) =
                    FramedBlob::encode(BlobClass::Data, data, leaf, codec).expect("encode framed");
                let enc_dur = t0.elapsed();

                let num_leaves = framed.header().frames.len();

                let t0 = Instant::now();
                for idx in 0..num_leaves {
                    let leaf_bytes = framed.decode_leaf(idx).expect("decode leaf");
                    std::hint::black_box(leaf_bytes);
                }
                let dec_dur = t0.elapsed();

                println!(
                    "{:<15} | {:<8?} | {:>6.2}x | {:>7.2} G/s | {:>7.2} G/s | {:>9.2} us",
                    name,
                    codec,
                    data.len() as f64 / framed.as_bytes().len() as f64,
                    gib_per_sec(data.len(), enc_dur),
                    gib_per_sec(data.len(), dec_dur),
                    dec_dur.as_secs_f64() * 1e6 / num_leaves as f64
                );
            }
        }
    }
}

#[test]
#[ignore = "benchmark: run with `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1`"]
fn bench_blob_cap_local_dir_and_fetch_unit() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let total_bytes = if cfg!(debug_assertions) {
        2 * 1024 * 1024
    } else {
        256 * 1024 * 1024
    };
    let caps: &[usize] = if cfg!(debug_assertions) {
        &[512 * 1024, 1024 * 1024]
    } else {
        &[
            2 * 1024 * 1024,
            4 * 1024 * 1024,
            8 * 1024 * 1024,
            16 * 1024 * 1024,
        ]
    };

    println!("\n=== 3. BLOB CAP: LocalDirStore::put_data THROUGHPUT & DEDUPE ({mode}) ===");
    let tmp = TempDir::new("rvisor-blob-bench");
    let data = build_mixed_guest_memory(total_bytes);

    println!(
        "{:>10} | {:>6} | {:>13} | {:>10} | {:>10}",
        "blob_cap", "blobs", "put_data G/s", "req/4GiB", "req/64GiB"
    );
    for &cap in caps {
        let dir = tmp.path().join(format!("cap-{cap}"));
        let store = LocalDirStore::open(&dir).expect("open LocalDirStore");
        let t0 = Instant::now();
        let mut blobs = 0usize;
        for chunk in data.chunks(cap) {
            let (_id, _meta) = store.put_data(chunk).expect("put_data");
            blobs += 1;
        }
        let dur = t0.elapsed();
        println!(
            "{:>7} MiB | {:>6} | {:>9.2} G/s | {:>10} | {:>10}",
            cap / (1024 * 1024),
            blobs,
            gib_per_sec(total_bytes, dur),
            (4 * 1024 * 1024 * 1024u64).div_ceil(cap as u64),
            (64 * 1024 * 1024 * 1024u64).div_ceil(cap as u64),
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // 2-image fixed-offset splitting dedupe across /usr/bin binaries (5% patched).
    let corpus_cap = if cfg!(debug_assertions) {
        4 * 1024 * 1024
    } else {
        128 * 1024 * 1024
    };
    let mut files = Vec::new();
    let mut total_file_bytes = 0usize;
    if let Ok(entries) = fs::read_dir("/usr/bin") {
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        for p in paths {
            if total_file_bytes >= corpus_cap {
                break;
            }
            if let Ok(meta) = fs::symlink_metadata(&p)
                && meta.is_file()
                && meta.len() > 0
                && let Ok(b) = fs::read(&p)
            {
                total_file_bytes += b.len();
                files.push(b);
            }
        }
    }
    if !files.is_empty() {
        let mut files_v2 = files.clone();
        for (i, f) in files_v2.iter_mut().enumerate() {
            if i % 20 == 0 && f.len() > 4096 {
                let mid = f.len() / 2;
                f[mid] ^= 0xff;
            }
        }
        println!(
            "\n--- Dedupe across {} /usr/bin files ({:.1} MiB) + 5%-patched v2 ---",
            files.len(),
            total_file_bytes as f64 / (1024.0 * 1024.0)
        );
        for &cap in caps {
            let mut seen = HashSet::new();
            let mut unique_bytes = 0usize;
            let mut logical_bytes = 0usize;
            let mut unique_blobs = 0usize;
            for f in files.iter().chain(files_v2.iter()) {
                for chunk in f.chunks(cap) {
                    logical_bytes += chunk.len();
                    let h: [u8; 32] = Sha256::digest(chunk).into();
                    if seen.insert(h) {
                        unique_bytes += chunk.len();
                        unique_blobs += 1;
                    }
                }
            }
            println!(
                "  cap={:>2} MiB: logical={:.1} MiB, unique={:.1} MiB ({:.2}x dedupe), unique_blobs={}",
                cap / (1024 * 1024),
                logical_bytes as f64 / (1024.0 * 1024.0),
                unique_bytes as f64 / (1024.0 * 1024.0),
                logical_bytes as f64 / unique_bytes as f64,
                unique_blobs
            );
        }
    }

    println!("\n=== 4. FETCH UNIT: LEAF VERIFY + SPARSE FILE pwrite ({mode}) ===");
    let blob_size = if cfg!(debug_assertions) {
        1024 * 1024
    } else {
        8 * 1024 * 1024
    };
    let units: &[usize] = if cfg!(debug_assertions) {
        &[64 * 1024, 256 * 1024]
    } else {
        &[64 * 1024, 128 * 1024, 256 * 1024, 512 * 1024, 1024 * 1024]
    };
    let src = vec![0xABu8; 1024 * 1024];
    for &unit in units {
        let sp = tmp.path().join(format!("sparse-{unit}.bin"));
        let f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&sp)
            .expect("open sparse file");
        f.set_len(blob_size as u64).expect("set_len");
        let iters = (blob_size / unit).min(64);
        let t0 = Instant::now();
        for i in 0..iters {
            let off = (i * unit) as u64;
            let leaves: Vec<&[u8]> = src[..unit].chunks(DEFAULT_LEAF_SIZE as usize).collect();
            let mut digests = vec![[0u8; 32]; leaves.len()];
            if leaves.len() == 1 {
                digests[0] = Sha256::digest(leaves[0]).into();
            } else {
                rotary_hash_many(&leaves, &mut digests);
            }
            std::hint::black_box(&digests);
            f.write_all_at(&src[..unit], off).expect("pwrite");
        }
        let dur = t0.elapsed();
        println!(
            "  unit={:>4} KiB: {:>6.2} us / fetch-unit ({:>5.2} GiB/s verify+pwrite)",
            unit / 1024,
            dur.as_secs_f64() * 1e6 / iters as f64,
            gib_per_sec(iters * unit, dur)
        );
    }
}

#[test]
#[ignore = "benchmark: run with `cargo test --release -p rvisor-blob --test format_bench -- --ignored --nocapture --test-threads=1`"]
fn bench_leaf_codec_candidates() {
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let size: usize = if cfg!(debug_assertions) {
        256 * 1024
    } else {
        32 * 1024 * 1024
    };
    let repeats = if cfg!(debug_assertions) {
        1usize
    } else {
        5usize
    };
    let leaf_sizes: &[usize] = if cfg!(debug_assertions) {
        &[DEFAULT_LEAF_SIZE as usize]
    } else {
        &[16 * 1024, DEFAULT_LEAF_SIZE as usize, 256 * 1024]
    };

    let size_label = if size >= 1024 * 1024 && size.is_multiple_of(1024 * 1024) {
        format!("{} MiB", size / (1024 * 1024))
    } else {
        format!("{} KiB", size / 1024)
    };
    println!(
        "\n=== 5. LEAF CODEC CANDIDATES (mode={mode}, bench_size={size_label}, repeats={repeats}) ==="
    );
    println!(
        "ratio = raw bytes / stored payload bytes (excludes RVFB's 52 B/leaf overhead: 32 B digest + 20 B frame entry)"
    );
    println!(
        "timing = codec only, reused buffers (no RVFB framing, per-leaf allocation or SHA-256 leaf verification)"
    );

    let guest_mem = build_mixed_guest_memory(size);
    let elf_buf = build_elf_corpus(size);
    let mut random_buf = vec![0u8; size];
    fill_pseudo_random(&mut random_buf, 0x1111_2222_3333_4444);
    let mut zero_buf = faulted_buf(size, 0x5A);
    zero_buf.fill(0);
    let text_buf = build_text_like_corpus(size);

    let mut corpora: Vec<(String, Vec<u8>)> = vec![
        ("guest_mem_mix".to_owned(), guest_mem),
        ("real_elf_bins".to_owned(), elf_buf),
        ("incompress_rnd".to_owned(), random_buf),
        ("zero_pages".to_owned(), zero_buf),
        ("text_like".to_owned(), text_buf),
    ];

    match load_external_corpora(size) {
        Some(ExternalCorpora { loaded, skipped }) => {
            println!(
                "external corpus (RVISOR_CODEC_CORPUS_DIR): loaded {} file(s)",
                loaded.len()
            );
            for (name, err) in skipped {
                println!("  external corpus skipped ({name}): {err}");
            }
            for item in loaded {
                let trunc = if item.truncated {
                    "truncated at bench_size"
                } else {
                    "not truncated"
                };
                println!(
                    "  external corpus {}: {} bytes ({trunc})",
                    item.name,
                    item.data.len()
                );
                corpora.push((item.name, item.data));
            }
        }
        None => {
            println!("external corpus (RVISOR_CODEC_CORPUS_DIR): unset (skipped)");
        }
    }

    // Materialize every corpus into freshly faulted private pages so untouched zero pages
    // (such as those in build_mixed_guest_memory or sparse external files) cannot alias
    // the OS shared zero page.
    for (_, data) in &mut corpora {
        *data = materialize_private_pages(data);
    }

    let codecs = [
        LeafCodec::None,
        LeafCodec::Lz4,
        LeafCodec::Snappy,
        LeafCodec::Zstd(-5),
        LeafCodec::Zstd(1),
        LeafCodec::Zstd(3),
    ];

    let name_w = corpora
        .iter()
        .map(|(n, _)| n.len())
        .max()
        .unwrap_or(14)
        .max(14);

    for &leaf_size in leaf_sizes {
        println!("\n--- Leaf size: {} KiB ---", leaf_size / 1024);
        println!(
            "{:<name_w$} | {:<8} | {:>10} | {:>11} | {:>15} | {:>11} | {:>15}",
            "corpus",
            "codec",
            "ratio",
            "enc med G/s",
            "enc min-max G/s",
            "dec med G/s",
            "dec min-max G/s"
        );
        for (name, data) in &corpora {
            let num_leaves = data.len().div_ceil(leaf_size);
            for &codec in &codecs {
                let mut encoder = LeafEncoder::new(codec, leaf_size);
                // Fault backing pages with a non-zero fill before timing; passthrough bounds
                // stored length at data.len().
                let mut stored = faulted_buf(data.len(), 0x5A);
                stored.clear();
                let mut frames = Vec::with_capacity(num_leaves);

                // Untimed warm-up encode pass to fault frames and initialize codec tables.
                for leaf in data.chunks(leaf_size) {
                    frames.push(encoder.encode_leaf(leaf, &mut stored));
                }
                std::hint::black_box(&stored);
                std::hint::black_box(&frames);

                let mut enc_gibs = Vec::with_capacity(repeats);
                for _ in 0..repeats {
                    stored.clear();
                    frames.clear();
                    let t0 = Instant::now();
                    for leaf in data.chunks(leaf_size) {
                        frames.push(encoder.encode_leaf(leaf, &mut stored));
                    }
                    let dur = t0.elapsed();
                    std::hint::black_box(&stored);
                    std::hint::black_box(&frames);
                    enc_gibs.push(gib_per_sec(data.len(), dur));
                }

                let ratio = data.len() as f64 / stored.len() as f64;

                let mut decoder = LeafDecoder::new(codec);
                // Non-zero fill faults pages and ensures zero_pages decode overwrites every byte.
                let mut decoded = faulted_buf(data.len(), 0xA5);

                // Untimed warm-up decode pass and round-trip verification.
                let mut dst_off = 0usize;
                for &frame in &frames {
                    let end = dst_off + frame.raw_len;
                    decoder.decode_leaf(frame, &stored, &mut decoded[dst_off..end]);
                    dst_off = end;
                }
                assert_eq!(
                    dst_off,
                    data.len(),
                    "decoded byte count mismatch: corpus={name} leaf={leaf_size} codec={}",
                    codec.name()
                );
                assert_eq!(
                    decoded.as_slice(),
                    data.as_slice(),
                    "roundtrip mismatch: corpus={name} leaf={leaf_size} codec={}",
                    codec.name()
                );
                std::hint::black_box(&decoded);

                let mut dec_gibs = Vec::with_capacity(repeats);
                for _ in 0..repeats {
                    let t0 = Instant::now();
                    let mut dst_off = 0usize;
                    for &frame in &frames {
                        let end = dst_off + frame.raw_len;
                        decoder.decode_leaf(frame, &stored, &mut decoded[dst_off..end]);
                        dst_off = end;
                    }
                    let dur = t0.elapsed();
                    assert_eq!(
                        dst_off,
                        data.len(),
                        "decoded byte count mismatch: corpus={name} leaf={leaf_size} codec={}",
                        codec.name()
                    );
                    std::hint::black_box(&decoded);
                    dec_gibs.push(gib_per_sec(data.len(), dur));
                }

                let (enc_med, enc_min, enc_max) = summarize_gibs(enc_gibs);
                let (dec_med, dec_min, dec_max) = summarize_gibs(dec_gibs);
                println!(
                    "{:<name_w$} | {:<8} | {:>9.2}x | {:>11.2} | {:>6.2} - {:>6.2} | {:>11.2} | {:>6.2} - {:>6.2}",
                    name,
                    codec.name(),
                    ratio,
                    enc_med,
                    enc_min,
                    enc_max,
                    dec_med,
                    dec_min,
                    dec_max
                );
            }
        }
    }
}
