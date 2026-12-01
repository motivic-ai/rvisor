//! Shared scenario, self-describing record, transport, metric, and verification logic
//! for the `volume_saturation` benchmark and `volume_saturation_smoke` test.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_protocol::{BlobId, JobId, PlacementEpoch};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, EXTENT_ALIGN, ExtentConflictPolicy, InodeId, LockKind, LockResult,
    MAX_VOLUME_FRAME_LEN, MIN_VOLUME_PROTO_VERSION, MountConfig, OpenFlags, ROOT_INODE,
    SharedVolumeMount, VOLUME_PROTO_VERSION, VolumeClientError, VolumeFrameHeader, VolumeFsyncMode,
    VolumeId, VolumeMessage, VolumeRequestEnvelope, VolumeResponse, VolumeTransport,
    is_supported_volume_version,
};

pub const RECORD_MAGIC: u32 = 0x5653_4154;
pub const RECORD_HEADER_LEN: usize = 32;
pub const COUNTER_RECORD_LEN: usize = 40;
pub const PAGE_BYTES: usize = EXTENT_ALIGN as usize;
pub const DISJOINT_SMALL_PAGES_PER_FILE: u64 = 1024;
pub const HOT_EXTENT_SLOTS_PER_WRITER: u64 = 4;

/// Benchmark scenario selector.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ScenarioKind {
    DisjointSmall = 1,
    DisjointLarge = 2,
    HotFileDisjointExtents = 3,
    HotExtentSubpage = 4,
    LockedCounter = 5,
    LeaseHandoff = 6,
}

impl ScenarioKind {
    pub const ALL: [Self; 6] = [
        Self::DisjointSmall,
        Self::DisjointLarge,
        Self::HotFileDisjointExtents,
        Self::HotExtentSubpage,
        Self::LockedCounter,
        Self::LeaseHandoff,
    ];

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::DisjointSmall),
            2 => Some(Self::DisjointLarge),
            3 => Some(Self::HotFileDisjointExtents),
            4 => Some(Self::HotExtentSubpage),
            5 => Some(Self::LockedCounter),
            6 => Some(Self::LeaseHandoff),
            _ => None,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "disjoint_files_small" | "disjoint_small" => Some(Self::DisjointSmall),
            "disjoint_files_large" | "disjoint_large" => Some(Self::DisjointLarge),
            "hot_file_disjoint_extents" => Some(Self::HotFileDisjointExtents),
            "hot_extent_subpage" => Some(Self::HotExtentSubpage),
            "locked_counter" => Some(Self::LockedCounter),
            "lease_handoff" => Some(Self::LeaseHandoff),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::DisjointSmall => "disjoint_files (small)",
            Self::DisjointLarge => "disjoint_files (large)",
            Self::HotFileDisjointExtents => "hot_file_disjoint_extents",
            Self::HotExtentSubpage => "hot_extent_subpage",
            Self::LockedCounter => "locked_counter",
            Self::LeaseHandoff => "lease_handoff",
        }
    }

    pub const fn publication_point(self) -> &'static str {
        match self {
            Self::DisjointSmall | Self::HotFileDisjointExtents | Self::HotExtentSubpage => "fsync",
            Self::DisjointLarge | Self::LeaseHandoff => "close",
            Self::LockedCounter => "unlock",
        }
    }

    pub const fn uses_shared_file(self) -> bool {
        matches!(
            self,
            Self::HotFileDisjointExtents
                | Self::HotExtentSubpage
                | Self::LockedCounter
                | Self::LeaseHandoff
        )
    }

    pub const fn shared_file_name(self) -> &'static str {
        match self {
            Self::HotFileDisjointExtents => "hot_extents.bin",
            Self::HotExtentSubpage => "hot_subpage.bin",
            Self::LockedCounter => "counter.bin",
            Self::LeaseHandoff => "handoff.bin",
            Self::DisjointSmall | Self::DisjointLarge => "",
        }
    }

    pub const fn default_op_bytes(self, quick: bool) -> u64 {
        match self {
            Self::DisjointSmall | Self::HotFileDisjointExtents | Self::LeaseHandoff => {
                PAGE_BYTES as u64
            }
            Self::DisjointLarge => {
                if quick {
                    64 * 1024
                } else {
                    8 * 1024 * 1024
                }
            }
            Self::HotExtentSubpage => 64,
            Self::LockedCounter => 8,
        }
    }

    pub fn size_label(self, op_bytes: u64) -> String {
        match self {
            Self::DisjointLarge
                if op_bytes >= 1024 * 1024 && op_bytes.is_multiple_of(1024 * 1024) =>
            {
                format!("{}MiB", op_bytes / (1024 * 1024))
            }
            _ if op_bytes >= 1024 && op_bytes.is_multiple_of(1024) => {
                format!("{}KiB", op_bytes / 1024)
            }
            _ => format!("{op_bytes}B"),
        }
    }
}

/// Byte width allocated to each writer inside the single 4 KiB page for `hot_extent_subpage`.
pub fn subpage_slot_size(writer_count: u32) -> Result<usize, String> {
    let w = writer_count as usize;
    if w == 0 {
        return Err("writer_count must be >= 1".into());
    }
    if w * 64 <= PAGE_BYTES {
        Ok(64)
    } else if w * RECORD_HEADER_LEN <= PAGE_BYTES {
        Ok(RECORD_HEADER_LEN)
    } else {
        Err(format!(
            "hot_extent_subpage supports at most {} writers in a {PAGE_BYTES}-byte page (got {w})",
            PAGE_BYTES / RECORD_HEADER_LEN
        ))
    }
}

/// Current wall-clock timestamp in nanoseconds since the Unix epoch.
pub fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Self-describing 32-byte record header embedded in every published write.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RecordHeader {
    pub writer_id: u32,
    pub seq: u64,
    pub ts_ns: u64,
    pub checksum: u64,
}

