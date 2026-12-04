use super::harness::{STATE_ENTRY_LEN, STATE_HEADER_LEN, WorkerStateEnvelope};
use super::*;

#[test]
fn state_envelope_roundtrip_and_checksum() {
    let env = WorkerStateEnvelope::build(42, 17);
    let bytes = env.encode();
    assert_eq!(bytes.len(), STATE_HEADER_LEN + 17 * STATE_ENTRY_LEN);
    let decoded = WorkerStateEnvelope::decode(&bytes).expect("decode should succeed");
    assert_eq!(decoded, env);

    let mut corrupted = bytes.clone();
    corrupted[STATE_HEADER_LEN + 3] ^= 0x01;
    assert!(WorkerStateEnvelope::decode(&corrupted).is_err());
}

#[test]
fn latency_stats_percentiles() {
    let stats = LatencyStats::from_samples(&[10.0, 2.0, 4.0, 8.0, 6.0]).unwrap();
    assert_eq!(stats.min, 2.0);
    assert_eq!(stats.p50, 6.0);
    assert_eq!(stats.p95, 10.0);
    assert_eq!(stats.max, 10.0);
}
