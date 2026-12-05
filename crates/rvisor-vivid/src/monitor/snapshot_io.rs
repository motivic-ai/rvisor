//! Live snapshot capture and manifest restore I/O for `rvisor-vivid-monitor`.
//!
//! Operates arch-neutrally across x86-64 and arm64 Linux via [`super::HostMachine`].

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use rvisor_blob::{
    BlobClass, BlobId, BlobStore, DEFAULT_BLOB_CAP, DEFAULT_LEAF_SIZE, EXTENT_PAGE_SIZE,
    ExtentSource, ExtentTree, ExtentTreeWriter, ExtentWriteStats, LeafManifest, LocalDirStore,
    hash_index,
};
use rvisor_protocol::{
    LifecycleEvent, RuntimeSnapshot, RuntimeSnapshotCommitted, RuntimeStartFromManifest,
    SnapshotMode, SnapshotParts, SpawnMode,
};
use rvisor_worker_pager::{PagerClient, RamRegion, RamRestorePlan, RamRestoreResolver};

use crate::machine::{ExtraDevices, MachineConfig};
use crate::ram_image::{RamImage, RamPiece};
use crate::snapshot::snapshot_view_digest;

use super::agent::Agent;
use super::answers::Answers;
use super::snapshot_manifest::{VividArchTag, VividSnapshotManifest};
use super::{
    HostMachine, MonitorConfig, StartFailure, error_codes, machine_config, next_operation_id,
    open_disk, start_failure_from_vivid,
};

const STREAM_CHUNK_BYTES: usize = 1024 * 1024;
pub(super) const QUIESCE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Result of a live [`capture_snapshot`] call.
pub(super) struct SnapshotOutcome {
    /// Committed snapshot metadata to report in `SnapshotCommitted`.
    pub committed: RuntimeSnapshotCommitted,
    /// `true` for `Stop` / `Move` snapshots where the machine must exit after replying.
    pub should_stop: bool,
}

/// Validates a [`RuntimeStartFromManifest`] request before touching KVM or storage.
pub(super) fn validate_start_from_manifest(
    config: &MonitorConfig,
    req: &RuntimeStartFromManifest,
) -> Result<(), StartFailure> {
    if req.lease_deadline_ms == 0 {
        return Err(StartFailure {
            code: error_codes::RUNTIME_INIT_FAILED,
            message: String::from("StartFromManifest lease_deadline_ms must be non-zero"),
        });
    }
    if config.blob_dir.is_none() {
        return Err(StartFailure {
            code: error_codes::SNAPSHOT_FAILED,
            message: String::from("StartFromManifest requires --blob-dir"),
        });
    }
    if let Some(overlay) = &config.overlay {
        if config.root_disk.is_some() {
            return Err(StartFailure {
                code: error_codes::RUNTIME_INIT_FAILED,
                message: String::from("--lower-disk and --upper-disk conflict with --root-disk"),
            });
        }
        if let (Ok(lower), Ok(upper)) = (fs::metadata(&overlay.lower), fs::metadata(&overlay.upper))
            && (lower.dev(), lower.ino()) == (upper.dev(), upper.ino())
        {
            return Err(StartFailure {
                code: error_codes::RUNTIME_INIT_FAILED,
                message: String::from("--lower-disk and --upper-disk name one file"),
            });
        }
    }
    Ok(())
}

