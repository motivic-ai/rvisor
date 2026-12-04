use super::*;

#[test]
fn default_build_tier_is_spot() {
    assert_eq!(DEFAULT_BUILD_TIER, JobTier::Spot);
}

#[test]
fn build_id_round_trip_is_bijective() {
    for (shard, seq) in [(0u16, 1u64), (7, 42), (u16::MAX, u64::MAX)] {
        let job_id = JobId::new(shard, seq);
        let encoded = format_build_id(job_id);
        assert!(encoded.starts_with(rvisor_common::id::ID_PREFIX_BUILD));
        assert_eq!(parse_build_id(&encoded).unwrap(), job_id);
    }
    assert!(parse_build_id("job-00000000000000000001").is_err());
    assert!(parse_build_id("build-short").is_err());
}

#[test]
fn context_and_image_opaque_ids_are_deterministic_and_store_resolves_context() {
    let blob = hash_index(b"example-context-tar");
    let ctx_id = format_build_context_id(&blob);
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_BUILD_CTX, &ctx_id)
            .is_ok()
    );
    assert_eq!(ctx_id, format_build_context_id(&blob));

    let img_id = format_image_id(&blob);
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_IMAGE, &img_id).is_ok()
    );
    assert_eq!(img_id, format_image_id(&blob));
    assert_ne!(ctx_id, img_id);

    let store = ImageBuildStore::new();
    store.record_context(1, blob).unwrap();
    assert_eq!(store.resolve_context_id(1, &ctx_id), Ok(blob));
    assert_eq!(
        store.resolve_context_id(2, &ctx_id),
        Err(ContextCheckError::NotFound)
    );

    let receipt = ImageBuildReceipt {
        image: blob,
        build_index: hash_index(b"example-build-index"),
        cache_hits: 0,
        cache_misses: 1,
        step_snapshots_written: 1,
    };
    store.record_build_success(JobId::new(0, 1), 1, &receipt);
    assert_eq!(store.resolve_built_image(1, &img_id), Some(blob));
    assert_eq!(store.resolve_built_image(2, &img_id), None);
    assert_eq!(store.resolve_built_image_any(&img_id), Some(blob));
}