pub fn compute_record_checksum(writer_id: u32, seq: u64, ts_ns: u64, context: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        for b in v.to_le_bytes() {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&mut h, u64::from(RECORD_MAGIC));
    mix(&mut h, u64::from(writer_id));
    mix(&mut h, seq);
    mix(&mut h, ts_ns);
    mix(&mut h, context);
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

impl RecordHeader {
    pub fn new(writer_id: u32, seq: u64, ts_ns: u64, context: u64) -> Self {
        Self {
            writer_id,
            seq,
            ts_ns,
            checksum: compute_record_checksum(writer_id, seq, ts_ns, context),
        }
    }

    pub fn encode(&self) -> [u8; RECORD_HEADER_LEN] {
        let mut out = [0u8; RECORD_HEADER_LEN];
        out[0..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        out[4..8].copy_from_slice(&self.writer_id.to_le_bytes());
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out[16..24].copy_from_slice(&self.ts_ns.to_le_bytes());
        out[24..32].copy_from_slice(&self.checksum.to_le_bytes());
        out
    }

    pub fn decode_and_verify(bytes: &[u8], context: u64) -> Result<Self, String> {
        if bytes.len() < RECORD_HEADER_LEN {
            return Err(format!(
                "short record header: {} < {RECORD_HEADER_LEN}",
                bytes.len()
            ));
        }
        let magic = u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes"));
        if magic != RECORD_MAGIC {
            return Err(format!("bad record magic {magic:#010x}"));
        }
        let writer_id = u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes"));
        let seq = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
        let ts_ns = u64::from_le_bytes(bytes[16..24].try_into().expect("8 bytes"));
        let checksum = u64::from_le_bytes(bytes[24..32].try_into().expect("8 bytes"));
        let expected = compute_record_checksum(writer_id, seq, ts_ns, context);
        if checksum != expected {
            return Err(format!(
                "checksum mismatch for writer={writer_id} seq={seq} ctx={context}: got {checksum:#018x}, expected {expected:#018x}"
            ));
        }
        Ok(Self {
            writer_id,
            seq,
            ts_ns,
            checksum,
        })
    }
}

/// Encode a 4 KiB page carrying a `RecordHeader` at offset 0 and a matching trailing checksum at `4088..4096`.
pub fn encode_page_record(
    buf: &mut [u8; PAGE_BYTES],
    writer_id: u32,
    seq: u64,
    ts_ns: u64,
    context: u64,
) -> RecordHeader {
    let hdr = RecordHeader::new(writer_id, seq, ts_ns, context);
    let fill = ((writer_id as u8).wrapping_mul(31)) ^ ((seq & 0xff) as u8) ^ 0x5a;
    buf.fill(fill);
    buf[..RECORD_HEADER_LEN].copy_from_slice(&hdr.encode());
    buf[PAGE_BYTES - 8..].copy_from_slice(&hdr.checksum.to_le_bytes());
    hdr
}

pub fn decode_and_verify_page_record(page: &[u8], context: u64) -> Result<RecordHeader, String> {
    if page.len() != PAGE_BYTES {
        return Err(format!("short page record: {} != {PAGE_BYTES}", page.len()));
    }
    let hdr = RecordHeader::decode_and_verify(&page[..RECORD_HEADER_LEN], context)?;
    let trailer = u64::from_le_bytes(page[PAGE_BYTES - 8..].try_into().expect("8 bytes"));
    if trailer != hdr.checksum {
        return Err(format!(
            "torn page trailer for writer={} seq={}: header={:#018x} trailer={:#018x}",
            hdr.writer_id, hdr.seq, hdr.checksum, trailer
        ));
    }
    Ok(hdr)
}

/// Encode a sub-page slot (`32` or `64` bytes) with a `RecordHeader` and trailing checksum copy when `slot.len() >= 40`.
pub fn encode_subpage_record(
    slot: &mut [u8],
    writer_id: u32,
    seq: u64,
    ts_ns: u64,
    context: u64,
) -> RecordHeader {
    let hdr = RecordHeader::new(writer_id, seq, ts_ns, context);
    let fill = ((writer_id as u8).wrapping_mul(17)) ^ ((seq & 0xff) as u8) ^ 0xa5;
    slot.fill(fill);
    slot[..RECORD_HEADER_LEN].copy_from_slice(&hdr.encode());
    if slot.len() >= RECORD_HEADER_LEN + 8 {
        let len = slot.len();
        slot[len - 8..].copy_from_slice(&hdr.checksum.to_le_bytes());
    }
    hdr
}

pub fn decode_and_verify_subpage_record(slot: &[u8], context: u64) -> Result<RecordHeader, String> {
    let hdr = RecordHeader::decode_and_verify(slot, context)?;
    if slot.len() >= RECORD_HEADER_LEN + 8 {
        let trailer = u64::from_le_bytes(slot[slot.len() - 8..].try_into().expect("8 bytes"));
        if trailer != hdr.checksum {
            return Err(format!(
                "torn subpage trailer for writer={} seq={}: header={:#018x} trailer={:#018x}",
                hdr.writer_id, hdr.seq, hdr.checksum, trailer
            ));
        }
    }
    Ok(hdr)
}

/// Encode the 40-byte `locked_counter` record: 8-byte little-endian counter + 32-byte header hashed with `counter`.
pub fn encode_counter_record(
    counter: u64,
    writer_id: u32,
    seq: u64,
    ts_ns: u64,
) -> [u8; COUNTER_RECORD_LEN] {
    let hdr = RecordHeader::new(writer_id, seq, ts_ns, counter);
    let mut out = [0u8; COUNTER_RECORD_LEN];
    out[0..8].copy_from_slice(&counter.to_le_bytes());
    out[8..COUNTER_RECORD_LEN].copy_from_slice(&hdr.encode());
    out
}

pub fn decode_and_verify_counter_record(
    bytes: &[u8],
) -> Result<(u64, Option<RecordHeader>), String> {
    if bytes.is_empty() || bytes.iter().all(|&b| b == 0) {
        return Ok((0, None));
    }
    if bytes.len() < COUNTER_RECORD_LEN {
        return Err(format!(
            "short counter record: {} < {COUNTER_RECORD_LEN}",
            bytes.len()
        ));
    }
    let counter = u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes"));
    let hdr = RecordHeader::decode_and_verify(&bytes[8..COUNTER_RECORD_LEN], counter)?;
    Ok((counter, Some(hdr)))
}

fn percentile_sorted_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let p = pct.clamp(0.0, 1.0);
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Nearest-rank percentile over an unsorted or sorted slice of nanosecond latencies.
#[allow(dead_code)]
pub fn percentile_ns(samples: &[u64], pct: f64) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    percentile_sorted_ns(&sorted, pct)
}

#[derive(Copy, Clone, Debug, Default)]
pub struct TtoSummary {
    pub count: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

pub fn summarize_tto(samples_ns: &[u64]) -> TtoSummary {
    if samples_ns.is_empty() {
        return TtoSummary::default();
    }
    let mut sorted = samples_ns.to_vec();
    sorted.sort_unstable();
    TtoSummary {
        count: sorted.len(),
        p50_ms: percentile_sorted_ns(&sorted, 0.50) as f64 / 1_000_000.0,
        p95_ms: percentile_sorted_ns(&sorted, 0.95) as f64 / 1_000_000.0,
        p99_ms: percentile_sorted_ns(&sorted, 0.99) as f64 / 1_000_000.0,
        max_ms: *sorted.last().unwrap_or(&0) as f64 / 1_000_000.0,
    }
}

pub fn median_f64(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let mid = s.len() / 2;
    if s.len() % 2 == 1 {
        s[mid]
    } else {
        (s[mid - 1] + s[mid]) * 0.5
    }
}

pub fn min_max_f64(vals: &[f64]) -> (f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0);
    }
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in vals {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    (lo, hi)
}

/// Content-addressed blob uploader/reader backed by a shared `LocalDirStore`.
pub struct LocalDirBlobBridge {
    store: Arc<LocalDirStore>,
}

impl LocalDirBlobBridge {
    pub fn new(store: Arc<LocalDirStore>) -> Self {
        Self { store }
    }
}

impl BlobUploader for LocalDirBlobBridge {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let (blob_id, _meta) = self
            .store
            .put_data(bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok((blob_id, 0, bytes.len() as u32))
    }
}

impl BlobReader for LocalDirBlobBridge {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        self.store
            .get_range(blob, u64::from(offset), len as usize)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))
    }
}

/// Direct persistent TCP `VolumeTransport` speaking framed `RVVM` messages to `rvisor-infra-volume`.
pub struct TcpVolumeTransport {
    stream: Mutex<TcpStream>,
    next_corr_id: AtomicU64,
    proto_version: u16,
}

impl TcpVolumeTransport {
    pub fn connect(addr: SocketAddr, timeout: Duration) -> Result<Self, VolumeClientError> {
        let mut stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| VolumeClientError::Disconnected(format!("tcp connect {addr}: {e}")))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        let corr_id = 1u64;
        let hello = VolumeMessage::Hello {
            min_version: MIN_VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        }
        .encode_frame_version(VOLUME_PROTO_VERSION, corr_id)?;
        stream
            .write_all(&hello)
            .and_then(|()| stream.flush())
            .map_err(|e| VolumeClientError::Disconnected(format!("handshake write: {e}")))?;

        let (hdr, msg) = read_rvvm_frame(&mut stream)?;
        if hdr.correlation_id != corr_id {
            return Err(VolumeClientError::UnexpectedResponse(
                "HelloAck correlation_id mismatch",
            ));
        }
        let negotiated = match msg {
            VolumeMessage::HelloAck { negotiated_version } => {
                if !is_supported_volume_version(negotiated_version) {
                    return Err(VolumeClientError::Wire(
                        rvisor_protocol::WireError::UnsupportedVersion(negotiated_version),
                    ));
                }
                negotiated_version
            }
            VolumeMessage::Response(Err(err)) => {
                return Err(VolumeClientError::from_wire_error(err));
            }
            _ => return Err(VolumeClientError::UnexpectedResponse("HelloAck")),
        };

        Ok(Self {
            stream: Mutex::new(stream),
            next_corr_id: AtomicU64::new(2),
            proto_version: negotiated,
        })
    }
}

fn read_rvvm_frame(
    stream: &mut TcpStream,
) -> Result<(VolumeFrameHeader, VolumeMessage), VolumeClientError> {
    let mut hdr_buf = [0u8; VolumeFrameHeader::WIRE_LEN];
    stream
        .read_exact(&mut hdr_buf)
        .map_err(|e| VolumeClientError::Disconnected(format!("tcp read header: {e}")))?;
    let header = VolumeFrameHeader::decode(&hdr_buf)?;
    if header.payload_len > MAX_VOLUME_FRAME_LEN {
        return Err(VolumeClientError::Wire(
            rvisor_protocol::WireError::FrameTooLarge {
                len: header.payload_len,
                max: MAX_VOLUME_FRAME_LEN,
            },
        ));
    }
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty() {
        stream
            .read_exact(&mut payload)
            .map_err(|e| VolumeClientError::Disconnected(format!("tcp read payload: {e}")))?;
    }
    let msg = VolumeMessage::decode_payload(header, &payload)?;
    Ok((header, msg))
}

