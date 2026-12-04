#![forbid(unsafe_code)]

mod snapshot_common;

use rvisor_blob::{BlobStore, IndexEnvelope, LocalDirStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{
    AdditiveZeroUpgrade, ColumnSpec, QuiescenceDomain, TableConfig, TableSet,
};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId, PreemptionOutcome};
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, ExposureTracker, PassPolicy, PassScheduler, PassTrigger,
    RestoreInput, RestoreOptions, SchemaRegistry, SnapshotEngine, SnapshotError, SnapshotLineage,
    SnapshotManifest, SnapshotMode, TableTarget,
};
use snapshot_common::{
    MockPlatform, PAGE_SIZE_U64, PREV_BUILD_V1_MANIFEST, PREV_BUILD_V1_TABLE_BASE,
    PREV_BUILD_V1_TABLE_INDEX, TempDirGuard, WidgetExtraV2, WidgetExtraV3, WidgetRowV1,
    WidgetV1ToV2Upgrade, WidgetV2ToV3Upgrade, page_pattern, rw_prot, test_host,
};
use std::sync::Arc;

// ===========================================================================
// Test 7: S1 Schema Upgrade Registry — Committed Previous-Build v1 Fixture
//         -> v2 Upgrade, Multi-Hop v1 -> v2 -> v3 Chain, and min_build Rejection
// ===========================================================================

