#![forbid(unsafe_code)]

//! Comprehensive unit, edge-case, codec-fuzz, and randomized invariant tests for `rvisor-lease`.

use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_lease::{
    AcquireOutcome, CODEC_VERSION, COMMAND_MAGIC, Clock, FencingToken, JobId, LeaderTerm,
    LeaseCheckError, LeaseCheckOk, LeaseCommand, LeaseConfig, LeaseEngine, LeaseError, LeaseEvent,
    LeaseGrant, LeaseMode, MAX_KEY_LEN, ManualClock, RevokeReason, SNAPSHOT_MAGIC, SystemClock,
    VolumeLeaseAdapter, VolumeResourceKey, WireError, decode_command, decode_snapshot,
    encode_command, encode_snapshot, is_supported_codec_version,
};

fn cfg_default() -> LeaseConfig {
    LeaseConfig {
        default_ttl_ms: 1_000,
        max_ttl_ms: 10_000,
        recall_silence_ms: 5_000,
        leader_grace_ms: 10_000,
        max_reentrant_depth: 4,
    }
}

fn unwrap_grant(res: Result<AcquireOutcome, LeaseError>) -> LeaseGrant {
    match res.expect("acquire must succeed") {
        AcquireOutcome::Granted(g) => g,
        other => panic!("expected Granted, got {other:?}"),
    }
}

mod codec_and_properties;
mod lifecycle_and_recall;
mod regressions;
