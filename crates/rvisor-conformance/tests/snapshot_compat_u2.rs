#![forbid(unsafe_code)]

//! M8 Package U2 — Snapshot Format Compatibility Corpus & Live Restore-on-HEAD
//! Conformance Suite (`rvisor-conformance`).
//!
//! Verifies backward compatibility and corruption/version rejection across:
//! - Committed golden `RVSM` `SnapshotManifest` wire fixtures (v1 no-tasks,
//!   v1 with-tasks rejection, v2 live task + inline `parent_manifest` GC
//!   independence per Issue #100, v3 image-root manifest + pre-v3/validation
//!   rejection, v99 future version rejection).
//! - Deterministic `table_schema_digest` stability, `TableImageIndex`
//!   `IndexEnvelope::refs` GC-rooting, and multi-hop `SchemaRegistry` upgrades
//!   (`v1 -> v2 -> v3`) preserving `ColumnUpgradePlan::DirectFromSource`.
//! - Live `rvisor-warden` snapshot capture -> on-disk manifest verification ->
//!   fresh-process restore-on-HEAD -> mutated-version restore rejection.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, ObjectKind, RegionId, init_host};
use rvisor_kernel_table::{
    ColumnDescriptor, ColumnKind, ColumnSpec, ColumnUpgradePlan, Handle, PersistError,
    QuiescenceDomain, Table, TableConfig, TableSchemaDescriptor,
};
use rvisor_kernel_task::{
    PlainSigAction, ProcessSnapshotState, QueuedSigInfo, RLIM_NLIMITS, RLimit, RestartRecord,
    TASK_COMM_LEN, TaskFpState, TaskGeneralRegs, TaskPrivateState,
};
use rvisor_protocol::{BlobClass, BlobTag, HashAlgorithm, HostArch, JobId};
use rvisor_warden_snapshot::extent_tree::OBJECT_NS_IMAGE_FILE;
use rvisor_warden_snapshot::{
    CapturedTaskState, FileContentDesc, FsRootRef, MIN_SNAPSHOT_MANIFEST_VERSION, MemorySpaceDesc,
    MigrationRowView, MultiHopSchemaStep, RVIM_FS_KIND, SNAPSHOT_MANIFEST_MAGIC,
    SNAPSHOT_MANIFEST_VERSION, SavedClocks, SchemaRegistry, SnapshotError, SnapshotManifest,
    SnapshotMode, SnapshotParts, TableImageIndex, TableImageRef, TablePersistMode, VmaSnapshotDesc,
    table_schema_digest,
};

// ---------------------------------------------------------------------------
// Shared test helpers (fresh PID+counter temp dirs, deterministic fixtures)
// ---------------------------------------------------------------------------

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("snapshot_corpus")
}

fn regen_enabled() -> bool {
    std::env::var_os("RVISOR_REGEN_SNAPSHOT_CORPUS").is_some()
}

fn det_blob(class: BlobClass, seed: u8) -> BlobId {
    let mut digest = [0u8; 32];
    for (i, b) in digest.iter_mut().enumerate() {
        *b = seed.wrapping_add((i as u8).wrapping_mul(13));
    }
    BlobId::new(BlobTag::new(HashAlgorithm::Sha256Leaf, class), digest)
}

fn expected_v1_no_tasks_manifest() -> SnapshotManifest {
    SnapshotManifest {
        format_version: MIN_SNAPSHOT_MANIFEST_VERSION,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::X86_64,
        job_id: JobId::new(1001, 42),
        parts: SnapshotParts::FS_AND_MEMORY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 77,
        parent_manifest: None,
        sandbox_epoch: 3,
        saved_clocks: SavedClocks {
            monotonic_ns: 1_234_567_890,
            realtime_ns: 1_700_000_000_000_000_000,
            boottime_ns: 1_234_567_890,
        },
        table_entries: vec![TableImageRef {
            table_name: "u2_compat_table".into(),
            kind_id: 7,
            schema_version: 1,
            schema_digest: GOLDEN_SCHEMA_DIGEST_V1,
            persist_mode: TablePersistMode::Full,
            image_blob: det_blob(BlobClass::Index, 0x11),
        }],
        memory_tree_root: Some(det_blob(BlobClass::Index, 0x22)),
        memory_spaces: vec![MemorySpaceDesc {
            object_id: 1,
            brk_start: 0x0060_0000,
            brk_current: 0x0060_4000,
            vmas: vec![VmaSnapshotDesc {
                start: 0x0040_0000,
                len: 0x0000_2000,
                prot: 0x5,
                kind: 1,
                flags: 0x2,
                file_object_id: None,
                file_offset: 0,
            }],
        }],
        file_contents: vec![FileContentDesc {
            object_id: 10,
            size: 4096,
        }],
        fs_roots: vec![FsRootRef {
            mount_path: "/".into(),
            fs_kind: "extentfs".into(),
            root_blob: det_blob(BlobClass::Index, 0x33),
            lease_epoch: 0,
        }],
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    }
}

fn expected_v2_live_task_manifest() -> SnapshotManifest {
    let mut general_regs = TaskGeneralRegs {
        x: [0u64; 31],
        sp: 0x7fff_ff00_0ff0,
        pc: 0x0040_1080,
        pstate: 0x0000_0246,
        tpidr_el0: 0x0070_0000,
        orig_x0: 35,
    };
    general_regs.x[0] = 0x1122_3344_5566_7788;
    general_regs.x[1] = 0xCAFE_BABE_DEAD_BEEF;
    general_regs.x[14] = 0x0123_4567_89AB_CDEF;

    let mut fp_state = TaskFpState {
        vregs: [[0u64; 2]; 32],
        fpsr: 0x0000_1F80,
        fpcr: 0x0000_037F,
        reserved: [0, 0],
    };
    fp_state.vregs[0] = [0x1011_1213_1415_1617, 0x1819_1A1B_1C1D_1E1F];
    fp_state.vregs[7] = [0x7071_7273_7475_7677, 0x7879_7A7B_7C7D_7E7F];

    let restart_record = RestartRecord {
        pinned_fd0: Handle::from_raw_parts(3, 1),
        pinned_fd1: Handle::from_raw_parts(0, 0),
        pinned_wait_queue: Handle::from_raw_parts(5, 1),
        pinned_aux: 0x42,
        bytes_transferred: 0,
        deadline_nanos: 9_876_543_210,
        syscall_nr: 35,
        saved_sigmask: 1 << 9,
        args: [0x7fff_0000, 0, 0, 0, 0, 0],
        clock_id: 1,
        flags: 0,
        restart_kind: 1,
        phase: 0,
    };

    let mut private_state = TaskPrivateState::initial();
    private_state.clear_child_tid = 0x0070_0100;
    private_state.sigaltstack_sp = 0x1000_0000;
    private_state.sigaltstack_size = 0x8000;
    private_state.blocked_mask = 1 << 9;
    private_state.saved_sigmask = 0;
    private_state.sigaltstack_flags = 0;
    private_state.has_saved_sigmask = 0;

    let mut limits = [RLimit::default(); RLIM_NLIMITS];
    limits[7] = RLimit {
        cur: 4096,
        max: 4096,
    };
    let mut comm = [0u8; TASK_COMM_LEN];
    comm[..8].copy_from_slice(b"u2-guest");

    let mut pending_fields = [0u8; 112];
    pending_fields[0] = 0x5A;
    let process = ProcessSnapshotState {
        actions: vec![(
            15,
            PlainSigAction {
                handler: 0x0040_1200,
                flags: 0x0C00_0000,
                restorer: 0x0040_1280,
                mask: 0,
            },
        )],
        task_pending: vec![QueuedSigInfo {
            signo: 10,
            errno: 0,
            code: 0,
            _pad: 0,
            fields: pending_fields,
        }],
        group_pending: Vec::new(),
        limits,
        dumpable: 1,
        comm,
        pdeathsig: 0,
        child_subreaper: false,
        next_tid: 2,
    };

    SnapshotManifest {
        format_version: 2,
        schema_epoch: 2,
        min_build: 1,
        arch: HostArch::X86_64,
        job_id: JobId::new(2002, 99),
        parts: SnapshotParts::FS_AND_MEMORY,
        mode: SnapshotMode::Delta,
        durable: true,
        family_id: 88,
        parent_manifest: Some(det_blob(BlobClass::Index, 0xAA)),
        sandbox_epoch: 5,
        saved_clocks: SavedClocks {
            monotonic_ns: 2_345_678_901,
            realtime_ns: 1_700_000_005_000_000_000,
            boottime_ns: 2_345_678_901,
        },
        table_entries: vec![TableImageRef {
            table_name: "u2_compat_table".into(),
            kind_id: 7,
            schema_version: 2,
            schema_digest: GOLDEN_SCHEMA_DIGEST_V2,
            persist_mode: TablePersistMode::Delta,
            image_blob: det_blob(BlobClass::Index, 0x44),
        }],
        memory_tree_root: Some(det_blob(BlobClass::Index, 0x55)),
        memory_spaces: vec![MemorySpaceDesc {
            object_id: 1,
            brk_start: 0x0060_0000,
            brk_current: 0x0060_8000,
            vmas: vec![VmaSnapshotDesc {
                start: 0x0040_0000,
                len: 0x0000_4000,
                prot: 0x5,
                kind: 1,
                flags: 0x2,
                file_object_id: None,
                file_offset: 0,
            }],
        }],
        file_contents: Vec::new(),
        fs_roots: vec![FsRootRef {
            mount_path: "/".into(),
            fs_kind: "extentfs".into(),
            root_blob: det_blob(BlobClass::Index, 0x66),
            lease_epoch: 4,
        }],
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: vec![CapturedTaskState {
            tid: 1,
            tgid: 1,
            address_space_object_id: 1,
            general_regs,
            fp_state,
            fp_ext: None,
            restart_record,
            private_state,
            process,
        }],
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    }
}

