#![forbid(unsafe_code)]

mod snapshot_common;

use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::Prot;
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain, TableSet};
use rvisor_kernel_task::{ClockId, ClockRebase, StopTheWorldCoordinator, TaskTables, WakeKind};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, CloneContext, CloneResetHook, FsRootRef,
    HostResourceRebuilder, IdentityRewriteHook, LogicalPageRange, RebuildContext, RestoreInput,
    RestoreOptions, SavedClocks, SchemaRegistry, SnapshotEngine, SnapshotError, SnapshotLineage,
    SnapshotManifest, SnapshotMode, SnapshotParts, address_space_object_id,
};
use snapshot_common::{
    MockPlatform, PAGE_SIZE_U64, SnapshotTestHost, page_pattern, rw_prot, test_host,
};
use std::sync::{Arc, Mutex, OnceLock};

// ===========================================================================
// Test 6: S5a Resume & S5b Clone Hooks, Clock Rebase, RNG Reseed, Waiter Wake
// ===========================================================================

struct RecordingRebuilder {
    name: &'static str,
    calls: Mutex<Vec<(JobId, u64)>>,
}

impl HostResourceRebuilder for RecordingRebuilder {
    fn name(&self) -> &str {
        self.name
    }

    fn rebuild(&self, ctx: &RebuildContext<'_>) -> Result<(), SnapshotError> {
        self.calls
            .lock()
            .unwrap()
            .push((ctx.effective_job_id, ctx.sandbox_epoch));
        Ok(())
    }
}

struct RecordingIdentityHook {
    rewritten: Mutex<Vec<(JobId, Option<String>)>>,
}

impl IdentityRewriteHook for RecordingIdentityHook {
    fn name(&self) -> &str {
        "identity-rewrite"
    }

    fn rewrite_identity(
        &self,
        new_job_id: JobId,
        new_network_identity: Option<&str>,
    ) -> Result<(), SnapshotError> {
        self.rewritten
            .lock()
            .unwrap()
            .push((new_job_id, new_network_identity.map(str::to_owned)));
        Ok(())
    }
}

struct RecordingCloneHook {
    name: &'static str,
    resets: Mutex<Vec<(JobId, u64, [u8; 32])>>,
}

impl CloneResetHook for RecordingCloneHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_clone_reset(&self, ctx: &CloneContext<'_>) -> Result<(), SnapshotError> {
        self.resets.lock().unwrap().push((
            ctx.new_job_id,
            ctx.sandbox_epoch,
            ctx.reseeded_rng_seed,
        ));
        Ok(())
    }
}

