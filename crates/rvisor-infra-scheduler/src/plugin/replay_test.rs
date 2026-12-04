use super::*;

#[test]
fn replay_decode_rejects_invalid_affinity_tier_and_trailing_bytes() {
    let batch = RecordedBatch {
        batch_id: 7,
        shard_id: 1,
        seed: 42,
        sample_k: 0,
        workers: Vec::new(),
        remembered_localities: Vec::new(),
        requests: Vec::new(),
        reservations: Vec::new(),
        live_outcomes: vec![PlacementDecision {
            job_id: JobId::new(1, 9),
            worker_id: Some(12),
            affinity_tier: AffinityTier::Az,
            score: 100,
            fallback_reason: FallbackReason::None,
        }],
    };
    let bin = batch.encode();
    assert_eq!(RecordedBatch::decode(&bin).expect("decode valid"), batch);

    let mut with_trailing = bin.clone();
    with_trailing.extend_from_slice(&[1, 2, 3]);
    assert_eq!(
        RecordedBatch::decode(&with_trailing),
        Err(ReplayDecodeError::TrailingBytes(3))
    );

    // In live_outcomes, affinity_tier sits 11 bytes before the end:
    // affinity_tier (1 B) + score (8 B) + fallback (2 B) = 11 bytes.
    let aff_pos = bin.len() - 11;
    let mut bad_aff = bin;
    bad_aff[aff_pos] = 5;
    assert_eq!(
        RecordedBatch::decode(&bad_aff),
        Err(ReplayDecodeError::InvalidDiscriminant("affinity_tier", 5))
    );
}

#[test]
fn replay_decode_rejects_v1_and_v2_formats() {
    let batch = RecordedBatch {
        batch_id: 1,
        shard_id: 0,
        seed: 9,
        sample_k: 0,
        workers: Vec::new(),
        remembered_localities: Vec::new(),
        requests: Vec::new(),
        reservations: Vec::new(),
        live_outcomes: Vec::new(),
    };
    let mut bin = batch.encode();
    assert_eq!(bin[4..8], REPLAY_VERSION.to_le_bytes());
    for version in [1u32, 2] {
        bin[4..8].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            RecordedBatch::decode(&bin),
            Err(ReplayDecodeError::UnsupportedVersion(version))
        );
    }
}
