#![forbid(unsafe_code)]

//! End-to-End Shared Volume Workload Smoke Suite.
//!
//! Exercises the full shipping shared-volume stack end-to-end:
//! `SharedVolumeMount` (`rvisor-warden-volume`)
//!   -> `RingVolumeTransport` (`rvisor-ring::RingPair`)
//!   -> `SocketVolumeRelayBackend` (`rvisor-worker-pager`)
//!   -> real TCP `VolumeServer` (`rvisor-infra-volume`)
//!   -> `VolumeService` backed by `LocalWalVolumeLog` + `LocalDirStore` (`rvisor-blob`)
//!
//! Verifies SQLite rollback-journal transactions and nested small-file unpack +
//! close-to-open dir-lease recall byte-for-byte.
//!
//! For the 3-trial `--release` comparator benchmark, run:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench volume_workload_bench
//! ```

#[allow(dead_code)]
#[path = "support/workload_harness.rs"]
mod harness;

use std::time::Duration;

use rvisor_infra_volume::ROOT_INODE;
use rvisor_warden_volume::{DirLeaseConfig, OpenFlags, VolumeClientError, VolumeFsyncMode};

use harness::*;

#[test]
fn v7_smoke_sqlite_rollback_journal_end_to_end() {
    let harness = FullStackHarness::new("smoke-sqlite", 7001);
    let dir_cfg = DirLeaseConfig {
        reserved_ino_count: 256,
        max_batch_ops: 64,
        max_batch_age: Duration::from_secs(10),
    };
    let client1 = harness.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);

    let db_dir = client1
        .mount
        .mkdir(ROOT_INODE, "sqlite", 0o755, 0, 0)
        .expect("mkdir sqlite")
        .inode;
    let db_attr = client1
        .mount
        .create(db_dir, "app.db", 0o644, 0, 0)
        .expect("create app.db");
    let dir_ep = client1
        .mount
        .acquire_dir_lease(db_dir)
        .expect("acquire dir lease on sqlite dir");

    let tx_count = 20;
    let db_pages = 8;
    let (_elapsed, _rpcs, expected_pages) = run_sqlite_rollback_txs_shared_volume(
        &client1,
        db_dir,
        db_attr.inode,
        OpenFlags::EXCLUSIVE_WRITE,
        tx_count,
        db_pages,
    );
    client1
        .mount
        .handle_dir_recall(db_dir, dir_ep)
        .expect("release dir lease");

    // Second client opens the DB and verifies byte-for-byte durability & close-to-open consistency.
    let client2 = harness.connect_client(VolumeFsyncMode::RemoteDurable, DirLeaseConfig::default());
    let looked_dir = client2
        .mount
        .lookup(ROOT_INODE, "sqlite")
        .expect("lookup sqlite dir");
    let looked_db = client2
        .mount
        .lookup(looked_dir.inode, "app.db")
        .expect("lookup app.db");
    assert_eq!(looked_db.size, (db_pages * PAGE_SIZE) as u64);

    // Journal must be unlinked (committed).
    assert!(matches!(
        client2.mount.lookup(looked_dir.inode, "app.db-journal"),
        Err(VolumeClientError::NotFound(_))
    ));

    let h2 = client2
        .mount
        .open(looked_db.inode, OpenFlags::READ_ONLY)
        .expect("client2 open app.db");
    for (page_idx, expected) in expected_pages.iter().enumerate() {
        let actual = client2
            .mount
            .read(h2, (page_idx * PAGE_SIZE) as u64, PAGE_SIZE)
            .expect("client2 read db page");
        assert_eq!(
            actual.as_slice(),
            expected.as_slice(),
            "mismatch on DB page {page_idx}"
        );
    }
    client2.mount.close(h2).expect("client2 close app.db");
}

#[test]
fn v7_smoke_small_file_unpack_and_close_to_open_recall() {
    let harness = FullStackHarness::new("smoke-unpack", 7002);
    let dir_cfg = DirLeaseConfig {
        reserved_ino_count: 256,
        max_batch_ops: 256,
        max_batch_age: Duration::from_secs(10),
    };
    let client1 = harness.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
    let client2 = harness.connect_client(VolumeFsyncMode::RemoteDurable, DirLeaseConfig::default());

    let unpack_root = client1
        .mount
        .mkdir(ROOT_INODE, "venv", 0o755, 0, 0)
        .expect("mkdir venv")
        .inode;

    let num_dirs = 5;
    let files_per_dir = 10; // 50 files total
    let file_size = 2048;

    let _dir_ep = client1
        .mount
        .acquire_dir_lease(unpack_root)
        .expect("acquire dir lease on venv");

    for d in 0..num_dirs {
        let subdir = client1
            .mount
            .mkdir(unpack_root, &format!("pkg_{d:02}"), 0o755, 0, 0)
            .expect("mkdir pkg subdir")
            .inode;
        for f in 0..files_per_dir {
            let payload = make_small_file_payload(d, f, file_size);
            let attr = client1
                .mount
                .create(subdir, &format!("mod_{f:03}.py"), 0o644, 0, 0)
                .expect("create batched file");
            let h = client1
                .mount
                .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
                .expect("open batched file");
            assert_eq!(
                client1.mount.write(h, 0, &payload).expect("write batched"),
                file_size
            );
            client1.mount.close(h).expect("close batched file");
        }
    }

    // All 55 ops (5 subdirs + 50 files) are still buffered under the dir-lease (cap=256).
    assert_eq!(client1.mount.pending_dir_ops(unpack_root), 55);

    // Client 2 looks up inside `venv` -> server triggers DirLeasePendingRecall on Client 1!
    let first_lookup = client2.mount.lookup(unpack_root, "pkg_00");
    assert!(
        matches!(
            first_lookup,
            Err(VolumeClientError::DirLeasePendingRecall { .. })
        ),
        "expected DirLeasePendingRecall, got {first_lookup:?}"
    );

    // Client 1 polls and handles the recall -> flushes all 55 ops + 50 file blobs and releases lease.
    let outcomes = client1
        .mount
        .poll_and_handle_recalls(true)
        .expect("client1 handle dir recall");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(client1.mount.pending_dir_ops(unpack_root), 0);

    // Client 2 immediately reads every single file and verifies byte-for-byte content.
    for d in 0..num_dirs {
        let subdir = client2
            .mount
            .lookup(unpack_root, &format!("pkg_{d:02}"))
            .expect("client2 lookup subdir");
        for f in 0..files_per_dir {
            let expected = make_small_file_payload(d, f, file_size);
            let file_attr = client2
                .mount
                .lookup(subdir.inode, &format!("mod_{f:03}.py"))
                .expect("client2 lookup file");
            assert_eq!(file_attr.size, file_size as u64);
            let h = client2
                .mount
                .open(file_attr.inode, OpenFlags::READ_ONLY)
                .expect("client2 open file");
            let actual = client2
                .mount
                .read(h, 0, file_size)
                .expect("client2 read file");
            assert_eq!(
                actual, expected,
                "content mismatch on pkg_{d:02}/mod_{f:03}.py"
            );
            client2.mount.close(h).expect("client2 close file");
        }
    }
}
