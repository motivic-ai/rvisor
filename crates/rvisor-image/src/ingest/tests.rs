use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ::tar::{Builder as TarBuilder, EntryType, Header as TarHeader};
use rvisor_blob::split_fixed;

use crate::error::ImageError;
use crate::format::ImageConfig;

use super::dedup::{
    FileContent, SMALL_DEDUPE_MAX_BUCKET_CHAIN, SmallContentInput, SmallFileDeduper,
    anonymous_spool,
};
use super::host_dir::decode_rdev;
use super::tar::parse_pax_timestamp;
use super::*;

#[test]
fn changing_file_size_preserves_the_original_packing_decision() {
    let store = rvisor_blob::MemoryStore::new();
    let mut tree = TreeState::new(1);
    let opts = IngestOptions::default()
        .with_blob_cap(8)
        .with_small_file_threshold(4);
    let data = b"abcdefghij";
    let content = tree.read_file(&store, &mut &data[..], 2, &opts).unwrap();
    let FileContent::Stored { size, slices } = content else {
        panic!("grew past pack limit")
    };
    assert_eq!(size, 10);
    assert_eq!(slices, split_fixed(&store, data, 8).unwrap());

    let content = tree.read_file(&store, &mut &data[..3], 10, &opts).unwrap();
    assert!(matches!(content, FileContent::InMemory(bytes) if bytes.as_slice() == b"abc"));

    let cap = STREAM_SPILL_THRESHOLD as usize + 8;
    let opts = opts.with_small_file_threshold(cap).with_blob_cap(cap);
    let content = tree
        .read_file(&store, &mut &data[..], STREAM_SPILL_THRESHOLD + 1, &opts)
        .unwrap();
    let FileContent::Stored { slices, .. } = content else {
        panic!("advertised above the legacy streaming cutoff")
    };
    assert_eq!(slices, split_fixed(&store, data, cap).unwrap());
}

#[test]
fn parses_pax_timestamps() {
    assert_eq!(parse_pax_timestamp("1700000000"), Some((1_700_000_000, 0)));
    assert_eq!(
        parse_pax_timestamp("1700000000.5"),
        Some((1_700_000_000, 500_000_000))
    );
    assert_eq!(
        parse_pax_timestamp("1700000000.000123456"),
        Some((1_700_000_000, 123_456))
    );
    assert_eq!(parse_pax_timestamp("-10.25"), Some((-11, 750_000_000)));
    assert_eq!(parse_pax_timestamp("-10"), Some((-10, 0)));
    assert_eq!(parse_pax_timestamp("invalid"), None);
}

#[cfg(target_os = "linux")]
#[test]
fn decodes_linux_rdev() {
    // /dev/null is major 1, minor 3 => 0x0103
    assert_eq!(decode_rdev(0x0103), (1, 3));
    // High major/minor bits
    let maj = 0x12345u64;
    let min = 0x6789au64;
    let dev = ((maj & 0xfff) << 8) | ((maj & !0xfff) << 32) | (min & 0xff) | ((min & !0xff) << 12);
    assert_eq!(decode_rdev(dev), (maj as u32, min as u32));
}

