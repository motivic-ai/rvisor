#![forbid(unsafe_code)]

//! End-to-end integration tests for `rvisor-kernel-net`'s `rvisor-kernel-table`
//! schema descriptors, `TableSchemaUpgrade` hooks (`V1 -> V2 -> V3`, direct
//! `V1 -> V3`, and pre-activation canary rollback `V3 -> V2`), and zero-copy
//! `DirectFromSource` mapped-base restore.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::{Host, HostError, HostRegion, ObjectKind, RegionId, init_host};
use rvisor_kernel_net::buf::ColumnStore;
use rvisor_kernel_net::stack::TestNet;
use rvisor_kernel_net::tcp::{
    BufMetaRow, COL_BUF_META, COL_CONN_TUPLE, COL_ECN_TELEMETRY_V2, COL_RTT_NS_V3,
    COL_SACK_CUBIC_RACK, COL_STATS, COL_TCP_HOT, COL_TCP_OPTS, COL_TIMERS, ConnTupleRow,
    DEFAULT_TCP_TABLE_CHUNK_SHIFT, EcnTelemetryV2Row, NetSchemaVersion, RttNsV3Row,
    SackCubicRackRow, StatsRow, TABLE_BYTES_PER_CONN_V1, TABLE_BYTES_PER_CONN_V2,
    TABLE_BYTES_PER_CONN_V3, TcpConnKind, TcpConnTable, TcpHotRow, TcpOptsRow, TcpState,
    TcpV1ToV2Upgrade, TcpV1ToV3Upgrade, TcpV2ToV3Upgrade, TcpV3ToV2RollbackUpgrade, TimersRow,
    export_shard_to_table_v1, read_v3_rtt_column, tcp_schema_v1, tcp_schema_v2, tcp_schema_v3,
    tcp_table_schema, tcp_upgrade_for,
};
use rvisor_kernel_net::wire::tcp::{TCP_ACK, TcpOptions};
use rvisor_kernel_table::{
    ColumnUpgradePlan, PersistError, QuiescenceDomain, TableConfig, TableSchemaUpgrade,
    parse_base_layout,
};

// ============================================================================
// 100% Safe `#![forbid(unsafe_code)]` Rule-H1 Test Host with Mapped-Base Support
// ============================================================================

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct SafeTableHost {
    next_id: AtomicU64,
    next_source_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    sources: Mutex<HashMap<u64, Vec<u8>>>,
    map_private_calls: Mutex<HashMap<u64, usize>>,
    start: Instant,
}

impl SafeTableHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            next_source_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            sources: Mutex::new(HashMap::new()),
            map_private_calls: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    fn register_source(&self, bytes: Vec<u8>) -> u64 {
        let id = self.next_source_id.fetch_add(1, Ordering::Relaxed);
        self.sources.lock().unwrap().insert(id, bytes);
        id
    }

    fn map_private_calls_for(&self, source_id: u64) -> usize {
        self.map_private_calls
            .lock()
            .unwrap()
            .get(&source_id)
            .copied()
            .unwrap_or(0)
    }
}