impl VolumeTransport for TcpVolumeTransport {
    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        let corr_id = self.next_corr_id.fetch_add(1, Ordering::Relaxed);
        let frame =
            VolumeMessage::Request(envelope).encode_frame_version(self.proto_version, corr_id)?;
        let mut stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        stream
            .write_all(&frame)
            .and_then(|()| stream.flush())
            .map_err(|e| VolumeClientError::Disconnected(format!("tcp write: {e}")))?;
        let (hdr, msg) = read_rvvm_frame(&mut stream)?;
        if hdr.correlation_id != corr_id {
            return Err(VolumeClientError::UnexpectedResponse(
                "Response correlation_id mismatch",
            ));
        }
        match msg {
            VolumeMessage::Response(Ok(resp)) => Ok(resp),
            VolumeMessage::Response(Err(err)) => Err(VolumeClientError::from_wire_error(err)),
            _ => Err(VolumeClientError::UnexpectedResponse("Response")),
        }
    }

    fn protocol_version(&self) -> u16 {
        self.proto_version
    }
}

pub type TcpMount =
    SharedVolumeMount<Arc<TcpVolumeTransport>, Arc<LocalDirBlobBridge>, Arc<LocalDirBlobBridge>>;

pub fn open_tcp_mount(
    service_addr: SocketAddr,
    blob_dir: &std::path::Path,
    volume_id: VolumeId,
    job_id: JobId,
) -> Result<TcpMount, String> {
    let store =
        Arc::new(LocalDirStore::open(blob_dir).map_err(|e| format!("open blob store: {e}"))?);
    let blobs = Arc::new(LocalDirBlobBridge::new(store));
    let transport = Arc::new(
        TcpVolumeTransport::connect(service_addr, Duration::from_secs(30))
            .map_err(|e| format!("connect volume service {service_addr}: {e}"))?,
    );
    let cfg = MountConfig::new(volume_id, job_id, PlacementEpoch(1))
        .with_fsync_mode(VolumeFsyncMode::RemoteDurable)
        .with_extent_conflict_policy(ExtentConflictPolicy::RebaseSubPage);
    SharedVolumeMount::mount(cfg, transport, Arc::clone(&blobs), blobs)
        .map_err(|e| format!("mount SharedVolumeMount: {e}"))
}

/// Parameters controlling a single peer run.
#[derive(Clone, Debug)]
pub struct RunParams {
    pub scenario: ScenarioKind,
    pub writer_count: u32,
    pub op_size_bytes: u64,
    pub shared_inode: InodeId,
    pub start_unix_ns: u64,
    pub warmup_ms: u64,
    pub window_ms: u64,
}

impl RunParams {
    pub fn measure_start_ns(&self) -> u64 {
        self.start_unix_ns
            .saturating_add(self.warmup_ms.saturating_mul(1_000_000))
    }

    pub fn measure_end_ns(&self) -> u64 {
        self.measure_start_ns()
            .saturating_add(self.window_ms.saturating_mul(1_000_000))
    }
}

#[derive(Clone, Debug, Default)]
pub struct WriterReport {
    pub writer_id: u32,
    pub total_acked_seq: u64,
    pub measured_ops: u64,
    pub measured_bytes: u64,
    pub max_op_wait_ns: u64,
    pub cpu_secs: f64,
    pub errors: BTreeMap<String, u64>,
    pub acks: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Default)]
pub struct ObserverReport {
    pub reader_id: u32,
    pub cpu_secs: f64,
    pub errors: BTreeMap<String, u64>,
    pub corrupt_records: u64,
    pub corrupt_details: Vec<String>,
    pub observations: Vec<(u32, u64, u64)>,
}

#[derive(Clone, Debug, Default)]
pub struct VerifierReport {
    pub checked_records: u64,
    pub lost_count: u64,
    pub details: Vec<String>,
}

pub fn error_kind_label(err: &VolumeClientError) -> &'static str {
    match err {
        VolumeClientError::ExtentVersionConflict { .. } => "ExtentVersionConflict",
        VolumeClientError::LeasePendingRecall { .. } => "LeasePendingRecall",
        VolumeClientError::DirLeasePendingRecall { .. } => "DirLeasePendingRecall",
        VolumeClientError::StaleLeaseEpoch { .. } => "StaleLeaseEpoch",
        VolumeClientError::LeaseRevoked { .. } => "LeaseRevoked",
        VolumeClientError::LockContended { .. } => "LockContended",
        VolumeClientError::NotFound(_) => "NotFound",
        VolumeClientError::AlreadyExists(_) => "AlreadyExists",
        VolumeClientError::Disconnected(_) => "Disconnected",
        VolumeClientError::Timeout => "Timeout",
        VolumeClientError::BlobIo(_) => "BlobIo",
        VolumeClientError::NotLeader(_) => "NotLeader",
        VolumeClientError::Remote { .. } => "Remote",
        _ => "Other",
    }
}

fn record_err(map: &mut BTreeMap<String, u64>, err: &VolumeClientError) {
    *map.entry(error_kind_label(err).to_owned()).or_insert(0) += 1;
}

pub fn sleep_until_unix_ns(target_ns: u64) {
    loop {
        let now = now_unix_ns();
        if now >= target_ns {
            break;
        }
        let rem_ns = target_ns - now;
        if rem_ns > 2_000_000 {
            thread::sleep(Duration::from_nanos(rem_ns - 1_000_000));
        } else if rem_ns > 100_000 {
            thread::sleep(Duration::from_micros(50));
        } else {
            thread::yield_now();
        }
    }
}

/// Query kernel `CLK_TCK` once (defaults to 100 Hz on Linux).
pub fn clock_ticks_per_sec() -> f64 {
    static HZ: OnceLock<f64> = OnceLock::new();
    *HZ.get_or_init(|| {
        std::process::Command::new("getconf")
            .arg("CLK_TCK")
            .output()
            .ok()
            .and_then(|out| {
                if out.status.success() {
                    String::from_utf8_lossy(&out.stdout)
                        .trim()
                        .parse::<f64>()
                        .ok()
                } else {
                    None
                }
            })
            .filter(|&v| v > 0.0)
            .unwrap_or(100.0)
    })
}

/// Sample user + system CPU ticks from `/proc/<pid>/stat` (or `/proc/self/stat` when `pid == 0`).
pub fn sample_proc_cpu_ticks(pid: u32) -> Option<u64> {
    let path = if pid == 0 {
        String::from("/proc/self/stat")
    } else {
        format!("/proc/{pid}/stat")
    };
    let text = fs::read_to_string(path).ok()?;
    let rparen = text.rfind(')')?;
    let mut fields = text[rparen + 1..].split_whitespace();
    // After ')': index 0 is field 3 (state), so field 14 (utime) is index 11 and field 15 (stime) is index 12.
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime.saturating_add(stime))
}

/// Sample storage-layer `write_bytes` from `/proc/<pid>/io`.
pub fn sample_proc_write_bytes(pid: u32) -> Option<u64> {
    let path = if pid == 0 {
        String::from("/proc/self/io")
    } else {
        format!("/proc/{pid}/io")
    };
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("write_bytes:") {
            return rest.trim().parse::<u64>().ok();
        }
    }
    None
}

pub fn disjoint_small_file_name(writer_id: u32, file_idx: u64) -> String {
    format!("w{writer_id}_s{file_idx}.bin")
}

pub fn disjoint_large_file_name(writer_id: u32, seq: u64) -> String {
    format!("w{writer_id}_l{seq}.bin")
}