#[test]
fn s1_previous_build_v1_fixture_upgrades_to_v2_and_v3_and_enforces_min_build() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    // Load the committed previous-build v1 binary artifacts into a fresh BlobStore.
    let (_base_id, _) = store.put_data(PREV_BUILD_V1_TABLE_BASE).unwrap();
    let idx_env = IndexEnvelope::decode(PREV_BUILD_V1_TABLE_INDEX).unwrap();
    let (_idx_id, _) = store.put_index(&idx_env).unwrap();
    let man_env = IndexEnvelope::decode(PREV_BUILD_V1_MANIFEST).unwrap();
    let (v1_manifest_id, _) = store.put_index(&man_env).unwrap();

    let loaded_v1 = SnapshotManifest::load(store.as_ref(), &v1_manifest_id).unwrap();
    assert_eq!(loaded_v1.schema_epoch, 1);
    assert_eq!(loaded_v1.min_build, 2);

    // 1. min_build enforcement: running build 1 MUST reject manifest requiring min_build 2!
    let empty_reg = SchemaRegistry::new();
    let mut no_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut reject_in: RestoreInput<'_, MockPlatform> = RestoreInput {
        schema_registry: &empty_reg,
        clock_rebase: &ClockRebase::new(),
        tasks: None,
        mm: None,
        thread: None,
        deferred: None,
        tables: &mut no_tables,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    assert!(matches!(
        SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(1),
            &mut reject_in
        ),
        Err(SnapshotError::IncompatibleBuild {
            required: 2,
            current: 1
        })
    ));

    // 2. Single-hop v1 -> v2 upgrade of the committed previous-build binary fixture!
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let mut table_v2 = ts2.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        2,
    );
    let lock_v2 = table_v2
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v2 = table_v2
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v2.domain())
        .unwrap();
    let col_extra_v2 = table_v2
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v2.domain())
        .unwrap();
    let v2_schema = table_v2.schema_descriptor();

    // Missing upgrade path MUST return SchemaUpgradeMissing!
    {
        let mut tgt = TableTarget::new("widgets", &mut table_v2);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut missing_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &empty_reg,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        assert!(matches!(
            SnapshotEngine::restore_snapshot(
                &store,
                &v1_manifest_id,
                RestoreOptions::resume(2),
                &mut missing_in
            ),
            Err(SnapshotError::SchemaUpgradeMissing {
                from_epoch: 1,
                to_epoch: 2,
                ..
            })
        ));
    }

    let mut reg = SchemaRegistry::new();
    reg.register_multi_hop_step(
        "widgets",
        1,
        2,
        Some(v2_schema.clone()),
        Box::new(WidgetV1ToV2Upgrade),
    );
    reg.register_multi_hop_step("widgets", 2, 3, None, Box::new(WidgetV2ToV3Upgrade));

    {
        let mut tgt = TableTarget::new("widgets", &mut table_v2);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut v2_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &reg,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _ = SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(2),
            &mut v2_in,
        )
        .unwrap();
    }

    let mut v2_rows = Vec::new();
    table_v2.for_each_live(|h| {
        let g = lock_v2.read(&table_v2, h).unwrap();
        v2_rows.push((*g.read(&col_widget_v2), *g.read(&col_extra_v2)));
    });
    v2_rows.sort_by_key(|(w, _)| w.id);
    assert_eq!(
        v2_rows,
        vec![
            (
                WidgetRowV1 { id: 10, value: 100 },
                WidgetExtraV2 { scaled: 307 }
            ),
            (
                WidgetRowV1 { id: 20, value: 200 },
                WidgetExtraV2 { scaled: 607 }
            ),
            (
                WidgetRowV1 { id: 30, value: 300 },
                WidgetExtraV2 { scaled: 907 }
            ),
        ]
    );

    // 3. Multi-hop v1 -> v2 -> v3 upgrade directly from the committed v1 fixture!
    let q3 = QuiescenceDomain::new();
    let ts3 = TableSet::new(Arc::clone(&q3));
    let mut table_v3 = ts3.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        3,
    );
    let lock_v3 = table_v3
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v3 = table_v3
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v3.domain())
        .unwrap();
    let col_extra_v2_in_v3 = table_v3
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v3.domain())
        .unwrap();
    let col_extra_v3 = table_v3
        .add_named_guarded_column::<WidgetExtraV3>(ColumnSpec::new("extra_v3"), lock_v3.domain())
        .unwrap();
    let col_zero_added = table_v3
        .add_named_guarded_column::<WidgetExtraV3>(ColumnSpec::new("zero_added"), lock_v3.domain())
        .unwrap();

    // Update final hop target_schema for v2 -> v3 so multi-hop transforms all target columns cleanly.
    reg.register_multi_hop_step(
        "widgets",
        2,
        3,
        Some(table_v3.schema_descriptor()),
        Box::new(WidgetV2ToV3Upgrade),
    );

    {
        let mut tgt = TableTarget::new("widgets", &mut table_v3);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut v3_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &reg,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _ = SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(3),
            &mut v3_in,
        )
        .unwrap();
    }

    let mut v3_rows = Vec::new();
    table_v3.for_each_live(|h| {
        let g = lock_v3.read(&table_v3, h).unwrap();
        v3_rows.push((
            *g.read(&col_widget_v3),
            *g.read(&col_extra_v2_in_v3),
            *g.read(&col_extra_v3),
            *g.read(&col_zero_added),
        ));
    });
    v3_rows.sort_by_key(|(w, _, _, _)| w.id);
    assert_eq!(
        v3_rows,
        vec![
            (
                WidgetRowV1 { id: 10, value: 100 },
                WidgetExtraV2 { scaled: 307 },
                WidgetExtraV3 { tag: 10_307 },
                WidgetExtraV3 { tag: 0 },
            ),
            (
                WidgetRowV1 { id: 20, value: 200 },
                WidgetExtraV2 { scaled: 607 },
                WidgetExtraV3 { tag: 10_607 },
                WidgetExtraV3 { tag: 0 },
            ),
            (
                WidgetRowV1 { id: 30, value: 300 },
                WidgetExtraV2 { scaled: 907 },
                WidgetExtraV3 { tag: 10_907 },
                WidgetExtraV3 { tag: 0 },
            ),
        ]
    );

    // 4. Direct S2 AdditiveZeroUpgrade registered via `SchemaRegistry::register`.
    let q4 = QuiescenceDomain::new();
    let ts4 = TableSet::new(Arc::clone(&q4));
    let mut table_add = ts4.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        2,
    );
    let lock_add = table_add
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_w_add = table_add
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_add.domain())
        .unwrap();
    let col_z_add = table_add
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("zero_col"), lock_add.domain())
        .unwrap();
    let mut reg_add = SchemaRegistry::new();
    reg_add.register("widgets", 1, Box::new(AdditiveZeroUpgrade::new()));
    {
        let mut tgt = TableTarget::new("widgets", &mut table_add);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut add_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &reg_add,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _ = SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(2),
            &mut add_in,
        )
        .unwrap();
    }
    let mut count_add = 0usize;
    table_add.for_each_live(|h| {
        let g = lock_add.read(&table_add, h).unwrap();
        assert_eq!(g.read(&col_z_add).scaled, 0);
        assert!(g.read(&col_w_add).id >= 10);
        count_add += 1;
    });
    assert_eq!(count_add, 3);
}

// ===========================================================================
// Test 8: S9 Pass Scheduler & Exposure Accounting + LocalDirStore round-trip
// ===========================================================================

