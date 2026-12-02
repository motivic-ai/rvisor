#![forbid(unsafe_code)]

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, MemoryStore};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    FsRootRef, RVIM_FS_KIND, SNAPSHOT_MANIFEST_VERSION, SavedClocks, SnapshotError,
    SnapshotManifest, SnapshotMode, SnapshotParts, VolumeMountManifestEntry,
};

fn base_manifest(
    format_version: u16,
    volume_mounts: Vec<VolumeMountManifestEntry>,
) -> SnapshotManifest {
    SnapshotManifest {
        format_version,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::X86_64,
        job_id: JobId::new(17, 10),
        parts: SnapshotParts::FS_ONLY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 1,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks {
            monotonic_ns: 100,
            realtime_ns: 200,
            boottime_ns: 300,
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
        guestfs_state: None,
        volume_mounts,
    }
}

#[test]
fn v4_volume_mounts_round_trip_and_intern_state_blob_ref() {
    let store = MemoryStore::new();
    let (state_blob, _) = store.put_data(b"volume-state-v2-placeholder").unwrap();

    let manifest = base_manifest(
        SNAPSHOT_MANIFEST_VERSION,
        vec![
            VolumeMountManifestEntry {
                volume_id: 42,
                mount_path: "/mnt/data".into(),
                read_only: false,
                state_blob: None,
            },
            VolumeMountManifestEntry {
                volume_id: 99,
                mount_path: "/mnt/ro".into(),
                read_only: true,
                state_blob: Some(state_blob),
            },
        ],
    );

    let env = manifest.to_envelope().unwrap();
    assert!(
        env.refs.contains(&state_blob),
        "non-empty state_blob must be interned in IndexEnvelope::refs"
    );
    assert_eq!(env.refs.len(), 1);

    let decoded = SnapshotManifest::from_envelope(&env).unwrap();
    assert_eq!(decoded, manifest);

    let (id, _) = manifest.commit(&store).unwrap();
    let loaded = SnapshotManifest::load(&store, &id).unwrap();
    assert_eq!(loaded, manifest);
}

#[test]
fn v3_and_older_manifests_decode_with_empty_volume_mounts() {
    let store = MemoryStore::new();
    let (rvim_blob, _) = store.put_data(b"rvim-root").unwrap();

    for ver in [1u16, 2u16, 3u16] {
        let mut m = base_manifest(ver, Vec::new());
        if ver == 3 {
            m.fs_roots.push(FsRootRef {
                mount_path: "/".into(),
                fs_kind: RVIM_FS_KIND.into(),
                root_blob: rvim_blob,
                lease_epoch: 0,
            });
        }
        let raw = m.encode().unwrap();
        let decoded = SnapshotManifest::decode(&raw).unwrap();
        assert_eq!(decoded.format_version, ver);
        assert!(decoded.volume_mounts.is_empty());
    }
}

#[test]
fn v4_empty_volume_mounts_and_v3_non_empty_are_rejected() {
    let err = base_manifest(4, Vec::new()).encode().unwrap_err();
    assert!(matches!(err, SnapshotError::InvalidManifest(_)), "{err:?}");

    // Wire-crafted v4 payload with volume_mounts count == 0 must be rejected.
    let v3_env = base_manifest(3, Vec::new()).to_envelope().unwrap();
    let mut payload = v3_env.payload.clone();
    payload[4..6].copy_from_slice(&4u16.to_le_bytes());
    payload.extend_from_slice(&0u32.to_le_bytes());
    let crafted = IndexEnvelope::new(v3_env.kind, v3_env.refs, payload);
    let err = SnapshotManifest::from_envelope(&crafted).unwrap_err();
    assert!(matches!(err, SnapshotError::InvalidManifest(_)), "{err:?}");

    // Older version carrying volume_mounts must be rejected.
    let entry = VolumeMountManifestEntry {
        volume_id: 1,
        mount_path: "/mnt/vol".into(),
        read_only: false,
        state_blob: None,
    };
    for ver in [1u16, 2u16, 3u16] {
        let err = base_manifest(ver, vec![entry.clone()])
            .encode()
            .unwrap_err();
        assert!(matches!(err, SnapshotError::InvalidManifest(_)), "{err:?}");
    }
}

#[test]
fn v4_rejects_duplicate_paths_non_normalised_paths_zero_state_blob_and_trailing_bytes() {
    let dup = base_manifest(
        4,
        vec![
            VolumeMountManifestEntry {
                volume_id: 1,
                mount_path: "/mnt/vol".into(),
                read_only: false,
                state_blob: None,
            },
            VolumeMountManifestEntry {
                volume_id: 2,
                mount_path: "/mnt/vol".into(),
                read_only: true,
                state_blob: None,
            },
        ],
    );
    assert!(matches!(
        dup.encode().unwrap_err(),
        SnapshotError::InvalidManifest(_)
    ));

    for bad_path in [
        "",
        "/",
        "mnt/vol",
        "/mnt/vol/",
        "/mnt//vol",
        "/mnt/./vol",
        "/mnt/../vol",
        "/mnt/vol\0x",
    ] {
        let m = base_manifest(
            4,
            vec![VolumeMountManifestEntry {
                volume_id: 7,
                mount_path: bad_path.into(),
                read_only: false,
                state_blob: None,
            }],
        );
        let err = m.encode().unwrap_err();
        assert!(
            matches!(err, SnapshotError::InvalidManifest(_)),
            "expected rejection for path {bad_path:?}, got {err:?}"
        );
    }

    let zero_blob = base_manifest(
        4,
        vec![VolumeMountManifestEntry {
            volume_id: 7,
            mount_path: "/mnt/vol".into(),
            read_only: false,
            state_blob: Some(BlobId::ZERO),
        }],
    );
    assert!(matches!(
        zero_blob.encode().unwrap_err(),
        SnapshotError::InvalidManifest(_)
    ));

    // Trailing bytes on a valid v4 manifest must be rejected.
    let valid = base_manifest(
        4,
        vec![VolumeMountManifestEntry {
            volume_id: 7,
            mount_path: "/mnt/vol".into(),
            read_only: false,
            state_blob: None,
        }],
    );
    let mut env = valid.to_envelope().unwrap();
    env.payload.push(0xAA);
    let err = SnapshotManifest::from_envelope(&env).unwrap_err();
    assert!(
        matches!(err, SnapshotError::InvalidManifest(ref msg) if msg.contains("trailing")),
        "{err:?}"
    );
}