const V3_IMAGE_FILE_INODE: u32 = 42;
const V3_IMAGE_FILE_OBJECT_ID: u64 = OBJECT_NS_IMAGE_FILE | (V3_IMAGE_FILE_INODE as u64);

fn expected_v3_image_root_manifest() -> SnapshotManifest {
    let mut general_regs = TaskGeneralRegs {
        x: [0u64; 31],
        sp: 0x7fff_ff00_1ff0,
        pc: 0x0040_2040,
        pstate: 0x0000_0246,
        tpidr_el0: 0x0070_2000,
        orig_x0: 0,
    };
    general_regs.x[0] = 0x2233_4455_6677_8899;
    general_regs.x[1] = 0xDEAD_BEEF_CAFE_BABE;

    let mut fp_state = TaskFpState {
        vregs: [[0u64; 2]; 32],
        fpsr: 0x0000_1F80,
        fpcr: 0x0000_037F,
        reserved: [0, 0],
    };
    fp_state.vregs[0] = [0x2021_2223_2425_2627, 0x2829_2A2B_2C2D_2E2F];

    let restart_record = RestartRecord {
        pinned_fd0: Handle::from_raw_parts(4, 1),
        pinned_fd1: Handle::from_raw_parts(0, 0),
        pinned_wait_queue: Handle::from_raw_parts(6, 1),
        pinned_aux: 0x43,
        bytes_transferred: 0,
        deadline_nanos: 10_987_654_321,
        syscall_nr: 35,
        saved_sigmask: 1 << 9,
        args: [0x7fff_1000, 0, 0, 0, 0, 0],
        clock_id: 1,
        flags: 0,
        restart_kind: 1,
        phase: 0,
    };

    let mut private_state = TaskPrivateState::initial();
    private_state.clear_child_tid = 0x0070_2100;
    private_state.sigaltstack_sp = 0x1000_0000;
    private_state.sigaltstack_size = 0x8000;
    private_state.blocked_mask = 1 << 9;

    let mut limits = [RLimit::default(); RLIM_NLIMITS];
    limits[7] = RLimit {
        cur: 4096,
        max: 4096,
    };
    let mut comm = [0u8; TASK_COMM_LEN];
    comm[..8].copy_from_slice(b"u2-image");

    let mut pending_fields = [0u8; 112];
    pending_fields[0] = 0xA5;
    let process = ProcessSnapshotState {
        actions: vec![(
            15,
            PlainSigAction {
                handler: 0x0040_2200,
                flags: 0x0C00_0000,
                restorer: 0x0040_2280,
                mask: 0,
            },
        )],
        task_pending: vec![QueuedSigInfo {
            signo: 10,
            errno: 0,
            code: 0,
            _pad: 0,
            fields: pending_fields,
        }],
        group_pending: Vec::new(),
        limits,
        dumpable: 1,
        comm,
        pdeathsig: 0,
        child_subreaper: false,
        next_tid: 2,
    };

    SnapshotManifest {
        format_version: 3,
        schema_epoch: 3,
        min_build: 1,
        arch: HostArch::X86_64,
        job_id: JobId::new(3003, 107),
        parts: SnapshotParts::FS_AND_MEMORY,
        mode: SnapshotMode::Delta,
        durable: true,
        family_id: 99,
        parent_manifest: Some(det_blob(BlobClass::Index, 0xBB)),
        sandbox_epoch: 7,
        saved_clocks: SavedClocks {
            monotonic_ns: 3_456_789_012,
            realtime_ns: 1_700_000_010_000_000_000,
            boottime_ns: 3_456_789_012,
        },
        table_entries: vec![TableImageRef {
            table_name: "u2_compat_table".into(),
            kind_id: 7,
            schema_version: 3,
            schema_digest: GOLDEN_SCHEMA_DIGEST_V3,
            persist_mode: TablePersistMode::Delta,
            image_blob: det_blob(BlobClass::Index, 0x77),
        }],
        memory_tree_root: Some(det_blob(BlobClass::Index, 0x88)),
        memory_spaces: vec![MemorySpaceDesc {
            object_id: 1,
            brk_start: 0x0060_0000,
            brk_current: 0x0060_8000,
            vmas: vec![
                VmaSnapshotDesc {
                    start: 0x0040_0000,
                    len: 0x0000_4000,
                    prot: 0x5,
                    kind: 6,
                    flags: 0x41,
                    file_object_id: Some(V3_IMAGE_FILE_OBJECT_ID),
                    file_offset: 0,
                },
                VmaSnapshotDesc {
                    start: 0x0070_0000,
                    len: 0x0000_2000,
                    prot: 0x3,
                    kind: 1,
                    flags: 0x5,
                    file_object_id: None,
                    file_offset: 0,
                },
            ],
        }],
        file_contents: Vec::new(),
        fs_roots: vec![FsRootRef {
            mount_path: "/".into(),
            fs_kind: RVIM_FS_KIND.into(),
            root_blob: det_blob(BlobClass::Index, 0x99),
            lease_epoch: 0,
        }],
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: vec![CapturedTaskState {
            tid: 1,
            tgid: 1,
            address_space_object_id: 1,
            general_regs,
            fp_state,
            fp_ext: None,
            restart_record,
            private_state,
            process,
        }],
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    }
}

/// Replace an exact byte sequence that appears once in `base.payload` with a
/// same-length replacement and re-encode the `IndexEnvelope`.
fn patch_rvsm_payload_once(base: &IndexEnvelope, needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    assert_eq!(needle.len(), replacement.len());
    let matches: Vec<usize> = base
        .payload
        .windows(needle.len())
        .enumerate()
        .filter_map(|(i, w)| (w == needle).then_some(i))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one match for needle in RVSM payload, found {}",
        matches.len()
    );
    let mut payload = base.payload.clone();
    let pos = matches[0];
    payload[pos..pos + replacement.len()].copy_from_slice(replacement);
    IndexEnvelope::new(IndexKind::Manifest, base.refs.clone(), payload)
        .encode()
        .expect("encode patched IndexEnvelope")
}

/// Patch the 2-byte little-endian `format_version` (bytes `4..6`) and optional
/// `flags` (bytes `6..8`) inside an `IndexEnvelope` whose payload starts with `"RVSM"`.
fn patch_rvsm_header(
    base: &IndexEnvelope,
    new_version: u16,
    extra_flags: u16,
    trailing: &[u8],
) -> Vec<u8> {
    let mut payload = base.payload.clone();
    assert_eq!(&payload[0..4], &SNAPSHOT_MANIFEST_MAGIC);
    payload[4..6].copy_from_slice(&new_version.to_le_bytes());
    let orig_flags = u16::from_le_bytes([payload[6], payload[7]]);
    payload[6..8].copy_from_slice(&(orig_flags | extra_flags).to_le_bytes());
    payload.extend_from_slice(trailing);
    let env = IndexEnvelope::new(IndexKind::Manifest, base.refs.clone(), payload);
    env.encode().expect("encode patched IndexEnvelope")
}

fn load_or_regen_fixture(name: &str, build_bytes: impl FnOnce() -> Vec<u8>) -> Vec<u8> {
    let path = corpus_dir().join(name);
    if regen_enabled() {
        let bytes = build_bytes();
        fs::create_dir_all(corpus_dir()).expect("create snapshot_corpus dir");
        fs::write(&path, &bytes).expect("write regenerated golden fixture");
        return bytes;
    }
    fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "missing committed golden snapshot fixture {}: {e}",
            path.display()
        )
    })
}