/// Captures a live snapshot of `machine` into `config.blob_dir`.
pub(super) fn capture_snapshot(
    config: &MonitorConfig,
    machine: &mut HostMachine,
    mut agent: Option<&mut Agent>,
    answers: &Answers<'_, '_>,
    request: RuntimeSnapshot,
) -> Result<SnapshotOutcome, (i32, String)> {
    if request.parts.contains(SnapshotParts::GPU) {
        return Err((
            error_codes::EOPNOTSUPP,
            String::from("GPU snapshots are not supported by rvisor-vivid-monitor"),
        ));
    }
    if !request.parts.contains(SnapshotParts::MEMORY) {
        return Err((
            error_codes::SNAPSHOT_FAILED,
            String::from("Vivid snapshots require SnapshotParts::MEMORY"),
        ));
    }
    let Some(blob_dir) = &config.blob_dir else {
        return Err((
            error_codes::SNAPSHOT_FAILED,
            String::from("Snapshot requires --blob-dir"),
        ));
    };
    let ram_bytes = config.memory_mib.checked_mul(1024 * 1024).ok_or_else(|| {
        (
            error_codes::SNAPSHOT_FAILED,
            format!("memory_mib {} overflows byte count", config.memory_mib),
        )
    })?;
    let store = LocalDirStore::open(blob_dir).map_err(|err| {
        (
            error_codes::SNAPSHOT_FAILED,
            format!("failed to open blob store {}: {err}", blob_dir.display()),
        )
    })?;

    let operation_id = next_operation_id();
    let mut quiesced = false;
    if let Some(a) = agent.as_deref_mut() {
        if let Err(msg) = a.quiesce(operation_id, QUIESCE_TIMEOUT, answers) {
            // If `quiesce` timed out just as the guest finished flushing and latched
            // `quiesced = Some(operation_id)`, releasing with `Continued` is idempotent
            // and prevents leaving the agent permanently wedged.
            let _ = a.lifecycle(
                LifecycleEvent::Continued,
                operation_id,
                0,
                LIFECYCLE_TIMEOUT,
                answers,
            );
            return Err((error_codes::SNAPSHOT_FAILED, msg));
        }
        quiesced = true;
    }

    if let Err(err) = machine.pause() {
        if quiesced && let Some(a) = agent.as_deref_mut() {
            let _ = a.lifecycle(
                LifecycleEvent::Continued,
                operation_id,
                0,
                LIFECYCLE_TIMEOUT,
                answers,
            );
        }
        return Err((
            error_codes::SNAPSHOT_FAILED,
            format!("failed to pause machine for snapshot: {err}"),
        ));
    }

    let capture_result = capture_paused(config, &store, machine, ram_bytes, request.parts);
    match capture_result {
        Ok(committed) => {
            let should_stop = matches!(request.mode, SnapshotMode::Stop | SnapshotMode::Move);
            if !should_stop {
                machine.resume();
                if quiesced && let Some(a) = agent {
                    let _ = a.lifecycle(
                        LifecycleEvent::Continued,
                        operation_id,
                        0,
                        LIFECYCLE_TIMEOUT,
                        answers,
                    );
                }
            }
            Ok(SnapshotOutcome {
                committed,
                should_stop,
            })
        }
        Err(err) => {
            machine.resume();
            if quiesced && let Some(a) = agent {
                let _ = a.lifecycle(
                    LifecycleEvent::Continued,
                    operation_id,
                    0,
                    LIFECYCLE_TIMEOUT,
                    answers,
                );
            }
            Err(err)
        }
    }
}