#[test]
fn ingest_rootfs_tar_profiled_matches_unprofiled_and_records_all_phases() {
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-image-profiled-test-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    let tmp = TempDir(dir);

    let tar_path = tmp.0.join("corpus.tar");
    let spec = crate::corpus::CorpusSpec::parse("files-16", crate::corpus::DEFAULT_CORPUS_SEED)
        .expect("valid corpus spec");
    {
        let mut f = File::create(&tar_path).expect("create tar");
        spec.write_tar(&mut f).expect("write corpus tar");
    }

    for (label, budget_bytes) in [("in_memory", 256 * 1024 * 1024usize), ("spooled", 64usize)] {
        let opts = IngestOptions::default()
            .with_small_file_memory_budget(budget_bytes)
            .with_spool_dir(tmp.0.clone());

        let store_a = rvisor_blob::MemoryStore::new();
        let expected = ingest_rootfs_tar(
            &store_a,
            File::open(&tar_path).expect("open tar"),
            ImageConfig::default(),
            &opts,
        )
        .expect("unprofiled ingest");

        let store_b = rvisor_blob::MemoryStore::new();
        let (actual, profile) =
            ingest_rootfs_tar_profiled(&store_b, &tar_path, ImageConfig::default(), &opts)
                .expect("profiled ingest");

        assert_eq!(
            actual, expected,
            "{label}: profiled ingest must match unprofiled result"
        );

        assert!(profile.size_of_node > 0);
        assert!(profile.size_of_dir_slot > 0);
        assert!(profile.size_of_file_content > 0);
        assert!(profile.size_of_blob_slice > 0);
        assert!(profile.size_of_resolved_extent > 0);
        assert!(profile.size_of_image_inode > 0);
        assert!(profile.size_of_image_dirent > 0);
        assert!(profile.size_of_image_extent > 0);

        let phase_names: Vec<&str> = profile.phases.iter().map(|p| p.phase).collect();
        assert_eq!(
            phase_names,
            vec![
                "before_walk",
                "after_walk",
                "after_dfs",
                "after_pack",
                "after_index_tables",
                "after_encode",
            ],
            "{label}: unexpected phase list"
        );

        let after_walk = &profile.phases[1].breakdown;
        assert!(after_walk.nodes_len > 0, "{label}: nodes_len");
        assert!(after_walk.nodes_vec_bytes > 0, "{label}: nodes_vec_bytes");
        assert!(after_walk.dir_count > 0, "{label}: dir_count");
        assert!(after_walk.dirent_count > 0, "{label}: dirent_count");
        assert!(
            after_walk.dir_name_heap_bytes > 0,
            "{label}: dir_name_heap_bytes"
        );
        assert!(
            after_walk.dir_btree_est_bytes > 0,
            "{label}: dir_btree_est_bytes"
        );
        assert!(after_walk.symlink_bytes > 0, "{label}: symlink_bytes");
        assert!(after_walk.xattr_bytes > 0, "{label}: xattr_bytes");
        if budget_bytes == 64 {
            assert!(after_walk.spooled_files > 0, "{label}: spooled_files");
            assert!(
                after_walk.spooled_logical_bytes > 0,
                "{label}: spooled_logical_bytes"
            );
            assert!(after_walk.spool_buf_bytes > 0, "{label}: spool_buf_bytes");
        } else {
            assert!(after_walk.in_memory_files > 0, "{label}: in_memory_files");
            assert!(
                after_walk.in_memory_payload_bytes > 0,
                "{label}: in_memory_payload_bytes"
            );
            assert_eq!(after_walk.spooled_files, 0, "{label}: spooled_files");
        }

        let after_dfs = &profile.phases[2].breakdown;
        assert!(after_dfs.dfs_node_to_ino_bytes > 0);
        assert!(after_dfs.dfs_ordered_nodes_bytes > 0);
        assert!(after_dfs.dfs_nlinks_bytes > 0);

        let after_pack = &profile.phases[3].breakdown;
        assert_eq!(after_pack.spool_buf_bytes, 0);
        assert_eq!(after_pack.in_memory_files, 0);
        assert_eq!(after_pack.in_memory_payload_bytes, 0);
        assert_eq!(after_pack.spooled_files, 0);
        assert_eq!(after_pack.small_dedupe_entries, 0);
        assert_eq!(after_pack.small_dedupe_bytes, 0);
        assert!(after_pack.small_file_runs_bytes > 0);
        assert!(after_pack.packed_runs_count > 0);
        assert!(after_pack.packed_runs_outer_bytes > 0);
        assert_eq!(after_pack.packed_runs_inner_bytes, 0);
        assert_eq!(after_pack.file_extents_count, 0);
        assert_eq!(after_pack.file_extents_outer_bytes, 0);
        assert_eq!(after_pack.file_extents_inner_bytes, 0);

        let after_index = &profile.phases[4].breakdown;
        assert!(after_index.nodes_len > 0);
        assert!(after_index.packed_runs_count > 0);
        assert!(after_index.index_inodes_bytes > 0);
        assert!(after_index.index_dirents_bytes > 0);
        assert!(after_index.index_extents_bytes > 0);
        assert!(after_index.index_string_pool_bytes > 0);
        assert!(after_index.index_string_intern_bytes > 0);
        assert!(after_index.index_refs_bytes > 0);
        assert!(after_index.index_ref_map_bytes > 0);
        assert!(after_index.index_xattrs_bytes > 0);
        assert_eq!(after_index.envelope_bytes, 0);

        let after_encode = &profile.phases[5].breakdown;
        assert_eq!(after_encode.nodes_len, 0);
        assert_eq!(after_encode.nodes_vec_bytes, 0);
        assert_eq!(after_encode.small_dedupe_entries, 0);
        assert_eq!(after_encode.packed_runs_count, 0);
        assert_eq!(after_encode.packed_runs_outer_bytes, 0);
        assert_eq!(after_encode.small_file_runs_bytes, 0);
        assert_eq!(after_encode.dfs_node_to_ino_bytes, 0);
        assert_eq!(after_encode.index_string_intern_bytes, 0);
        assert_eq!(after_encode.index_ref_map_bytes, 0);
        assert!(after_encode.index_inodes_bytes > 0);
        assert!(after_encode.envelope_bytes > 0);
    }
}