/// Execute the writer role for one data-point repetition on `mount`.
pub fn run_writer<T: VolumeTransport, U: BlobUploader, R: BlobReader>(
    mount: &SharedVolumeMount<T, U, R>,
    writer_id: u32,
    params: &RunParams,
) -> Result<WriterReport, String> {
    let measure_start = params.measure_start_ns();
    let measure_end = params.measure_end_ns();

    let mut report = WriterReport {
        writer_id,
        ..WriterReport::default()
    };

    match params.scenario {
        ScenarioKind::DisjointSmall => {
            let mut file_idx = 0u64;
            let mut page_in_file = 0u64;
            let attr = mount
                .create(
                    ROOT_INODE,
                    &disjoint_small_file_name(writer_id, file_idx),
                    0o644,
                    0,
                    0,
                )
                .map_err(|e| format!("create initial disjoint small file: {e}"))?;
            let mut handle = mount
                .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
                .map_err(|e| format!("open initial disjoint small file: {e}"))?;

            sleep_until_unix_ns(params.start_unix_ns);
            let mut cpu_start: Option<u64> = None;
            let mut page = [0u8; PAGE_BYTES];

            loop {
                let now = now_unix_ns();
                if cpu_start.is_none() && now >= measure_start {
                    cpu_start = sample_proc_cpu_ticks(0);
                }
                if now >= measure_end {
                    break;
                }

                if page_in_file >= DISJOINT_SMALL_PAGES_PER_FILE {
                    if let Err(e) = mount.close(handle) {
                        record_err(&mut report.errors, &e);
                        break;
                    }
                    file_idx += 1;
                    page_in_file = 0;
                    let next_attr = match mount.create(
                        ROOT_INODE,
                        &disjoint_small_file_name(writer_id, file_idx),
                        0o644,
                        0,
                        0,
                    ) {
                        Ok(a) => a,
                        Err(e) => {
                            record_err(&mut report.errors, &e);
                            break;
                        }
                    };
                    handle = match mount.open(next_attr.inode, OpenFlags::EXCLUSIVE_WRITE) {
                        Ok(h) => h,
                        Err(e) => {
                            record_err(&mut report.errors, &e);
                            break;
                        }
                    };
                }

                let seq = report.total_acked_seq + 1;
                let offset = page_in_file * PAGE_BYTES as u64;
                let op_start = Instant::now();
                let write_ts = now_unix_ns();
                encode_page_record(&mut page, writer_id, seq, write_ts, offset);
                match mount
                    .write(handle, offset, &page)
                    .and_then(|_| mount.fsync(handle))
                {
                    Ok(()) => {
                        let ack_ns = now_unix_ns();
                        let wait_ns = op_start.elapsed().as_nanos() as u64;
                        report.total_acked_seq = seq;
                        page_in_file += 1;
                        if ack_ns >= measure_start && ack_ns < measure_end {
                            report.measured_ops += 1;
                            report.measured_bytes += PAGE_BYTES as u64;
                            report.max_op_wait_ns = report.max_op_wait_ns.max(wait_ns);
                            report.acks.push((seq, ack_ns));
                        }
                    }
                    Err(e) => {
                        record_err(&mut report.errors, &e);
                    }
                }
            }

            let cpu_end = sample_proc_cpu_ticks(0);
            if let (Some(s), Some(e)) = (cpu_start, cpu_end) {
                report.cpu_secs = e.saturating_sub(s) as f64 / clock_ticks_per_sec();
            }
            let _ = mount.close(handle);
        }

        ScenarioKind::DisjointLarge => {
            let file_len = params.op_size_bytes as usize;
            if file_len < RECORD_HEADER_LEN * 2 || !file_len.is_multiple_of(PAGE_BYTES) {
                return Err(format!("invalid large op_size_bytes {file_len}"));
            }
            let mut buf = vec![0x3cu8; file_len];
            sleep_until_unix_ns(params.start_unix_ns);
            let mut cpu_start: Option<u64> = None;

            loop {
                let now = now_unix_ns();
                if cpu_start.is_none() && now >= measure_start {
                    cpu_start = sample_proc_cpu_ticks(0);
                }
                if now >= measure_end {
                    break;
                }

                let seq = report.total_acked_seq + 1;
                let op_start = Instant::now();
                let write_ts = now_unix_ns();
                let hdr = RecordHeader::new(writer_id, seq, write_ts, file_len as u64);
                let hdr_bytes = hdr.encode();
                let fill = ((writer_id as u8).wrapping_mul(29)) ^ ((seq & 0xff) as u8) ^ 0x3c;
                buf[RECORD_HEADER_LEN..PAGE_BYTES].fill(fill);
                buf[..RECORD_HEADER_LEN].copy_from_slice(&hdr_bytes);
                let mid = (file_len / 2) & !(PAGE_BYTES - 1);
                buf[mid..mid + RECORD_HEADER_LEN].copy_from_slice(&hdr_bytes);
                buf[file_len - RECORD_HEADER_LEN..].copy_from_slice(&hdr_bytes);

                let name = disjoint_large_file_name(writer_id, seq);
                let res = mount
                    .create(ROOT_INODE, &name, 0o644, 0, 0)
                    .and_then(|attr| {
                        let h = mount.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)?;
                        let chunk_size = 1024 * 1024;
                        let mut off = 0usize;
                        while off < file_len {
                            let end = (off + chunk_size).min(file_len);
                            mount.write(h, off as u64, &buf[off..end])?;
                            off = end;
                        }
                        mount.close(h)
                    });
                match res {
                    Ok(()) => {
                        let ack_ns = now_unix_ns();
                        let wait_ns = op_start.elapsed().as_nanos() as u64;
                        report.total_acked_seq = seq;
                        if ack_ns >= measure_start && ack_ns < measure_end {
                            report.measured_ops += 1;
                            report.measured_bytes += file_len as u64;
                            report.max_op_wait_ns = report.max_op_wait_ns.max(wait_ns);
                            report.acks.push((seq, ack_ns));
                        }
                    }
                    Err(e) => {
                        record_err(&mut report.errors, &e);
                    }
                }
            }

            let cpu_end = sample_proc_cpu_ticks(0);
            if let (Some(s), Some(e)) = (cpu_start, cpu_end) {
                report.cpu_secs = e.saturating_sub(s) as f64 / clock_ticks_per_sec();
            }
        }

        ScenarioKind::HotFileDisjointExtents => {
            let handle = mount
                .open(params.shared_inode, OpenFlags::SHARED_WRITE)
                .map_err(|e| format!("open hot_extents file: {e}"))?;
            sleep_until_unix_ns(params.start_unix_ns);
            let mut cpu_start: Option<u64> = None;
            let mut page = [0u8; PAGE_BYTES];

            loop {
                let now = now_unix_ns();
                if cpu_start.is_none() && now >= measure_start {
                    cpu_start = sample_proc_cpu_ticks(0);
                }
                if now >= measure_end {
                    break;
                }

                let seq = report.total_acked_seq + 1;
                let slot = (seq - 1) % HOT_EXTENT_SLOTS_PER_WRITER;
                let offset =
                    (u64::from(writer_id) * HOT_EXTENT_SLOTS_PER_WRITER + slot) * PAGE_BYTES as u64;
                let op_start = Instant::now();
                let write_ts = now_unix_ns();
                encode_page_record(&mut page, writer_id, seq, write_ts, offset);
                match mount
                    .write(handle, offset, &page)
                    .and_then(|_| mount.fsync(handle))
                {
                    Ok(()) => {
                        let ack_ns = now_unix_ns();
                        let wait_ns = op_start.elapsed().as_nanos() as u64;
                        report.total_acked_seq = seq;
                        if ack_ns >= measure_start && ack_ns < measure_end {
                            report.measured_ops += 1;
                            report.measured_bytes += PAGE_BYTES as u64;
                            report.max_op_wait_ns = report.max_op_wait_ns.max(wait_ns);
                            report.acks.push((seq, ack_ns));
                        }
                    }
                    Err(e) => {
                        record_err(&mut report.errors, &e);
                    }
                }
            }

            let cpu_end = sample_proc_cpu_ticks(0);
            if let (Some(s), Some(e)) = (cpu_start, cpu_end) {
                report.cpu_secs = e.saturating_sub(s) as f64 / clock_ticks_per_sec();
            }
            if mount.dirty_bytes(params.shared_inode) == 0 {
                let _ = mount.close(handle);
            }
        }

        ScenarioKind::HotExtentSubpage => {
            let slot_size = subpage_slot_size(params.writer_count)?;
            let offset = (writer_id as usize * slot_size) as u64;
            let handle = mount
                .open(params.shared_inode, OpenFlags::SHARED_WRITE)
                .map_err(|e| format!("open hot_subpage file: {e}"))?;
            sleep_until_unix_ns(params.start_unix_ns);
            let mut cpu_start: Option<u64> = None;
            let mut slot_buf = vec![0u8; slot_size];

            loop {
                let now = now_unix_ns();
                if cpu_start.is_none() && now >= measure_start {
                    cpu_start = sample_proc_cpu_ticks(0);
                }
                if now >= measure_end {
                    break;
                }

                let seq = report.total_acked_seq + 1;
                let op_start = Instant::now();
                let write_ts = now_unix_ns();
                encode_subpage_record(&mut slot_buf, writer_id, seq, write_ts, offset);
                match mount
                    .write(handle, offset, &slot_buf)
                    .and_then(|_| mount.fsync(handle))
                {
                    Ok(()) => {
                        let ack_ns = now_unix_ns();
                        let wait_ns = op_start.elapsed().as_nanos() as u64;
                        report.total_acked_seq = seq;
                        if ack_ns >= measure_start && ack_ns < measure_end {
                            report.measured_ops += 1;
                            report.measured_bytes += slot_size as u64;
                            report.max_op_wait_ns = report.max_op_wait_ns.max(wait_ns);
                            report.acks.push((seq, ack_ns));
                        }
                    }
                    Err(e) => {
                        record_err(&mut report.errors, &e);
                    }
                }
            }

            let cpu_end = sample_proc_cpu_ticks(0);
            if let (Some(s), Some(e)) = (cpu_start, cpu_end) {
                report.cpu_secs = e.saturating_sub(s) as f64 / clock_ticks_per_sec();
            }
            // Do not publish an unacknowledged dirty page left behind by a failed final fsync.
            if mount.dirty_bytes(params.shared_inode) == 0 {
                let _ = mount.close(handle);
            }
        }

        ScenarioKind::LockedCounter => {
            let inode = params.shared_inode;
            let owner = u64::from(writer_id) + 1;
            let handle = mount
                .open(inode, OpenFlags::SHARED_WRITE)
                .map_err(|e| format!("open counter file: {e}"))?;
            sleep_until_unix_ns(params.start_unix_ns);
            let mut cpu_start: Option<u64> = None;

            loop {
                let now = now_unix_ns();
                if cpu_start.is_none() && now >= measure_start {
                    cpu_start = sample_proc_cpu_ticks(0);
                }
                if now >= measure_end {
                    break;
                }

                let op_start = Instant::now();
                let mut backoff_us = 50u64;
                let mut acquired = false;
                loop {
                    match mount.lock(inode, owner, LockKind::Exclusive, 0, 8) {
                        Ok(LockResult::Acquired) => {
                            acquired = true;
                            break;
                        }
                        Ok(LockResult::Contended) => {
                            if now_unix_ns() >= measure_end {
                                break;
                            }
                            let jitter = u64::from(writer_id % 7) * 10;
                            thread::sleep(Duration::from_micros(backoff_us + jitter));
                            backoff_us = (backoff_us * 2).min(2000);
                        }
                        Err(e) => {
                            record_err(&mut report.errors, &e);
                            if now_unix_ns() >= measure_end {
                                break;
                            }
                            thread::sleep(Duration::from_micros(200));
                        }
                    }
                }
                if !acquired {
                    break;
                }

                let seq = report.total_acked_seq + 1;
                let read_res = mount.read(handle, 0, COUNTER_RECORD_LEN);
                let cur_val = match read_res {
                    Ok(bytes) => match decode_and_verify_counter_record(&bytes) {
                        Ok((v, _)) => v,
                        Err(_) => {
                            *report.errors.entry("CorruptRead".to_owned()).or_insert(0) += 1;
                            let _ = mount.unlock(inode, owner, 0, 8);
                            continue;
                        }
                    },
                    Err(e) => {
                        record_err(&mut report.errors, &e);
                        let _ = mount.unlock(inode, owner, 0, 8);
                        continue;
                    }
                };

                let next_val = cur_val + 1;
                let write_ts = now_unix_ns();
                let encoded = encode_counter_record(next_val, writer_id, seq, write_ts);
                let publish_res = mount
                    .write(handle, 0, &encoded)
                    .and_then(|_| mount.unlock(inode, owner, 0, 8));
                match publish_res {
                    Ok(()) => {
                        let ack_ns = now_unix_ns();
                        let wait_ns = op_start.elapsed().as_nanos() as u64;
                        report.total_acked_seq = seq;
                        if ack_ns >= measure_start && ack_ns < measure_end {
                            report.measured_ops += 1;
                            report.measured_bytes += 8;
                            report.max_op_wait_ns = report.max_op_wait_ns.max(wait_ns);
                            report.acks.push((seq, ack_ns));
                        }
                    }
                    Err(e) => {
                        record_err(&mut report.errors, &e);
                        let _ = mount.unlock(inode, owner, 0, 8);
                    }
                }
            }

            let cpu_end = sample_proc_cpu_ticks(0);
            if let (Some(s), Some(e)) = (cpu_start, cpu_end) {
                report.cpu_secs = e.saturating_sub(s) as f64 / clock_ticks_per_sec();
            }
            if mount.dirty_bytes(inode) == 0 {
                let _ = mount.close(handle);
            }
        }

        ScenarioKind::LeaseHandoff => {
            let inode = params.shared_inode;
            let offset = u64::from(writer_id) * PAGE_BYTES as u64;
            sleep_until_unix_ns(params.start_unix_ns);
            let mut cpu_start: Option<u64> = None;
            let mut page = [0u8; PAGE_BYTES];
            let mut recall_poll_counter = 0u64;

            loop {
                let now = now_unix_ns();
                if cpu_start.is_none() && now >= measure_start {
                    cpu_start = sample_proc_cpu_ticks(0);
                }
                if now >= measure_end {
                    break;
                }

                let op_start = Instant::now();
                let mut backoff_us = 50u64;
                let handle = loop {
                    match mount.open(inode, OpenFlags::EXCLUSIVE_WRITE) {
                        Ok(h) => break Some(h),
                        Err(VolumeClientError::LeasePendingRecall { .. }) => {
                            if now_unix_ns() >= measure_end {
                                break None;
                            }
                            let jitter = u64::from(writer_id % 7) * 10;
                            thread::sleep(Duration::from_micros(backoff_us + jitter));
                            backoff_us = (backoff_us * 2).min(2000);
                        }
                        Err(e) => {
                            record_err(&mut report.errors, &e);
                            if now_unix_ns() >= measure_end {
                                break None;
                            }
                            thread::sleep(Duration::from_micros(200));
                        }
                    }
                };
                let Some(handle) = handle else {
                    break;
                };

                let seq = report.total_acked_seq + 1;
                let write_ts = now_unix_ns();
                encode_page_record(&mut page, writer_id, seq, write_ts, offset);
                match mount
                    .write(handle, offset, &page)
                    .and_then(|_| mount.close(handle))
                {
                    Ok(()) => {
                        let ack_ns = now_unix_ns();
                        let wait_ns = op_start.elapsed().as_nanos() as u64;
                        report.total_acked_seq = seq;
                        if ack_ns >= measure_start && ack_ns < measure_end {
                            report.measured_ops += 1;
                            report.measured_bytes += PAGE_BYTES as u64;
                            report.max_op_wait_ns = report.max_op_wait_ns.max(wait_ns);
                            report.acks.push((seq, ack_ns));
                        }
                    }
                    Err(e) => {
                        record_err(&mut report.errors, &e);
                        let _ = mount.poll_and_handle_recalls(true);
                    }
                }

                // Drain queued recall notices periodically so the service recall queue stays bounded.
                recall_poll_counter += 1;
                if recall_poll_counter.is_multiple_of(32) {
                    let _ = mount.poll_and_handle_recalls(true);
                }
            }

            let cpu_end = sample_proc_cpu_ticks(0);
            if let (Some(s), Some(e)) = (cpu_start, cpu_end) {
                report.cpu_secs = e.saturating_sub(s) as f64 / clock_ticks_per_sec();
            }
            let _ = mount.poll_and_handle_recalls(true);
        }
    }

    Ok(report)
}