fn capture_paused(
    config: &MonitorConfig,
    store: &LocalDirStore,
    machine: &HostMachine,
    ram_bytes: u64,
    parts: SnapshotParts,
) -> Result<RuntimeSnapshotCommitted, (i32, String)> {
    let snap_err = |msg: String| (error_codes::SNAPSHOT_FAILED, msg);

    let state = machine
        .save_state()
        .map_err(|err| snap_err(format!("failed to save machine state: {err}")))?;
    let machine_view_digest = snapshot_view_digest(&state).ok_or_else(|| {
        snap_err(String::from(
            "saved machine state missing valid view digest",
        ))
    })?;

    let mut ram_stream = ExtentStreamWriter::new(store, ram_bytes)
        .map_err(|err| snap_err(format!("failed to initialize RAM extent writer: {err}")))?;
    machine
        .save_ram(&mut ram_stream)
        .map_err(|err| snap_err(format!("failed to stream guest RAM: {err}")))?;
    let (ram_tree, ram_stats) = ram_stream
        .finish()
        .map_err(|err| snap_err(format!("failed to finalize RAM extent tree: {err}")))?;

    write_leaf_manifest_sidecars(store, &ram_tree)
        .map_err(|err| snap_err(format!("failed to write RAM leaf manifest sidecars: {err}")))?;

    let mut bytes_written = ram_stats
        .data_bytes_written
        .saturating_add(ram_stats.index_bytes_written);

    let writable_disk = config
        .overlay
        .as_ref()
        .map(|o| o.upper.as_path())
        .or(config.root_disk.as_deref());

    let (disk_tree_blob, disk_bytes) = if parts.contains(SnapshotParts::FILESYSTEM)
        && let Some(disk_path) = writable_disk
    {
        let (disk_blob, disk_len, disk_stats) =
            capture_disk_file(store, disk_path).map_err(|err| {
                snap_err(format!(
                    "failed to capture disk {}: {err}",
                    disk_path.display()
                ))
            })?;
        bytes_written = bytes_written
            .saturating_add(disk_stats.data_bytes_written)
            .saturating_add(disk_stats.index_bytes_written);
        (Some(disk_blob), disk_len)
    } else {
        (None, 0)
    };

    let (state_blob, _) = store
        .put_data(&state)
        .map_err(|err| snap_err(format!("failed to store machine state blob: {err}")))?;
    bytes_written = bytes_written.saturating_add(state.len() as u64);

    let manifest = VividSnapshotManifest {
        arch: VividArchTag::host(),
        parts: u16::from(parts.0),
        ram_bytes,
        vcpus: config.vcpus,
        machine_view_digest,
        state_blob,
        ram_tree_blob: ram_tree.root_blob(),
        disk_tree_blob,
        disk_bytes,
    };
    let manifest_bytes = manifest.encode();
    let manifest_id = hash_index(&manifest_bytes);
    store
        .put(&manifest_id, &manifest_bytes)
        .map_err(|err| snap_err(format!("failed to store snapshot manifest: {err}")))?;
    bytes_written = bytes_written.saturating_add(manifest_bytes.len() as u64);

    Ok(RuntimeSnapshotCommitted {
        manifest: manifest_id,
        captured_parts: parts,
        bytes_written,
    })
}

/// Verified snapshot manifest, state blob, RAM extent tree, and optional disk extent tree
/// loaded from `config.blob_dir` before touching any live VM or disk file.
pub(super) struct LoadedSnapshot {
    pub store: LocalDirStore,
    pub manifest: VividSnapshotManifest,
    pub ram_bytes: u64,
    pub state: Vec<u8>,
    pub ram_tree: ExtentTree,
    pub disk_tree: Option<ExtentTree>,
}

/// Loads and verifies `manifest_id` against `config` without mutating any live machine or disk.
pub(super) fn load_verified_snapshot(
    config: &MonitorConfig,
    manifest_id: &BlobId,
) -> Result<LoadedSnapshot, StartFailure> {
    let snap_fail = |message: String| StartFailure {
        code: error_codes::SNAPSHOT_FAILED,
        message,
    };

    let Some(blob_dir) = &config.blob_dir else {
        return Err(snap_fail(String::from(
            "snapshot restore/rollback requires --blob-dir",
        )));
    };
    let ram_bytes = config
        .memory_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| StartFailure {
            code: error_codes::RUNTIME_INIT_FAILED,
            message: format!("memory_mib {} overflows byte count", config.memory_mib),
        })?;

    let store = LocalDirStore::open(blob_dir).map_err(|err| {
        snap_fail(format!(
            "failed to open blob store {}: {err}",
            blob_dir.display()
        ))
    })?;

    let manifest_bytes = store
        .get_verified(manifest_id)
        .map_err(|err| snap_fail(format!("failed to read snapshot manifest: {err}")))?;
    let manifest = VividSnapshotManifest::decode(&manifest_bytes)
        .map_err(|err| snap_fail(format!("invalid snapshot manifest: {err}")))?;

    if manifest.arch != VividArchTag::host() {
        return Err(snap_fail(format!(
            "snapshot architecture {:?} does not match host {:?}",
            manifest.arch,
            VividArchTag::host()
        )));
    }
    if manifest.ram_bytes != ram_bytes {
        return Err(snap_fail(format!(
            "snapshot ram_bytes ({}) does not match configured memory ({ram_bytes})",
            manifest.ram_bytes
        )));
    }
    if manifest.vcpus != config.vcpus {
        return Err(snap_fail(format!(
            "snapshot vcpus ({}) does not match configured vcpus ({})",
            manifest.vcpus, config.vcpus
        )));
    }

    let state = store
        .get_verified(&manifest.state_blob)
        .map_err(|err| snap_fail(format!("failed to read snapshot state blob: {err}")))?;
    let actual_digest = snapshot_view_digest(&state);
    if actual_digest != Some(manifest.machine_view_digest) {
        return Err(snap_fail(String::from(
            "snapshot state machine_view_digest does not match manifest",
        )));
    }

    let ram_tree = ExtentTree::load(&store, manifest.ram_tree_blob, manifest.ram_bytes)
        .map_err(|err| snap_fail(format!("failed to load RAM extent tree: {err}")))?;

    let writable_disk = config
        .overlay
        .as_ref()
        .map(|o| o.upper.as_path())
        .or(config.root_disk.as_deref());
    let disk_tree = if let Some(disk_tree_blob) = manifest.disk_tree_blob {
        if writable_disk.is_none() {
            return Err(snap_fail(String::from(
                "snapshot manifest includes a disk image, but neither --root-disk nor --upper-disk was configured",
            )));
        }
        let tree_len = page_aligned_len(manifest.disk_bytes)
            .map_err(|err| snap_fail(format!("invalid snapshot disk length: {err}")))?;
        let tree = ExtentTree::load(&store, disk_tree_blob, tree_len)
            .map_err(|err| snap_fail(format!("failed to load disk extent tree: {err}")))?;
        verify_disk_tree_blobs(&store, &tree).map_err(snap_fail)?;
        Some(tree)
    } else {
        None
    };

    Ok(LoadedSnapshot {
        store,
        manifest,
        ram_bytes,
        state,
        ram_tree,
        disk_tree,
    })
}