fn store_raw_manifest_envelope(store: &LocalDirStore, raw: &[u8]) -> BlobId {
    let env = IndexEnvelope::decode(raw).expect("decode committed IndexEnvelope");
    assert_eq!(env.kind, IndexKind::Manifest);
    let (id, _) = store.put_index(&env).expect("put_index into LocalDirStore");
    id
}

// ---------------------------------------------------------------------------
// Minimal Safe (`#![forbid(unsafe_code)]`) Test Host for `Table` Round-Trips
// ---------------------------------------------------------------------------

const TEST_PAGE_SIZE: usize = 4096;

#[repr(C, align(4096))]
struct AtomicPage([AtomicU8; TEST_PAGE_SIZE]);

impl AtomicPage {
    fn new_zeroed() -> Self {
        Self([const { AtomicU8::new(0) }; TEST_PAGE_SIZE])
    }
}

struct U2TableTestHost {
    next_region_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Arc<Vec<AtomicPage>>>>,
}

impl U2TableTestHost {
    fn new() -> Self {
        Self {
            next_region_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for U2TableTestHost {
    fn page_size(&self) -> usize {
        TEST_PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let page_count = len.div_ceil(TEST_PAGE_SIZE);
        let actual_len = page_count
            .checked_mul(TEST_PAGE_SIZE)
            .ok_or(HostError::OutOfMemory)?;
        let mut pages = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            pages.push(AtomicPage::new_zeroed());
        }
        let arc = Arc::new(pages);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_region_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, arc);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .map(|_| ())
            .ok_or(HostError::NotFound)
    }

    fn discard_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
    ) -> Result<(), HostError> {
        let regions = self.regions.lock().unwrap();
        let pages = regions.get(&region).ok_or(HostError::NotFound)?;
        let slice = pages
            .get(page_offset..page_offset + page_count)
            .ok_or(HostError::InvalidArgument)?;
        for byte in slice.iter().flat_map(|p| &p.0) {
            byte.store(0, Ordering::Release);
        }
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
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
        1_000_000_000
    }

    fn boottime_nanos(&self) -> u64 {
        1_000_000_000
    }

