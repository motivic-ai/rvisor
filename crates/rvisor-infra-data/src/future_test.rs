use std::sync::Arc;
use std::thread;

use rvisor_blob::MemoryStore;

use super::*;
use crate::catalog::DEFAULT_BLOB_SPILL_THRESHOLD;

enum Waiter {
    Await,
    Subscriber,
}

fn assert_wakes(waiter: Waiter, resolve: fn(&FutureObject, StoredValue)) {
    let future = FutureObject::new(1, 2);
    let spiller = BlobSpiller::new(Arc::new(MemoryStore::new()), DEFAULT_BLOB_SPILL_THRESHOLD);
    let shutdown = AtomicBool::new(false);
    let limit = Duration::from_secs(5);
    thread::scope(|scope| {
        let before_spawn = Instant::now();
        let return_by = before_spawn + Duration::from_secs(10);
        let handle = scope.spawn(|| {
            let payload = match waiter {
                Waiter::Await => {
                    future
                        .await_result(1, 30_000, &spiller, &shutdown, None)
                        .unwrap()
                        .payload
                }
                Waiter::Subscriber => {
                    let (_, id, _) = future.register_subscriber(1, "subscriber").unwrap();
                    future
                        .wait_delivery("subscriber", id, 30_000, &spiller, &shutdown, None)
                        .unwrap()
                        .payload
                }
            };
            (payload, Instant::now())
        });

        let park_by = Instant::now() + limit;
        let parked = loop {
            // Acquiring this lock observes the count after wait_timeout released the lock.
            if future.inner.lock().unwrap().waiters == 1 {
                break true;
            }
            if Instant::now() >= park_by {
                break false;
            }
            thread::sleep(Duration::from_millis(1));
        };
        let start = Instant::now();
        if parked {
            resolve(&future, StoredValue::from_slice(b"ready"));
        } else {
            future.close_and_wake();
        }
        let (payload, returned) = handle.join().unwrap();
        assert!(
            returned <= return_by,
            "inconclusive schedule: waiter returned {:?} after the pre-spawn timestamp (limit 10s)",
            returned.duration_since(before_spawn)
        );
        assert!(parked, "waiter did not park within {limit:?}");
        assert_eq!(payload, b"ready");
        let elapsed = returned.duration_since(start);
        assert!(elapsed <= limit, "waiter returned after {elapsed:?}");
    });
}

fn resolve(future: &FutureObject, payload: StoredValue) {
    future.resolve(2, false, 0, payload, 1).unwrap();
}

fn commit(future: &FutureObject, payload: StoredValue) {
    future.commit_resolve(1, false, 0, payload);
}

fn replay(future: &FutureObject, payload: StoredValue) {
    future.replay_resolve(1, false, 0, payload);
}

#[test]
fn resolve_wakes_parked_await() {
    assert_wakes(Waiter::Await, resolve);
}

#[test]
fn resolve_wakes_parked_subscriber() {
    assert_wakes(Waiter::Subscriber, resolve);
}

#[test]
fn commit_resolve_wakes_parked_await() {
    assert_wakes(Waiter::Await, commit);
}

#[test]
fn commit_resolve_wakes_parked_subscriber() {
    assert_wakes(Waiter::Subscriber, commit);
}

#[test]
fn replay_resolve_wakes_parked_await() {
    assert_wakes(Waiter::Await, replay);
}

#[test]
fn replay_resolve_wakes_parked_subscriber() {
    assert_wakes(Waiter::Subscriber, replay);
}