#[test]
fn small_file_dedupe_matches_across_in_memory_and_spooled_storage() {
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-image-dedupe-test-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    let tmp = TempDir(dir);

    let alpha = b"alpha-content-0123456789"; // 24 bytes
    let beta = b"beta--content-abcdefghij"; // 24 bytes
    let gamma = b"gamma-content-9876543210"; // 24 bytes
    let files: [(&str, &[u8]); 5] = [
        ("a_mem.txt", alpha),
        ("b_mem_dup.txt", alpha),
        ("c_spooled.txt", beta),
        ("d_spooled_dup.txt", beta),
        ("e_distinct.txt", gamma),
    ];

    let mut tar_bytes = Vec::new();
    {
        let mut builder = TarBuilder::new(&mut tar_bytes);
        for (name, data) in files {
            let mut header = TarHeader::new_gnu();
            header.set_entry_type(EntryType::Regular);
            header.set_mode(0o644);
            header.set_size(data.len() as u64);
            header.set_cksum();
            builder
                .append_data(&mut header, name, data)
                .expect("append tar entry");
        }
        builder.finish().expect("finish tar");
    }

    // With a 4096-byte budget all five files remain in memory (both-in-mem dedup).
    let opts_in_mem = IngestOptions::default()
        .with_small_file_memory_budget(4096)
        .with_spool_dir(tmp.0.clone());
    let store_in_mem = rvisor_blob::MemoryStore::new();
    let res_in_mem = ingest_rootfs_tar(
        &store_in_mem,
        tar_bytes.as_slice(),
        ImageConfig::default(),
        &opts_in_mem,
    )
    .expect("in-memory ingest");

    // With a 32-byte budget only `a_mem.txt` (24 B) fits in memory; `b_mem_dup.txt` spills to
    // spool (in-mem + spooled dedup), and `c_spooled.txt` / `d_spooled_dup.txt` both spill
    // (both-spooled dedup).
    let opts_spooled = IngestOptions::default()
        .with_small_file_memory_budget(32)
        .with_spool_dir(tmp.0.clone());
    let store_spooled = rvisor_blob::MemoryStore::new();
    let res_spooled = ingest_rootfs_tar(
        &store_spooled,
        tar_bytes.as_slice(),
        ImageConfig::default(),
        &opts_spooled,
    )
    .expect("spooled ingest");

    assert_eq!(res_spooled, res_in_mem);
    assert_eq!(res_spooled.stats.file_count, 5);
    assert_eq!(res_spooled.stats.logical_bytes, (24 * 5) as u64);
    assert_eq!(res_spooled.stats.unique_blob_bytes, (24 * 3) as u64);

    for (store, res) in [(&store_in_mem, res_in_mem), (&store_spooled, res_spooled)] {
        let reader = crate::reader::ImageReader::load(store, &res.image_id).expect("load image");
        let ino_a = reader.resolve_path("/a_mem.txt").unwrap().unwrap();
        let ino_b = reader.resolve_path("/b_mem_dup.txt").unwrap().unwrap();
        let ino_c = reader.resolve_path("/c_spooled.txt").unwrap().unwrap();
        let ino_d = reader.resolve_path("/d_spooled_dup.txt").unwrap().unwrap();
        let ino_e = reader.resolve_path("/e_distinct.txt").unwrap().unwrap();

        let ext_a = reader.file_extents(ino_a).unwrap();
        let ext_b = reader.file_extents(ino_b).unwrap();
        let ext_c = reader.file_extents(ino_c).unwrap();
        let ext_d = reader.file_extents(ino_d).unwrap();
        let ext_e = reader.file_extents(ino_e).unwrap();

        assert_eq!(ext_a, ext_b, "in-mem and duplicate share exact extent");
        assert_eq!(ext_c, ext_d, "spooled and duplicate share exact extent");
        assert_ne!(ext_a, ext_c);
        assert_ne!(ext_a, ext_e);
        assert_ne!(ext_c, ext_e);

        assert_eq!(reader.read_file(store, ino_a).unwrap().as_slice(), alpha);
        assert_eq!(reader.read_file(store, ino_b).unwrap().as_slice(), alpha);
        assert_eq!(reader.read_file(store, ino_c).unwrap().as_slice(), beta);
        assert_eq!(reader.read_file(store, ino_d).unwrap().as_slice(), beta);
        assert_eq!(reader.read_file(store, ino_e).unwrap().as_slice(), gamma);
    }
}