/// Execute the observer (reader) role for one data-point repetition on `mount`.
pub fn run_observer<T: VolumeTransport, U: BlobUploader, R: BlobReader>(
    mount: &SharedVolumeMount<T, U, R>,
    reader_id: u32,
    params: &RunParams,
) -> Result<ObserverReport, String> {
    let measure_start = params.measure_start_ns();
    let measure_end = params.measure_end_ns();
    let grace_end = measure_end.saturating_add(100_000_000);

    let mut report = ObserverReport {
        reader_id,
        ..ObserverReport::default()
    };
    let mut record_corrupt = |msg: String| {
        report.corrupt_records += 1;
        if report.corrupt_details.len() < 10 {
            report.corrupt_details.push(msg);
        }
    };

    sleep_until_unix_ns(params.start_unix_ns);
    let mut cpu_start: Option<u64> = None;
    let mut cpu_end: Option<u64> = None;

    let w_count = params.writer_count as usize;
    let mut rr_cursor = (reader_id as usize) % w_count.max(1);

    let mut small_file_idx = vec![0u64; w_count];
    let mut small_page_idx = vec![0u64; w_count];
    let mut small_inodes: Vec<Option<InodeId>> = vec![None; w_count];
    let mut large_next_seq = vec![1u64; w_count];
    let mut seen_writer_seq = vec![0u64; w_count];
    let mut seen_slot_seq = vec![0u64; w_count * HOT_EXTENT_SLOTS_PER_WRITER as usize];
    let mut seen_counter = 0u64;

    loop {
        let now = now_unix_ns();
        if cpu_start.is_none() && now >= measure_start {
            cpu_start = sample_proc_cpu_ticks(0);
        }
        if cpu_end.is_none() && now >= measure_end {
            cpu_end = sample_proc_cpu_ticks(0);
        }
        if now >= grace_end {
            break;
        }

        let mut progressed = false;

        match params.scenario {
            ScenarioKind::DisjointSmall => {
                let w = rr_cursor % w_count;
                rr_cursor = rr_cursor.wrapping_add(1);
                let ino = match small_inodes[w] {
                    Some(i) => Some(i),
                    None => {
                        let name = disjoint_small_file_name(w as u32, small_file_idx[w]);
                        match mount.lookup(ROOT_INODE, &name) {
                            Ok(attr) => {
                                small_inodes[w] = Some(attr.inode);
                                Some(attr.inode)
                            }
                            Err(VolumeClientError::NotFound(_)) => None,
                            Err(e) => {
                                record_err(&mut report.errors, &e);
                                None
                            }
                        }
                    }
                };
                if let Some(inode) = ino {
                    match mount.open(inode, OpenFlags::READ_ONLY) {
                        Ok(h) => {
                            let size = mount.cached_attr(inode).map_or(0, |a| a.size);
                            let avail_pages = size / PAGE_BYTES as u64;
                            while small_page_idx[w] < avail_pages {
                                let off = small_page_idx[w] * PAGE_BYTES as u64;
                                match mount.read(h, off, PAGE_BYTES) {
                                    Ok(bytes) if bytes.len() == PAGE_BYTES => {
                                        let obs_ns = now_unix_ns();
                                        match decode_and_verify_page_record(&bytes, off) {
                                            Ok(hdr) => {
                                                if obs_ns >= measure_start {
                                                    report.observations.push((
                                                        hdr.writer_id,
                                                        hdr.seq,
                                                        obs_ns,
                                                    ));
                                                }
                                                small_page_idx[w] += 1;
                                                progressed = true;
                                            }
                                            Err(msg) => {
                                                record_corrupt(format!(
                                                    "observer {reader_id} disjoint_small w={w} off={off}: {msg}"
                                                ));
                                                small_page_idx[w] += 1;
                                            }
                                        }
                                    }
                                    Ok(_) => break,
                                    Err(e) => {
                                        record_err(&mut report.errors, &e);
                                        break;
                                    }
                                }
                            }
                            let _ = mount.close(h);
                            if small_page_idx[w] >= DISJOINT_SMALL_PAGES_PER_FILE {
                                small_file_idx[w] += 1;
                                small_page_idx[w] = 0;
                                small_inodes[w] = None;
                            }
                        }
                        Err(e) => record_err(&mut report.errors, &e),
                    }
                }
            }

            ScenarioKind::DisjointLarge => {
                let w = rr_cursor % w_count;
                rr_cursor = rr_cursor.wrapping_add(1);
                let seq = large_next_seq[w];
                let name = disjoint_large_file_name(w as u32, seq);
                match mount.lookup(ROOT_INODE, &name) {
                    Ok(attr) if attr.size >= params.op_size_bytes => {
                        match mount.open(attr.inode, OpenFlags::READ_ONLY) {
                            Ok(h) => {
                                let head = mount.read(h, 0, RECORD_HEADER_LEN);
                                let tail = mount.read(
                                    h,
                                    params.op_size_bytes - RECORD_HEADER_LEN as u64,
                                    RECORD_HEADER_LEN,
                                );
                                let obs_ns = now_unix_ns();
                                let _ = mount.close(h);
                                match (head, tail) {
                                    (Ok(hb), Ok(tb)) => {
                                        match (
                                            RecordHeader::decode_and_verify(
                                                &hb,
                                                params.op_size_bytes,
                                            ),
                                            RecordHeader::decode_and_verify(
                                                &tb,
                                                params.op_size_bytes,
                                            ),
                                        ) {
                                            (Ok(h1), Ok(h2)) if h1 == h2 => {
                                                if obs_ns >= measure_start {
                                                    report.observations.push((
                                                        h1.writer_id,
                                                        h1.seq,
                                                        obs_ns,
                                                    ));
                                                }
                                                large_next_seq[w] += 1;
                                                progressed = true;
                                            }
                                            (r1, r2) => {
                                                record_corrupt(format!(
                                                    "observer {reader_id} disjoint_large {name}: head={r1:?} tail={r2:?}"
                                                ));
                                                large_next_seq[w] += 1;
                                            }
                                        }
                                    }
                                    (Err(e), _) | (_, Err(e)) => {
                                        record_err(&mut report.errors, &e);
                                    }
                                }
                            }
                            Err(e) => record_err(&mut report.errors, &e),
                        }
                    }
                    Ok(_) | Err(VolumeClientError::NotFound(_)) => {}
                    Err(e) => record_err(&mut report.errors, &e),
                }
            }

            ScenarioKind::HotFileDisjointExtents => {
                match mount.open(params.shared_inode, OpenFlags::READ_ONLY) {
                    Ok(h) => {
                        let size = mount.cached_attr(params.shared_inode).map_or(0, |a| a.size);
                        let total_slots = w_count * HOT_EXTENT_SLOTS_PER_WRITER as usize;
                        for (slot_idx, seen) in
                            seen_slot_seq.iter_mut().enumerate().take(total_slots)
                        {
                            let off = (slot_idx * PAGE_BYTES) as u64;
                            if off + RECORD_HEADER_LEN as u64 > size {
                                continue;
                            }
                            match mount.read(h, off, RECORD_HEADER_LEN) {
                                Ok(bytes) if bytes.len() == RECORD_HEADER_LEN => {
                                    if bytes.iter().all(|&b| b == 0) {
                                        continue;
                                    }
                                    let obs_ns = now_unix_ns();
                                    match RecordHeader::decode_and_verify(&bytes, off) {
                                        Ok(hdr) => {
                                            if hdr.seq > *seen {
                                                *seen = hdr.seq;
                                                if obs_ns >= measure_start {
                                                    report.observations.push((
                                                        hdr.writer_id,
                                                        hdr.seq,
                                                        obs_ns,
                                                    ));
                                                }
                                                progressed = true;
                                            }
                                        }
                                        Err(msg) => {
                                            record_corrupt(format!(
                                                "observer {reader_id} hot_extents slot={slot_idx}: {msg}"
                                            ));
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    record_err(&mut report.errors, &e);
                                    break;
                                }
                            }
                        }
                        let _ = mount.close(h);
                    }
                    Err(e) => record_err(&mut report.errors, &e),
                }
            }

            ScenarioKind::HotExtentSubpage => {
                let slot_size = subpage_slot_size(params.writer_count)?;
                match mount.open(params.shared_inode, OpenFlags::READ_ONLY) {
                    Ok(h) => {
                        match mount.read(h, 0, PAGE_BYTES) {
                            Ok(bytes) => {
                                let obs_ns = now_unix_ns();
                                for (w, seen) in
                                    seen_writer_seq.iter_mut().enumerate().take(w_count)
                                {
                                    let start = w * slot_size;
                                    let end = start + slot_size;
                                    if end > bytes.len() {
                                        break;
                                    }
                                    let slice = &bytes[start..end];
                                    if slice.iter().all(|&b| b == 0) {
                                        continue;
                                    }
                                    match decode_and_verify_subpage_record(slice, start as u64) {
                                        Ok(hdr) => {
                                            if hdr.seq > *seen {
                                                *seen = hdr.seq;
                                                if obs_ns >= measure_start {
                                                    report.observations.push((
                                                        hdr.writer_id,
                                                        hdr.seq,
                                                        obs_ns,
                                                    ));
                                                }
                                                progressed = true;
                                            }
                                        }
                                        Err(msg) => {
                                            record_corrupt(format!(
                                                "observer {reader_id} hot_subpage w={w}: {msg}"
                                            ));
                                        }
                                    }
                                }
                            }
                            Err(e) => record_err(&mut report.errors, &e),
                        }
                        let _ = mount.close(h);
                    }
                    Err(e) => record_err(&mut report.errors, &e),
                }
            }

            ScenarioKind::LockedCounter => {
                match mount.open(params.shared_inode, OpenFlags::READ_ONLY) {
                    Ok(h) => {
                        match mount.read(h, 0, COUNTER_RECORD_LEN) {
                            Ok(bytes) => {
                                let obs_ns = now_unix_ns();
                                match decode_and_verify_counter_record(&bytes) {
                                    Ok((counter, Some(hdr))) => {
                                        if counter > seen_counter {
                                            seen_counter = counter;
                                            if obs_ns >= measure_start {
                                                report.observations.push((
                                                    hdr.writer_id,
                                                    hdr.seq,
                                                    obs_ns,
                                                ));
                                            }
                                            progressed = true;
                                        }
                                    }
                                    Ok((0, None)) => {}
                                    Ok((c, None)) => {
                                        record_corrupt(format!(
                                            "observer {reader_id} locked_counter non-zero {c} without header"
                                        ));
                                    }
                                    Err(msg) => {
                                        record_corrupt(format!(
                                            "observer {reader_id} locked_counter: {msg}"
                                        ));
                                    }
                                }
                            }
                            Err(e) => record_err(&mut report.errors, &e),
                        }
                        let _ = mount.close(h);
                    }
                    Err(e) => record_err(&mut report.errors, &e),
                }
            }

            ScenarioKind::LeaseHandoff => {
                match mount.open(params.shared_inode, OpenFlags::READ_ONLY) {
                    Ok(h) => {
                        let size = mount.cached_attr(params.shared_inode).map_or(0, |a| a.size);
                        for (w, seen) in seen_writer_seq.iter_mut().enumerate().take(w_count) {
                            let off = (w * PAGE_BYTES) as u64;
                            if off + RECORD_HEADER_LEN as u64 > size {
                                continue;
                            }
                            match mount.read(h, off, RECORD_HEADER_LEN) {
                                Ok(bytes) if bytes.len() == RECORD_HEADER_LEN => {
                                    if bytes.iter().all(|&b| b == 0) {
                                        continue;
                                    }
                                    let obs_ns = now_unix_ns();
                                    match RecordHeader::decode_and_verify(&bytes, off) {
                                        Ok(hdr) => {
                                            if hdr.seq > *seen {
                                                *seen = hdr.seq;
                                                if obs_ns >= measure_start {
                                                    report.observations.push((
                                                        hdr.writer_id,
                                                        hdr.seq,
                                                        obs_ns,
                                                    ));
                                                }
                                                progressed = true;
                                            }
                                        }
                                        Err(msg) => {
                                            record_corrupt(format!(
                                                "observer {reader_id} lease_handoff w={w}: {msg}"
                                            ));
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    record_err(&mut report.errors, &e);
                                    break;
                                }
                            }
                        }
                        let _ = mount.close(h);
                    }
                    Err(e) => record_err(&mut report.errors, &e),
                }
            }
        }

        if !progressed {
            thread::yield_now();
        }
    }

    let cpu_end = cpu_end.or_else(|| sample_proc_cpu_ticks(0));
    if let (Some(s), Some(e)) = (cpu_start, cpu_end) {
        report.cpu_secs = e.saturating_sub(s) as f64 / clock_ticks_per_sec();
    }

    Ok(report)
}

/// Verify all acknowledged records on a fresh mount after writers stop.
impl VerifierReport {
    fn add_loss(&mut self, count: u64, msg: String) {
        self.lost_count = self.lost_count.saturating_add(count);
        if self.details.len() < 20 {
            self.details.push(msg);
        }
    }
}

pub fn run_verifier<T: VolumeTransport, U: BlobUploader, R: BlobReader>(
    mount: &SharedVolumeMount<T, U, R>,
    params: &RunParams,
    expected_writers: &[(u32, u64)],
) -> Result<VerifierReport, String> {
    let mut report = VerifierReport::default();

    let expected_map: HashMap<u32, u64> = expected_writers.iter().copied().collect();

    match params.scenario {
        ScenarioKind::DisjointSmall => {
            let mut expected_files: HashMap<String, (u32, u64, u64)> = HashMap::new();
            for &(w, total_seq) in expected_writers {
                let num_files = if total_seq == 0 {
                    1
                } else {
                    total_seq.div_ceil(DISJOINT_SMALL_PAGES_PER_FILE)
                };
                for f_idx in 0..num_files {
                    let start_seq = f_idx * DISJOINT_SMALL_PAGES_PER_FILE + 1;
                    let end_seq = ((f_idx + 1) * DISJOINT_SMALL_PAGES_PER_FILE).min(total_seq);
                    let pages = if total_seq == 0 {
                        0
                    } else {
                        end_seq - start_seq + 1
                    };
                    expected_files
                        .insert(disjoint_small_file_name(w, f_idx), (w, start_seq, pages));
                }
            }

            let entries = mount
                .readdir(ROOT_INODE)
                .map_err(|e| format!("verifier readdir root: {e}"))?;
            for entry in &entries {
                if !expected_files.contains_key(&entry.name) {
                    report.add_loss(1, format!("unexpected file in root: {}", entry.name));
                }
            }

            for (name, (w, start_seq, pages)) in &expected_files {
                let attr = match mount.lookup(ROOT_INODE, name) {
                    Ok(a) => a,
                    Err(e) => {
                        report.add_loss(1, format!("missing file {name} for writer {w}: {e}"));
                        continue;
                    }
                };
                let expected_size = pages * PAGE_BYTES as u64;
                if attr.size != expected_size {
                    report.add_loss(
                        1,
                        format!("file {name} size {} != expected {expected_size}", attr.size),
                    );
                }
                if *pages == 0 {
                    continue;
                }
                let h = match mount.open(attr.inode, OpenFlags::READ_ONLY) {
                    Ok(h) => h,
                    Err(e) => {
                        report.add_loss(1, format!("open {name}: {e}"));
                        continue;
                    }
                };
                for p in 0..*pages {
                    let off = p * PAGE_BYTES as u64;
                    let exp_seq = start_seq + p;
                    report.checked_records += 1;
                    match mount.read(h, off, PAGE_BYTES) {
                        Ok(bytes) => match decode_and_verify_page_record(&bytes, off) {
                            Ok(hdr) => {
                                if hdr.writer_id != *w || hdr.seq != exp_seq {
                                    report.add_loss(1, format!(
                                        "{name} off={off}: got (w={}, seq={}), expected (w={w}, seq={exp_seq})",
                                        hdr.writer_id, hdr.seq
                                    ));
                                }
                            }
                            Err(msg) => report.add_loss(1, format!("{name} off={off}: {msg}")),
                        },
                        Err(e) => report.add_loss(1, format!("read {name} off={off}: {e}")),
                    }
                }
                let _ = mount.close(h);
            }
        }

        ScenarioKind::DisjointLarge => {
            let mut expected_files: HashMap<String, (u32, u64)> = HashMap::new();
            for &(w, total_seq) in expected_writers {
                for seq in 1..=total_seq {
                    expected_files.insert(disjoint_large_file_name(w, seq), (w, seq));
                }
            }

            let entries = mount
                .readdir(ROOT_INODE)
                .map_err(|e| format!("verifier readdir root: {e}"))?;
            for entry in &entries {
                if !expected_files.contains_key(&entry.name) {
                    report.add_loss(1, format!("unexpected large file in root: {}", entry.name));
                }
            }

            let file_len = params.op_size_bytes;
            let mid_off = ((file_len as usize / 2) & !(PAGE_BYTES - 1)) as u64;
            for (name, (w, seq)) in &expected_files {
                report.checked_records += 1;
                let attr = match mount.lookup(ROOT_INODE, name) {
                    Ok(a) => a,
                    Err(e) => {
                        report.add_loss(1, format!("missing large file {name}: {e}"));
                        continue;
                    }
                };
                if attr.size != file_len {
                    report.add_loss(
                        1,
                        format!(
                            "large file {name} size {} != expected {file_len}",
                            attr.size
                        ),
                    );
                    continue;
                }
                let h = match mount.open(attr.inode, OpenFlags::READ_ONLY) {
                    Ok(h) => h,
                    Err(e) => {
                        report.add_loss(1, format!("open large file {name}: {e}"));
                        continue;
                    }
                };
                let checks = [
                    ("head", 0u64),
                    ("mid", mid_off),
                    ("tail", file_len - RECORD_HEADER_LEN as u64),
                ];
                for (label, off) in checks {
                    match mount.read(h, off, RECORD_HEADER_LEN) {
                        Ok(bytes) => match RecordHeader::decode_and_verify(&bytes, file_len) {
                            Ok(hdr) => {
                                if hdr.writer_id != *w || hdr.seq != *seq {
                                    report.add_loss(1, format!(
                                        "{name} {label}: got (w={}, seq={}), expected (w={w}, seq={seq})",
                                        hdr.writer_id, hdr.seq
                                    ));
                                }
                            }
                            Err(msg) => report.add_loss(1, format!("{name} {label}: {msg}")),
                        },
                        Err(e) => report.add_loss(1, format!("read {name} {label}: {e}")),
                    }
                }
                let _ = mount.close(h);
            }
        }

        ScenarioKind::HotFileDisjointExtents => {
            let attr = mount
                .getattr(params.shared_inode)
                .map_err(|e| format!("verifier getattr hot_extents: {e}"))?;
            let max_expected_size =
                u64::from(params.writer_count) * HOT_EXTENT_SLOTS_PER_WRITER * PAGE_BYTES as u64;
            if attr.size > max_expected_size {
                report.add_loss(
                    1,
                    format!(
                        "hot_extents size {} exceeds max expected {max_expected_size}",
                        attr.size
                    ),
                );
            }
            let h = mount
                .open(params.shared_inode, OpenFlags::READ_ONLY)
                .map_err(|e| format!("verifier open hot_extents: {e}"))?;
            for w in 0..params.writer_count {
                let total_seq = expected_map.get(&w).copied().unwrap_or(0);
                for s in 0..HOT_EXTENT_SLOTS_PER_WRITER {
                    let off = (u64::from(w) * HOT_EXTENT_SLOTS_PER_WRITER + s) * PAGE_BYTES as u64;
                    let expected_seq = if total_seq > s {
                        Some(
                            s + 1
                                + ((total_seq - 1 - s) / HOT_EXTENT_SLOTS_PER_WRITER)
                                    * HOT_EXTENT_SLOTS_PER_WRITER,
                        )
                    } else {
                        None
                    };
                    report.checked_records += 1;
                    let bytes = match mount.read(h, off, PAGE_BYTES) {
                        Ok(b) => b,
                        Err(e) => {
                            report.add_loss(1, format!("read hot_extents w={w} slot={s}: {e}"));
                            continue;
                        }
                    };
                    match expected_seq {
                        Some(exp_seq) => match decode_and_verify_page_record(&bytes, off) {
                            Ok(hdr) => {
                                if hdr.writer_id != w || hdr.seq != exp_seq {
                                    report.add_loss(1, format!(
                                        "hot_extents w={w} slot={s}: got (w={}, seq={}), expected (w={w}, seq={exp_seq})",
                                        hdr.writer_id, hdr.seq
                                    ));
                                }
                            }
                            Err(msg) => {
                                report.add_loss(1, format!("hot_extents w={w} slot={s}: {msg}"));
                            }
                        },
                        None => {
                            if !bytes.iter().all(|&b| b == 0) {
                                report.add_loss(1, format!(
                                    "hot_extents w={w} slot={s}: unexpected non-zero bytes in unwritten slot"
                                ));
                            }
                        }
                    }
                }
            }
            let _ = mount.close(h);
        }

        ScenarioKind::HotExtentSubpage => {
            let slot_size = subpage_slot_size(params.writer_count)?;
            let attr = mount
                .getattr(params.shared_inode)
                .map_err(|e| format!("verifier getattr hot_subpage: {e}"))?;
            if attr.size > PAGE_BYTES as u64 {
                report.add_loss(
                    1,
                    format!(
                        "hot_subpage size {} exceeds one page ({PAGE_BYTES})",
                        attr.size
                    ),
                );
            }
            let h = mount
                .open(params.shared_inode, OpenFlags::READ_ONLY)
                .map_err(|e| format!("verifier open hot_subpage: {e}"))?;
            let bytes = mount
                .read(h, 0, PAGE_BYTES)
                .map_err(|e| format!("verifier read hot_subpage: {e}"))?;
            let _ = mount.close(h);

            for w in 0..params.writer_count {
                let total_seq = expected_map.get(&w).copied().unwrap_or(0);
                let start = w as usize * slot_size;
                let end = start + slot_size;
                report.checked_records += 1;
                if total_seq == 0 {
                    if start < bytes.len() {
                        let check_end = end.min(bytes.len());
                        if !bytes[start..check_end].iter().all(|&b| b == 0) {
                            report.add_loss(
                                1,
                                format!(
                                    "hot_subpage w={w}: non-zero bytes for writer with 0 acked ops"
                                ),
                            );
                        }
                    }
                    continue;
                }
                if end > bytes.len() {
                    report.add_loss(1, format!(
                        "hot_subpage w={w}: file truncated ({} < {end}) for acked seq={total_seq}",
                        bytes.len()
                    ));
                    continue;
                }
                match decode_and_verify_subpage_record(&bytes[start..end], start as u64) {
                    Ok(hdr) => {
                        if hdr.writer_id != w || hdr.seq != total_seq {
                            report.add_loss(1, format!(
                                "hot_subpage w={w}: got (w={}, seq={}), expected (w={w}, seq={total_seq})",
                                hdr.writer_id, hdr.seq
                            ));
                        }
                    }
                    Err(msg) => report.add_loss(1, format!("hot_subpage w={w}: {msg}")),
                }
            }

            let used_end = params.writer_count as usize * slot_size;
            if used_end < bytes.len() && !bytes[used_end..].iter().all(|&b| b == 0) {
                report.add_loss(
                    1,
                    "hot_subpage: unexpected non-zero bytes beyond active writer slots".into(),
                );
            }
        }

        ScenarioKind::LockedCounter => {
            let expected_total: u64 = expected_writers.iter().map(|&(_, s)| s).sum();
            let h = mount
                .open(params.shared_inode, OpenFlags::READ_ONLY)
                .map_err(|e| format!("verifier open counter: {e}"))?;
            let bytes = mount
                .read(h, 0, COUNTER_RECORD_LEN)
                .map_err(|e| format!("verifier read counter: {e}"))?;
            let _ = mount.close(h);

            report.checked_records = 1;
            match decode_and_verify_counter_record(&bytes) {
                Ok((actual, hdr_opt)) => {
                    if actual != expected_total {
                        let diff = expected_total.abs_diff(actual).max(1);
                        report.add_loss(
                            diff,
                            format!(
                                "locked_counter final={actual} != expected_acked={expected_total}"
                            ),
                        );
                    }
                    if actual > 0 {
                        match hdr_opt {
                            Some(hdr) => {
                                let max_seq = expected_map.get(&hdr.writer_id).copied();
                                match max_seq {
                                    Some(limit) if hdr.seq >= 1 && hdr.seq <= limit => {}
                                    _ => report.add_loss(
                                        1,
                                        format!(
                                            "locked_counter unknown record (writer={}, seq={})",
                                            hdr.writer_id, hdr.seq
                                        ),
                                    ),
                                }
                            }
                            None => {
                                report.add_loss(1, "locked_counter missing record header".into())
                            }
                        }
                    }
                }
                Err(msg) => report.add_loss(1, format!("locked_counter corrupt: {msg}")),
            }
        }

        ScenarioKind::LeaseHandoff => {
            let attr = mount
                .getattr(params.shared_inode)
                .map_err(|e| format!("verifier getattr lease_handoff: {e}"))?;
            let max_expected_size = u64::from(params.writer_count) * PAGE_BYTES as u64;
            if attr.size > max_expected_size {
                report.add_loss(
                    1,
                    format!(
                        "lease_handoff size {} exceeds max expected {max_expected_size}",
                        attr.size
                    ),
                );
            }
            let h = mount
                .open(params.shared_inode, OpenFlags::READ_ONLY)
                .map_err(|e| format!("verifier open lease_handoff: {e}"))?;
            for w in 0..params.writer_count {
                let total_seq = expected_map.get(&w).copied().unwrap_or(0);
                let off = u64::from(w) * PAGE_BYTES as u64;
                report.checked_records += 1;
                let bytes = match mount.read(h, off, PAGE_BYTES) {
                    Ok(b) => b,
                    Err(e) => {
                        report.add_loss(1, format!("read lease_handoff w={w}: {e}"));
                        continue;
                    }
                };
                if total_seq == 0 {
                    if !bytes.iter().all(|&b| b == 0) {
                        report.add_loss(
                            1,
                            format!(
                                "lease_handoff w={w}: non-zero page for writer with 0 acked ops"
                            ),
                        );
                    }
                    continue;
                }
                match decode_and_verify_page_record(&bytes, off) {
                    Ok(hdr) => {
                        if hdr.writer_id != w || hdr.seq != total_seq {
                            report.add_loss(1, format!(
                                "lease_handoff w={w}: got (w={}, seq={}), expected (w={w}, seq={total_seq})",
                                hdr.writer_id, hdr.seq
                            ));
                        }
                    }
                    Err(msg) => report.add_loss(1, format!("lease_handoff w={w}: {msg}")),
                }
            }
            let _ = mount.close(h);
        }
    }

    Ok(report)
}
