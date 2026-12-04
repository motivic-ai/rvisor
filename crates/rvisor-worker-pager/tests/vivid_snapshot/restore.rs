#![forbid(unsafe_code)]

//! Capture-to-restore tests using the same daemon, store and RAM region as the restore suite.
use super::*;
use rvisor_blob::{Codec, EXTENT_LEAF_SPAN, encode_framed};
use rvisor_protocol::HostArch;
use rvisor_worker_pager::ram_capture::{FullRamCapture, capture_ram};
use rvisor_worker_pager::vivid_snapshot::{load_snapshot, write_snapshot};
use rvisor_worker_pager::{BaseDiskCache, DiskTreeWriteOptions, JobDisk, write_disk_tree};
use std::io::Write;

fn restore_ram(
    daemon: &PagerDaemon,
    client: &mut PagerClient,
    tree: &ExtentTree,
    host_page: u64,
) -> (Vec<u8>, rvisor_worker_pager::ApplyStats) {
    for run in tree.all_runs() {
        if let ExtentSource::Blob {
            blob_id,
            blob_offset,
        } = run.source
        {
            daemon
                .cache()
                .prefetch_range(blob_id, u64::from(blob_offset), run.len)
                .unwrap();
        }
    }
    let mut plan = RamRestorePlan::build(tree, tree.total_size(), client).unwrap();
    assert_eq!(plan.missing_bytes(), 0);
    let region = TestRamRegion::new(tree.total_size() as usize, host_page);
    let stats = plan.apply_resident(&region).unwrap();
    (region.image(), stats)
}

#[test]
fn odd_stream_writes_restore_mixed_host_pages_through_the_pager() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-vivid-odd-writes-")
        .tempdir()
        .expect("tempdir");
    let (store, daemon, sock, job) = setup_daemon(&tmp, DEFAULT_FETCH_UNIT);
    let mut bytes = non_zero_pattern(16384 * 9, 17);
    bytes[4096..8192].fill(0);
    bytes[16384..32768].fill(0);
    let mut sink = FullRamCapture::new(store.as_ref(), bytes.len() as u64, 16384, 32768).unwrap();
    for chunk in bytes.chunks(1031) {
        sink.write_all(chunk).unwrap();
    }
    let ram = sink.finish().unwrap();
    assert_eq!(ram.host_page_size, 16384);
    assert_eq!(ram.stats.zero_bytes, 20480);
    assert_eq!(ram.stats.bytes_supplied, bytes.len() as u64);
    assert_eq!(
        ram.stats.extent.data_bytes_written,
        bytes.len() as u64 - 20480
    );
    assert_eq!(
        ram.tree.read_bytes(store.as_ref(), 0, bytes.len()).unwrap(),
        bytes
    );
    attach_leaf_manifests(store.as_ref(), &ram.tree);
    let mut client = PagerClient::connect_unix(job, &sock).unwrap();
    let (restored, stats) = restore_ram(&daemon, &mut client, &ram.tree, 16384);
    assert!(stats.bytes_filled >= 4096);
    assert_eq!(restored, bytes);
    let (restored, stats) = restore_ram(&daemon, &mut client, &ram.tree, 4096);
    assert_eq!(stats.bytes_filled, 0);
    assert_eq!(restored, bytes);
}