impl Host for SafeTableHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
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
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        if len == 0 || !offset.is_multiple_of(4096) {
            return Err(HostError::InvalidArgument);
        }
        let sources = self.sources.lock().unwrap();
        let src = sources.get(&source_id).ok_or(HostError::NotFound)?;
        let start = usize::try_from(offset).map_err(|_| HostError::InvalidArgument)?;
        let end = start.checked_add(len).ok_or(HostError::InvalidArgument)?;
        if end > src.len() {
            return Err(HostError::InvalidArgument);
        }

        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let mut backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let slice = &src[start..end];
        for (page_idx, chunk) in slice.chunks(4096).enumerate() {
            backing[page_idx].0[..chunk.len()].copy_from_slice(chunk);
        }
        drop(sources);

        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        *self
            .map_private_calls
            .lock()
            .unwrap()
            .entry(source_id)
            .or_insert(0) += 1;

        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (idx, b) in buf.iter_mut().enumerate() {
            *b = (idx as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn test_host() -> &'static SafeTableHost {
    static HOST: OnceLock<SafeTableHost> = OnceLock::new();
    let h = HOST.get_or_init(SafeTableHost::new);
    let _ = init_host(h);
    h
}

// ============================================================================
// Unique Temporary Directory Guard (PID + Atomic Counter, Cleaned Up on Drop)
// ============================================================================

struct UniqueTempDir {
    path: PathBuf,
}

impl UniqueTempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("{prefix}_{pid}_{id}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UniqueTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ============================================================================
// Test 1: Schema Descriptors, Exact Byte Sums, Direct-Map Flags & Table Parity
// ============================================================================

#[test]
fn tcp_schema_descriptors_match_column_sizes_and_table_bytes_v1() {
    let _ = test_host();

    let v1 = tcp_schema_v1();
    let v2 = tcp_schema_v2();
    let v3 = tcp_schema_v3();

    assert_eq!(v1.kind_id, TcpConnKind::KIND_ID);
    assert_eq!(v1.kind_id, 0xFF10);
    assert_eq!(v1.kind_name, "tcp_conn");
    assert_eq!(v1.chunk_shift, DEFAULT_TCP_TABLE_CHUNK_SHIFT);
    assert_eq!(v1.schema_version, 1);
    assert_eq!(v2.schema_version, 2);
    assert_eq!(v3.schema_version, 3);

    assert_eq!(v1.columns.len(), 7);
    assert_eq!(v2.columns.len(), 8);
    assert_eq!(v3.columns.len(), 9);

    let sum_bytes = |desc: &rvisor_kernel_table::TableSchemaDescriptor| -> usize {
        desc.header.elem_size as usize
            + desc
                .columns
                .iter()
                .map(|c| c.elem_size as usize)
                .sum::<usize>()
    };

    assert_eq!(sum_bytes(&v1), TABLE_BYTES_PER_CONN_V1);
    assert_eq!(sum_bytes(&v1), 420);
    assert_eq!(sum_bytes(&v2), TABLE_BYTES_PER_CONN_V2);
    assert_eq!(sum_bytes(&v2), 436);
    assert_eq!(sum_bytes(&v3), TABLE_BYTES_PER_CONN_V3);
    assert_eq!(sum_bytes(&v3), 468);

    // Verify exact column names, sizes, unique IDs, persistence, and direct-map flags.
    let expected_v3_sizes = [
        (COL_CONN_TUPLE, ConnTupleRow::SIZE),
        (COL_TCP_HOT, TcpHotRow::SIZE),
        (COL_SACK_CUBIC_RACK, SackCubicRackRow::SIZE),
        (COL_BUF_META, BufMetaRow::SIZE),
        (COL_TIMERS, TimersRow::SIZE),
        (COL_TCP_OPTS, TcpOptsRow::SIZE),
        (COL_STATS, StatsRow::SIZE),
        (COL_ECN_TELEMETRY_V2, EcnTelemetryV2Row::SIZE),
        (COL_RTT_NS_V3, RttNsV3Row::SIZE),
    ];

    let mut seen_ids = HashSet::new();
    let mut seen_names = HashSet::new();
    for (col, &(expected_name, expected_sz)) in v3.columns.iter().zip(expected_v3_sizes.iter()) {
        assert_eq!(col.name, expected_name);
        assert_eq!(col.elem_size as usize, expected_sz);
        assert_eq!(col.elem_stride as usize, expected_sz);
        assert!(col.persisted);
        assert_eq!(col.direct_map_compatible, cfg!(target_endian = "little"));
        assert!(seen_ids.insert(col.column_id), "duplicate column_id");
        assert!(
            seen_names.insert(col.name.as_str()),
            "duplicate column name"
        );
    }

    // Verify real `TcpConnTable::table.schema_descriptor()` matches `tcp_table_schema` identically.
    let q = QuiescenceDomain::new();
    for version in [
        NetSchemaVersion::V1,
        NetSchemaVersion::V2,
        NetSchemaVersion::V3,
    ] {
        let cfg = TableConfig::small();
        let t = TcpConnTable::new(Arc::clone(&q), version, cfg).expect("create table");
        assert_eq!(
            t.table.schema_descriptor(),
            tcp_table_schema(version, cfg.chunk_shift)
        );
    }

    // Verify `tcp_upgrade_for` dispatch matrix.
    assert!(tcp_upgrade_for(NetSchemaVersion::V1, NetSchemaVersion::V2).is_some());
    assert!(tcp_upgrade_for(NetSchemaVersion::V2, NetSchemaVersion::V3).is_some());
    assert!(tcp_upgrade_for(NetSchemaVersion::V1, NetSchemaVersion::V3).is_some());
    assert!(tcp_upgrade_for(NetSchemaVersion::V3, NetSchemaVersion::V2).is_some());
    assert!(tcp_upgrade_for(NetSchemaVersion::V3, NetSchemaVersion::V1).is_none());
    assert!(tcp_upgrade_for(NetSchemaVersion::V2, NetSchemaVersion::V1).is_none());
    assert!(tcp_upgrade_for(NetSchemaVersion::V1, NetSchemaVersion::V1).is_none());
    assert!(tcp_upgrade_for(NetSchemaVersion::V2, NetSchemaVersion::V2).is_none());
    assert!(tcp_upgrade_for(NetSchemaVersion::V3, NetSchemaVersion::V3).is_none());
}

// ============================================================================
// Test 2: Real `Table<TcpConnKind>` V1 -> V2 -> V3, Direct V1 -> V3 & V3 -> V2 Rollback
// ============================================================================

#[test]
fn real_kernel_table_v1_to_v2_to_v3_and_v3_to_v2_rollback_roundtrip() {
    let host = test_host();
    let tmp = UniqueTempDir::new("rvisor_net_table_schema_upgrade");

    // 1. Bring up live established IPv4 + IPv6 TCP connections on `NetStack`
    //    and exchange data + ACKs so RTT, timers, stats, and hot rows are realistic.
    let mut net = TestNet::new_default();
    let opts = TcpOptions {
        mss: Some(1440),
        window_scale: Some(7),
        sack_permitted: true,
        timestamp: Some((1000, 0)),
        ..Default::default()
    };
    let (sock4, mut peer4) = net.create_active_established_v4(443, 0x10_000, opts);
    let (sock6, mut peer6) = net.create_active_established_v6(8443, 0x20_000, opts);

    net.now_us += 15_000;
    net.stack
        .tcp_send(sock4, b"hello-v4-schema-upgrade", net.now_us)
        .unwrap();
    let (_, data4) = net.pop_tx_tcp().expect("v4 data segment");
    peer4.peer_ack = data4.seq.wrapping_add(data4.payload.len() as u32);
    net.now_us += 22_000;
    net.inject_tcp(
        &peer4.peer_ip,
        &peer4.local_ip,
        peer4.peer_port,
        peer4.local_port,
        peer4.peer_seq,
        peer4.peer_ack,
        TCP_ACK,
        65535,
        &TcpOptions {
            timestamp: Some((1040, data4.options.timestamp.unwrap().0)),
            ..Default::default()
        },
        &[],
    );

    net.now_us += 12_000;
    net.stack
        .tcp_send(sock6, b"hello-v6-schema-upgrade", net.now_us)
        .unwrap();
    let (_, data6) = net.pop_tx_tcp().expect("v6 data segment");
    peer6.peer_ack = data6.seq.wrapping_add(data6.payload.len() as u32);
    net.now_us += 35_000;
    net.inject_tcp(
        &peer6.peer_ip,
        &peer6.local_ip,
        peer6.peer_port,
        peer6.local_port,
        peer6.peer_seq,
        peer6.peer_ack,
        TCP_ACK,
        65535,
        &TcpOptions {
            timestamp: Some((2080, data6.options.timestamp.unwrap().0)),
            ..Default::default()
        },
        &[],
    );

    assert_eq!(net.stack.tcp_state(sock4), Some(TcpState::Established));
    assert_eq!(net.stack.tcp_state(sock6), Some(TcpState::Established));

    // Capture a V1 `NetStackSnapshot` AND compute the authoritative V3 upgrade via
    // `NetStackSnapshot::upgrade_to_latest()` for bit-for-bit comparison.
    let v1_snap = net.stack.snapshot_durable();
    assert_eq!(v1_snap.schema_version, NetSchemaVersion::V1);

    let mut ref_v3_snap = v1_snap.clone();
    ref_v3_snap.upgrade_to_latest().unwrap();
    assert_eq!(ref_v3_snap.schema_version, NetSchemaVersion::V3);

    // Pick every shard that has live connections (covers both v4 and v6 connections).
    let populated_shards: Vec<usize> = v1_snap
        .tcp
        .shards
        .iter()
        .enumerate()
        .filter(|(_, s)| s.live_connections > 0)
        .map(|(i, _)| i)
        .collect();
    assert!(!populated_shards.is_empty());

    let q = QuiescenceDomain::new();
    let mut thread = q.register();
    let cfg = TableConfig::small();

    for shard_idx in populated_shards {
        let shard_v1 = &v1_snap.tcp.shards[shard_idx];
        let shard_ref_v3 = &ref_v3_snap.tcp.shards[shard_idx];
        let ref_v3_rtt_col = ColumnStore::<{ RttNsV3Row::SIZE }>::restore_from_pages(
            shard_ref_v3.rtt_ns_v3.as_ref().expect("ref v3 rtt col"),
        )
        .expect("restore ref v3 rtt col");

        // 2. Export shard into a REAL Schema V1 `TcpConnTable` and persist to disk.
        let (table_v1, handles) =
            export_shard_to_table_v1(shard_v1, Arc::clone(&q), &mut thread, cfg)
                .expect("export shard to V1 table");
        assert_eq!(handles.len(), shard_v1.live_connections);

        // Snapshot baseline row values for every live handle.
        let baseline_rows: Vec<_> = handles
            .iter()
            .map(|&(slot_idx, h)| {
                (
                    slot_idx,
                    h,
                    table_v1.read_conn_tuple(h, &thread).unwrap(),
                    table_v1.read_tcp_hot(h).unwrap(),
                    table_v1.read_sack_cubic_rack(h).unwrap(),
                    table_v1.read_buf_meta(h).unwrap(),
                    table_v1.read_timers(h).unwrap(),
                    table_v1.read_tcp_opts(h).unwrap(),
                    table_v1.read_stats(h).unwrap(),
                )
            })
            .collect();

        let v1_bytes = table_v1.table.dump_full().expect("dump V1 table");
        let v1_path = tmp.path().join(format!("shard_{shard_idx}_v1.rvtb"));
        fs::write(&v1_path, &v1_bytes).expect("write V1 snapshot file");
        let v1_disk_bytes = fs::read(&v1_path).expect("read V1 snapshot file");

        // 3. Upgrade V1 -> V2 via `TcpV1ToV2Upgrade` using zero-copy `restore_mapped_base_with_upgrade`.
        let v1_to_v2 = TcpV1ToV2Upgrade;
        let v1_to_v2_plan = v1_to_v2
            .plan(&tcp_schema_v1(), &tcp_schema_v2())
            .expect("plan V1 -> V2");
        assert_eq!(
            v1_to_v2_plan,
            vec![
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 0 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 1 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 2 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 3 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 4 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 5 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 6 },
                ColumnUpgradePlan::ZeroDefault,
            ]
        );

        let v1_layout = parse_base_layout(&v1_disk_bytes).expect("parse V1 base layout");
        let v1_source_id = host.register_source(v1_disk_bytes.clone());
        let mut table_v2 = TcpConnTable::new(Arc::clone(&q), NetSchemaVersion::V2, cfg).unwrap();
        table_v2
            .table
            .restore_mapped_base_with_upgrade(v1_source_id, &v1_layout, &[], &v1_to_v2)
            .expect("restore V1 -> V2 mapped base");
        // Header + 7 unchanged V1 columns = 8 zero-copy `map_readonly_private` calls per chunk!
        assert_eq!(
            host.map_private_calls_for(v1_source_id),
            8 * v1_layout.chunks.len()
        );

        for (slot_idx, h, tuple, hot, warm, buf_meta, timers, opts, stats) in &baseline_rows {
            assert_eq!(table_v2.read_conn_tuple(*h, &thread).unwrap(), *tuple);
            assert_eq!(table_v2.read_tcp_hot(*h).unwrap(), *hot);
            assert_eq!(table_v2.read_sack_cubic_rack(*h).unwrap(), *warm);
            assert_eq!(table_v2.read_buf_meta(*h).unwrap(), *buf_meta);
            assert_eq!(table_v2.read_timers(*h).unwrap(), *timers);
            assert_eq!(table_v2.read_tcp_opts(*h).unwrap(), *opts);
            assert_eq!(table_v2.read_stats(*h).unwrap(), *stats);
            assert_eq!(
                table_v2.read_ecn_v2(*h).unwrap(),
                EcnTelemetryV2Row::default(),
                "V1 -> V2 must zero-default ecn_telemetry_v2 for slot {slot_idx}"
            );
        }

        // Mutate V2 ECN telemetry so we prove V2 -> V3 AND V3 -> V2 rollback preserve it!
        let mut expected_ecn = Vec::with_capacity(baseline_rows.len());
        for (i, (_, h, ..)) in baseline_rows.iter().enumerate() {
            let ecn = EcnTelemetryV2Row {
                ecn_ce_marks: 10 + i as u32,
                ece_acks_rx: 20 + i as u32,
                cwr_sent: 30 + i as u32,
                dsack_dups: 40 + i as u32,
            };
            assert!(table_v2.write_ecn_v2(*h, ecn));
            expected_ecn.push(ecn);
        }
        table_v2.table.flush_for_snapshot(&mut thread);
        let v2_bytes = table_v2.table.dump_full().expect("dump V2 table");
        let v2_path = tmp.path().join(format!("shard_{shard_idx}_v2.rvtb"));
        fs::write(&v2_path, &v2_bytes).expect("write V2 snapshot file");
        let v2_disk_bytes = fs::read(&v2_path).expect("read V2 snapshot file");

        // 4. Upgrade V2 -> V3 via `TcpV2ToV3Upgrade` using zero-copy `restore_mapped_base_with_upgrade`.
        let v2_to_v3 = TcpV2ToV3Upgrade;
        let v2_to_v3_plan = v2_to_v3
            .plan(&tcp_schema_v2(), &tcp_schema_v3())
            .expect("plan V2 -> V3");
        assert_eq!(
            v2_to_v3_plan,
            vec![
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 0 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 1 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 2 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 3 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 4 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 5 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 6 },
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 7 },
                ColumnUpgradePlan::TransformRow,
            ]
        );

        let v2_layout = parse_base_layout(&v2_disk_bytes).expect("parse V2 base layout");
        let v2_source_id = host.register_source(v2_disk_bytes.clone());
        let mut table_v3 = TcpConnTable::new(Arc::clone(&q), NetSchemaVersion::V3, cfg).unwrap();
        table_v3
            .table
            .restore_mapped_base_with_upgrade(v2_source_id, &v2_layout, &[], &v2_to_v3)
            .expect("restore V2 -> V3 mapped base");
        // Header + 8 unchanged V2 columns are zero-copy mapped via `map_readonly_private`
        // (plus temporary source-chunk mappings used to construct `SourceRowView` for `TransformRow`).
        assert!(host.map_private_calls_for(v2_source_id) >= 9 * v2_layout.chunks.len());

        for (idx, (slot_idx, h, tuple, hot, warm, buf_meta, timers, opts, stats)) in
            baseline_rows.iter().enumerate()
        {
            assert_eq!(table_v3.read_conn_tuple(*h, &thread).unwrap(), *tuple);
            assert_eq!(table_v3.read_tcp_hot(*h).unwrap(), *hot);
            assert_eq!(table_v3.read_sack_cubic_rack(*h).unwrap(), *warm);
            assert_eq!(table_v3.read_buf_meta(*h).unwrap(), *buf_meta);
            assert_eq!(table_v3.read_timers(*h).unwrap(), *timers);
            assert_eq!(table_v3.read_tcp_opts(*h).unwrap(), *opts);
            assert_eq!(table_v3.read_stats(*h).unwrap(), *stats);
            assert_eq!(table_v3.read_ecn_v2(*h).unwrap(), expected_ecn[idx]);

            // Bit-for-bit equality with `NetStackSnapshot::upgrade_to_latest()`!
            let expected_rtt = RttNsV3Row::decode(ref_v3_rtt_col.row_bytes(*slot_idx as usize));
            let actual_rtt = read_v3_rtt_column(&table_v3, *h).expect("V3 RTT row present");
            assert_eq!(actual_rtt, expected_rtt);
            assert_eq!(actual_rtt.srtt_ns, u64::from(hot.srtt_us) * 1_000);
            assert_eq!(actual_rtt.rttvar_ns, u64::from(hot.rttvar_us) * 1_000);
            assert_eq!(
                actual_rtt.min_rtt_ns,
                u64::from(warm.rack_min_rtt_us) * 1_000
            );
            assert_eq!(actual_rtt.rto_ns, u64::from(hot.rto_us) * 1_000);
        }

        // 5. Direct two-hop V1 -> V3 via `TcpV1ToV3Upgrade` (`restore_full_with_upgrade`).
        let v1_to_v3 = tcp_upgrade_for(NetSchemaVersion::V1, NetSchemaVersion::V3).unwrap();
        let mut table_v3_direct =
            TcpConnTable::new(Arc::clone(&q), NetSchemaVersion::V3, cfg).unwrap();
        table_v3_direct
            .table
            .restore_full_with_upgrade(&v1_disk_bytes, &[], v1_to_v3.as_ref())
            .expect("restore V1 -> V3 direct");

        for (slot_idx, h, tuple, hot, warm, buf_meta, timers, opts, stats) in &baseline_rows {
            assert_eq!(
                table_v3_direct.read_conn_tuple(*h, &thread).unwrap(),
                *tuple
            );
            assert_eq!(table_v3_direct.read_tcp_hot(*h).unwrap(), *hot);
            assert_eq!(table_v3_direct.read_sack_cubic_rack(*h).unwrap(), *warm);
            assert_eq!(table_v3_direct.read_buf_meta(*h).unwrap(), *buf_meta);
            assert_eq!(table_v3_direct.read_timers(*h).unwrap(), *timers);
            assert_eq!(table_v3_direct.read_tcp_opts(*h).unwrap(), *opts);
            assert_eq!(table_v3_direct.read_stats(*h).unwrap(), *stats);
            assert_eq!(
                table_v3_direct.read_ecn_v2(*h).unwrap(),
                EcnTelemetryV2Row::default()
            );
            let expected_rtt = RttNsV3Row::decode(ref_v3_rtt_col.row_bytes(*slot_idx as usize));
            assert_eq!(
                read_v3_rtt_column(&table_v3_direct, *h).unwrap(),
                expected_rtt
            );
        }

        // 6. Canary rollback V3 -> V2 via `TcpV3ToV2RollbackUpgrade` preserving 100% of V1 + V2 rows!
        table_v3.table.flush_for_snapshot(&mut thread);
        let v3_bytes = table_v3.table.dump_full().expect("dump V3 table");
        let v3_path = tmp.path().join(format!("shard_{shard_idx}_v3.rvtb"));
        fs::write(&v3_path, &v3_bytes).expect("write V3 snapshot file");
        let v3_disk_bytes = fs::read(&v3_path).expect("read V3 snapshot file");

        let v3_layout = parse_base_layout(&v3_disk_bytes).expect("parse V3 base layout");
        let v3_source_id = host.register_source(v3_disk_bytes);
        let rollback = TcpV3ToV2RollbackUpgrade;
        let mut table_v2_rolled_back =
            TcpConnTable::new(Arc::clone(&q), NetSchemaVersion::V2, cfg).unwrap();
        table_v2_rolled_back
            .table
            .restore_mapped_base_with_upgrade(v3_source_id, &v3_layout, &[], &rollback)
            .expect("restore V3 -> V2 canary rollback");
        // Header + 8 unchanged V2 columns = 9 zero-copy `map_readonly_private` calls per chunk!
        assert_eq!(
            host.map_private_calls_for(v3_source_id),
            9 * v3_layout.chunks.len()
        );

        for (idx, (_, h, tuple, hot, warm, buf_meta, timers, opts, stats)) in
            baseline_rows.iter().enumerate()
        {
            assert_eq!(
                table_v2_rolled_back.read_conn_tuple(*h, &thread).unwrap(),
                *tuple
            );
            assert_eq!(table_v2_rolled_back.read_tcp_hot(*h).unwrap(), *hot);
            assert_eq!(
                table_v2_rolled_back.read_sack_cubic_rack(*h).unwrap(),
                *warm
            );
            assert_eq!(table_v2_rolled_back.read_buf_meta(*h).unwrap(), *buf_meta);
            assert_eq!(table_v2_rolled_back.read_timers(*h).unwrap(), *timers);
            assert_eq!(table_v2_rolled_back.read_tcp_opts(*h).unwrap(), *opts);
            assert_eq!(table_v2_rolled_back.read_stats(*h).unwrap(), *stats);
            assert_eq!(
                table_v2_rolled_back.read_ecn_v2(*h).unwrap(),
                expected_ecn[idx]
            );
            assert!(table_v2_rolled_back.read_rtt_v3(*h).is_none());
        }
    }
}