    fn realtime_nanos(&self) -> u64 {
        1_700_000_000_000_000_000
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_test_host() {
    static HOST: OnceLock<U2TableTestHost> = OnceLock::new();
    let host = HOST.get_or_init(U2TableTestHost::new);
    let _ = init_host(host);
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
struct U2CompatKind;

impl ObjectKind for U2CompatKind {
    const KIND_ID: u16 = 7;
    const NAME: &'static str = "u2_compat_table";
    const IS_COUNTED: bool = false;
}

// ---------------------------------------------------------------------------
// Golden Schema Digests & Multi-Hop Upgrade Types
// ---------------------------------------------------------------------------

// Pinned golden FNV-1a digests for `u2_schema_v1`, `u2_schema_v2`, `u2_schema_v3`.
// Any accidental change to `table_schema_digest` fails `u2_schema_digest_stability_and_multihop_upgrade`.
const GOLDEN_SCHEMA_DIGEST_V1: u64 = 0x299e_32d4_604d_759b;
const GOLDEN_SCHEMA_DIGEST_V2: u64 = 0xcd2e_970c_1229_2701;
const GOLDEN_SCHEMA_DIGEST_V3: u64 = 0x7425_e47f_7e0b_4c8d;

fn col_desc(id: u32, name: &str, elem_size: u32, schema_version: u32) -> ColumnDescriptor {
    ColumnDescriptor {
        column_id: id,
        name: name.to_owned(),
        kind: ColumnKind::Guarded,
        elem_size,
        elem_stride: elem_size,
        schema_version,
        persisted: true,
        direct_map_compatible: true,
    }
}

fn u2_schema_v1() -> TableSchemaDescriptor {
    TableSchemaDescriptor {
        kind_id: 7,
        kind_name: "u2_compat_table".to_owned(),
        schema_version: 1,
        chunk_shift: 4,
        header: ColumnDescriptor::header(1),
        columns: vec![col_desc(1, "id", 8, 1), col_desc(2, "flags", 4, 1)],
    }
}

fn u2_schema_v2() -> TableSchemaDescriptor {
    TableSchemaDescriptor {
        kind_id: 7,
        kind_name: "u2_compat_table".to_owned(),
        schema_version: 2,
        chunk_shift: 4,
        header: ColumnDescriptor::header(2),
        columns: vec![
            col_desc(1, "id", 8, 1),
            col_desc(2, "flags", 4, 1),
            col_desc(3, "scaled", 8, 2),
        ],
    }
}

fn u2_schema_v3() -> TableSchemaDescriptor {
    TableSchemaDescriptor {
        kind_id: 7,
        kind_name: "u2_compat_table".to_owned(),
        schema_version: 3,
        chunk_shift: 4,
        header: ColumnDescriptor::header(3),
        columns: vec![
            col_desc(1, "id", 8, 1),
            col_desc(2, "flags", 4, 1),
            col_desc(3, "scaled", 8, 3),
            col_desc(4, "tag", 4, 3),
        ],
    }
}

struct U2StepV1ToV2;

impl MultiHopSchemaStep for U2StepV1ToV2 {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            match col.name.as_str() {
                "id" | "flags" => {
                    let src_idx = source
                        .column_index_by_name(&col.name)
                        .expect("source column exists");
                    plans.push(ColumnUpgradePlan::DirectFromSource {
                        source_col_idx: src_idx,
                    });
                }
                "scaled" => plans.push(ColumnUpgradePlan::TransformRow),
                other => {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!("unexpected v2 column {other}"),
                    });
                }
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
        assert_eq!(target_col.name, "scaled");
        let id_bytes = source_row
            .column_bytes_by_name("id")
            .expect("id column present");
        let id = u64::from_le_bytes(id_bytes.try_into().expect("8-byte id"));
        dst.copy_from_slice(&(id.wrapping_mul(3).wrapping_add(7)).to_le_bytes());
        Ok(())
    }
}

struct U2StepV2ToV3;

impl MultiHopSchemaStep for U2StepV2ToV3 {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            match col.name.as_str() {
                "id" | "flags" => {
                    let src_idx = source
                        .column_index_by_name(&col.name)
                        .expect("source column exists");
                    plans.push(ColumnUpgradePlan::DirectFromSource {
                        source_col_idx: src_idx,
                    });
                }
                "scaled" => plans.push(ColumnUpgradePlan::TransformRow),
                "tag" => plans.push(ColumnUpgradePlan::ZeroDefault),
                other => {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!("unexpected v3 column {other}"),
                    });
                }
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
        assert_eq!(target_col.name, "scaled");
        let prev_bytes = source_row
            .column_bytes_by_name("scaled")
            .expect("scaled column present");
        let prev = u64::from_le_bytes(prev_bytes.try_into().expect("8-byte scaled"));
        dst.copy_from_slice(&(prev.wrapping_add(100)).to_le_bytes());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Corpus Compatibility Tests
// ---------------------------------------------------------------------------

#[test]
fn u2_corpus_v1_no_tasks_loads_on_head() {
    let expected = expected_v1_no_tasks_manifest();
    let raw = load_or_regen_fixture("manifest_v1_no_tasks.bin", || {
        expected.encode().expect("encode v1 no-tasks manifest")
    });

    let dir = TempDirGuard::new("rvisor-u2-v1-no-tasks");
    let store = LocalDirStore::open(dir.path()).expect("open LocalDirStore");
    let blob_id = store_raw_manifest_envelope(&store, &raw);

    let loaded = SnapshotManifest::load(&store, &blob_id)
        .expect("v1 manifest with zero live tasks must load on HEAD");
    assert_eq!(loaded.format_version, MIN_SNAPSHOT_MANIFEST_VERSION);
    assert_eq!(loaded.job_id, expected.job_id);
    assert_eq!(loaded.arch, expected.arch);
    assert_eq!(loaded.memory_tree_root, expected.memory_tree_root);
    assert_eq!(loaded.fs_roots, expected.fs_roots);
    assert!(
        loaded.live_tasks.is_empty(),
        "v1 corpus has zero live tasks"
    );
    assert_eq!(loaded, expected);
}

#[test]
fn u2_corpus_v1_with_tasks_rejected() {
    const MANIFEST_FLAG_HAS_LIVE_TASKS: u16 = 1 << 1;
    let raw = load_or_regen_fixture("manifest_v1_with_tasks.bin", || {
        let base = expected_v1_no_tasks_manifest()
            .to_envelope()
            .expect("encode base v1 envelope");
        // Claim 1 live task in a v1 manifest (pre-v2 lacked ProcessSnapshotState).
        patch_rvsm_header(
            &base,
            MIN_SNAPSHOT_MANIFEST_VERSION,
            MANIFEST_FLAG_HAS_LIVE_TASKS,
            &1u32.to_le_bytes(),
        )
    });

    let dir = TempDirGuard::new("rvisor-u2-v1-with-tasks");
    let store = LocalDirStore::open(dir.path()).expect("open LocalDirStore");
    let blob_id = store_raw_manifest_envelope(&store, &raw);

    let err = SnapshotManifest::load(&store, &blob_id)
        .expect_err("v1 manifest claiming live tasks MUST be rejected on HEAD");
    match err {
        SnapshotError::InvalidManifest(msg) => {
            assert!(
                msg.contains("version 1") && msg.contains("signal"),
                "expected explicit v1 signal-state rejection, got: {msg}"
            );
        }
        other => panic!("expected SnapshotError::InvalidManifest, got {other:?}"),
    }
}

#[test]
fn u2_corpus_v2_live_task_loads_and_roundtrips_with_inline_parent() {
    let expected = expected_v2_live_task_manifest();
    let raw = load_or_regen_fixture("manifest_v2_live_task.bin", || {
        expected.encode().expect("encode v2 live-task manifest")
    });

    let dir = TempDirGuard::new("rvisor-u2-v2-live-task");
    let store = LocalDirStore::open(dir.path()).expect("open LocalDirStore");
    let blob_id = store_raw_manifest_envelope(&store, &raw);

    // Verify Issue #100 GC independence: parent_manifest is inline and NEVER in IndexEnvelope::refs.
    let env = store.get_index(&blob_id).expect("get_index v2 manifest");
    assert_eq!(&env.payload[0..4], &SNAPSHOT_MANIFEST_MAGIC);
    let parent_id = expected
        .parent_manifest
        .expect("v2 corpus has inline parent_manifest");
    assert!(
        !env.refs.contains(&parent_id),
        "parent_manifest {parent_id:?} must NOT appear in IndexEnvelope::refs (Issue #100)"
    );
    assert!(
        env.refs
            .contains(&expected.memory_tree_root.expect("memory_tree_root")),
        "memory_tree_root must be GC-rooted in IndexEnvelope::refs"
    );
    assert!(
        env.refs.contains(&expected.fs_roots[0].root_blob),
        "fs_root.root_blob must be GC-rooted in IndexEnvelope::refs"
    );

    // Decode via SnapshotManifest::load and verify live task registers + ProcessSnapshotState.
    let loaded =
        SnapshotManifest::load(&store, &blob_id).expect("v2 live-task manifest must load on HEAD");
    assert_eq!(loaded, expected);
    assert_eq!(loaded.format_version, 2);
    assert_eq!(loaded.parent_manifest, Some(parent_id));
    assert_eq!(loaded.live_tasks.len(), 1);
    let task = &loaded.live_tasks[0];
    assert_eq!(task.general_regs.x[0], 0x1122_3344_5566_7788);
    assert_eq!(task.general_regs.pc, 0x0040_1080);
    assert_eq!(task.process.actions.len(), 1);
    assert_eq!(task.process.actions[0].0, 15);
    assert_eq!(task.process.task_pending.len(), 1);
    assert_eq!(task.process.task_pending[0].signo, 10);
    assert_eq!(task.process.limits[7].cur, 4096);

    // Re-encode via SnapshotManifest::commit and assert semantic + exact wire equality.
    let (re_id, _) = loaded.commit(&store).expect("re-commit v2 manifest");
    assert_eq!(re_id, blob_id, "re-committed manifest BlobId must match");
    let re_wire = loaded.encode().expect("re-encode v2 manifest");
    assert_eq!(re_wire, raw, "re-encoded v2 manifest wire bytes must match");
    let reloaded = SnapshotManifest::load(&store, &re_id).expect("reload re-committed manifest");
    assert_eq!(reloaded, loaded);
}

#[test]
fn u2_corpus_v3_image_root_loads_and_roundtrips_with_inline_parent() {
    let expected = expected_v3_image_root_manifest();
    let raw = load_or_regen_fixture("manifest_v3_image_root.bin", || {
        expected.encode().expect("encode v3 image-root manifest")
    });

    let dir = TempDirGuard::new("rvisor-u2-v3-image-root");
    let store = LocalDirStore::open(dir.path()).expect("open LocalDirStore");
    let blob_id = store_raw_manifest_envelope(&store, &raw);

    // Verify RVSM header and Issue #100 GC independence: parent_manifest is inline
    // and NEVER in IndexEnvelope::refs, while memory_tree_root, table image, and
    // RVIM fs root are GC-rooted in IndexEnvelope::refs.
    let env = store.get_index(&blob_id).expect("get_index v3 manifest");
    assert_eq!(&env.payload[0..4], &SNAPSHOT_MANIFEST_MAGIC);
    let wire_ver = u16::from_le_bytes([env.payload[4], env.payload[5]]);
    assert_eq!(wire_ver, 3);
    let parent_id = expected
        .parent_manifest
        .expect("v3 corpus has inline parent_manifest");
    assert!(
        !env.refs.contains(&parent_id),
        "parent_manifest {parent_id:?} must NOT appear in IndexEnvelope::refs (Issue #100)"
    );
    assert!(
        env.refs
            .contains(&expected.memory_tree_root.expect("memory_tree_root")),
        "memory_tree_root must be GC-rooted in IndexEnvelope::refs"
    );
    assert!(
        env.refs.contains(&expected.table_entries[0].image_blob),
        "table_entries[0].image_blob must be GC-rooted in IndexEnvelope::refs"
    );
    assert!(
        env.refs.contains(&expected.fs_roots[0].root_blob),
        "RVIM fs_root.root_blob must be GC-rooted in IndexEnvelope::refs"
    );
    assert_eq!(
        env.refs.len(),
        3,
        "v3 fixture refs should contain exactly memory_tree_root, table image, and RVIM root"
    );

    // Decode via SnapshotManifest::load and verify exact manifest equality.
    let loaded =
        SnapshotManifest::load(&store, &blob_id).expect("v3 image-root manifest must load on HEAD");
    assert_eq!(loaded, expected);
    assert_eq!(loaded.format_version, 3);
    assert_eq!(loaded.parent_manifest, Some(parent_id));
    assert_eq!(loaded.fs_roots.len(), 1);
    assert_eq!(loaded.fs_roots[0].fs_kind, RVIM_FS_KIND);
    assert_eq!(
        loaded.memory_spaces[0].vmas[0].file_object_id,
        Some(V3_IMAGE_FILE_OBJECT_ID)
    );
    assert_eq!(loaded.live_tasks.len(), 1);
    assert_eq!(loaded.live_tasks[0].general_regs.pc, 0x0040_2040);

    // Re-encode via SnapshotManifest::commit and SnapshotManifest::encode and assert
    // exact BlobId and byte-identical wire equality.
    let (re_id, _) = loaded.commit(&store).expect("re-commit v3 manifest");
    assert_eq!(re_id, blob_id, "re-committed manifest BlobId must match");
    let re_wire = loaded.encode().expect("re-encode v3 manifest");
    assert_eq!(re_wire, raw, "re-encoded v3 manifest wire bytes must match");
    let reloaded = SnapshotManifest::load(&store, &re_id).expect("reload re-committed manifest");
    assert_eq!(reloaded, loaded);
}

#[test]
fn u2_corpus_v3_downgraded_to_v2_or_v1_rejected() {
    let raw_v3 = fs::read(corpus_dir().join("manifest_v3_image_root.bin"))
        .expect("read committed manifest_v3_image_root.bin");
    let env_v3 = IndexEnvelope::decode(&raw_v3).expect("decode v3 IndexEnvelope");

    // 1. Presenting the exact committed v3 image-root payload under version 2 must be
    //    refused so image-file VMAs cannot be misread under pre-v3 semantics.
    let raw_v2 = patch_rvsm_header(&env_v3, 2, 0, &[]);
    let err_decode = SnapshotManifest::decode(&raw_v2)
        .expect_err("image-file VMA presented under version 2 must be rejected");
    assert!(
        matches!(
            &err_decode,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "expected image-root validation error for downgraded v2 payload, got {err_decode:?}"
    );

    let dir = TempDirGuard::new("rvisor-u2-v3-downgraded-v2");
    let store = LocalDirStore::open(dir.path()).expect("open LocalDirStore");
    let id_v2 = store_raw_manifest_envelope(&store, &raw_v2);
    let err_load = SnapshotManifest::load(&store, &id_v2)
        .expect_err("loading downgraded v2 image-root manifest from store must fail");
    assert!(
        matches!(
            &err_load,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "expected image-root validation error on store load, got {err_load:?}"
    );

    // 2. Version 1 with zero live tasks (so the v1 live-task check does not fire first)
    //    and an image-file VMA must also be refused by the pre-v3 image-file rule.
    let mut no_tasks_v3 = expected_v3_image_root_manifest();
    no_tasks_v3.live_tasks.clear();
    let no_tasks_env = no_tasks_v3
        .to_envelope()
        .expect("encode v3 no-tasks image-root envelope");
    let raw_v1 = patch_rvsm_header(&no_tasks_env, MIN_SNAPSHOT_MANIFEST_VERSION, 0, &[]);
    let err_v1 = SnapshotManifest::decode(&raw_v1)
        .expect_err("image-file VMA presented under version 1 must be rejected");
    assert!(
        matches!(
            &err_v1,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "expected image-root validation error for downgraded v1 payload, got {err_v1:?}"
    );
}

#[test]
fn u2_corpus_v3_image_file_without_rvim_root_rejected() {
    // 1. Struct validation & encode refuse a v3 manifest with an image-file VMA
    //    when fs_roots is empty or contains only a non-RVIM filesystem kind.
    let mut empty_roots = expected_v3_image_root_manifest();
    empty_roots.fs_roots.clear();
    let err_empty = empty_roots
        .validate()
        .expect_err("v3 image-file VMA with empty fs_roots must fail validate()");
    assert!(
        matches!(
            &err_empty,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "unexpected error for empty fs_roots: {err_empty:?}"
    );
    assert!(empty_roots.encode().is_err());

    let mut wrong_kind = expected_v3_image_root_manifest();
    wrong_kind.fs_roots[0].fs_kind = "extentfs".into();
    let err_kind = wrong_kind
        .validate()
        .expect_err("v3 image-file VMA without RVIM_FS_KIND root must fail validate()");
    assert!(
        matches!(
            &err_kind,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "unexpected error for non-RVIM fs_kind: {err_kind:?}"
    );
    assert!(wrong_kind.encode().is_err());

    // 2. Wire decode path: replacing "image_rvim" with a same-length non-RVIM kind
    //    in the committed v3 fixture envelope must be refused on decode.
    let raw_v3 = fs::read(corpus_dir().join("manifest_v3_image_root.bin"))
        .expect("read committed manifest_v3_image_root.bin");
    let env_v3 = IndexEnvelope::decode(&raw_v3).expect("decode v3 IndexEnvelope");
    let raw_wrong_kind = patch_rvsm_payload_once(&env_v3, RVIM_FS_KIND.as_bytes(), b"extentfs__");
    let err_decode = SnapshotManifest::decode(&raw_wrong_kind)
        .expect_err("v3 wire payload with image-file VMA and non-RVIM root must be rejected");
    assert!(
        matches!(
            &err_decode,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "unexpected decode error for non-RVIM root: {err_decode:?}"
    );
}

#[test]
fn u2_corpus_v3_invalid_image_inodes_rejected() {
    let raw_v3 = fs::read(corpus_dir().join("manifest_v3_image_root.bin"))
        .expect("read committed manifest_v3_image_root.bin");
    let env_v3 = IndexEnvelope::decode(&raw_v3).expect("decode v3 IndexEnvelope");
    let orig_oid_bytes = V3_IMAGE_FILE_OBJECT_ID.to_le_bytes();

    // 1. Zero inode (`OBJECT_NS_IMAGE_FILE | 0`) is invalid even under v3 + RVIM root.
    let zero_ino_oid = OBJECT_NS_IMAGE_FILE;
    let mut zero_manifest = expected_v3_image_root_manifest();
    zero_manifest.memory_spaces[0].vmas[0].file_object_id = Some(zero_ino_oid);
    let err_zero_struct = zero_manifest
        .validate()
        .expect_err("image-file VMA with inode 0 must fail validate()");
    assert!(
        matches!(
            &err_zero_struct,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "unexpected struct error for inode 0: {err_zero_struct:?}"
    );
    let raw_zero_ino =
        patch_rvsm_payload_once(&env_v3, &orig_oid_bytes, &zero_ino_oid.to_le_bytes());
    let err_zero_decode = SnapshotManifest::decode(&raw_zero_ino)
        .expect_err("wire payload with image-file inode 0 must be rejected");
    assert!(
        matches!(
            &err_zero_decode,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "unexpected decode error for inode 0: {err_zero_decode:?}"
    );

    // 2. Inode exceeding u32::MAX (`OBJECT_NS_IMAGE_FILE | (1 << 32)`) is invalid.
    let overflow_ino_oid = OBJECT_NS_IMAGE_FILE | (u64::from(u32::MAX) + 1);
    let mut overflow_manifest = expected_v3_image_root_manifest();
    overflow_manifest.memory_spaces[0].vmas[0].file_object_id = Some(overflow_ino_oid);
    let err_overflow_struct = overflow_manifest
        .validate()
        .expect_err("image-file VMA with inode > u32::MAX must fail validate()");
    assert!(
        matches!(
            &err_overflow_struct,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "unexpected struct error for inode > u32::MAX: {err_overflow_struct:?}"
    );
    let raw_overflow_ino =
        patch_rvsm_payload_once(&env_v3, &orig_oid_bytes, &overflow_ino_oid.to_le_bytes());
    let err_overflow_decode = SnapshotManifest::decode(&raw_overflow_ino)
        .expect_err("wire payload with image-file inode > u32::MAX must be rejected");
    assert!(
        matches!(
            &err_overflow_decode,
            SnapshotError::InvalidManifest(msg)
                if msg.contains("invalid image inode reference or missing image root")
        ),
        "unexpected decode error for inode > u32::MAX: {err_overflow_decode:?}"
    );

    // 3. Boundary maximum valid u32 inode (`OBJECT_NS_IMAGE_FILE | u32::MAX`) round-trips cleanly.
    let mut max_ino_manifest = expected_v3_image_root_manifest();
    max_ino_manifest.memory_spaces[0].vmas[0].file_object_id =
        Some(OBJECT_NS_IMAGE_FILE | u64::from(u32::MAX));
    let wire_max = max_ino_manifest
        .encode()
        .expect("v3 manifest with max u32 image inode must encode");
    let decoded_max = SnapshotManifest::decode(&wire_max)
        .expect("v3 manifest with max u32 image inode must decode");
    assert_eq!(decoded_max, max_ino_manifest);
}

#[test]
fn u2_corpus_v3_version_bounds_and_optional_image_root() {
    let raw_v3 = fs::read(corpus_dir().join("manifest_v3_image_root.bin"))
        .expect("read committed manifest_v3_image_root.bin");
    let env_v3 = IndexEnvelope::decode(&raw_v3).expect("decode v3 IndexEnvelope");

    // 1. Version 4 (`SNAPSHOT_MANIFEST_VERSION + 1`) is rejected cleanly.
    let next_ver = SNAPSHOT_MANIFEST_VERSION + 1;
    let raw_v4 = patch_rvsm_header(&env_v3, next_ver, 0, &[]);
    let err_v4 = SnapshotManifest::decode(&raw_v4)
        .expect_err("version above SNAPSHOT_MANIFEST_VERSION must be rejected");
    assert!(
        matches!(
            &err_v4,
            SnapshotError::InvalidManifest(msg)
                if msg.contains(&format!("version {next_ver}"))
        ),
        "expected InvalidManifest mentioning version {next_ver}, got {err_v4:?}"
    );

    // 2. Version 3 with no RVIM root and no image-file VMAs is valid and round-trips.
    let mut v3_no_image = expected_v2_live_task_manifest();
    v3_no_image.format_version = 3;
    let wire_no_image = v3_no_image
        .encode()
        .expect("v3 manifest without image root or image VMAs must encode");
    assert_eq!(
        SnapshotManifest::decode(&wire_no_image).expect("decode v3 non-image manifest"),
        v3_no_image
    );

    // 3. Version 3 with an RVIM root and no image-file VMAs is valid and round-trips.
    let mut v3_rvim_no_image_vma = expected_v3_image_root_manifest();
    v3_rvim_no_image_vma.memory_spaces[0].vmas.remove(0);
    let wire_rvim_only = v3_rvim_no_image_vma
        .encode()
        .expect("v3 manifest with RVIM root and anonymous VMAs only must encode");
    assert_eq!(
        SnapshotManifest::decode(&wire_rvim_only).expect("decode v3 RVIM-only manifest"),
        v3_rvim_no_image_vma
    );
}

#[test]
fn u2_corpus_future_and_zero_versions_rejected() {
    let raw_v99 = load_or_regen_fixture("manifest_v99_future.bin", || {
        let base = expected_v1_no_tasks_manifest()
            .to_envelope()
            .expect("encode base v1 envelope");
        patch_rvsm_header(&base, 99, 0, &[])
    });

    let dir = TempDirGuard::new("rvisor-u2-bad-versions");
    let store = LocalDirStore::open(dir.path()).expect("open LocalDirStore");

    // 1. Committed future wire version 99 must be rejected cleanly.
    let id_v99 = store_raw_manifest_envelope(&store, &raw_v99);
    let err_v99 = SnapshotManifest::load(&store, &id_v99)
        .expect_err("future version 99 manifest must be rejected");
    assert!(
        matches!(&err_v99, SnapshotError::InvalidManifest(msg) if msg.contains("99")),
        "expected InvalidManifest mentioning version 99, got {err_v99:?}"
    );

    // 2. Wire version 0 must be rejected cleanly.
    let base_env = expected_v1_no_tasks_manifest()
        .to_envelope()
        .expect("base envelope");
    let raw_v0 = patch_rvsm_header(&base_env, 0, 0, &[]);
    let err_v0 = SnapshotManifest::decode(&raw_v0).expect_err("version 0 must be rejected");
    assert!(
        matches!(&err_v0, SnapshotError::InvalidManifest(msg) if msg.contains("version 0")),
        "expected InvalidManifest mentioning version 0, got {err_v0:?}"
    );

    // 3. Bad magic must be rejected cleanly.
    let mut bad_payload = base_env.payload.clone();
    bad_payload[0..4].copy_from_slice(b"XXXX");
    let bad_magic_env = IndexEnvelope::new(IndexKind::Manifest, base_env.refs.clone(), bad_payload);
    let err_magic =
        SnapshotManifest::from_envelope(&bad_magic_env).expect_err("bad magic must be rejected");
    assert!(
        matches!(&err_magic, SnapshotError::InvalidManifest(msg) if msg.contains("magic")),
        "expected InvalidManifest mentioning magic, got {err_magic:?}"
    );

    // 4. Truncated payloads at multiple cut points must return Err without panicking.
    for cut in [0usize, 1, 3, 4, 6, 8, 16, 40, base_env.payload.len() - 1] {
        let trunc_env = IndexEnvelope::new(
            IndexKind::Manifest,
            base_env.refs.clone(),
            base_env.payload[..cut].to_vec(),
        );
        assert!(
            SnapshotManifest::from_envelope(&trunc_env).is_err(),
            "truncated payload of length {cut} must be rejected"
        );
    }

    // 5. Truncated IndexEnvelope bytes must return Err without panicking.
    for cut in [0usize, 1, 4, 12, raw_v99.len() / 2] {
        assert!(
            SnapshotManifest::decode(&raw_v99[..cut]).is_err(),
            "truncated envelope of length {cut} must be rejected"
        );
    }
}

#[test]
fn u2_schema_digest_stability_and_multihop_upgrade() {
    let v1 = u2_schema_v1();
    let v2 = u2_schema_v2();
    let v3 = u2_schema_v3();

    let d1 = table_schema_digest(&v1);
    let d2 = table_schema_digest(&v2);
    let d3 = table_schema_digest(&v3);

    if regen_enabled() {
        eprintln!(
            "GOLDEN_SCHEMA_DIGEST_V1 = {d1:#018x}\nGOLDEN_SCHEMA_DIGEST_V2 = {d2:#018x}\nGOLDEN_SCHEMA_DIGEST_V3 = {d3:#018x}"
        );
    } else {
        assert_eq!(
            d1, GOLDEN_SCHEMA_DIGEST_V1,
            "v1 table_schema_digest drifted! got {d1:#018x}"
        );
        assert_eq!(
            d2, GOLDEN_SCHEMA_DIGEST_V2,
            "v2 table_schema_digest drifted! got {d2:#018x}"
        );
        assert_eq!(
            d3, GOLDEN_SCHEMA_DIGEST_V3,
            "v3 table_schema_digest drifted! got {d3:#018x}"
        );
    }
    assert_ne!(d1, d2);
    assert_ne!(d2, d3);
    assert_ne!(d1, d3);

    // Build compatibility checks.
    assert!(SchemaRegistry::check_build_compat(1, 1).is_ok());
    assert!(SchemaRegistry::check_build_compat(1, 5).is_ok());
    assert!(matches!(
        SchemaRegistry::check_build_compat(5, 1),
        Err(SnapshotError::IncompatibleBuild {
            required: 5,
            current: 1
        })
    ));

    // Multi-hop v1 -> v2 -> v3 upgrade preserving unchanged columns via DirectFromSource.
    let mut reg = SchemaRegistry::new();
    reg.register_multi_hop_step(
        "u2_compat_table",
        1,
        2,
        Some(v2.clone()),
        Box::new(U2StepV1ToV2),
    );
    reg.register_multi_hop_step(
        "u2_compat_table",
        2,
        3,
        Some(v3.clone()),
        Box::new(U2StepV2ToV3),
    );

    assert!(
        reg.resolve_upgrade("u2_compat_table", 3, 3)
            .expect("same-epoch resolve")
            .is_none()
    );
    assert!(matches!(
        reg.resolve_upgrade("u2_compat_table", 1, 99),
        Err(SnapshotError::SchemaUpgradeMissing {
            from_epoch: 1,
            to_epoch: 99,
            ..
        })
    ));

    let chained = reg
        .resolve_upgrade("u2_compat_table", 1, 3)
        .expect("resolve v1 -> v2 -> v3")
        .expect("non-trivial upgrade");
    let plans = chained.plan(&v1, &v3).expect("plan v1 -> v2 -> v3");
    assert_eq!(
        plans,
        vec![
            ColumnUpgradePlan::DirectFromSource { source_col_idx: 0 },
            ColumnUpgradePlan::DirectFromSource { source_col_idx: 1 },
            ColumnUpgradePlan::TransformRow,
            ColumnUpgradePlan::ZeroDefault,
        ],
        "unchanged columns must stay DirectFromSource across multi-hop v1 -> v2 -> v3"
    );

    // Execute the full multi-hop v1 -> v2 -> v3 upgrade on a real `rvisor_kernel_table::Table`
    // so both `U2StepV1ToV2::transform_row` and `U2StepV2ToV3::transform_row` actually run.
    ensure_test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let cfg = TableConfig {
        chunk_shift: 4,
        ..TableConfig::small()
    };

    let table_v1: Table<U2CompatKind> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let lock_v1 = table_v1
        .add_named_lock_column("lock", LockLevel::ProcessTree)
        .expect("add v1 lock column");
    let col_id_v1 = table_v1
        .add_named_guarded_column::<u64>(ColumnSpec::new("id"), lock_v1.domain())
        .expect("add v1 id column");
    let col_flags_v1 = table_v1
        .add_named_guarded_column::<u32>(ColumnSpec::new("flags"), lock_v1.domain())
        .expect("add v1 flags column");

    let expected_inputs: [(u64, u32); 2] = [(10, 0x11), (42, 0x22)];
    let mut handles = Vec::with_capacity(expected_inputs.len());
    for &(id_val, flags_val) in &expected_inputs {
        let mut draft = table_v1.alloc_draft(&thread).expect("alloc v1 draft row");
        col_id_v1.init(&mut draft, id_val);
        col_flags_v1.init(&mut draft, flags_val);
        handles.push(draft.publish());
    }
    table_v1.flush_for_snapshot(&mut thread);
    let v1_snapshot = table_v1.dump_full().expect("dump_full v1 table");

    let mut table_v3: Table<U2CompatKind> = Table::with_schema_version(Arc::clone(&domain), cfg, 3);
    let lock_v3 = table_v3
        .add_named_lock_column("lock", LockLevel::ProcessTree)
        .expect("add v3 lock column");
    let col_id_v3 = table_v3
        .add_named_guarded_column::<u64>(ColumnSpec::new("id"), lock_v3.domain())
        .expect("add v3 id column");
    let col_flags_v3 = table_v3
        .add_named_guarded_column::<u32>(ColumnSpec::new("flags"), lock_v3.domain())
        .expect("add v3 flags column");
    let col_scaled_v3 = table_v3
        .add_named_guarded_column::<u64>(ColumnSpec::new("scaled"), lock_v3.domain())
        .expect("add v3 scaled column");
    let col_tag_v3 = table_v3
        .add_named_guarded_column::<u32>(ColumnSpec::new("tag"), lock_v3.domain())
        .expect("add v3 tag column");

    table_v3
        .restore_full_with_upgrade(&v1_snapshot, &[], chained.as_ref())
        .expect("restore_full_with_upgrade v1 -> v2 -> v3");

    let mut live_count = 0usize;
    table_v3.for_each_live(|_| live_count += 1);
    assert_eq!(live_count, expected_inputs.len());

    for (&h, &(id_val, flags_val)) in handles.iter().zip(expected_inputs.iter()) {
        let guard = lock_v3
            .read(&table_v3, h)
            .expect("restored handle must be live in v3 table");
        assert_eq!(
            *guard.read(&col_id_v3),
            id_val,
            "id must be preserved identically via DirectFromSource"
        );
        assert_eq!(
            *guard.read(&col_flags_v3),
            flags_val,
            "flags must be preserved identically via DirectFromSource"
        );
        assert_eq!(
            *guard.read(&col_scaled_v3),
            id_val * 3 + 7 + 100,
            "scaled must reflect both U2StepV1ToV2 and U2StepV2ToV3 transform_row steps in order"
        );
        assert_eq!(
            *guard.read(&col_tag_v3),
            0,
            "additive tag column must be zero-initialized via ZeroDefault"
        );
    }

    // Verify TableImageIndex GC-rooting (`IndexEnvelope::refs`) and base + delta round-trip.
    let dir = TempDirGuard::new("rvisor-u2-table-index");
    let store = LocalDirStore::open(dir.path()).expect("open LocalDirStore");
    let base_bytes = vec![0xABu8; 4096];
    let delta_bytes = vec![0xCDu8; 1024];

    let (base_idx, base_id, _, _) =
        TableImageIndex::store_full(&store, 2048, "u2_compat_table", 7, 1, d1, &base_bytes)
            .expect("store_full TableImageIndex");
    assert_eq!(base_idx.base_slices.len(), 2);

    let (delta_idx, delta_id, _, _) = base_idx
        .append_delta(&store, 2048, &delta_bytes)
        .expect("append_delta TableImageIndex");
    assert_eq!(delta_idx.delta_layers.len(), 1);

    let env = store
        .get_index(&delta_id)
        .expect("get_index TableImageIndex");
    assert_eq!(env.kind, IndexKind::TableImageIndex);
    for slice in delta_idx
        .base_slices
        .iter()
        .chain(delta_idx.delta_layers.iter().flatten())
    {
        assert!(
            env.refs.contains(&slice.blob_id),
            "TableImageIndex slice blob {:?} must be GC-rooted in IndexEnvelope::refs",
            slice.blob_id
        );
    }

    let loaded_base =
        TableImageIndex::load_from(&store, &base_id).expect("load_from base TableImageIndex");
    assert_eq!(
        loaded_base
            .load_base_bytes(&store)
            .expect("load base bytes"),
        base_bytes
    );

    let loaded_delta =
        TableImageIndex::load_from(&store, &delta_id).expect("load_from delta TableImageIndex");
    assert_eq!(loaded_delta, delta_idx);
    assert_eq!(
        loaded_delta
            .load_base_bytes(&store)
            .expect("load base bytes from delta index"),
        base_bytes
    );
    assert_eq!(
        loaded_delta
            .load_delta_layers(&store)
            .expect("load delta layers"),
        vec![delta_bytes]
    );
}

// ---------------------------------------------------------------------------
// Live `rvisor-warden` Capture -> Corpus Verification -> Fresh Restore-on-HEAD
// ---------------------------------------------------------------------------

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod live_warden {
    use super::*;

    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::ColdBootSpec;
    use rvisor_protocol::{
        Attempt, ExitReason, ExitRecord, FrameHeader, PlacementEpoch,
        SnapshotMode as ProtoSnapshotMode, SnapshotParts as ProtoSnapshotParts, SpawnMode,
        WardenControlMessage, WardenSnapshot, WardenStartColdBoot, WardenStartFromManifest,
        WardenTerminate,
    };

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .to_path_buf()
    }

    fn target_profile_dir() -> PathBuf {
        let exe = std::env::current_exe().expect("current_exe");
        for ancestor in exe.ancestors().skip(1) {
            if matches!(
                ancestor.file_name().and_then(|s| s.to_str()),
                Some("debug" | "release")
            ) {
                return ancestor.to_path_buf();
            }
        }
        if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
            return PathBuf::from(dir).join("debug");
        }
        workspace_root().join("target").join("debug")
    }

    fn warden_bin() -> PathBuf {
        static BUILT: OnceLock<()> = OnceLock::new();
        let profile_dir = target_profile_dir();
        let candidate = profile_dir.join("rvisor-warden");
        if !candidate.is_file() {
            BUILT.get_or_init(|| {
                if profile_dir.join("rvisor-warden").is_file() {
                    return;
                }
                let mut cmd = Command::new("cargo");
                cmd.current_dir(workspace_root())
                    .args(["build", "-p", "rvisor-warden"]);
                if profile_dir.file_name().and_then(|s| s.to_str()) == Some("release") {
                    cmd.arg("--release");
                }
                let status = cmd.status().expect("invoke cargo build -p rvisor-warden");
                assert!(
                    status.success(),
                    "failed to build rvisor-warden binary (exit {status})"
                );
            });
        }
        assert!(
            candidate.is_file(),
            "expected rvisor-warden binary at {}",
            candidate.display()
        );
        candidate
    }

    fn fixture_arch_config() -> (&'static str, &'static str, &'static str) {
        #[cfg(target_arch = "aarch64")]
        {
            (
                "RVISOR_FIXTURES_DIR",
                "aarch64-linux-musl",
                "aarch64-unknown-linux-musl",
            )
        }
        #[cfg(target_arch = "x86_64")]
        {
            (
                "RVISOR_X86_64_FIXTURES_DIR",
                "x86_64-linux-musl",
                "x86_64-unknown-linux-musl",
            )
        }
    }

    fn load_spinloop_fixture() -> Vec<u8> {
        let (env_var, subdir, target_triple) = fixture_arch_config();
        if let Some(dir) = std::env::var_os(env_var) {
            let p = PathBuf::from(dir).join("spinloop");
            if p.is_file() {
                return fs::read(&p).expect("read spinloop from env dir");
            }
        }
        let root = workspace_root();
        let prebuilt = root.join("target/fixtures").join(subdir).join("spinloop");
        if prebuilt.is_file() {
            return fs::read(&prebuilt).expect("read prebuilt spinloop");
        }
        let tmp = TempDirGuard::new("rvisor-u2-spinloop-build");
        let out = tmp.path().join("spinloop");
        let status = Command::new("rustc")
            .current_dir(&root)
            .args([
                "--edition=2024",
                "--target",
                target_triple,
                "-C",
                "linker=rust-lld",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-O",
                "-o",
            ])
            .arg(&out)
            .arg(root.join("fixtures/spinloop.rs"))
            .status()
            .expect("invoke rustc to compile spinloop fixture");
        assert!(
            status.success(),
            "compiling spinloop fixture for {target_triple} failed (exit {status})"
        );
        fs::read(&out).expect("read compiled spinloop")
    }

    fn read_stderr_tail(path: &Path) -> String {
        const MAX_TAIL_BYTES: usize = 4096;
        match fs::read(path) {
            Ok(bytes) if !bytes.is_empty() => {
                let start = bytes.len().saturating_sub(MAX_TAIL_BYTES);
                let tail = String::from_utf8_lossy(&bytes[start..]);
                format!("\n--- warden stderr ({}) ---\n{}", path.display(), tail)
            }
            _ => String::new(),
        }
    }

    struct WardenProc {
        child: Option<Child>,
        conn: UnixStream,
        stdout: PathBuf,
        stderr: PathBuf,
    }

    impl WardenProc {
        fn spawn(dir: &Path, name: &str, blob_dir: &Path) -> Self {
            let sock = dir.join(format!("{name}.sock"));
            let stdout = dir.join(format!("{name}.out"));
            let stderr = dir.join(format!("{name}.err"));
            let journal = dir.join(format!("{name}.exit"));
            let child = Command::new(warden_bin())
                .arg("--control-socket")
                .arg(&sock)
                .arg("--blob-dir")
                .arg(blob_dir)
                .arg("--exit-journal")
                .arg(&journal)
                .stdin(Stdio::null())
                .stdout(fs::File::create(&stdout).expect("create warden stdout"))
                .stderr(fs::File::create(&stderr).expect("create warden stderr"))
                .spawn()
                .expect("spawn rvisor-warden");
            let mut child = Some(child);
            let deadline = Instant::now() + Duration::from_secs(10);
            let conn = loop {
                match UnixStream::connect(&sock) {
                    Ok(s) => break s,
                    Err(_) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        if let Some(mut c) = child.take() {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        panic!(
                            "warden {name} never bound {}: {e}{}",
                            sock.display(),
                            read_stderr_tail(&stderr)
                        );
                    }
                }
            };
            conn.set_read_timeout(Some(Duration::from_secs(30)))
                .expect("set read timeout");
            Self {
                child,
                conn,
                stdout,
                stderr,
            }
        }

        fn stderr_tail_diag(&self) -> String {
            read_stderr_tail(&self.stderr)
        }

        fn send(&mut self, msg: &WardenControlMessage, corr: u64) {
            self.conn
                .write_all(&msg.encode_frame(corr).expect("encode control frame"))
                .unwrap_or_else(|e| panic!("write control frame: {e}{}", self.stderr_tail_diag()));
        }

        fn try_recv(&mut self) -> Option<(u64, WardenControlMessage)> {
            let mut hdr = [0u8; FrameHeader::WIRE_LEN];
            match self.conn.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return None,
                Err(e) => panic!("read warden control header: {e}{}", self.stderr_tail_diag()),
            }
            let h = FrameHeader::decode(&hdr).expect("decode control frame header");
            let mut frame = hdr.to_vec();
            frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
            self.conn
                .read_exact(&mut frame[FrameHeader::WIRE_LEN..])
                .unwrap_or_else(|e| {
                    panic!("read control frame payload: {e}{}", self.stderr_tail_diag())
                });
            let (h, msg) =
                WardenControlMessage::decode_frame(&frame).expect("decode control frame");
            Some((h.correlation_id, msg))
        }

        fn recv(&mut self) -> (u64, WardenControlMessage) {
            self.try_recv().unwrap_or_else(|| {
                panic!(
                    "warden closed control socket unexpectedly{}",
                    self.stderr_tail_diag()
                )
            })
        }

        fn wait_guest_ready(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !fs::read_to_string(&self.stdout).is_ok_and(|out| out.contains("ready")) {
                assert!(
                    Instant::now() < deadline,
                    "guest never printed `ready` to stdout{}",
                    self.stderr_tail_diag()
                );
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn terminate_and_wait(mut self) -> Option<ExitRecord> {
            self.send(
                &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 }),
                99,
            );
            let rec = loop {
                match self.try_recv() {
                    None => break None,
                    Some((_, WardenControlMessage::Exited(rec))) => break Some(rec),
                    Some(_) => {}
                }
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            let status = loop {
                let maybe_status = self
                    .child
                    .as_mut()
                    .expect("child present")
                    .try_wait()
                    .unwrap_or_else(|e| panic!("try_wait warden: {e}{}", self.stderr_tail_diag()));
                if let Some(s) = maybe_status {
                    self.child = None;
                    break s;
                }
                assert!(
                    Instant::now() < deadline,
                    "warden did not exit cleanly{}",
                    self.stderr_tail_diag()
                );
                thread::sleep(Duration::from_millis(10));
            };
            assert!(
                status.success(),
                "warden exited with {status}{}",
                self.stderr_tail_diag()
            );
            rec
        }
    }

    impl Drop for WardenProc {
        fn drop(&mut self) {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    #[test]
    fn u2_live_warden_snapshot_capture_and_fresh_restore() {
        let dir = TempDirGuard::new("rvisor-u2-live-warden");
        let blob_dir = dir.path().join("blobs");
        let store = LocalDirStore::open(&blob_dir).expect("open LocalDirStore");

        let (image, _) = store
            .put_data(&load_spinloop_fixture())
            .expect("store spinloop fixture");
        let (spec_blob, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["spinloop".into()],
                env: Vec::new(),
                tty: false,
                options: Default::default(),
            })
            .expect("store ColdBootSpec");

        let job_id = JobId::new(82, 1);
        let epoch1 = PlacementEpoch(1);

        // 1. Cold-boot live `rvisor-warden`, wait for guest `ready` (SIGTERM handler installed),
        //    and capture a live snapshot into `blob_dir`.
        let mut orig = WardenProc::spawn(dir.path(), "orig", &blob_dir);
        orig.send(
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: epoch1,
                spec_blob,
                lease_deadline_ms: 60_000,
            }),
            1,
        );
        match orig.recv() {
            (1, WardenControlMessage::Ready) => {}
            other => panic!(
                "expected Ready from cold boot, got {other:?}{}",
                orig.stderr_tail_diag()
            ),
        }
        orig.wait_guest_ready();

        orig.send(
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: epoch1,
                mode: ProtoSnapshotMode::Fork,
                parts: ProtoSnapshotParts::FS_AND_MEMORY,
            }),
            2,
        );
        let manifest_id = match orig.recv() {
            (2, WardenControlMessage::SnapshotCommitted(done)) => {
                assert_eq!(done.captured_parts, ProtoSnapshotParts::FS_AND_MEMORY);
                assert!(done.bytes_written > 0);
                done.manifest
            }
            other => panic!(
                "expected SnapshotCommitted, got {other:?}{}",
                orig.stderr_tail_diag()
            ),
        };

        // Terminate original warden and confirm clean exit 0.
        let orig_exit = orig
            .terminate_and_wait()
            .expect("original warden emitted Exited");
        assert_eq!(orig_exit.reason, ExitReason::Exited);
        assert_eq!(orig_exit.exit_code, 0);

        // 2. Inspect the on-disk captured manifest envelope & verify RVSM header + version.
        let captured_env = store
            .get_index(&manifest_id)
            .expect("read captured manifest envelope");
        assert_eq!(captured_env.kind, IndexKind::Manifest);
        assert_eq!(&captured_env.payload[0..4], &SNAPSHOT_MANIFEST_MAGIC);
        let wire_ver = u16::from_le_bytes([captured_env.payload[4], captured_env.payload[5]]);
        assert_eq!(
            wire_ver, 2,
            "captures without an RVIM root retain v2 compatibility"
        );
        let parsed = SnapshotManifest::from_envelope(&captured_env)
            .expect("captured manifest must decode cleanly on HEAD");
        assert_eq!(parsed.job_id, job_id);
        assert_eq!(parsed.live_tasks.len(), 1);

        // 3. Fresh `rvisor-warden` process restores from `manifest_id` on HEAD and exits 0
        //    on SIGTERM (proving live task + signal handler state survived capture & restore).
        let epoch2 = PlacementEpoch(2);
        let mut restored = WardenProc::spawn(dir.path(), "restored", &blob_dir);
        restored.send(
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: epoch2,
                manifest: manifest_id,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Resume,
                lease_deadline_ms: 60_000,
            }),
            10,
        );
        match restored.recv() {
            (10, WardenControlMessage::Ready) => {}
            other => panic!(
                "expected Ready from restored warden, got {other:?}{}",
                restored.stderr_tail_diag()
            ),
        }
        thread::sleep(Duration::from_millis(50));
        let restored_exit = restored
            .terminate_and_wait()
            .expect("restored warden emitted Exited");
        assert_eq!(restored_exit.job_id, job_id);
        assert_eq!(restored_exit.epoch, epoch2);
        assert_eq!(restored_exit.reason, ExitReason::Exited);
        assert_eq!(
            restored_exit.exit_code, 0,
            "restored spinloop must catch SIGTERM and exit 0"
        );

        // 4. Mutate the captured manifest's wire version to unsupported v99 in a separate
        //    blob store copy and verify a fresh `rvisor-warden` rejects restore cleanly!
        let bad_blob_dir = dir.path().join("blobs-mutated");
        let bad_store = LocalDirStore::open(&bad_blob_dir).expect("open mutated LocalDirStore");
        let mutated_raw = patch_rvsm_header(&captured_env, 99, 0, &[]);
        let mutated_id = store_raw_manifest_envelope(&bad_store, &mutated_raw);

        let mut bad_warden = WardenProc::spawn(dir.path(), "mutated", &bad_blob_dir);
        bad_warden.send(
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(3),
                manifest: mutated_id,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Resume,
                lease_deadline_ms: 60_000,
            }),
            20,
        );
        match bad_warden.recv() {
            (20, WardenControlMessage::Error { message, .. }) => {
                assert!(
                    message.contains("99") || message.contains("unsupported"),
                    "expected unsupported version error from warden, got: {message}{}",
                    bad_warden.stderr_tail_diag()
                );
            }
            other => panic!(
                "expected Error rejecting v99 manifest, got {other:?}{}",
                bad_warden.stderr_tail_diag()
            ),
        }
        assert!(
            bad_warden.terminate_and_wait().is_none(),
            "idle warden after rejected StartFromManifest should exit cleanly without Exited"
        );
    }
}