#[test]
fn s5a_resume_and_s5b_clone_semantics() {
    // Isolate custom clock jumps on a dedicated scoped host so parallel tests
    // never observe monotonic clock shifts.
    static CLOCK_HOST: OnceLock<SnapshotTestHost> = OnceLock::new();
    let h = CLOCK_HOST.get_or_init(SnapshotTestHost::new);
    rvisor_kernel_core::with_scoped_host(h, || {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

        // Set high source host monotonic clock (simulating long-running source machine).
        h.set_clocks(50_000_000_000_000, 1_760_000_000_000_000_000);

        let quiescence = QuiescenceDomain::new();
        let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let src_clock = ClockRebase::new();
        let mut lineage = SnapshotLineage::new();

        let cap_in: CaptureInput<'_, MockPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &quiescence,
            clock_rebase: Some(&src_clock),
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let orig_job_id = JobId::new(3, 42);
        let snap = SnapshotEngine::capture_snapshot(
            &cap_in,
            &store,
            CaptureOptions::filesystem_only(orig_job_id, HostArch::Arm64, SnapshotMode::Full),
            &mut lineage,
            |_| {},
        )
        .unwrap();

        // Simulate restoring onto a freshly booted target host with MUCH SMALLER monotonic clock
        // and LATER wall clock!
        h.set_clocks(10_000_000, 1_760_003_600_000_000_000);

        let rebuilder_files = RecordingRebuilder {
            name: "files-rebuilder",
            calls: Mutex::new(Vec::new()),
        };
        let rebuilder_timers = RecordingRebuilder {
            name: "timers-rebuilder",
            calls: Mutex::new(Vec::new()),
        };
        let id_hook = RecordingIdentityHook {
            rewritten: Mutex::new(Vec::new()),
        };
        let socket_reset_hook = RecordingCloneHook {
            name: "eager-socket-reset",
            resets: Mutex::new(Vec::new()),
        };
        let epoll_epoch_hook = RecordingCloneHook {
            name: "epoll-epoch-bump",
            resets: Mutex::new(Vec::new()),
        };

        // --- Part A: S5a Resume ---
        let sr = SchemaRegistry::new();
        let resume_clk = ClockRebase::new();
        let resumed = {
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut resume_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &resume_clk,
                tasks: None,
                mm: None,
                thread: None,
                deferred: None,
                tables: &mut empty_tables,
                resource_rebuilders: &[&rebuilder_files, &rebuilder_timers],
                identity_hook: Some(&id_hook),
                clone_hooks: &[&socket_reset_hook, &epoll_epoch_hook],
            };
            SnapshotEngine::restore_snapshot(
                &store,
                &snap.manifest_id,
                RestoreOptions::resume(1),
                &mut resume_in,
            )
            .unwrap()
        };

        // Monotonic clock MUST NOT jump backwards!
        assert!(
            resume_clk.now_nanos(ClockId::Monotonic) >= snap.manifest.saved_clocks.monotonic_ns,
            "monotonic clock jumped backwards across resume!"
        );
        // Wall clock MUST jump to current target host realtime!
        assert_eq!(resumed.clock_offsets.realtime_offset_ns, 0);
        assert!(resume_clk.now_nanos(ClockId::Realtime) >= 1_760_003_600_000_000_000);

        // Resume keeps JobId & sandbox_epoch, runs rebuilders, and NEVER runs clone hooks/RNG reseed!
        assert_eq!(resumed.effective_job_id, orig_job_id);
        assert_eq!(resumed.sandbox_epoch, snap.manifest.sandbox_epoch);
        assert_eq!(resumed.reseeded_rng_seed, None);
        assert_eq!(
            resumed.rebuild_hooks_invoked,
            vec!["files-rebuilder", "timers-rebuilder"]
        );
        assert!(resumed.clone_hooks_invoked.is_empty());
        assert!(id_hook.rewritten.lock().unwrap().is_empty());
        assert!(socket_reset_hook.resets.lock().unwrap().is_empty());

        // --- Part B: S5b Clone (with active WaitQueue + Epoll waiter!) ---
        let q_clone = QuiescenceDomain::new();
        let tasks_clone = TaskTables::new(Arc::clone(&q_clone)).unwrap();
        let reg_clone = q_clone.register();
        let wq = tasks_clone.wait_table().create_queue(&reg_clone).unwrap();
        let _epoll_entry = tasks_clone
            .wait_table()
            .attach(
                wq,
                WakeKind::Epoll {
                    target: 77,
                    key: 99,
                },
                0x1, // POLLIN only — clone reset MUST still notify regardless of interest_mask!
                0,
                &reg_clone,
            )
            .unwrap();
        let mut deferred = DeferredList::new();
        let clone_clk = ClockRebase::new();
        let clone_job_id = JobId::new(9, 777);

        let cloned = {
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut clone_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &clone_clk,
                tasks: Some(&tasks_clone),
                mm: None,
                thread: Some(&reg_clone),
                deferred: Some(&mut deferred),
                tables: &mut empty_tables,
                resource_rebuilders: &[&rebuilder_files, &rebuilder_timers],
                identity_hook: Some(&id_hook),
                clone_hooks: &[&socket_reset_hook, &epoll_epoch_hook],
            };
            SnapshotEngine::restore_snapshot(
                &store,
                &snap.manifest_id,
                RestoreOptions::clone_sandbox(1, clone_job_id, Some("fd00::777".into())),
                &mut clone_in,
            )
            .unwrap()
        };

        assert_eq!(cloned.effective_job_id, clone_job_id);
        assert!(cloned.sandbox_epoch > snap.manifest.sandbox_epoch);
        assert_eq!(
            tasks_clone.wait_table().queue_sandbox_epoch(wq),
            Some(cloned.sandbox_epoch)
        );
        assert_eq!(cloned.clone_waiter_deferred_wakes, 1);
        assert!(clone_clk.now_nanos(ClockId::Monotonic) >= snap.manifest.saved_clocks.monotonic_ns);
        let seed1 = cloned.reseeded_rng_seed.expect("Clone must reseed RNG");
        assert_ne!(seed1, [0u8; 32]);
        assert_eq!(
            cloned.clone_hooks_invoked,
            vec!["identity-rewrite", "eager-socket-reset", "epoll-epoch-bump"]
        );
        assert_eq!(
            *id_hook.rewritten.lock().unwrap(),
            vec![(clone_job_id, Some("fd00::777".into()))]
        );
        assert_eq!(socket_reset_hook.resets.lock().unwrap().len(), 1);
        assert_eq!(epoll_epoch_hook.resets.lock().unwrap().len(), 1);

        // Drain deferred epoll wake and verify it carries the bumped sandbox_epoch!
        let mut saw_epoll_epoch = None;
        tasks_clone.drain_deferred_list(&mut deferred, &reg_clone, |act| {
            if let rvisor_kernel_task::DeferredAction::EpollWake {
                target,
                sandbox_epoch,
                ..
            } = act
            {
                assert_eq!(target, 77);
                saw_epoll_epoch = Some(sandbox_epoch);
            }
        });
        assert_eq!(saw_epoll_epoch, Some(cloned.sandbox_epoch));

        // Second clone MUST get a distinct RNG seed!
        let cloned2 = {
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut clone2_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &ClockRebase::new(),
                tasks: None,
                mm: None,
                thread: None,
                deferred: None,
                tables: &mut empty_tables,
                resource_rebuilders: &[],
                identity_hook: None,
                clone_hooks: &[],
            };
            SnapshotEngine::restore_snapshot(
                &store,
                &snap.manifest_id,
                RestoreOptions::clone_sandbox(1, JobId::new(9, 778), None),
                &mut clone2_in,
            )
            .unwrap()
        };
        assert_ne!(cloned2.reseeded_rng_seed.unwrap(), seed1);
    });
}

// ===========================================================================
// Test 9: Snapshot-After-Lazy-Restore (Untouched Lazy Pages Preserved!)
// ===========================================================================

