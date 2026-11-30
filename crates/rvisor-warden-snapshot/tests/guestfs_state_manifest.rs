#![forbid(unsafe_code)]

//! Wire-format round-trip and backward-compatibility tests for
//! `SnapshotManifest::guestfs_state` (Issue #659).

use rvisor_blob::MemoryStore;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    SNAPSHOT_MANIFEST_VERSION, SavedClocks, SnapshotManifest, SnapshotMode, SnapshotParts,
};

fn base_manifest(guestfs_state: Option<Vec<u8>>) -> SnapshotManifest {
    SnapshotManifest {
        format_version: SNAPSHOT_MANIFEST_VERSION,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::X86_64,
        job_id: JobId::new(6, 59),
        parts: SnapshotParts::FS_AND_MEMORY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 1,
        parent_manifest: None,
        sandbox_epoch: 2,
        saved_clocks: SavedClocks {
            monotonic_ns: 1000,
            realtime_ns: 2000,
            boottime_ns: 1000,
        },
        table_entries: Vec::new(),
        memory_tree_root: None,
        memory_spaces: Vec::new(),
        file_contents: Vec::new(),
        fs_roots: Vec::new(),
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu: None,
        guestfs_state,
    }
}

#[test]
fn manifest_round_trip_with_none_and_some_guestfs_state() {
    let store = MemoryStore::new();

    // 1. Manifest without guestfs_state leaves MANIFEST_FLAG_HAS_GUESTFS_STATE (1 << 3) clear.
    let none_manifest = base_manifest(None);
    let env_none = none_manifest.to_envelope().unwrap();
    let flags_none = u16::from_le_bytes(env_none.payload[6..8].try_into().unwrap());
    assert_eq!(
        flags_none & (1 << 3),
        0,
        "MANIFEST_FLAG_HAS_GUESTFS_STATE must be clear when guestfs_state is None"
    );
    let (id_none, _) = none_manifest.commit(&store).unwrap();
    let loaded_none = SnapshotManifest::load(&store, &id_none).unwrap();
    assert_eq!(loaded_none, none_manifest);
    assert_eq!(loaded_none.guestfs_state, None);

    // 2. Manifest with guestfs_state sets MANIFEST_FLAG_HAS_GUESTFS_STATE and round-trips exact bytes.
    let payload = b"RVGF\x01\x00sample-guestfs-bytes".to_vec();
    let some_manifest = base_manifest(Some(payload.clone()));
    let env_some = some_manifest.to_envelope().unwrap();
    let flags_some = u16::from_le_bytes(env_some.payload[6..8].try_into().unwrap());
    assert_ne!(
        flags_some & (1 << 3),
        0,
        "MANIFEST_FLAG_HAS_GUESTFS_STATE must be set when guestfs_state is Some"
    );
    let (id_some, _) = some_manifest.commit(&store).unwrap();
    let loaded_some = SnapshotManifest::load(&store, &id_some).unwrap();
    assert_eq!(loaded_some, some_manifest);
    assert_eq!(
        loaded_some.guestfs_state.as_deref(),
        Some(payload.as_slice())
    );

    // 3. Legacy v1 manifest without guestfs_state still decodes cleanly with guestfs_state: None.
    let mut legacy_v1 = base_manifest(None);
    legacy_v1.format_version = 1;
    let wire_v1 = legacy_v1.encode().unwrap();
    let decoded_v1 = SnapshotManifest::decode(&wire_v1).unwrap();
    assert_eq!(decoded_v1, legacy_v1);
    assert_eq!(decoded_v1.guestfs_state, None);
}
