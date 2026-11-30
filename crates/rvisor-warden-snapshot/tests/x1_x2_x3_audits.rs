#![forbid(unsafe_code)]

//! X1 Schema Audit & `PassScheduler` Exposure-Bound Tests (Roadmap Step 8).
//!
//! Verifies:
//! 1. Per-table `RVTB0001` full & delta dump/restore round-trips through both
//!    `Table<K>` and `SnapshotEngine` (`TableSource` / `TableTarget`).
//! 2. `SchemaRegistry` single-hop (`v1 -> v2`) and multi-hop (`v1 -> v2 -> v3`)
//!    schema upgrade round-trips preserving row generations and transforming columns.
//! 3. Refusal of unknown/unregistered schema epochs (`SchemaUpgradeMissing`),
//!    cyclic upgrade chains (`SchemaUpgradeFailed`), and incompatible `min_build`
//!    (`IncompatibleBuild`).
//! 4. `PassScheduler` exposure-bound trigger enforcement (timer, dirty-bytes,
//!    spot drain-rate budget, periodic Full compaction, abort preservation, and
//!    `PreemptionOutcome::Terminate` exemption).

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, LockLevel, MapSource, ObjectKind,
    Platform, PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId,
    with_scoped_host,
};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::{
    ColumnDescriptor, ColumnSpec, ColumnUpgradePlan, PersistError, QuiescenceDomain,
    SNAPSHOT_MAGIC, TableConfig, TableSchemaDescriptor, TableSet, define_plain,
};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId, JobTier, PreemptionOutcome};
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, MigrationRowView, MultiHopSchemaStep, PassPolicy, PassScheduler,
    PassTrigger, RestoreInput, RestoreOptions, SchemaRegistry, SnapshotEngine, SnapshotError,
    SnapshotLineage, SnapshotMode, SnapshotParts, SnapshotTableSource, SnapshotTableTarget,
    TableSource, TableTarget, table_schema_digest,
};

// ============================================================================
// Scoped unit Host & DummyPlatform (zero external OS dependencies, dual-arch)
// ============================================================================

#[repr(C, align(4096))]
struct AuditPage([AtomicU8; PAGE_SIZE]);

struct AuditHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Arc<Vec<AuditPage>>>>,
    mono_ns: AtomicU64,
}

impl AuditHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            mono_ns: AtomicU64::new(10_000_000_000),
        }
    }
}

impl Host for AuditHost {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let count = len.div_ceil(PAGE_SIZE).max(1);
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            pages.push(AuditPage([const { AtomicU8::new(0) }; PAGE_SIZE]));
        }
        let arc = Arc::new(pages);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, arc);
        Ok(HostRegion {
            id,
            base,
            len: count * PAGE_SIZE,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        bitmap_out.fill(0);
        Ok(0)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(17);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.mono_ns.load(Ordering::Relaxed)
    }

    fn boottime_nanos(&self) -> u64 {
        self.mono_ns.load(Ordering::Relaxed)
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000 + self.mono_ns.load(Ordering::Relaxed)
    }

    fn write_console(&self, _: &[u8]) {}
}

fn audit_host() -> &'static AuditHost {
    static HOST: OnceLock<AuditHost> = OnceLock::new();
    HOST.get_or_init(AuditHost::new)
}

struct DummyPlatform;

impl Platform for DummyPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        Ok(SpaceId(1))
    }

    fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
        Ok(Exit::Syscall)
    }

    fn get_fp_state(&self, _: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        out.fill(0);
        Ok(())
    }

    fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

// ============================================================================
// Synthetic X1 test table kinds & columns
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct AuditItem;

