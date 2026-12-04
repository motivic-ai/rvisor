use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use super::conn::encode_bounded_end_stream_error;
use super::listener::try_acquire_conn_slot;
use super::*;
use crate::wire::{FLAG_DURABLE, FLAG_STALE_OK, RpcError, StatusCode};

#[test]
fn server_config_defaults_to_v2_only() {
    let cfg = RvrpServerConfig::default();
    assert_eq!(cfg.min_version, 2);
    assert_eq!(cfg.max_version, 2);
}

#[test]
fn request_context_flags_and_case_insensitive_meta() {
    let ctx = RequestContext {
        method_id: 1,
        stream_id: 3,
        flags: FLAG_DURABLE | FLAG_STALE_OK,
        deadline_at: Instant::now(),
        auth_token: Some("tok".to_owned()),
        metadata: vec![("X-Request-Id".to_owned(), "abc".to_owned())],
    };
    assert!(ctx.is_durable());
    assert!(ctx.is_stale_ok());
    assert_eq!(ctx.meta("x-request-id"), Some("abc"));
    assert_eq!(ctx.meta("missing"), None);
}

#[test]
fn encode_bounded_end_stream_error_truncates_on_utf8_boundary() {
    // Each 'é' is 2 bytes in UTF-8; cap=5 must truncate to 4 bytes ("éé").
    let err = RpcError::with_details(StatusCode::Internal, "éééé", vec![1, 2, 3, 4]);
    let (flags, payload) = encode_bounded_end_stream_error(&err, 5);
    assert_eq!(flags, 0);
    assert_eq!(std::str::from_utf8(&payload).unwrap(), "éé");
}

#[test]
fn try_acquire_conn_slot_enforces_limit_and_releases_on_drop() {
    let active = Arc::new(AtomicUsize::new(0));
    let g1 = try_acquire_conn_slot(&active, Some(2)).expect("slot 1");
    let g2 = try_acquire_conn_slot(&active, Some(2)).expect("slot 2");
    assert!(try_acquire_conn_slot(&active, Some(2)).is_none());
    assert_eq!(active.load(Ordering::Acquire), 2);
    drop(g1);
    assert_eq!(active.load(Ordering::Acquire), 1);
    let _g3 = try_acquire_conn_slot(&active, Some(2)).expect("slot 3 after release");
    assert_eq!(active.load(Ordering::Acquire), 2);
    drop(g2);
}