#[test]
fn snapshot_after_lazy_restore_preserves_untouched_pages_in_delta_and_full() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let q1 = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q1));
    let tasks1 = TaskTables::new(Arc::clone(&q1)).unwrap();
    let stw1 = StopTheWorldCoordinator::new();
    let mm1 = MmManager::new(
        &ts1,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg1 = q1.register();

    let as1 = mm1.create_address_space(&reg1).unwrap();
    let va = 0x6000_0000u64;
    let pages = 32u64;
    mm1.mmap_anonymous(
        &reg1,
        as1,
        va,
        pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..pages {
        mm1.copy_out(as1, va + p * PAGE_SIZE_U64, &page_pattern(5, p))
            .unwrap();
    }

    let mut lin1 = SnapshotLineage::new();
    let cap1 = CaptureInput {
        tasks: &tasks1,
        stw: &stw1,
        quiescence: &q1,
        clock_rebase: None,
        mm: Some(&mm1),
        address_spaces: &[(1, as1)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let s1 = SnapshotEngine::capture_snapshot(
        &cap1,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut lin1,
        |_| {},
    )
    .unwrap();

    // Restore lazily into mm2, mutate ONLY 2 pages (pages 3 and 17), NEVER touch the other 30!
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let stw2 = StopTheWorldCoordinator::new();
    let mm2 = MmManager::new(
        &ts2,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();

    let sr = SchemaRegistry::new();
    let clk2 = ClockRebase::new();
    let mut restored = {
        let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
        let mut r_in = RestoreInput {
            schema_registry: &sr,
            clock_rebase: &clk2,
            tasks: None,
            mm: Some(&mm2),
            thread: Some(&reg2),
            deferred: None,
            tables: &mut empty_tables,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let mut opts = RestoreOptions::resume(1);
        opts.fetch_unit_pages = 1;
        SnapshotEngine::restore_snapshot(&store, &s1.manifest_id, opts, &mut r_in).unwrap()
    };

    let as2 = restored.restored_spaces[0].1;
    let mod3 = page_pattern(500, 3);
    let mod17 = page_pattern(500, 17);
    mm2.copy_out(as2, va + 3 * PAGE_SIZE_U64, &mod3).unwrap();
    mm2.copy_out(as2, va + 17 * PAGE_SIZE_U64, &mod17).unwrap();

    // Take Delta snapshot s2 AND Full snapshot s3 from lazily-restored mm2!
    let cap2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, as2)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let s2_delta = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    // Delta snapshot only wrote 2 dirty pages (8 KiB) while preserving all 30 untouched lazy pages!
    assert_eq!(s2_delta.stats.memory_data_bytes_written, 2 * PAGE_SIZE_U64);

    let s3_full = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    // Full snapshot materialized all 32 pages (2 resident + 30 streamed from prior tree).
    assert_eq!(
        s3_full.stats.memory_data_bytes_written,
        pages * PAGE_SIZE_U64
    );

    // Regression: taking ANOTHER Delta (s4) AFTER Full (s3) on the same lazily-restored
    // sandbox MUST keep all remaining untouched lazy pages intact (never silently deleting them).
    let mod21 = page_pattern(501, 21);
    mm2.copy_out(as2, va + 21 * PAGE_SIZE_U64, &mod21).unwrap();
    let s4_delta_after_full = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    assert_eq!(
        s4_delta_after_full.stats.memory_data_bytes_written,
        PAGE_SIZE_U64
    );

    // Verify s2_delta, s3_full, AND s4_delta_after_full contain exact expected bytes for ALL 32 pages!
    for (snap, has_mod21) in [
        (&s2_delta, false),
        (&s3_full, false),
        (&s4_delta_after_full, true),
    ] {
        let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
            Arc::clone(&store),
            snap.manifest.memory_tree_root.unwrap(),
        );
        for p in 0..pages {
            let got = reader
                .read_page_bytes(address_space_object_id(1), (va / PAGE_SIZE_U64) + p)
                .unwrap()
                .unwrap();
            let exp = match p {
                3 => mod3,
                17 => mod17,
                21 if has_mod21 => mod21,
                _ => page_pattern(5, p),
            };
            assert_eq!(got.as_slice(), exp.as_slice(), "mismatch on page {p}");
        }
    }

    let _ = mm1.destroy_address_space(&reg1, as1);
    let _ = mm2.destroy_address_space(&reg2, as2);
}

#[test]
fn restore_handles_high_and_max_sandbox_epoch_resume_sync_and_arch_mismatch() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let reg_schema = SchemaRegistry::new();
    let (fs_blob, _) = store.put_data(b"fs-root").unwrap();

    let put_manifest = |epoch: u64, arch: HostArch| -> BlobId {
        let m = SnapshotManifest {
            format_version: 1,
            schema_epoch: 1,
            min_build: 1,
            arch,
            job_id: JobId::new(1, 99),
            parts: SnapshotParts::FS_ONLY,
            mode: SnapshotMode::Full,
            durable: true,
            family_id: 7,
            parent_manifest: None,
            sandbox_epoch: epoch,
            saved_clocks: SavedClocks {
                monotonic_ns: 10,
                realtime_ns: 20,
                boottime_ns: 30,
            },
            table_entries: Vec::new(),
            memory_tree_root: None,
            memory_spaces: Vec::new(),
            file_contents: Vec::new(),
            fs_roots: vec![FsRootRef {
                mount_path: "/".into(),
                fs_kind: "extentfs".into(),
                root_blob: fs_blob,
                lease_epoch: 0,
            }],
            gpu_meta: None,
            transient_secrets: None,
            live_tasks: Vec::new(),
            guest_cpu: None,
            guestfs_state: None,
            volume_mounts: Vec::new(),
        };
        m.commit(store.as_ref()).unwrap().0
    };

    let q = QuiescenceDomain::new();
    let reg = q.register();
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let clk = ClockRebase::new();

    // 1. Resume syncs TaskTables::sandbox_epoch to a high manifest epoch in O(1).
    let high_epoch = 1u64 << 50;
    let m_high = put_manifest(high_epoch, HostArch::Arm64);
    let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput::<MockPlatform> {
        schema_registry: &reg_schema,
        clock_rebase: &clk,
        tasks: Some(&tasks),
        mm: None,
        thread: Some(&reg),
        deferred: None,
        tables: &mut empty_tables,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let resumed =
        SnapshotEngine::restore_snapshot(&store, &m_high, RestoreOptions::resume(1), &mut r_in)
            .unwrap();
    assert_eq!(resumed.sandbox_epoch, high_epoch);
    assert_eq!(tasks.sandbox_epoch(), high_epoch);

    // 2. Clone advances O(1) strictly past `high_epoch`.
    let cloned = SnapshotEngine::restore_snapshot(
        &store,
        &m_high,
        RestoreOptions::clone_sandbox(1, JobId::new(1, 100), None),
        &mut r_in,
    )
    .unwrap();
    assert_eq!(cloned.sandbox_epoch, high_epoch + 1);
    assert_eq!(tasks.sandbox_epoch(), high_epoch + 1);

    // 3. Clone with `sandbox_epoch == u64::MAX` returns InvalidManifest immediately (no hang/panic).
    let m_max = put_manifest(u64::MAX, HostArch::Arm64);
    let max_err = match SnapshotEngine::restore_snapshot(
        &store,
        &m_max,
        RestoreOptions::clone_sandbox(1, JobId::new(1, 101), None),
        &mut r_in,
    ) {
        Err(err) => err,
        Ok(_) => panic!("clone with sandbox_epoch == u64::MAX must fail"),
    };
    assert!(matches!(max_err, SnapshotError::InvalidManifest(_)));

    // 4. Cross-arch restore (`X86_64` manifest into `Arm64` MockPlatform) fails with InvalidManifest.
    let pool = Arc::new(ExtentPool::new());
    let plat = MockPlatform::new();
    let ts = TableSet::new(Arc::clone(&q));
    let mm = MmManager::new(&ts, Arc::clone(&pool), plat, MmConfig::default()).unwrap();
    let m_x86 = put_manifest(2, HostArch::X86_64);
    let mut empty_tables_mm: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in_mm = RestoreInput {
        schema_registry: &reg_schema,
        clock_rebase: &clk,
        tasks: Some(&tasks),
        mm: Some(&mm),
        thread: Some(&reg),
        deferred: None,
        tables: &mut empty_tables_mm,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let arch_err = match SnapshotEngine::restore_snapshot(
        &store,
        &m_x86,
        RestoreOptions::resume(1),
        &mut r_in_mm,
    ) {
        Err(err) => err,
        Ok(_) => panic!("cross-arch restore must fail"),
    };
    assert!(matches!(arch_err, SnapshotError::InvalidManifest(_)));
}

#[test]
fn lazy_restore_keeps_private_file_links_across_restore_capture_restore() {
    use rvisor_warden_snapshot::file_content_object_id;

    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x5000_0000u64;
    let new_mm = |q: &Arc<QuiescenceDomain>| {
        let ts = TableSet::new(Arc::clone(q));
        MmManager::new(
            &ts,
            Arc::new(ExtentPool::new()),
            MockPlatform::new(),
            MmConfig::default(),
        )
        .unwrap()
    };
    let restore =
        |mm: &MmManager<MockPlatform>, reg: &rvisor_kernel_table::RegisteredThread, id: &BlobId| {
            let sr = SchemaRegistry::new();
            let clk = ClockRebase::new();
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut r_in = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &clk,
                tasks: None,
                mm: Some(mm),
                thread: Some(reg),
                deferred: None,
                tables: &mut empty_tables,
                resource_rebuilders: &[],
                identity_hook: None,
                clone_hooks: &[],
            };
            let mut o = RestoreOptions::resume(1);
            o.fetch_unit_pages = 1;
            SnapshotEngine::restore_snapshot(&store, id, o, &mut r_in).unwrap()
        };
    let q1 = QuiescenceDomain::new();
    let tasks1 = TaskTables::new(Arc::clone(&q1)).unwrap();
    let stw1 = StopTheWorldCoordinator::new();
    let mm1 = new_mm(&q1);
    let reg1 = q1.register();
    let as1 = mm1.create_address_space(&reg1).unwrap();
    let fc1 = mm1.create_file_content(&reg1).unwrap();
    for p in 0..4u64 {
        mm1.write_file(fc1, p * PAGE_SIZE_U64, &page_pattern(44, p))
            .unwrap();
    }
    // Map file pages 1..4 so the link must carry a non-zero file offset.
    mm1.mmap_file(
        &reg1,
        as1,
        va,
        3 * PAGE_SIZE_U64,
        Prot::READ,
        MAP_PRIVATE | MAP_FIXED,
        fc1,
        PAGE_SIZE_U64,
    )
    .unwrap();
    let mut lin = SnapshotLineage::new();
    let cap = CaptureInput {
        tasks: &tasks1,
        stw: &stw1,
        quiescence: &q1,
        clock_rebase: None,
        mm: Some(&mm1),
        address_spaces: &[(1, as1)],
        file_contents: &[(1, fc1)],
        tables: &[],
        secrets_provider: None,
    };
    let s1 = SnapshotEngine::capture_snapshot(
        &cap,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 62), HostArch::Arm64),
        &mut lin,
        |_| {},
    )
    .unwrap();

    let q2 = QuiescenceDomain::new();
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let stw2 = StopTheWorldCoordinator::new();
    let mm2 = new_mm(&q2);
    let reg2 = q2.register();
    let mut r2 = restore(&mm2, &reg2, &s1.manifest_id);
    let (as2, fc2) = (r2.restored_spaces[0].1, r2.restored_files[0].1);
    let cap2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, as2)],
        file_contents: &[(1, fc2)],
        tables: &[],
        secrets_provider: None,
    };
    for (name, opts) in [
        (
            "delta",
            CaptureOptions::durable_delta(JobId::new(1, 62), HostArch::Arm64),
        ),
        (
            "full",
            CaptureOptions::durable_full(JobId::new(1, 62), HostArch::Arm64),
        ),
    ] {
        let s2 =
            SnapshotEngine::capture_snapshot(&cap2, &store, opts, &mut r2.lineage, |_| {}).unwrap();
        let q3 = QuiescenceDomain::new();
        let mm3 = new_mm(&q3);
        let reg3 = q3.register();
        let r3 = restore(&mm3, &reg3, &s2.manifest_id);
        let vma = s2.manifest.memory_spaces[0]
            .vmas
            .iter()
            .find(|v| v.start == va)
            .unwrap();
        assert_eq!(
            vma.file_object_id,
            Some(file_content_object_id(1)),
            "{name}: VMA lost its file"
        );
        assert_eq!(vma.file_offset, PAGE_SIZE_U64, "{name}");
        let mut buf = [0u8; PAGE_SIZE];
        for p in 0..3u64 {
            mm3.copy_in(r3.restored_spaces[0].1, va + p * PAGE_SIZE_U64, &mut buf)
                .unwrap();
            assert_eq!(
                buf,
                page_pattern(44, p + 1),
                "{name}: unfaulted private file page {p}"
            );
        }
    }
}

