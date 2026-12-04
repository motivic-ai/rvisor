//! Unit tests for [`DrainControl`] and JSON command dispatch.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rvisor_common::clock::ManualClock;

use super::{DrainControl, DrainSnapshot, dispatch_drain_command};

#[test]
fn drain_uncordon_transitions_and_hooks() {
    let clock = Arc::new(ManualClock::new(1_750_000_000_000));
    let ctrl = DrainControl::with_clock(Arc::clone(&clock) as Arc<dyn rvisor_common::clock::Clock>);
    let notifications = Arc::new(AtomicUsize::new(0));
    let notif_clone = Arc::clone(&notifications);
    ctrl.on_change(move |_snap| {
        notif_clone.fetch_add(1, Ordering::Relaxed);
    });

    assert!(!ctrl.is_draining());
    let init = ctrl.snapshot();
    assert!(!init.draining);
    assert_eq!(init.reason, None);
    assert_eq!(init.transitions, 0);

    // Uncordon while already active is a no-op.
    let noop = ctrl.uncordon();
    assert!(!noop.draining);
    assert_eq!(noop.transitions, 0);
    assert_eq!(notifications.load(Ordering::Relaxed), 0);

    // Drain transitions state and fires hook.
    clock.advance_ms(500);
    let drained = ctrl.drain(Some("kernel upgrade".into()));
    assert!(ctrl.is_draining());
    assert!(drained.draining);
    assert_eq!(drained.reason.as_deref(), Some("kernel upgrade"));
    assert_eq!(drained.updated_at_unix_ms, 1_750_000_000_500);
    assert_eq!(drained.transitions, 1);
    assert_eq!(notifications.load(Ordering::Relaxed), 1);

    // Re-draining updates reason without bumping transitions or firing duplicate hook.
    clock.advance_ms(250);
    let redrained = ctrl.drain(Some("hardware swap".into()));
    assert_eq!(redrained.reason.as_deref(), Some("hardware swap"));
    assert_eq!(redrained.transitions, 1);
    assert_eq!(notifications.load(Ordering::Relaxed), 1);

    // Uncordon clears reason, bumps transitions, and fires hook.
    clock.advance_ms(250);
    let active = ctrl.uncordon();
    assert!(!ctrl.is_draining());
    assert!(!active.draining);
    assert_eq!(active.reason, None);
    assert_eq!(active.updated_at_unix_ms, 1_750_000_001_000);
    assert_eq!(active.transitions, 2);
    assert_eq!(notifications.load(Ordering::Relaxed), 2);
}

#[test]
fn dispatch_drain_command_json_roundtrip() {
    let clock = Arc::new(ManualClock::new(42_000));
    let ctrl = DrainControl::with_clock(clock);

    let r1 = dispatch_drain_command(&ctrl, r#"{"action":"drain","reason":"spot"}"#);
    let s1 = DrainSnapshot::from_json_str(&r1).expect("parse drain resp");
    assert!(s1.draining);
    assert_eq!(s1.reason.as_deref(), Some("spot"));
    assert_eq!(s1.transitions, 1);

    let r2 = dispatch_drain_command(&ctrl, r#"{"action":"status"}"#);
    let s2 = DrainSnapshot::from_json_str(&r2).expect("parse status resp");
    assert_eq!(s2, s1);

    let r3 = dispatch_drain_command(&ctrl, r#"{"action":"uncordon"}"#);
    let s3 = DrainSnapshot::from_json_str(&r3).expect("parse uncordon resp");
    assert!(!s3.draining);
    assert_eq!(s3.reason, None);
    assert_eq!(s3.transitions, 2);

    let bad = dispatch_drain_command(&ctrl, r#"{"action":"reboot"}"#);
    assert!(bad.contains("error"));
    assert!(DrainSnapshot::from_json_str(&bad).is_err());
}
