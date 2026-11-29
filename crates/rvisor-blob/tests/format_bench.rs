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
use std::fs::{self, File, OpenOptions};
use std::io::Read;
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