/// Verifies that every blob referenced by `tree` is locally present and non-peer before
/// truncating or overwriting a live writable disk image.
pub(super) fn verify_disk_tree_blobs(
    store: &LocalDirStore,
    tree: &ExtentTree,
) -> Result<(), String> {
    let mut checked = BTreeSet::new();
    for run in tree.all_runs() {
        match run.source {
            ExtentSource::Zero => {}
            ExtentSource::Peer { .. } => {
                return Err(String::from(
                    "peer disk extent runs are not supported by local restore",
                ));
            }
            ExtentSource::Blob {
                blob_id,
                blob_offset,
            } => {
                if checked.insert(blob_id) {
                    let meta = store
                        .head(&blob_id)
                        .map_err(|err| format!("stat disk blob {blob_id:?}: {err}"))?
                        .ok_or_else(|| format!("missing disk blob {blob_id:?}"))?;
                    if u64::from(blob_offset) > meta.size {
                        return Err(format!(
                            "disk blob {blob_id:?} offset {blob_offset} exceeds length {}",
                            meta.size
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Opens all local blob files referenced by `ram_tree` so [`build_ram_pieces`] can borrow them.
pub(super) fn open_ram_piece_files(
    store: &LocalDirStore,
    ram_tree: &ExtentTree,
) -> Result<HashMap<BlobId, File>, StartFailure> {
    let snap_fail = |message: String| StartFailure {
        code: error_codes::SNAPSHOT_FAILED,
        message,
    };
    let mut files: HashMap<BlobId, File> = HashMap::new();
    for run in ram_tree.all_runs() {
        match run.source {
            ExtentSource::Blob { blob_id, .. } => {
                if let std::collections::hash_map::Entry::Vacant(entry) = files.entry(blob_id) {
                    let file = store.open_file(&blob_id).map_err(|err| {
                        snap_fail(format!("failed to open RAM blob {blob_id:?}: {err}"))
                    })?;
                    entry.insert(file);
                }
            }
            ExtentSource::Zero => {}
            ExtentSource::Peer { .. } => {
                return Err(snap_fail(String::from(
                    "peer RAM extent runs are not supported by local restore",
                )));
            }
        }
    }
    Ok(files)
}

/// Builds borrowed [`RamPiece`] descriptors referencing `files`.
pub(super) fn build_ram_pieces<'a>(
    ram_tree: &ExtentTree,
    files: &'a HashMap<BlobId, File>,
) -> Result<Vec<RamPiece<'a>>, StartFailure> {
    let snap_fail = |message: String| StartFailure {
        code: error_codes::SNAPSHOT_FAILED,
        message,
    };
    let mut pieces = Vec::new();
    for run in ram_tree.all_runs() {
        match run.source {
            ExtentSource::Blob {
                blob_id,
                blob_offset,
            } => {
                let file = files.get(&blob_id).ok_or_else(|| {
                    snap_fail(format!("missing opened file for RAM blob {blob_id:?}"))
                })?;
                pieces.push(RamPiece {
                    image_offset: run.guest_offset,
                    file: file.as_fd(),
                    file_offset: u64::from(blob_offset),
                    len: run.len,
                });
            }
            ExtentSource::Zero => {}
            ExtentSource::Peer { .. } => {
                return Err(snap_fail(String::from(
                    "peer RAM extent runs are not supported by local restore",
                )));
            }
        }
    }
    Ok(pieces)
}

/// Restores a Vivid machine from `req.manifest` in `config.blob_dir` (or via `config.pager_socket`).
pub(super) fn open_and_restore_machine(
    config: &MonitorConfig,
    req: &RuntimeStartFromManifest,
) -> Result<(HostMachine, Option<UnixStream>, LifecycleEvent), StartFailure> {
    let loaded = load_verified_snapshot(config, &req.manifest)?;
    let (machine, agent_socket) = start_from_loaded_snapshot(config, &loaded, req.job_id)?;
    let restore_event = match req.mode {
        SpawnMode::Resume => LifecycleEvent::Resumed,
        SpawnMode::Clone => LifecycleEvent::Cloned,
    };
    Ok((machine, agent_socket, restore_event))
}

/// Materializes any disk tree in `loaded`, builds a restored `HostMachine` (local or UFFD pager),
/// and starts its vCPU and device threads.
pub(super) fn start_from_loaded_snapshot(
    config: &MonitorConfig,
    loaded: &LoadedSnapshot,
    job_id: rvisor_protocol::JobId,
) -> Result<(HostMachine, Option<UnixStream>), StartFailure> {
    let snap_fail = |message: String| StartFailure {
        code: error_codes::SNAPSHOT_FAILED,
        message,
    };

    let writable_disk = config
        .overlay
        .as_ref()
        .map(|o| o.upper.as_path())
        .or(config.root_disk.as_deref());
    if let (Some(disk_tree), Some(disk_path)) = (&loaded.disk_tree, writable_disk) {
        materialize_disk_file(
            &loaded.store,
            disk_tree,
            disk_path,
            loaded.manifest.disk_bytes,
        )
        .map_err(|err| {
            snap_fail(format!(
                "failed to materialize disk {}: {err}",
                disk_path.display()
            ))
        })?;
    }

    let mut extra = ExtraDevices {
        cpu_tag: config.cpu_tag.clone(),
        ..ExtraDevices::default()
    };
    let root_disk = if let Some(overlay) = &config.overlay {
        let lower = open_disk(&overlay.lower, "lower", true)?;
        extra.disks.push(open_disk(&overlay.upper, "upper", false)?);
        Some(lower)
    } else {
        config
            .root_disk
            .as_deref()
            .map(|path| open_disk(path, "root", false))
            .transpose()?
    };

    let machine_cfg = MachineConfig {
        initrd: None,
        extra_cmdline: String::new(),
        agent_channel: config.agent_timeout.map(|_| Default::default()),
        root_disk,
        extra,
        ..machine_config(loaded.ram_bytes, config.vcpus)
    };

    let prepared = if let Some(pager_sock) = &config.pager_socket {
        restore_via_pager(
            machine_cfg,
            &loaded.state,
            &loaded.ram_tree,
            loaded.ram_bytes,
            job_id,
            pager_sock,
        )?
    } else {
        restore_from_local_store(machine_cfg, &loaded.state, &loaded.ram_tree, &loaded.store)?
    };

    let agent_socket = prepared.take_agent_channel();
    let machine = prepared.start().map_err(start_failure_from_vivid)?;
    Ok((machine, agent_socket))
}

fn restore_from_local_store(
    machine_cfg: MachineConfig,
    state: &[u8],
    ram_tree: &ExtentTree,
    store: &LocalDirStore,
) -> Result<crate::machine::PreparedMachine<super::HostArch>, StartFailure> {
    let files = open_ram_piece_files(store, ram_tree)?;
    let pieces = build_ram_pieces(ram_tree, &files)?;
    HostMachine::restore_mapped(machine_cfg, state, &pieces).map_err(start_failure_from_vivid)
}

struct MonitorRamRegion {
    image: RamImage,
}

impl RamRegion for MonitorRamRegion {
    fn map_piece(
        &self,
        image_offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> io::Result<()> {
        self.image
            .map_piece(image_offset, file, file_offset, len)
            .map_err(io::Error::other)
    }

    fn fill(&self, image_offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.image
            .fill(image_offset, bytes)
            .map_err(io::Error::other)
    }

    fn host_page_size(&self) -> u64 {
        self.image.host_page_size()
    }
}

fn restore_via_pager(
    machine_cfg: MachineConfig,
    state: &[u8],
    ram_tree: &ExtentTree,
    ram_bytes: u64,
    job_id: rvisor_protocol::JobId,
    pager_sock: &Path,
) -> Result<crate::machine::PreparedMachine<super::HostArch>, StartFailure> {
    let snap_fail = |message: String| StartFailure {
        code: error_codes::SNAPSHOT_FAILED,
        message,
    };

    let mut client = PagerClient::connect_unix(job_id, pager_sock).map_err(|err| {
        snap_fail(format!(
            "failed to connect to pager {}: {err}",
            pager_sock.display()
        ))
    })?;

    // Benchmarked in `benches/restore_partial.rs` (`BENCHMARKS.md`, #1788): overlapping
    // `fetch_image_ranges(restore_touched_ranges)` with restore setup overlaps within
    // measurement noise (< 1.5 ms on 276–278 ms cold restores) against monitor-only UFFD
    // demand paging, so keep the simpler arch-neutral monitor-only UFFD path.
    let mut plan = RamRestorePlan::build(ram_tree, ram_bytes, &mut client)
        .map_err(|err| snap_fail(format!("failed to build RAM restore plan: {err}")))?;
    let missing = plan.missing_ranges();

    HostMachine::restore_partial(machine_cfg, state, &missing, |image| {
        let region = MonitorRamRegion { image };
        plan.apply_resident(&region).map_err(io::Error::other)?;
        let resolver = RamRestoreResolver::from_plan(ram_tree.clone(), &plan, client, region, 0)
            .map_err(io::Error::other)?;
        Ok(move |off, len| resolver.on_missing(off, len).map_err(io::Error::other))
    })
    .map_err(start_failure_from_vivid)
}

fn write_leaf_manifest_sidecars(store: &LocalDirStore, tree: &ExtentTree) -> Result<(), String> {
    let mut blobs = BTreeSet::new();
    for run in tree.all_runs() {
        if let ExtentSource::Blob { blob_id, .. } = run.source {
            blobs.insert(blob_id);
        }
    }
    for blob_id in blobs {
        let bytes = store
            .get(&blob_id)
            .map_err(|err| format!("read RAM blob {blob_id:?}: {err}"))?;
        let (actual, manifest) = LeafManifest::compute(BlobClass::Data, &bytes, DEFAULT_LEAF_SIZE)
            .map_err(|err| format!("compute leaf manifest for {blob_id:?}: {err}"))?;
        if actual != blob_id {
            return Err(format!(
                "RAM blob digest mismatch while computing leaf manifest: expected {blob_id:?}, got {actual:?}"
            ));
        }
        store
            .put_leaf_manifest(&blob_id, &manifest)
            .map_err(|err| format!("store leaf manifest for {blob_id:?}: {err}"))?;
    }
    Ok(())
}

fn capture_disk_file(
    store: &LocalDirStore,
    path: &Path,
) -> Result<(BlobId, u64, ExtentWriteStats), String> {
    let mut file = File::open(path).map_err(|err| format!("open: {err}"))?;
    file.sync_all().map_err(|err| format!("sync_all: {err}"))?;
    let file_len = file
        .metadata()
        .map_err(|err| format!("metadata: {err}"))?
        .len();
    let tree_len = page_aligned_len(file_len)?;
    let mut writer = ExtentTreeWriter::new(store, tree_len, DEFAULT_BLOB_CAP)
        .map_err(|err| format!("init extent writer: {err}"))?;
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut offset = 0u64;
    while offset < file_len {
        let want = usize::try_from((file_len - offset).min(STREAM_CHUNK_BYTES as u64))
            .unwrap_or(STREAM_CHUNK_BYTES);
        file.read_exact(&mut buf[..want])
            .map_err(|err| format!("read at {offset}: {err}"))?;
        let aligned = want.div_ceil(EXTENT_PAGE_SIZE as usize) * (EXTENT_PAGE_SIZE as usize);
        if aligned > want {
            buf[want..aligned].fill(0);
        }
        writer
            .write_range(offset, &buf[..aligned])
            .map_err(|err| format!("write extent range at {offset}: {err}"))?;
        offset += want as u64;
    }
    let (tree, stats) = writer.finish().map_err(|err| format!("finish: {err}"))?;
    Ok((tree.root_blob(), file_len, stats))
}

pub(super) fn materialize_disk_file(
    store: &LocalDirStore,
    tree: &ExtentTree,
    path: &Path,
    exact_len: u64,
) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| format!("create parent dir: {err}"))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|err| format!("open for materialize: {err}"))?;
    file.set_len(exact_len)
        .map_err(|err| format!("set_len({exact_len}): {err}"))?;

    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    for run in tree.all_runs() {
        let (blob_id, blob_offset) = match run.source {
            ExtentSource::Zero => continue,
            ExtentSource::Blob {
                blob_id,
                blob_offset,
            } => (blob_id, blob_offset),
            ExtentSource::Peer { .. } => {
                return Err(String::from(
                    "peer disk extent runs are not supported by local restore",
                ));
            }
        };
        if run.guest_offset >= exact_len {
            continue;
        }
        let max_len = run.len.min(exact_len - run.guest_offset);
        let mut done = 0u64;
        while done < max_len {
            let take = usize::try_from((max_len - done).min(STREAM_CHUNK_BYTES as u64))
                .unwrap_or(STREAM_CHUNK_BYTES);
            let dst = &mut buf[..take];
            store
                .get_range_into(&blob_id, u64::from(blob_offset) + done, dst)
                .map_err(|err| format!("read disk blob {blob_id:?}: {err}"))?;
            file.write_all_at(dst, run.guest_offset + done)
                .map_err(|err| format!("write disk at {}: {err}", run.guest_offset + done))?;
            done += take as u64;
        }
    }
    file.sync_all().map_err(|err| format!("sync_all: {err}"))?;
    Ok(())
}

fn page_aligned_len(len: u64) -> Result<u64, String> {
    len.div_ceil(EXTENT_PAGE_SIZE)
        .checked_mul(EXTENT_PAGE_SIZE)
        .ok_or_else(|| format!("length {len} overflows page alignment"))
}

/// Chunked `io::Write` adapter streaming guest RAM straight into an [`ExtentTreeWriter`]
/// with bounded 1 MiB buffering (no temporary RAM file on disk).
struct ExtentStreamWriter<'a, S: BlobStore + ?Sized> {
    writer: ExtentTreeWriter<'a, S>,
    expected_len: u64,
    offset: u64,
    buf: Vec<u8>,
}

impl<'a, S: BlobStore + ?Sized> ExtentStreamWriter<'a, S> {
    fn new(store: &'a S, expected_len: u64) -> Result<Self, rvisor_blob::BlobError> {
        let writer = ExtentTreeWriter::new(store, expected_len, DEFAULT_BLOB_CAP)?;
        Ok(Self {
            writer,
            expected_len,
            offset: 0,
            buf: Vec::with_capacity(STREAM_CHUNK_BYTES),
        })
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.writer
            .write_range(self.offset, &self.buf)
            .map_err(io::Error::other)?;
        self.offset = self.offset.saturating_add(self.buf.len() as u64);
        self.buf.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<(ExtentTree, ExtentWriteStats), String> {
        self.flush_buf().map_err(|err| err.to_string())?;
        if self.offset != self.expected_len {
            return Err(format!(
                "short RAM stream: wrote {} of {} bytes",
                self.offset, self.expected_len
            ));
        }
        self.writer.finish().map_err(|err| err.to_string())
    }
}

impl<S: BlobStore + ?Sized> Write for ExtentStreamWriter<'_, S> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut remaining = data;
        while !remaining.is_empty() {
            let space = STREAM_CHUNK_BYTES - self.buf.len();
            let take = remaining.len().min(space);
            self.buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buf.len() == STREAM_CHUNK_BYTES {
                self.flush_buf()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