#[test]
fn small_file_deduper_handles_hash_collisions_and_caps_bucket_chain() {
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-image-collision-test-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    let tmp = TempDir(dir);

    let mut spool = anonymous_spool(&tmp.0).expect("create anonymous spool");
    let p0 = b"payload-00000000";
    let p1 = b"payload-11111111";
    let p2 = b"payload-22222222";
    let p3 = b"payload-33333333";
    let p4 = b"payload-44444444";
    let p5 = b"payload-55555555";
    spool.write_all(p1).expect("write p1");
    spool.write_all(p3).expect("write p3");
    spool.write_all(p5).expect("write p5");
    spool.flush().expect("flush spool");

    const FORCED_HASH: u64 = 0xdead_beef_cafe_babe;
    let len = p0.len() as u32;

    let mut deduper = SmallFileDeduper::new();
    let mut packed: Vec<Vec<u8>> = Vec::new();
    let mut verify_scratch = Vec::new();

    fn push_run(packed: &mut Vec<Vec<u8>>, bytes: &[u8]) -> Result<u32, ImageError> {
        let id = packed.len() as u32;
        packed.push(bytes.to_vec());
        Ok(id)
    }

    // 1. Two distinct payloads with the same (hash, len) are never conflated.
    let run0 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::InMemory(Arc::new(p0.to_vec())),
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("insert p0");
    let run1 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::Spooled {
                offset: 0,
                bytes: p1,
            },
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("insert p1");
    assert_ne!(run0, run1);
    assert_eq!(packed[run0 as usize].as_slice(), p0);
    assert_eq!(packed[run1 as usize].as_slice(), p1);
    assert_eq!(deduper.bucket_len(FORCED_HASH, len), 2);

    // Fill the remaining two slots of the bounded collision chain (up to 4).
    let run2 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::InMemory(Arc::new(p2.to_vec())),
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("insert p2");
    let run3 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::Spooled {
                offset: u64::from(len),
                bytes: p3,
            },
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("insert p3");
    assert_eq!([run0, run1, run2, run3], [0, 1, 2, 3]);
    assert_eq!(
        deduper.bucket_len(FORCED_HASH, len),
        SMALL_DEDUPE_MAX_BUCKET_CHAIN
    );

    // 2. Duplicates of any of the first 4 colliding payloads match their exact run ID via
    //    byte-for-byte verification (across both InMemory and Spooled inputs).
    let dup0 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::Spooled {
                offset: 0,
                bytes: p0,
            },
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("dup p0");
    let dup1 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::InMemory(Arc::new(p1.to_vec())),
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("dup p1");
    let dup2 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::InMemory(Arc::new(p2.to_vec())),
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("dup p2");
    let dup3 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::Spooled {
                offset: u64::from(len),
                bytes: p3,
            },
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("dup p3");
    assert_eq!([dup0, dup1, dup2, dup3], [run0, run1, run2, run3]);
    assert_eq!(packed.len(), 4);

    // 3. A 5th+ distinct colliding payload is packed cleanly as its own run without growing
    //    the bucket past SMALL_DEDUPE_MAX_BUCKET_CHAIN (4).
    let run4 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::InMemory(Arc::new(p4.to_vec())),
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("insert p4");
    let run5 = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::Spooled {
                offset: u64::from(len) * 2,
                bytes: p5,
            },
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("insert p5");
    assert_eq!(run4, 4);
    assert_eq!(run5, 5);
    assert_eq!(packed[run4 as usize].as_slice(), p4);
    assert_eq!(packed[run5 as usize].as_slice(), p5);
    assert_eq!(
        deduper.bucket_len(FORCED_HASH, len),
        SMALL_DEDUPE_MAX_BUCKET_CHAIN
    );
    // Only the two unique InMemory entries stored in the bucket (p0, p2) are retained.
    assert_eq!(deduper.in_mem.len(), 2);

    // Re-inserting p4 (which was never added to the full bucket) packs its own run rather than
    // conflating with p0..p3 or expanding the bucket.
    let run4_again = deduper
        .dedupe_or_insert_with_hash(
            FORCED_HASH,
            SmallContentInput::InMemory(Arc::new(p4.to_vec())),
            Some(&mut spool),
            &mut verify_scratch,
            |b| push_run(&mut packed, b),
        )
        .expect("re-insert p4");
    assert_eq!(run4_again, 6);
    assert_eq!(packed[run4_again as usize].as_slice(), p4);
    assert_eq!(
        deduper.bucket_len(FORCED_HASH, len),
        SMALL_DEDUPE_MAX_BUCKET_CHAIN
    );
    assert_eq!(deduper.in_mem.len(), 2);
}