#[test]
fn warm_bulk_map_resume_clone_cow_sparse_and_subsequent_delta() {
    let _host = test_host();

    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let stw = StopTheWorldCoordinator::new();
    let clk = ClockRebase::new();
    let sr = SchemaRegistry::new();

    let as_h = mm.create_address_space(&reg).unwrap();
    let total_pages = 32u64;
    let va = mm
        .mmap_anonymous(
            &reg,
            as_h,
            0x2000_0000,
            total_pages * PAGE_SIZE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    for p in 0..total_pages {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(1, p))
            .unwrap();
    }

    let mut lineage = SnapshotLineage::new();
    let mut cap_opts = CaptureOptions::durable_full(JobId::new(9, 1), HostArch::Arm64);
    cap_opts.parts = SnapshotParts::MEMORY;
    let spaces = [(1u64, as_h)];
    let empty_tables: [&dyn rvisor_warden_snapshot::SnapshotTableSource; 0] = [];
    let cap_in = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: Some(&clk),
        mm: Some(&mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &empty_tables,
        secrets_provider: None,
    };
    let full =
        SnapshotEngine::capture_snapshot(&cap_in, &store, cap_opts, &mut lineage, |_| {}).unwrap();
    mm.destroy_address_space(&reg, as_h).unwrap();

    // Build a partial/sparse BlobProfile covering [0..12) and [20..28) (20 of 32 pages),
    // leaving [12..20) and [28..32) non-preloaded to verify demand-faulting on gaps.
    let space_oid = full.manifest.memory_spaces[0].object_id;
    let base_page = va / PAGE_SIZE_U64;
    let profile = BlobProfile::new(
        "sparse-bulk-map-test",
        vec![
            LogicalPageRange::new(space_oid, base_page, 12),
            LogicalPageRange::new(space_oid, base_page + 20, 8),
        ],
    );

    // 1. RestoreMode::Resume with bulk_map_preloaded = true.
    let pool2 = Arc::new(ExtentPool::new());
    let platform2 = MockPlatform::new();
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let mm2 = MmManager::new(
        &ts2,
        Arc::clone(&pool2),
        Arc::clone(&platform2),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(profile.clone());
    r_opts.bulk_map_preloaded = true;
    let mut empty_targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: Some(&tasks2),
        mm: Some(&mm2),
        thread: Some(&reg2),
        deferred: None,
        tables: &mut empty_targets,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let mut res =
        SnapshotEngine::restore_snapshot(&store, &full.manifest_id, r_opts, &mut r_in).unwrap();
    assert_eq!(res.preload_report.pages_preloaded, 20);
    assert_eq!(res.preload_report.pages_bulk_mapped, 20);
    assert_eq!(
        res.warm_cache.as_ref().unwrap().len(),
        0,
        "bulk-mapped anonymous VMA pages should be evicted from WarmPageCache staging"
    );

    let ras = res.restored_spaces[0].1;
    let mut buf = [0u8; PAGE_SIZE];

    // Read all 20 preloaded pages -> ZERO page_in_calls and ZERO blob_reads!
    for p in (0..12u64).chain(20..28u64) {
        assert_eq!(
            mm2.installed_prot(ras, va + p * PAGE_SIZE_U64).unwrap(),
            Some(Prot::READ),
            "bulk-mapped MAP_PRIVATE RW page must be installed read-only (CoW)"
        );
        mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, page_pattern(1, p));
    }
    let page_in_before_gaps: u64 = res.backings.iter().map(|b| b.stats().page_in_calls).sum();
    let blob_reads_before_gaps: u64 = res.backings.iter().map(|b| b.stats().blob_reads).sum();
    assert_eq!(
        page_in_before_gaps, 0,
        "reading bulk-mapped preloaded pages must incur 0 page_in_calls"
    );
    assert_eq!(blob_reads_before_gaps, 0);

    // Non-preloaded gap pages [12..20) and [28..32) are not yet installed and demand-fault cleanly.
    assert_eq!(
        mm2.installed_prot(ras, va + 12 * PAGE_SIZE_U64).unwrap(),
        None
    );
    for p in (12..20u64).chain(28..32u64) {
        mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, page_pattern(1, p));
    }
    let page_in_after_gaps: u64 = res.backings.iter().map(|b| b.stats().page_in_calls).sum();
    assert!(
        page_in_after_gaps > 0,
        "non-preloaded gap pages must demand-fault through SnapshotExtentBacking"
    );

    // Write to bulk-mapped private pages 2 and 21 -> CoW breaks without mutating lazy_fc!
    let mutated_2 = page_pattern(99, 2);
    let mutated_21 = page_pattern(99, 21);
    mm2.copy_out(ras, va + 2 * PAGE_SIZE_U64, &mutated_2)
        .unwrap();
    mm2.copy_out(ras, va + 21 * PAGE_SIZE_U64, &mutated_21)
        .unwrap();
    let lazy_fc = res.lazy_backing_files[0];
    let mut fc_check = [0u8; PAGE_SIZE];
    mm2.read_file(lazy_fc, 2 * PAGE_SIZE_U64, &mut fc_check)
        .unwrap();
    assert_eq!(
        fc_check,
        page_pattern(1, 2),
        "MAP_PRIVATE CoW write after warm bulk-map must not mutate underlying FileContent"
    );

    // Take a subsequent Delta snapshot after warm bulk-mapped restore + writes!
    let mut delta_opts = CaptureOptions::durable_delta(JobId::new(9, 1), HostArch::Arm64);
    delta_opts.parts = SnapshotParts::MEMORY;
    let spaces2 = [(1u64, ras)];
    let cap_in2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw,
        quiescence: &q2,
        clock_rebase: Some(&clk),
        mm: Some(&mm2),
        address_spaces: &spaces2,
        file_contents: &[],
        tables: &empty_tables,
        secrets_provider: None,
    };
    let delta =
        SnapshotEngine::capture_snapshot(&cap_in2, &store, delta_opts, &mut res.lineage, |_| {})
            .unwrap();
    assert_eq!(
        delta.stats.dirty_pages_committed, 2,
        "subsequent Delta after warm bulk-map must commit exactly the 2 written pages"
    );

    // Destroy ras + lazy_backing_files -> zero leaked frames!
    mm2.destroy_address_space(&reg2, ras).unwrap();
    for fc in res.lazy_backing_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    assert_eq!(
        pool2.live_frames(),
        1,
        "only shared trampoline frame should remain after teardown"
    );

    // 2. RestoreMode::Clone from the Delta with bulk_map_preloaded = true and verify all 32 pages!
    let pool3 = Arc::new(ExtentPool::new());
    let platform3 = MockPlatform::new();
    let q3 = QuiescenceDomain::new();
    let ts3 = TableSet::new(Arc::clone(&q3));
    let tasks3 = TaskTables::new(Arc::clone(&q3)).unwrap();
    let mm3 = MmManager::new(
        &ts3,
        Arc::clone(&pool3),
        Arc::clone(&platform3),
        MmConfig::default(),
    )
    .unwrap();
    let reg3 = q3.register();
    let mut c_opts = RestoreOptions::clone_sandbox(1, JobId::new(9, 2), Some("10.0.0.2/32".into()));
    c_opts.preload_profile = Some(profile);
    c_opts.bulk_map_preloaded = true;
    let mut empty_targets3: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut c_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: Some(&tasks3),
        mm: Some(&mm3),
        thread: Some(&reg3),
        deferred: None,
        tables: &mut empty_targets3,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let clone_res =
        SnapshotEngine::restore_snapshot(&store, &delta.manifest_id, c_opts, &mut c_in).unwrap();
    assert_eq!(clone_res.preload_report.pages_bulk_mapped, 20);
    assert!(clone_res.reseeded_rng_seed.is_some());

    let cas = clone_res.restored_spaces[0].1;
    for p in 0..total_pages {
        mm3.copy_in(cas, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        let expected = match p {
            2 => mutated_2,
            21 => mutated_21,
            _ => page_pattern(1, p),
        };
        assert_eq!(
            buf, expected,
            "page {p} mismatch after Delta + Clone bulk-map"
        );
    }
    mm3.destroy_address_space(&reg3, cas).unwrap();
    for fc in clone_res.lazy_backing_files {
        mm3.destroy_file_content(&reg3, fc).unwrap();
    }
    assert_eq!(pool3.live_frames(), 1);
}

