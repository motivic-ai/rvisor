use std::fs;
use std::path::Path;
use std::time::Duration;

use super::{
    MaintenanceEvent, MaintenanceKind, parse_maintenance, read_exit_reason, select_exit_reason,
};
use crate::GuestInterface;

#[test]
fn parse_three_token_known_and_unknown_kinds() {
    let p = Path::new("/run/rvisor/maintenance");
    assert!(parse_maintenance("   \n\n", p).unwrap().is_empty());

    let list = parse_maintenance(
        "m-1 migrate 30000\nm-2 pause 5000\nm-3 terminate 1500\nm-4 renumber 9000\nm-5 evacuate 4200\n",
        p,
    )
    .unwrap();
    assert_eq!(list.len(), 5);
    assert_eq!(list[0].kind, MaintenanceKind::Migrate);
    assert_eq!(list[0].remaining(), Duration::from_millis(30_000));
    assert_eq!(list[0].reason, None);
    assert_eq!(list[0].reason_str(), None);
    assert_eq!(list[1].kind, MaintenanceKind::Pause);
    assert_eq!(list[2].kind, MaintenanceKind::Terminate);
    assert_eq!(list[3].kind, MaintenanceKind::Renumber);
    assert_eq!(list[4].kind, MaintenanceKind::Unknown("evacuate".into()));
    assert_eq!(list[4].kind.as_str(), "evacuate");
}

#[test]
fn parse_four_token_with_reasons_and_json_encoding() {
    let p = Path::new("/run/rvisor/maintenance");
    let raw = "\
m-1 terminate 5000 quota_exhausted\n\
m-2 terminate 10000 preempted\n\
m-3 pause 2500 idle_pause\n\
m-4 migrate 8000\n";
    let list = parse_maintenance(raw, p).unwrap();
    assert_eq!(list.len(), 4);

    assert_eq!(list[0].id, "m-1");
    assert_eq!(list[0].kind, MaintenanceKind::Terminate);
    assert_eq!(list[0].remaining_ms, 5000);
    assert_eq!(list[0].reason_str(), Some("quota_exhausted"));

    assert_eq!(list[1].reason_str(), Some("preempted"));
    assert_eq!(list[2].kind, MaintenanceKind::Pause);
    assert_eq!(list[2].reason_str(), Some("idle_pause"));
    assert_eq!(list[3].reason_str(), None);

    // JSON includes `"reason"` when present and omits it when `None`.
    let json_with_reason = list[0].to_json().to_compact_string();
    assert_eq!(
        json_with_reason,
        r#"{"id":"m-1","kind":"terminate","remaining_ms":5000,"reason":"quota_exhausted"}"#
    );
    let json_without_reason = list[3].to_json().to_compact_string();
    assert_eq!(
        json_without_reason,
        r#"{"id":"m-4","kind":"migrate","remaining_ms":8000}"#
    );
}

#[test]
fn parse_rejects_malformed_token_counts_and_control_chars() {
    let p = Path::new("/run/rvisor/maintenance");
    for bad in [
        "only-id\n",
        "m-1 migrate\n",
        "m-1 migrate nope\n",
        "m-1 migrate -5\n",
        "m-1 terminate 1000 quota_exhausted extra\n",
        "m-1 terminate 1000 bad\x00reason\n",
        "m-1 terminate 1000 bad\x07reason\n",
        "m-1 terminate 1000 bad\x1breason\n",
        "m-1 terminate 1000 bad\x7freason\n",
    ] {
        assert!(
            parse_maintenance(bad, p).unwrap_err().is_parse_error(),
            "expected parse error for `{bad:?}`"
        );
    }
}

#[test]
fn select_and_read_exit_reason_prefers_urgent_terminate() {
    let events = vec![
        MaintenanceEvent {
            id: "m-1".into(),
            kind: MaintenanceKind::Migrate,
            remaining_ms: 1000,
            reason: Some("host_drain".into()),
        },
        MaintenanceEvent {
            id: "m-2".into(),
            kind: MaintenanceKind::Terminate,
            remaining_ms: 5000,
            reason: Some("preempted".into()),
        },
        MaintenanceEvent {
            id: "m-3".into(),
            kind: MaintenanceKind::Terminate,
            remaining_ms: 2000,
            reason: Some("quota_exhausted".into()),
        },
    ];
    assert_eq!(select_exit_reason(&events), Some("quota_exhausted"));

    // Falls back to event kind when 3-token notice has no reason.
    let no_reason = vec![MaintenanceEvent {
        id: "m-4".into(),
        kind: MaintenanceKind::Terminate,
        remaining_ms: 3000,
        reason: None,
    }];
    assert_eq!(select_exit_reason(&no_reason), Some("terminate"));

    // Falls back to most urgent non-terminate event when no terminate event exists.
    let pause_only = vec![MaintenanceEvent {
        id: "m-5".into(),
        kind: MaintenanceKind::Pause,
        remaining_ms: 1500,
        reason: Some("idle_pause".into()),
    }];
    assert_eq!(select_exit_reason(&pause_only), Some("idle_pause"));
    assert_eq!(select_exit_reason(&[]), None);

    // End-to-end file read via `read_exit_reason` and `GuestInterface::read_exit_reason`.
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-guest-exit-reason-")
        .tempdir()
        .expect("create tempdir");
    assert_eq!(read_exit_reason(tmp.path()), None);

    fs::write(
        tmp.path().join("maintenance"),
        "evt-1 terminate 4000 quota_exhausted\n",
    )
    .unwrap();
    assert_eq!(
        read_exit_reason(tmp.path()).as_deref(),
        Some("quota_exhausted")
    );
    let guest = GuestInterface::from_paths(tmp.path(), tmp.path());
    assert_eq!(guest.read_exit_reason().as_deref(), Some("quota_exhausted"));

    // Empty maintenance file -> None.
    fs::write(tmp.path().join("maintenance"), "\n").unwrap();
    assert_eq!(read_exit_reason(tmp.path()), None);
}
