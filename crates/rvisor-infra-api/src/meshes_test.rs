use super::*;

#[test]
fn mesh_store_persists_across_restart_and_isolates_tenants() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("meshes.bin");

    let (m1, m2) = {
        let store = MeshStore::open(&path).unwrap();
        let m1 = store.create_or_get(10, "train-net", 1_000).unwrap();
        let m1_again = store.create_or_get(10, "train-net", 2_000).unwrap();
        assert_eq!(m1, m1_again);
        assert_ne!(m1.mesh_id & MESH_ID_BIT, 0);

        let m2 = store.create_or_get(20, "train-net", 1_500).unwrap();
        assert_ne!(m1.mesh_id, m2.mesh_id);
        assert_ne!(m2.mesh_id & MESH_ID_BIT, 0);
        (m1, m2)
    };

    // Reopen from disk: both mesh IDs and monotonic sequence must survive.
    let reopened = MeshStore::open(&path).unwrap();
    assert_eq!(reopened.get_by_id(10, m1.mesh_id), Some(m1.clone()));
    assert_eq!(reopened.get_by_id(10, m2.mesh_id), None);
    assert_eq!(reopened.get_by_id(20, m2.mesh_id), Some(m2.clone()));

    let m3 = reopened.create_or_get(10, "infer-net", 3_000).unwrap();
    assert!(m3.mesh_id > m2.mesh_id);

    // Tenant 10 cannot attach tenant 20's mesh ID.
    let err = reopened
        .resolve_create_meshes(10, &[], &[m2.mesh_id], 4_000)
        .unwrap_err();
    assert!(matches!(err, MeshStoreError::Forbidden(_)));

    // Tenant 10 cannot attach an unregistered high-bit mesh ID (prevents cross-tenant squatting).
    let unregistered = MESH_ID_BIT | 99_999;
    let err = reopened
        .resolve_create_meshes(10, &[], &[unregistered], 4_000)
        .unwrap_err();
    assert!(matches!(err, MeshStoreError::InvalidMeshId(_)));

    // Tenant 10 can resolve its own meshes canonically.
    let resolved = reopened
        .resolve_create_meshes(10, &["train-net".to_owned()], &[m3.mesh_id], 4_000)
        .unwrap();
    assert_eq!(resolved, [m1.mesh_id, m3.mesh_id, 0, 0]);
}

#[test]
fn resolve_create_meshes_empty_is_zero_alloc_fast_path() {
    let store = MeshStore::in_memory();
    assert_eq!(store.resolve_create_meshes(1, &[], &[], 0).unwrap(), [0; 4]);
}