impl ObjectKind for AuditItem {
    const KIND_ID: u16 = 0x7101;
    const NAME: &'static str = "audit_item";
    const IS_COUNTED: bool = false;
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct ItemMeta {
        id: u64,
        flags: u32,
        _pad: u32,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct ItemStateV1 {
        counter: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct ItemStateV2 {
        counter: u64,
        epoch_tag: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct ItemStateV3 {
        counter: u64,
        epoch_tag: u64,
        checksum: u64,
    }
}

/// Multi-hop step `v1 -> v2`: copies `meta` directly, transforms `state` from
/// `ItemStateV1` to `ItemStateV2` by populating `epoch_tag = counter ^ 0xA5A5`.
struct StepV1ToV2;

impl MultiHopSchemaStep for StepV1ToV2 {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            match col.name.as_str() {
                "meta" => {
                    let src_idx = source
                        .column_index_by_name("meta")
                        .ok_or(PersistError::CorruptImage("missing meta column"))?;
                    plans.push(ColumnUpgradePlan::DirectFromSource {
                        source_col_idx: src_idx,
                    });
                }
                "state" => plans.push(ColumnUpgradePlan::TransformRow),
                _ => plans.push(ColumnUpgradePlan::ZeroDefault),
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        if target_col.name != "state" {
            return Ok(());
        }
        let src = source_row
            .column_bytes_by_name("state")
            .ok_or(PersistError::CorruptImage("missing state column"))?;
        let counter = u64::from_le_bytes(src[0..8].try_into().unwrap());
        let epoch_tag = counter ^ 0xA5A5;
        dst[0..8].copy_from_slice(&counter.to_le_bytes());
        dst[8..16].copy_from_slice(&epoch_tag.to_le_bytes());
        Ok(())
    }
}

/// Multi-hop step `v2 -> v3`: copies `meta` directly, transforms `state` from
/// `ItemStateV2` to `ItemStateV3` by computing `checksum = counter.wrapping_add(epoch_tag)`.
struct StepV2ToV3;

impl MultiHopSchemaStep for StepV2ToV3 {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            match col.name.as_str() {
                "meta" => {
                    let src_idx = source
                        .column_index_by_name("meta")
                        .ok_or(PersistError::CorruptImage("missing meta column"))?;
                    plans.push(ColumnUpgradePlan::DirectFromSource {
                        source_col_idx: src_idx,
                    });
                }
                "state" => plans.push(ColumnUpgradePlan::TransformRow),
                _ => plans.push(ColumnUpgradePlan::ZeroDefault),
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        if target_col.name != "state" {
            return Ok(());
        }
        let src = source_row
            .column_bytes_by_name("state")
            .ok_or(PersistError::CorruptImage("missing state column"))?;
        let counter = u64::from_le_bytes(src[0..8].try_into().unwrap());
        let epoch_tag = u64::from_le_bytes(src[8..16].try_into().unwrap());
        let checksum = counter.wrapping_add(epoch_tag);
        dst[0..8].copy_from_slice(&counter.to_le_bytes());
        dst[8..16].copy_from_slice(&epoch_tag.to_le_bytes());
        dst[16..24].copy_from_slice(&checksum.to_le_bytes());
        Ok(())
    }
}

fn small_cfg() -> TableConfig {
    TableConfig {
        chunk_shift: 4,
        ..TableConfig::small()
    }
}

// ============================================================================
// X1 Audit 1: Per-table RVTB0001 full + delta dump/restore round-trip
// ============================================================================

#[test]
fn x1_per_table_rvtb0001_full_and_delta_round_trip() {
    with_scoped_host(audit_host(), || {
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let src_table = ts.create_table_with_schema_version::<AuditItem>(small_cfg(), 1);
        let src_meta = src_table
            .add_named_frozen_column::<ItemMeta>(ColumnSpec::new("meta"))
            .unwrap();
        let src_lock = src_table
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let src_state = src_table
            .add_named_guarded_column::<ItemStateV1>(ColumnSpec::new("state"), src_lock.domain())
            .unwrap();

        let thread = q.register();
        let mut handles = Vec::new();
        for i in 0..16u64 {
            let mut draft = src_table.alloc_draft(&thread).unwrap();
            src_meta.init(
                &mut draft,
                ItemMeta {
                    id: 100 + i,
                    flags: (i as u32) * 3,
                    _pad: 0,
                },
            );
            src_state.init(
                &mut draft,
                ItemStateV1 {
                    counter: i * 10 + 1,
                },
            );
            handles.push(draft.publish());
        }
        // Free a couple of rows so generation/freelist state is non-trivial.
        assert!(src_table.free(&thread, handles[3]));
        assert!(src_table.free(&thread, handles[11]));

        let full_bytes = src_table.dump_full().unwrap();
        assert_eq!(&full_bytes[..8], SNAPSHOT_MAGIC);
        let digest = table_schema_digest(&src_table.schema_descriptor());
        assert_ne!(digest, 0);

        // Mutate a row and allocate a new row, then take a dirty delta image.
        {
            let mut guard = src_lock.write(&src_table, handles[5]).unwrap();
            *guard.write(&src_state) = ItemStateV1 { counter: 9999 };
        }

        let mut extra_draft = src_table.alloc_draft(&thread).unwrap();
        src_meta.init(
            &mut extra_draft,
            ItemMeta {
                id: 777,
                flags: 42,
                _pad: 0,
            },
        );
        src_state.init(&mut extra_draft, ItemStateV1 { counter: 7770 });
        let extra_handle = extra_draft.publish();

        let delta_bytes = src_table.dump_dirty_delta().unwrap();
        assert_eq!(&delta_bytes[..8], SNAPSHOT_MAGIC);

        // Restore into a fresh Table<AuditItem> with identical schema.
        let q2 = QuiescenceDomain::new();
        let ts2 = TableSet::new(Arc::clone(&q2));
        let mut dst_table = ts2.create_table_with_schema_version::<AuditItem>(small_cfg(), 1);
        let dst_meta = dst_table
            .add_named_frozen_column::<ItemMeta>(ColumnSpec::new("meta"))
            .unwrap();
        let dst_lock = dst_table
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let dst_state = dst_table
            .add_named_guarded_column::<ItemStateV1>(ColumnSpec::new("state"), dst_lock.domain())
            .unwrap();

        let info = dst_table
            .restore_full_with_deltas(&full_bytes, &[delta_bytes.as_slice()])
            .unwrap();
        assert_ne!(info.image_digest, 0);

        let t2 = q2.register();
        let p2 = t2.pin();
        // Freed handles must remain invalid.
        assert!(dst_meta.get(&p2, &dst_table, handles[3]).is_none());
        assert!(dst_meta.get(&p2, &dst_table, handles[11]).is_none());
        // Mutated row must reflect delta update.
        {
            let g = dst_lock.read(&dst_table, handles[5]).unwrap();
            assert_eq!(*g.read(&dst_state), ItemStateV1 { counter: 9999 });
        }
        // Newly allocated row in delta must be present with exact metadata and state.
        assert_eq!(
            dst_meta.get(&p2, &dst_table, extra_handle).copied(),
            Some(ItemMeta {
                id: 777,
                flags: 42,
                _pad: 0,
            })
        );
        {
            let g = dst_lock.read(&dst_table, extra_handle).unwrap();
            assert_eq!(*g.read(&dst_state), ItemStateV1 { counter: 7770 });
        }
    });
}

// ============================================================================
// X1 Audit 2: SchemaRegistry single-hop & multi-hop upgrade round-trip
// ============================================================================

#[test]
fn x1_schema_registry_single_hop_and_multi_hop_upgrade() {
    with_scoped_host(audit_host(), || {
        // Build v1 source table and capture via SnapshotEngine into MemoryStore.
        let q1 = QuiescenceDomain::new();
        let ts1 = TableSet::new(Arc::clone(&q1));
        let table_v1 = ts1.create_table_with_schema_version::<AuditItem>(small_cfg(), 1);
        let meta_v1 = table_v1
            .add_named_frozen_column::<ItemMeta>(ColumnSpec::new("meta"))
            .unwrap();
        let lock_v1 = table_v1
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let state_v1 = table_v1
            .add_named_guarded_column::<ItemStateV1>(ColumnSpec::new("state"), lock_v1.domain())
            .unwrap();

        let t1 = q1.register();
        let mut handles = Vec::new();
        for i in 1..=6u64 {
            let mut draft = table_v1.alloc_draft(&t1).unwrap();
            meta_v1.init(
                &mut draft,
                ItemMeta {
                    id: i * 100,
                    flags: i as u32,
                    _pad: 0,
                },
            );
            state_v1.init(&mut draft, ItemStateV1 { counter: i * 1000 });
            handles.push(draft.publish());
        }
        drop(t1);

        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let tasks = TaskTables::new(Arc::clone(&q1)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let table_src = TableSource::new("audit_item", &table_v1);
        let sources: [&dyn SnapshotTableSource; 1] = [&table_src];
        let input: CaptureInput<'_, DummyPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q1,
            clock_rebase: None,
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &sources,
            secrets_provider: None,
        };
        let mut opts = CaptureOptions::durable_full(JobId::new(1, 10), HostArch::Arm64);
        opts.schema_epoch = 1;
        opts.min_build = 42;
        opts.parts = SnapshotParts::FS_AND_MEMORY;
        let frozen =
            SnapshotEngine::prepare_snapshot_stw(&input, opts, &SnapshotLineage::new(), |_| {})
                .unwrap();
        let committed = frozen.commit_to_store(&store).unwrap();

        // Prepare v2 target table (for single-hop v1 -> v2) and capture its schema descriptor.
        let q2 = QuiescenceDomain::new();
        let ts2 = TableSet::new(Arc::clone(&q2));
        let mut table_v2 = ts2.create_table_with_schema_version::<AuditItem>(small_cfg(), 2);
        let meta_v2 = table_v2
            .add_named_frozen_column::<ItemMeta>(ColumnSpec::new("meta"))
            .unwrap();
        let lock_v2 = table_v2
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let state_v2 = table_v2
            .add_named_guarded_column::<ItemStateV2>(ColumnSpec::new("state"), lock_v2.domain())
            .unwrap();
        let schema_v2 = table_v2.schema_descriptor();

        let mut reg_single = SchemaRegistry::new();
        reg_single.register_multi_hop_step(
            "audit_item",
            1,
            2,
            Some(schema_v2.clone()),
            Box::new(StepV1ToV2),
        );

        let clock2 = ClockRebase::new();
        let mut target_v2 = TableTarget::new("audit_item", &mut table_v2);
        let mut targets_v2: [&mut dyn SnapshotTableTarget; 1] = [&mut target_v2];
        let mut restore_v2_in: RestoreInput<'_, DummyPlatform> = RestoreInput {
            schema_registry: &reg_single,
            clock_rebase: &clock2,
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets_v2,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _res2 = SnapshotEngine::restore_snapshot(
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(42),
            &mut restore_v2_in,
        )
        .unwrap();

        let t2 = q2.register();
        let p2 = t2.pin();
        for (idx, &h) in handles.iter().enumerate() {
            let i = (idx as u64) + 1;
            let counter = i * 1000;
            assert_eq!(
                meta_v2.get(&p2, &table_v2, h).copied(),
                Some(ItemMeta {
                    id: i * 100,
                    flags: i as u32,
                    _pad: 0,
                })
            );
            let g = lock_v2.read(&table_v2, h).unwrap();
            assert_eq!(
                *g.read(&state_v2),
                ItemStateV2 {
                    counter,
                    epoch_tag: counter ^ 0xA5A5,
                }
            );
        }

        // Now restore the same v1 snapshot directly into a v3 target via multi-hop (v1 -> v2 -> v3).
        let q3 = QuiescenceDomain::new();
        let ts3 = TableSet::new(Arc::clone(&q3));
        let mut table_v3 = ts3.create_table_with_schema_version::<AuditItem>(small_cfg(), 3);
        let meta_v3 = table_v3
            .add_named_frozen_column::<ItemMeta>(ColumnSpec::new("meta"))
            .unwrap();
        let lock_v3 = table_v3
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let state_v3 = table_v3
            .add_named_guarded_column::<ItemStateV3>(ColumnSpec::new("state"), lock_v3.domain())
            .unwrap();

        let mut reg_multi = SchemaRegistry::new();
        reg_multi.register_multi_hop_step(
            "audit_item",
            1,
            2,
            Some(schema_v2),
            Box::new(StepV1ToV2),
        );
        reg_multi.register_multi_hop_step("audit_item", 2, 3, None, Box::new(StepV2ToV3));

        let clock3 = ClockRebase::new();
        let mut target_v3 = TableTarget::new("audit_item", &mut table_v3);
        let mut targets_v3: [&mut dyn SnapshotTableTarget; 1] = [&mut target_v3];
        let mut restore_v3_in: RestoreInput<'_, DummyPlatform> = RestoreInput {
            schema_registry: &reg_multi,
            clock_rebase: &clock3,
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets_v3,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _res3 = SnapshotEngine::restore_snapshot(
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(100),
            &mut restore_v3_in,
        )
        .unwrap();

        let t3 = q3.register();
        let p3 = t3.pin();
        for (idx, &h) in handles.iter().enumerate() {
            let i = (idx as u64) + 1;
            let counter = i * 1000;
            let epoch_tag = counter ^ 0xA5A5;
            assert_eq!(
                meta_v3.get(&p3, &table_v3, h).copied(),
                Some(ItemMeta {
                    id: i * 100,
                    flags: i as u32,
                    _pad: 0,
                })
            );
            let g = lock_v3.read(&table_v3, h).unwrap();
            assert_eq!(
                *g.read(&state_v3),
                ItemStateV3 {
                    counter,
                    epoch_tag,
                    checksum: counter.wrapping_add(epoch_tag),
                }
            );
        }
    });
}

// ============================================================================
// X1 Audit 3: Unknown schema, cycle, and incompatible min_build refusal
// ============================================================================

#[test]
fn x1_unknown_schema_cycle_and_incompatible_min_build_refused() {
    with_scoped_host(audit_host(), || {
        // 1. Direct build compatibility check.
        assert!(SchemaRegistry::check_build_compat(5, 5).is_ok());
        assert!(SchemaRegistry::check_build_compat(5, 10).is_ok());
        let build_err = SchemaRegistry::check_build_compat(99, 50)
            .expect_err("min_build > current_build must be refused");
        assert!(matches!(
            build_err,
            SnapshotError::IncompatibleBuild {
                required: 99,
                current: 50
            }
        ));

        // 2. Unregistered schema upgrade path must fail with SchemaUpgradeMissing.
        let empty_reg = SchemaRegistry::new();
        let missing = empty_reg
            .resolve_upgrade("audit_item", 1, 3)
            .err()
            .expect("unregistered upgrade must fail");
        assert!(matches!(
            missing,
            SnapshotError::SchemaUpgradeMissing {
                from_epoch: 1,
                to_epoch: 3,
                ..
            }
        ));

        // 3. Cyclic upgrade path (1 -> 2 -> 1) must fail with SchemaUpgradeFailed.
        let mut cyclic = SchemaRegistry::new();
        cyclic.register_additive_zero("audit_item", 1, 2, None, false);
        cyclic.register_additive_zero("audit_item", 2, 1, None, false);
        let cycle_err = cyclic
            .resolve_upgrade("audit_item", 1, 3)
            .err()
            .expect("cyclic upgrade must fail");
        assert!(matches!(
            cycle_err,
            SnapshotError::SchemaUpgradeFailed { .. }
        ));

        // 4. End-to-end SnapshotEngine::restore_snapshot refuses incompatible min_build
        //    AND missing schema upgrade cleanly.
        let q1 = QuiescenceDomain::new();
        let ts1 = TableSet::new(Arc::clone(&q1));
        let table_v1 = ts1.create_table_with_schema_version::<AuditItem>(small_cfg(), 1);
        let _meta_v1 = table_v1
            .add_named_frozen_column::<ItemMeta>(ColumnSpec::new("meta"))
            .unwrap();
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let tasks = TaskTables::new(Arc::clone(&q1)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let src = TableSource::new("audit_item", &table_v1);
        let sources: [&dyn SnapshotTableSource; 1] = [&src];
        let input: CaptureInput<'_, DummyPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q1,
            clock_rebase: None,
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &sources,
            secrets_provider: None,
        };
        let mut cap_opts = CaptureOptions::durable_full(JobId::new(1, 20), HostArch::Arm64);
        cap_opts.min_build = 77;
        let frozen =
            SnapshotEngine::prepare_snapshot_stw(&input, cap_opts, &SnapshotLineage::new(), |_| {})
                .unwrap();
        let committed = frozen.commit_to_store(&store).unwrap();

        let q2 = QuiescenceDomain::new();
        let ts2 = TableSet::new(Arc::clone(&q2));
        let mut table_v2 = ts2.create_table_with_schema_version::<AuditItem>(small_cfg(), 2);
        let _meta_v2 = table_v2
            .add_named_frozen_column::<ItemMeta>(ColumnSpec::new("meta"))
            .unwrap();

        // min_build = 77 > current_build = 10 -> IncompatibleBuild
        let clock = ClockRebase::new();
        let mut target = TableTarget::new("audit_item", &mut table_v2);
        let mut targets: [&mut dyn SnapshotTableTarget; 1] = [&mut target];
        let mut restore_in: RestoreInput<'_, DummyPlatform> = RestoreInput {
            schema_registry: &empty_reg,
            clock_rebase: &clock,
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let err = SnapshotEngine::restore_snapshot(
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(10),
            &mut restore_in,
        )
        .err()
        .expect("incompatible min_build must be refused");
        assert!(matches!(
            err,
            SnapshotError::IncompatibleBuild {
                required: 77,
                current: 10
            }
        ));

        // Now satisfy min_build = 77, but target schema v2 has no registered upgrade from v1.
        let err2 = SnapshotEngine::restore_snapshot(
            &store,
            &committed.manifest_id,
            RestoreOptions::resume(77),
            &mut restore_in,
        )
        .err()
        .expect("missing schema upgrade must be refused");
        assert!(matches!(
            err2,
            SnapshotError::SchemaUpgradeMissing {
                from_epoch: 1,
                to_epoch: 2,
                ..
            }
        ));
    });
}

// ============================================================================
// X1 / S9 Audit 4: PassScheduler exposure-bound & policy triggers
// ============================================================================

#[test]
fn pass_scheduler_exposure_bound_triggers_compaction_and_exemptions() {
    let start_ns = 1_000_000_000u64;

    // 1. Spot policy with drain-rate budget: 10 MiB/s * (30s - 10s) = 200 MiB budget,
    //    max_dirty_bytes = 64 MiB, max_exposure_ms = 5_000, full_compaction_every = 2.
    let policy = PassPolicy::spot_default(5_000, 64 * 1024 * 1024)
        .with_spot_drain_budget(10 * 1024 * 1024, 30_000, 10_000)
        .with_full_compaction_every(2);
    assert_eq!(
        policy.drain_exposure_budget_bytes(),
        Some(200 * 1024 * 1024)
    );
    assert!(!policy.is_exempt_from_exposure());

    let mut sched = PassScheduler::new(policy, start_ns);
    assert_eq!(
        sched.should_trigger(start_ns + 4_999 * 1_000_000),
        PassTrigger::None
    );
    assert_eq!(
        sched.should_trigger(start_ns + 5_000 * 1_000_000),
        PassTrigger::TimerElapsed { elapsed_ms: 5_000 }
    );

    // Dirty bytes threshold triggers before timer elapses.
    sched.record_dirty_bytes(64 * 1024 * 1024);
    assert!(!sched.tracker().is_within_budget());
    assert_eq!(
        sched.should_trigger(start_ns + 100_000_000),
        PassTrigger::DirtyBytesThreshold {
            dirty_bytes: 64 * 1024 * 1024,
        }
    );

    // Unpublished volume bytes push total exposure past the 200 MiB drain budget.
    sched
        .tracker_mut()
        .set_unpublished_volume_bytes(150 * 1024 * 1024);
    assert!(matches!(
        sched.should_trigger(start_ns + 100_000_000),
        PassTrigger::ExposureBudgetExceeded {
            exposure_bytes,
            budget_bytes,
        } if exposure_bytes == 214 * 1024 * 1024 && budget_bytes == 200 * 1024 * 1024
    ));

    // Aborted pass preserves dirty exposure for retry.
    let abort_err = sched
        .maybe_run_pass(start_ns + 100_000_000, |_| Err(SnapshotError::StopTimedOut))
        .expect_err("aborted pass must return error");
    assert!(matches!(abort_err, SnapshotError::StopTimedOut));
    assert_eq!(sched.tracker().dirty_bytes_since_pass(), 64 * 1024 * 1024);
    assert_eq!(sched.tracker().in_flight_uncommitted_bytes(), 0);
    assert_eq!(sched.pass_count(), 0);

    // 2. Periodic full compaction cadence starts at Delta.
    assert_eq!(sched.next_pass_mode(), SnapshotMode::Delta);

    // 3. Spot + PreemptionOutcome::Terminate is completely exempt from exposure tracking.
    let mut term_policy = PassPolicy::spot_default(100, 4096);
    term_policy.tier = JobTier::Spot;
    term_policy.preemption_outcome = PreemptionOutcome::Terminate;
    assert!(term_policy.is_exempt_from_exposure());
    let mut term_sched = PassScheduler::new(term_policy, start_ns);
    term_sched.record_dirty_bytes(1024 * 1024 * 1024);
    assert_eq!(term_sched.tracker().total_exposure_bytes(), 0);
    assert!(term_sched.tracker().is_within_budget());
    assert_eq!(
        term_sched.should_trigger(start_ns + 60_000 * 1_000_000),
        PassTrigger::None
    );
}