// ============================================================================
// Test 3: Fail-Closed Validation (Kind, Version, Chunk Shift, Column Size)
// ============================================================================

#[test]
fn schema_upgrades_reject_mismatched_kind_version_and_chunk_shift() {
    let v1 = tcp_schema_v1();
    let v2 = tcp_schema_v2();
    let v3 = tcp_schema_v3();

    // Wrong source kind_id.
    let mut bad_kind = v1.clone();
    bad_kind.kind_id = 0x1234;
    assert_eq!(
        TcpV1ToV2Upgrade.plan(&bad_kind, &v2),
        Err(PersistError::KindMismatch {
            expected: TcpConnKind::KIND_ID,
            found: 0x1234,
        })
    );
    assert_eq!(
        TcpV1ToV3Upgrade.plan(&bad_kind, &v3),
        Err(PersistError::KindMismatch {
            expected: TcpConnKind::KIND_ID,
            found: 0x1234,
        })
    );

    // Wrong target kind_id.
    let mut bad_target_kind = v2.clone();
    bad_target_kind.kind_id = 0x5678;
    assert_eq!(
        TcpV1ToV2Upgrade.plan(&v1, &bad_target_kind),
        Err(PersistError::KindMismatch {
            expected: TcpConnKind::KIND_ID,
            found: 0x5678,
        })
    );

    // Wrong chunk_shift.
    let v2_shift10 = tcp_table_schema(NetSchemaVersion::V2, 10);
    assert_eq!(
        TcpV1ToV2Upgrade.plan(&v1, &v2_shift10),
        Err(PersistError::ChunkShiftMismatch {
            expected: 10,
            found: DEFAULT_TCP_TABLE_CHUNK_SHIFT,
        })
    );
    assert_eq!(
        TcpV2ToV3Upgrade.plan(&v2_shift10, &v3),
        Err(PersistError::ChunkShiftMismatch {
            expected: DEFAULT_TCP_TABLE_CHUNK_SHIFT,
            found: 10,
        })
    );
    assert_eq!(
        TcpV3ToV2RollbackUpgrade.plan(&v3, &v2_shift10),
        Err(PersistError::ChunkShiftMismatch {
            expected: 10,
            found: DEFAULT_TCP_TABLE_CHUNK_SHIFT,
        })
    );

    // Wrong schema_version transitions.
    assert!(matches!(
        TcpV1ToV2Upgrade.plan(&v2, &v3),
        Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: 2,
            to_version: 3,
            ..
        })
    ));
    assert!(matches!(
        TcpV2ToV3Upgrade.plan(&v1, &v3),
        Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: 1,
            to_version: 3,
            ..
        })
    ));
    assert!(matches!(
        TcpV1ToV3Upgrade.plan(&v1, &v2),
        Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: 1,
            to_version: 2,
            ..
        })
    ));
    assert!(matches!(
        TcpV3ToV2RollbackUpgrade.plan(&v3, &v1),
        Err(PersistError::UnsupportedSchemaUpgrade {
            from_version: 3,
            to_version: 1,
            ..
        })
    ));

    // Truncated / corrupted column elem_size.
    let mut bad_hot_size = v2.clone();
    bad_hot_size.columns[1].elem_size = 32;
    bad_hot_size.columns[1].elem_stride = 32;
    assert!(matches!(
        TcpV2ToV3Upgrade.plan(&bad_hot_size, &v3),
        Err(PersistError::UnsupportedSchemaUpgrade { .. })
    ));

    let mut bad_v2_ecn_size = v2.clone();
    bad_v2_ecn_size.columns[7].elem_size = 8;
    bad_v2_ecn_size.columns[7].elem_stride = 8;
    assert!(matches!(
        TcpV1ToV2Upgrade.plan(&v1, &bad_v2_ecn_size),
        Err(PersistError::UnsupportedSchemaUpgrade { .. })
    ));

    let mut bad_v3_rtt_size = v3.clone();
    bad_v3_rtt_size.columns[8].elem_size = 16;
    bad_v3_rtt_size.columns[8].elem_stride = 16;
    assert!(matches!(
        TcpV2ToV3Upgrade.plan(&v2, &bad_v3_rtt_size),
        Err(PersistError::UnsupportedSchemaUpgrade { .. })
    ));
    assert!(matches!(
        TcpV1ToV3Upgrade.plan(&v1, &bad_v3_rtt_size),
        Err(PersistError::UnsupportedSchemaUpgrade { .. })
    ));

    // Missing required column in V3 source during rollback.
    let mut v3_missing_ecn = v3.clone();
    v3_missing_ecn.columns.remove(7);
    assert!(matches!(
        TcpV3ToV2RollbackUpgrade.plan(&v3_missing_ecn, &v2),
        Err(PersistError::UnsupportedSchemaUpgrade { .. })
    ));
}