#[test]
fn s9_pass_scheduler_triggers_and_spot_exposure_accounting() {
    let _h = test_host();
    let tmp = TempDirGuard::new("s9-passes");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.path).unwrap());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let mm = MmManager::new(&table_set, pool, MockPlatform::new(), MmConfig::default()).unwrap();
    let reg = quiescence.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x5000_0000u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        16 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..16u64 {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(1, p))
            .unwrap();
    }

    let policy = PassPolicy::spot_default(5_000, 32 * 1024)
        .with_spot_drain_budget(10_000, 12_000, 2_000) // budget = 100_000 B
        .with_full_compaction_every(2);
    let t0 = 1_000_000_000u64;
    let mut sched = PassScheduler::new(policy, t0);
    let mut lineage = SnapshotLineage::new();

    // Below thresholds -> no trigger.
    sched.record_dirty_pages(4); // 16 KiB < 32 KiB
    assert_eq!(sched.should_trigger(t0 + 1_000_000_000), PassTrigger::None);
    assert!(sched.tracker().is_within_budget());

    // 1. Cross dirty-byte threshold (32 KiB) -> DirtyBytesThreshold fires!
    sched.record_dirty_pages(4); // now 32 KiB
    assert_eq!(
        sched.should_trigger(t0 + 1_000_000_000),
        PassTrigger::DirtyBytesThreshold {
            dirty_bytes: 32 * 1024
        }
    );

    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    // Aborted pass (e.g. STW timeout) MUST keep dirty exposure intact!
    let abort_res = sched.maybe_run_pass(t0 + 1_000_000_000, |_| Err(SnapshotError::StopTimedOut));
    assert!(matches!(abort_res, Err(SnapshotError::StopTimedOut)));
    assert_eq!(sched.tracker().dirty_bytes_since_pass(), 32 * 1024);
    assert_eq!(sched.tracker().in_flight_uncommitted_bytes(), 0);

    // Execute pass 1 (Delta) -> resets dirty exposure and updates committed manifest!
    let m1 = sched
        .maybe_run_pass(t0 + 1_000_000_000, |mode| {
            let mut opts = CaptureOptions::durable_delta(JobId::new(2, 1), HostArch::Arm64);
            opts.mode = mode;
            SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {})
        })
        .unwrap()
        .expect("pass 1 must trigger");
    assert_eq!(m1.pass_seq, 1);
    assert_eq!(m1.mode, SnapshotMode::Delta);
    assert_eq!(sched.tracker().dirty_bytes_since_pass(), 0);
    assert_eq!(
        sched.tracker().last_committed_manifest(),
        Some(m1.manifest_id)
    );

    // 2. Timer threshold fires after 5_000 ms even with small dirty count!
    mm.copy_out(as_h, va, &page_pattern(2, 0)).unwrap();
    sched.record_dirty_pages(1);
    let t2 = m1.committed_at_ns + 5_500_000_000;
    assert!(matches!(
        sched.should_trigger(t2),
        PassTrigger::TimerElapsed { elapsed_ms: 5500 }
    ));
    let m2 = sched
        .maybe_run_pass(t2, |mode| {
            let mut opts = CaptureOptions::durable_delta(JobId::new(2, 1), HostArch::Arm64);
            opts.mode = mode;
            SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {})
        })
        .unwrap()
        .expect("pass 2 must trigger");
    assert_eq!(m2.pass_seq, 2);
    assert_eq!(m2.mode, SnapshotMode::Delta);

    // 3. Spot exposure budget exceeded via unpublished volume bytes -> triggers pass 3 (Full compaction!).
    sched.tracker_mut().set_unpublished_volume_bytes(110_000);
    let t3 = m2.committed_at_ns + 500_000_000;
    assert_eq!(
        sched.should_trigger(t3),
        PassTrigger::ExposureBudgetExceeded {
            exposure_bytes: 110_000,
            budget_bytes: 100_000,
        }
    );
    let m3 = sched
        .maybe_run_pass(t3, |mode| {
            let mut opts = CaptureOptions::durable_delta(JobId::new(2, 1), HostArch::Arm64);
            opts.mode = mode;
            SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {})
        })
        .unwrap()
        .expect("pass 3 must trigger");
    assert_eq!(m3.pass_seq, 3);
    assert_eq!(
        m3.mode,
        SnapshotMode::Full,
        "after 2 consecutive deltas, full_compaction_every=2 must run Full pass"
    );
    assert_eq!(sched.history().len(), 3);

    // 4. Spot + PreemptionOutcome::Terminate is exempt from exposure accounting!
    let mut term_policy = PassPolicy::spot_default(1_000, 4096);
    term_policy.preemption_outcome = PreemptionOutcome::Terminate;
    let mut term_tracker = ExposureTracker::new(term_policy, 0);
    term_tracker.record_dirty_bytes(10 * 1024 * 1024);
    assert_eq!(term_tracker.total_exposure_bytes(), 0);
    assert!(term_tracker.is_within_budget());
    assert_eq!(
        term_tracker.evaluate_trigger(100_000_000_000),
        PassTrigger::None
    );

    // Verify LocalDirStore actually persisted the latest manifest on disk and restores cleanly!
    let loaded = SnapshotManifest::load(store.as_ref(), &m3.manifest_id).unwrap();
    assert_eq!(loaded.mode, SnapshotMode::Full);
    assert_eq!(loaded.job_id, JobId::new(2, 1));
    let _ = mm.destroy_address_space(&reg, as_h);
}
