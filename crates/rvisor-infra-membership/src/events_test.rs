use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

#[test]
fn event_hub_bounded_queue_close_and_departure_hooks() {
    let hub = EventHub::new();
    let sub = hub.subscribe();
    assert_eq!(hub.subscriber_count(), 1);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let hook_id = hub.register_departure_hook(move |wid, lt, reason| {
        assert_eq!(wid, 7);
        assert_eq!(lt, LeaseTerm(3));
        assert_eq!(reason, DepartureReason::CloudTerminated);
        calls_c.fetch_add(1, Ordering::Relaxed);
    });

    // Overflow subscriber queue by 5 events -> drops oldest, never blocks.
    for i in 0..(MAX_SUBSCRIBER_QUEUE_LEN + 5) {
        hub.publish(MembershipEvent::WorkerDraining {
            worker_id: i as WorkerId,
            lease_term: LeaseTerm(1),
            drain_until_ms: 1000,
        });
    }
    assert_eq!(sub.dropped_count(), 5);
    assert_eq!(
        sub.recv_sequenced_timeout(Duration::from_millis(50)),
        Err(RecvSequencedError::Lagged(5))
    );
    // First surviving event should be worker_id 5.
    assert_eq!(
        sub.try_recv(),
        Some(MembershipEvent::WorkerDraining {
            worker_id: 5,
            lease_term: LeaseTerm(1),
            drain_until_ms: 1000,
        })
    );

    // Departure hook fires on WorkerDeparted and stops after unregister.
    hub.publish(MembershipEvent::WorkerDeparted {
        worker_id: 7,
        lease_term: LeaseTerm(3),
        reason: DepartureReason::CloudTerminated,
    });
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(hub.unregister_departure_hook(hook_id));
    hub.publish(MembershipEvent::WorkerDeparted {
        worker_id: 7,
        lease_term: LeaseTerm(3),
        reason: DepartureReason::CloudTerminated,
    });
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // disconnect_subscribers closes existing sub while allowing new subscribers.
    hub.disconnect_subscribers();
    while sub.try_recv().is_some() {}
    assert_eq!(
        sub.recv_timeout(Duration::from_millis(50)),
        Err(RecvTimeoutError::Closed)
    );
    let sub2 = hub.subscribe();
    assert_eq!(hub.subscriber_count(), 1);
    let seq = hub.publish(MembershipEvent::WorkerDraining {
        worker_id: 99,
        lease_term: LeaseTerm(1),
        drain_until_ms: 500,
    });
    assert_eq!(
        sub2.recv_sequenced_timeout(Duration::from_millis(50)),
        Ok((
            seq,
            MembershipEvent::WorkerDraining {
                worker_id: 99,
                lease_term: LeaseTerm(1),
                drain_until_ms: 500,
            }
        ))
    );

    // Permanent close_all prevents future subscriptions from staying open.
    hub.close_all();
    assert_eq!(
        sub2.recv_timeout(Duration::from_millis(50)),
        Err(RecvTimeoutError::Closed)
    );
}

#[test]
fn recv_timeout_handles_duration_max_without_overflow_panic() {
    let hub = EventHub::new();
    let sub = hub.subscribe();
    hub.publish(MembershipEvent::WorkerDraining {
        worker_id: 1,
        lease_term: LeaseTerm(1),
        drain_until_ms: 10,
    });
    let ev = sub.recv_timeout(Duration::MAX).expect("no overflow panic");
    assert!(matches!(ev, MembershipEvent::WorkerDraining { .. }));
}