#[test]
fn file_snapshot_restores_ram_clones_disks_and_shares_a_second_capture() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-vivid-vm-files-")
        .tempdir()
        .expect("tempdir");
    let path = tmp.path();
    let disk_size = 3 * EXTENT_LEAF_SPAN as usize;
    let mut disk_bytes = non_zero_pattern(disk_size, 4);
    let disk_path = path.join("input.img");
    fs::write(&disk_path, &disk_bytes).unwrap();
    let ram_path = path.join("ram");
    let size = 4 * EXTENT_LEAF_SPAN as usize;
    let mut ram_bytes = non_zero_pattern(size, 9);
    ram_bytes[4096..8192].fill(0);
    fs::write(&ram_path, &ram_bytes).unwrap();
    let id = {
        let store = LocalDirStore::open(path.join("store")).unwrap();
        let image = File::open(disk_path).unwrap();
        let (base, _) = write_disk_tree(&store, &image, DiskTreeWriteOptions::default()).unwrap();
        let disk = JobDisk::create(&image, base, path.join("running")).unwrap();
        disk.write_at(128, b"before pause").unwrap();
        disk_bytes[128..140].copy_from_slice(b"before pause");
        let (disk_tree, _) = disk.capture(&store).unwrap();
        let file = File::open(&ram_path).unwrap();
        let ram = capture_ram(&store, size as u64, 4096, 0, None, |buf, off| {
            file.read_exact_at(buf, off)
        })
        .unwrap();
        write_snapshot(
            &store,
            b"machine state",
            &ram,
            &[disk_tree],
            HostArch::X86_64,
            1,
            None,
        )
        .unwrap()
    };

    let (store, daemon, sock, job) = setup_daemon(&tmp, DEFAULT_FETCH_UNIT);
    let store = store.as_ref();
    let loaded = load_snapshot(store, &id).unwrap();
    assert_eq!(loaded.state, b"machine state");
    let disk = &loaded.disks[0];
    attach_leaf_manifests(store, &loaded.ram);
    attach_leaf_manifests(store, disk);
    let mut client = PagerClient::connect_unix(job, &sock).unwrap();
    let (restored, _) = restore_ram(&daemon, &mut client, &loaded.ram, 4096);
    assert_eq!(restored, ram_bytes);
    let cache = BaseDiskCache::new(path.join("bases"));
    let base = cache.ensure(disk.root_blob(), disk, &mut client).unwrap();
    let a = JobDisk::create(&base, disk.clone(), path.join("clone-a")).unwrap();
    let b = JobDisk::create(&base, disk.clone(), path.join("clone-b")).unwrap();
    let mut image = vec![0; disk_size];
    a.read_at(0, &mut image).unwrap();
    assert_eq!(image, disk_bytes);
    b.read_at(0, &mut image).unwrap();
    assert_eq!(image, disk_bytes);
    a.write_at(13, b"A").unwrap();
    b.write_at(13, b"B").unwrap();
    let mut byte = [0];
    a.read_at(13, &mut byte).unwrap();
    assert_eq!(&byte, b"A");
    b.read_at(13, &mut byte).unwrap();
    assert_eq!(&byte, b"B");
    base.read_exact_at(&mut image, 0).unwrap();
    assert_eq!(image, disk_bytes);
    assert_eq!(disk.read_bytes(store, 0, disk_size).unwrap(), disk_bytes);

    let file = File::create_new(path.join("restored-ram")).unwrap();
    file.write_all_at(&restored, 0).unwrap();
    let dirty = [0..4096, size as u64 - 4096..size as u64];
    ram_bytes[..4096].fill(0);
    ram_bytes[size - 4096..].fill(23);
    for range in &dirty {
        file.write_all_at(
            &ram_bytes[range.start as usize..range.end as usize],
            range.start,
        )
        .unwrap();
    }
    let file = File::open(path.join("restored-ram")).unwrap();
    let mut reads = Vec::new();
    let ram = capture_ram(
        store,
        size as u64,
        4096,
        0,
        Some((&loaded.ram, &dirty)),
        |buf, off| {
            reads.push(off..off + buf.len() as u64);
            file.read_exact_at(buf, off)
        },
    )
    .unwrap();
    assert_eq!(reads, dirty);
    assert_eq!(ram.stats.extent.subtrees_reused, 2);
    assert_eq!(ram.stats.extent.index_nodes_written, 3);
    let (next_disk, stats) = a.capture(store).unwrap();
    assert_eq!(stats.subtrees_reused, 2);
    let id2 = write_snapshot(
        store,
        b"next state",
        &ram,
        &[next_disk],
        HostArch::X86_64,
        2,
        Some(id),
    )
    .unwrap();
    let second = load_snapshot(store, &id2).unwrap();
    assert_ne!(id, id2);
    assert_eq!(second.index.parent_snapshot, Some(id));
    assert_eq!(second.state, b"next state");
    assert_eq!(second.ram.read_bytes(store, 0, size).unwrap(), ram_bytes);
    disk_bytes[13] = b'A';
    assert_eq!(
        second.disks[0].read_bytes(store, 0, disk_size).unwrap(),
        disk_bytes
    );
    assert_eq!(loaded.ram.read_bytes(store, 0, size).unwrap(), restored);
}