#[test]
fn mid_restore_cleanup_rollback_on_missing_extent_blob_leaks_zero_resources() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let stw = StopTheWorldCoordinator::new();
    let clk = ClockRebase::new();
    let sr = SchemaRegistry::new();

    // Build a multi-space, multi-VMA sandbox with a regular FileContent, two
    // MAP_SHARED|MAP_ANONYMOUS regions, and private anonymous VMAs.
    let pool1 = Arc::new(ExtentPool::new());
    let plat1 = MockPlatform::new();
    let q1 = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q1));
    let tasks1 = TaskTables::new(Arc::clone(&q1)).unwrap();
    let mm1 = MmManager::new(&ts1, Arc::clone(&pool1), plat1, MmConfig::default()).unwrap();
    let reg1 = q1.register();

    let fc1 = mm1
        .create_file_content_from_bytes(&reg1, &page_pattern(10, 0))
        .unwrap();

    let as1 = mm1.create_address_space(&reg1).unwrap();
    let va_shared1 = 0x2000_0000u64;
    let va_priv1 = 0x2100_0000u64;
    mm1.mmap_anonymous(
        &reg1,
        as1,
        va_shared1,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm1.copy_out(as1, va_shared1, &page_pattern(20, 0)).unwrap();
    mm1.copy_out(as1, va_shared1 + PAGE_SIZE_U64, &page_pattern(20, 1))
        .unwrap();

    mm1.mmap_anonymous(
        &reg1,
        as1,
        va_priv1,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm1.copy_out(as1, va_priv1, &page_pattern(30, 0)).unwrap();
    mm1.copy_out(as1, va_priv1 + PAGE_SIZE_U64, &page_pattern(30, 1))
        .unwrap();

    let as2 = mm1.create_address_space(&reg1).unwrap();
    let va_priv2 = 0x2200_0000u64;
    let va_img = 0x2300_0000u64;
    let va_shared2 = 0x2400_0000u64;
    mm1.mmap_anonymous(
        &reg1,
        as2,
        va_priv2,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm1.copy_out(as2, va_priv2, &page_pattern(40, 0)).unwrap();
    mm1.copy_out(as2, va_priv2 + PAGE_SIZE_U64, &page_pattern(40, 1))
        .unwrap();

    mm1.mmap_anonymous(
        &reg1,
        as2,
        va_img,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm1.copy_out(as2, va_img, &page_pattern(50, 0)).unwrap();
    mm1.copy_out(as2, va_img + PAGE_SIZE_U64, &page_pattern(50, 1))
        .unwrap();

    mm1.mmap_anonymous(
        &reg1,
        as2,
        va_shared2,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm1.copy_out(as2, va_shared2, &page_pattern(60, 0)).unwrap();
    mm1.copy_out(as2, va_shared2 + PAGE_SIZE_U64, &page_pattern(60, 1))
        .unwrap();

    // Use PAGE_SIZE blob_cap so every distinct page lands in its own data blob.
    let mut cap_opts = CaptureOptions::durable_full(JobId::new(11, 1), HostArch::Arm64);
    cap_opts.parts = SnapshotParts::MEMORY;
    cap_opts.blob_cap = PAGE_SIZE;
    let spaces = [(1u64, as1), (2u64, as2)];
    let files = [(1u64, fc1)];
    let empty_sources: [&dyn rvisor_warden_snapshot::SnapshotTableSource; 0] = [];
    let cap_in = CaptureInput {
        tasks: &tasks1,
        stw: &stw,
        quiescence: &q1,
        clock_rebase: Some(&clk),
        mm: Some(&mm1),
        address_spaces: &spaces,
        file_contents: &files,
        tables: &empty_sources,
        secrets_provider: None,
    };
    let mut lineage = SnapshotLineage::new();
    let snap =
        SnapshotEngine::capture_snapshot(&cap_in, &store, cap_opts, &mut lineage, |_| {}).unwrap();
    let tree_root = snap.manifest.memory_tree_root.unwrap();
    let tree = rvisor_warden_snapshot::ExtentTreeReader::new(Arc::clone(&store), tree_root);

    // Prepare a clean target MmManager.
    let pool2 = Arc::new(ExtentPool::new());
    let plat2 = MockPlatform::new();
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let mm2 = MmManager::new(&ts2, Arc::clone(&pool2), plat2, MmConfig::default()).unwrap();
    let reg2 = q2.register();
    assert_eq!(pool2.live_frames(), 1, "baseline shared trampoline frame");

    // Case 1: Fail mid-memory_spaces loop on Space 2's second VMA (`va_img`)
    // AFTER `fc1`, both shared-anon extents, Space 1 (with warm bulk-mapped
    // private VMA + shared-anon VMA), and Space 2's first VMA are already
    // allocated and mapped.
    let mut bad_manifest = snap.manifest.clone();
    bad_manifest.format_version = 3;
    let (dummy_fs_blob, _) = store.put_data(b"dummy-rvim-root").unwrap();
    bad_manifest.parts = SnapshotParts::FS_AND_MEMORY;
    bad_manifest.fs_roots.push(FsRootRef {
        mount_path: "/".into(),
        fs_kind: rvisor_warden_snapshot::RVIM_FS_KIND.into(),
        root_blob: dummy_fs_blob,
        lease_epoch: 0,
    });
    let space2_oid = address_space_object_id(2);
    let vma_img = bad_manifest
        .memory_spaces
        .iter_mut()
        .find(|s| s.object_id == space2_oid)
        .unwrap()
        .vmas
        .iter_mut()
        .find(|v| v.start == va_img)
        .unwrap();
    vma_img.file_object_id = Some(rvisor_warden_snapshot::extent_tree::OBJECT_NS_IMAGE_FILE | 7);
    let (bad_manifest_id, _) = bad_manifest.commit(store.as_ref()).unwrap();

    let img_entries = tree
        .lookup_range(space2_oid, va_img / PAGE_SIZE_U64, 2)
        .unwrap();
    let img_blob_id = match img_entries[0].backing {
        rvisor_warden_snapshot::ExtentBacking::Blob { blob_id, .. } => blob_id,
        other => panic!("expected Blob backing for va_img, got {other:?}"),
    };
    assert!(
        store.delete(&img_blob_id, None).unwrap(),
        "delete va_img data blob"
    );

    let img_fc = mm2
        .create_file_content_with_size(&reg2, 2 * PAGE_SIZE_U64)
        .unwrap();
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(BlobProfile::new(
        "rollback-warm",
        vec![LogicalPageRange::new(
            address_space_object_id(1),
            va_priv1 / PAGE_SIZE_U64,
            1,
        )],
    ));
    r_opts.bulk_map_preloaded = true;
    let mut empty_targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: Some(&tasks2),
        mm: Some(&mm2),
        thread: Some(&reg2),
        deferred: None,
        tables: &mut empty_targets,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let err = match SnapshotEngine::restore_with_image_files(
        &store,
        &bad_manifest_id,
        bad_manifest,
        r_opts,
        &mut r_in,
        |ino, f| {
            assert_eq!(ino, 7);
            f(img_fc)
        },
    ) {
        Err(err) => err,
        Ok(_) => panic!("restore must fail when Space 2 VMA data blob is missing"),
    };
    assert!(
        matches!(err, SnapshotError::Blob(_)),
        "expected SnapshotError::Blob, got {err:?}"
    );
    mm2.destroy_file_content(&reg2, img_fc).unwrap();
    assert_eq!(
        mm2.as_table().stats().live_rows,
        0,
        "RestoreMmCleanupGuard must leave zero leaked address spaces"
    );
    assert_eq!(
        mm2.file_content_table().stats().live_rows,
        0,
        "RestoreMmCleanupGuard must leave zero leaked FileContents"
    );
    assert_eq!(
        mm2.mapping_table().stats().live_rows,
        0,
        "RestoreMmCleanupGuard must leave zero leaked mappings"
    );
    assert_eq!(
        pool2.live_frames(),
        1,
        "RestoreMmCleanupGuard + SharedSliceReleaseGuard must leave zero leaked frames"
    );

    // Case 2: Fail mid-file_contents loop when the second shared-anon object's
    // data blob is missing AFTER `fc1` and the first shared-anon slice are
    // already allocated.
    let shared_oids: Vec<u64> = snap
        .manifest
        .file_contents
        .iter()
        .map(|fc| fc.object_id)
        .filter(|&oid| rvisor_warden_snapshot::is_shared_anon_object_id(oid))
        .collect();
    assert_eq!(shared_oids.len(), 2);
    let second_sa_entries = tree.lookup_range(shared_oids[1], 0, 2).unwrap();
    let second_sa_blob = match second_sa_entries[0].backing {
        rvisor_warden_snapshot::ExtentBacking::Blob { blob_id, .. } => blob_id,
        other => panic!("expected Blob backing for second shared_anon, got {other:?}"),
    };
    assert!(
        store.delete(&second_sa_blob, None).unwrap(),
        "delete second shared_anon data blob"
    );

    let err2 = match SnapshotEngine::restore_snapshot(
        &store,
        &snap.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in,
    ) {
        Err(err) => err,
        Ok(_) => panic!("restore must fail when second shared_anon data blob is missing"),
    };
    assert!(
        matches!(err2, SnapshotError::Blob(_)),
        "expected SnapshotError::Blob, got {err2:?}"
    );
    assert_eq!(mm2.as_table().stats().live_rows, 0);
    assert_eq!(mm2.file_content_table().stats().live_rows, 0);
    assert_eq!(mm2.mapping_table().stats().live_rows, 0);
    assert_eq!(
        pool2.live_frames(),
        1,
        "SharedSliceReleaseGuard + RestoreMmCleanupGuard must release all frames on shared_anon failure"
    );

    mm1.destroy_address_space(&reg1, as1).unwrap();
    mm1.destroy_address_space(&reg1, as2).unwrap();
    mm1.destroy_file_content(&reg1, fc1).unwrap();
}