#[test]
fn cold_restore_without_sidecars_keeps_a_page_that_is_a_framed_blob() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-vivid-cold-frame-")
        .tempdir()
        .expect("tempdir");
    let (store, _daemon, sock, job) = setup_daemon(&tmp, DEFAULT_FETCH_UNIT);
    let store = store.as_ref();
    let (_, _, frame) = encode_framed(
        BlobClass::Data,
        &[0x2a; 4096],
        DEFAULT_LEAF_SIZE,
        Codec::Lz4,
    )
    .unwrap();
    let mut bytes = vec![0; 4 * 4096];
    bytes[..frame.len()].copy_from_slice(&frame);
    bytes[2 * 4096..].copy_from_slice(&non_zero_pattern(2 * 4096, 31));
    let ram = capture_ram(store, bytes.len() as u64, 4096, 4096, None, |buf, off| {
        buf.copy_from_slice(&bytes[off as usize..][..buf.len()]);
        Ok(())
    })
    .unwrap();
    let id = write_snapshot(store, b"state", &ram, &[], HostArch::X86_64, 1, None).unwrap();
    let loaded = load_snapshot(store, &id).unwrap();

    let client = PagerClient::connect_unix(job, &sock).unwrap();
    let region = Arc::new(TestRamRegion::new(bytes.len(), 4096));
    let (plan, resolver) = RamRestoreResolver::prepare(
        loaded.ram,
        bytes.len() as u64,
        client,
        Arc::clone(&region),
        8,
    )
    .unwrap();
    assert_eq!(plan.resident_bytes(), 0);
    for page in [0, 2, 3] {
        resolver.on_missing(page * 4096, 4096).unwrap();
    }
    assert_eq!(region.image(), bytes);
}

#[test]
fn disks_of_one_root_and_different_lengths_restore_through_one_base_cache() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-vivid-zero-disks-")
        .tempdir()
        .expect("tempdir");
    let (store, _daemon, sock, job) = setup_daemon(&tmp, DEFAULT_FETCH_UNIT);
    let store = store.as_ref();
    let path = tmp.path();
    let lengths = [4096, 8192];
    let disks = lengths.map(|len| {
        let image = path.join(format!("zero-{len}"));
        fs::write(&image, vec![0; len]).unwrap();
        let image = File::open(image).unwrap();
        let (tree, _) = write_disk_tree(store, &image, DiskTreeWriteOptions::default()).unwrap();
        tree
    });
    assert_eq!(disks[0].root_blob(), disks[1].root_blob());
    let ram = capture_ram(store, 4096, 4096, 0, None, |buf, _| {
        buf.fill(7);
        Ok(())
    })
    .unwrap();
    let id = write_snapshot(store, b"state", &ram, &disks, HostArch::X86_64, 1, None).unwrap();
    let loaded = load_snapshot(store, &id).unwrap();

    let mut client = PagerClient::connect_unix(job, &sock).unwrap();
    let cache = BaseDiskCache::new(path.join("bases"));
    assert_eq!(loaded.disks.len(), lengths.len());
    for (disk, len) in loaded.disks.iter().zip(lengths) {
        let base = cache.ensure(disk.root_blob(), disk, &mut client).unwrap();
        assert_eq!(base.metadata().unwrap().len(), len as u64);
    }
}
