use super::*;
use std::sync::{Arc, Condvar, Mutex};

#[test]
fn ring_roundtrip_and_hostile_revoked_clear_cannot_revive_broker() {
    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());

    // Sealed memfd must reject truncation with EPERM.
    // SAFETY: Testing host kernel seal enforcement on valid open memfd.
    let trunc_rc = unsafe { libc::ftruncate(client_ring.fd().as_raw_fd(), 0) };
    assert_eq!(trunc_rc, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM)
    );

    let sr = Arc::clone(&server_ring);
    let worker = thread::spawn(move || {
        for expected_req in 1..=8u64 {
            loop {
                if let Some(job) = sr.try_claim() {
                    assert_eq!(job.request().request, expected_req);
                    job.complete(Ok(IoctlResult {
                        ret: expected_req as i32 * 10,
                    }));
                    break;
                }
                sr.wait_for_work(|| false);
            }
        }
    });

    // Timing is off by default so the hot path pays no clock reads.
    set_thread_ring_timing(false);
    take_thread_ring_ns();
    for i in 1..=4u64 {
        let res = client_ring
            .submit_and_wait(IoctlJobRequest::plain(BrokerFd(5), i, 0, 64))
            .unwrap();
        assert_eq!(res.ret, i as i32 * 10);
    }
    assert_eq!(take_thread_ring_ns(), 0, "default hot path does not time");

    set_thread_ring_timing(true);
    for i in 5..=8u64 {
        let res = client_ring
            .submit_and_wait(IoctlJobRequest::plain(BrokerFd(5), i, 0, 64))
            .unwrap();
        assert_eq!(res.ret, i as i32 * 10);
    }
    set_thread_ring_timing(false);
    worker.join().unwrap();
    assert!(take_thread_ring_ns() > 0, "opt-in submissions were timed");
    assert_eq!(take_thread_ring_ns(), 0, "and taking resets");

    // Broker revokes ring; even if hostile client overwrites `hdr.revoked` back to 0 in SHM,
    // broker's process-private `local_revoked` remains true and `try_claim` refuses work.
    server_ring.revoke();
    assert!(server_ring.is_revoked());
    client_ring.header().revoked.store(0, Ordering::SeqCst);
    assert!(server_ring.is_revoked());
    assert!(server_ring.try_claim().is_none());
}

/// A broker worker that saw `local_revoked` cancels the slot before `revoke` stores
/// `hdr.revoked`; if the broker dies there the waiter must still return.
#[test]
fn waiter_returns_on_a_slot_cancelled_before_hdr_revoked() {
    let server_ring = IoctlRing::create().unwrap();
    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = IoctlRing::from_fd(dup).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(client_ring.submit_and_wait(IoctlJobRequest::plain(BrokerFd(5), 1, 0, 0)));
    });
    let slot = &server_ring.header().slots[0];
    while slot.state.load(Ordering::SeqCst) != SLOT_SUBMITTED {
        thread::yield_now();
    }
    slot.state.store(SLOT_CANCELLED, Ordering::SeqCst);
    slot.done_futex.store(WAIT_REVOKED, Ordering::SeqCst);
    sys::futex_wake(&slot.done_futex, i32::MAX);
    let res = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("waiter still spinning on a cancelled slot");
    assert_eq!(res.unwrap_err(), BrokerError::NotActive);
}

#[test]
fn decoupled_slots_prevent_head_of_line_blocking_across_192_fast_ioctls() {
    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let slow_entered = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let mut workers = Vec::new();
    for _ in 0..2 {
        let sr = Arc::clone(&server_ring);
        let g = Arc::clone(&gate);
        let se = Arc::clone(&slow_entered);
        let st = Arc::clone(&stop);
        workers.push(thread::spawn(move || {
            while !st.load(Ordering::Acquire) {
                if let Some(job) = sr.try_claim() {
                    if job.request().request == 9999 {
                        se.store(true, Ordering::Release);
                        let (lock, cv) = &*g;
                        let mut released = lock.lock().unwrap();
                        while !*released {
                            released = cv.wait(released).unwrap();
                        }
                        job.complete(Ok(IoctlResult { ret: 9999 }));
                    } else {
                        let ret = job.request().request as i32;
                        job.complete(Ok(IoctlResult { ret }));
                    }
                    continue;
                }
                sr.wait_for_work(|| st.load(Ordering::Acquire));
            }
        }));
    }

    // Launch 1 slow blocking request (occupying slot 0).
    let cr_slow = Arc::clone(&client_ring);
    let slow_thread = thread::spawn(move || {
        cr_slow
            .submit_and_wait(IoctlJobRequest::plain(BrokerFd(1), 9999, 0, 0))
            .unwrap()
            .ret
    });

    while !slow_entered.load(Ordering::Acquire) {
        thread::yield_now();
    }

    // Stream 192 fast ioctls (3x ring capacity!) while slot 0 remains blocked!
    for i in 1..=192u64 {
        let res = client_ring
            .submit_and_wait(IoctlJobRequest::plain(BrokerFd(1), i, 0, 0))
            .unwrap();
        assert_eq!(res.ret, i as i32);
    }

    // Release slow request and verify clean completion.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    assert_eq!(slow_thread.join().unwrap(), 9999);

    stop.store(true, Ordering::Release);
    server_ring.revoke();
    for w in workers {
        w.join().unwrap();
    }
}

fn wait_until(limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !pred() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::yield_now();
    }
    true
}

#[test]
fn parse_spin_policy_precedence_and_defaults() {
    let parse = |ns, iters| parse_spin_policy_with_warn(ns, iters, |_, _| {});
    assert_eq!(
        parse(None, None),
        SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
    );
    assert_eq!(parse(None, Some("1024")), SpinPolicy::Iters(1024));
    assert_eq!(
        parse(Some("20000"), None),
        SpinPolicy::Time(Duration::from_nanos(20_000))
    );
    assert_eq!(parse(Some("0"), None), SpinPolicy::Time(Duration::ZERO));
    assert_eq!(
        parse(Some("15000"), Some("1024")),
        SpinPolicy::Time(Duration::from_nanos(15_000))
    );
    assert_eq!(
        parse(Some("not-a-number"), Some("512")),
        SpinPolicy::Iters(512)
    );
    assert_eq!(
        parse(None, Some("not-a-number")),
        SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
    );
    assert_eq!(
        parse(Some("50us"), Some("bad")),
        SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
    );
}

#[test]
fn parse_env_number_trims_whitespace_and_warns_only_on_malformed() {
    let mut warnings = Vec::new();
    assert_eq!(
        parse_spin_policy_with_warn(Some("  12345 \n"), Some("\t64 "), |k, v| {
            warnings.push((k.to_owned(), v.to_owned()));
        }),
        SpinPolicy::Time(Duration::from_nanos(12_345))
    );
    assert!(warnings.is_empty());

    assert_eq!(
        parse_spin_policy_with_warn(Some("   \t\n"), Some("  256 "), |k, v| {
            warnings.push((k.to_owned(), v.to_owned()));
        }),
        SpinPolicy::Iters(256)
    );
    assert!(warnings.is_empty());

    assert_eq!(
        parse_spin_policy_with_warn(Some(""), Some("  "), |k, v| {
            warnings.push((k.to_owned(), v.to_owned()));
        }),
        SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
    );
    assert!(warnings.is_empty());

    assert_eq!(
        parse_spin_policy_with_warn(Some(" 50us "), Some(" nope "), |k, v| {
            warnings.push((k.to_owned(), v.to_owned()));
        }),
        SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
    );
    assert_eq!(
        warnings,
        vec![
            ("RVISOR_GPUIO_SPIN_NS".to_owned(), " 50us ".to_owned()),
            ("RVISOR_GPUIO_SPIN".to_owned(), " nope ".to_owned()),
        ]
    );
}

#[test]
fn time_spin_returns_immediately_on_completion() {
    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
    let long_budget = SpinPolicy::Time(Duration::from_secs(5));

    let sr = Arc::clone(&server_ring);
    let worker = thread::spawn(move || {
        sr.wait_for_work_with_policy(|| false, long_budget);
        let job = sr.try_claim().expect("job queued");
        job.complete(Ok(IoctlResult { ret: 42 }));
    });

    let t0 = Instant::now();
    let res = client_ring
        .submit_and_wait_with_policy(
            IoctlJobRequest::plain(BrokerFd(1), 7, 0, 0),
            || true,
            long_budget,
        )
        .unwrap();
    let elapsed = t0.elapsed();
    worker.join().unwrap();

    assert_eq!(res.ret, 42);
    assert!(
        elapsed < Duration::from_secs(1),
        "spin waited {elapsed:?} instead of returning on completion"
    );
}

#[test]
fn time_spin_honours_deadline_before_futex_wait() {
    let budget = Duration::from_millis(20);
    let limit = Duration::from_secs(2);
    let policy = SpinPolicy::Time(budget);

    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let wake = Arc::new(AtomicBool::new(false));
    let sr = Arc::clone(&server_ring);
    let w = Arc::clone(&wake);
    let t0 = Instant::now();
    let sleeper = thread::spawn(move || {
        sr.wait_for_work_with_policy(|| w.load(Ordering::SeqCst), policy);
    });
    let entered = wait_until(limit, || {
        server_ring.header().server_sleepers.load(Ordering::SeqCst) != 0
    });
    let worker_spun = t0.elapsed();
    wake.store(true, Ordering::SeqCst);
    server_ring.wake_one_worker();
    sleeper.join().unwrap();
    assert!(
        entered,
        "worker did not enter futex wait within {limit:?} for budget {budget:?}"
    );
    assert!(
        worker_spun >= budget && worker_spun < limit,
        "worker entered futex after {worker_spun:?} for budget {budget:?}"
    );

    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
    let cr = Arc::clone(&client_ring);
    let t1 = Instant::now();
    let submitter = thread::spawn(move || {
        cr.submit_and_wait_with_policy(
            IoctlJobRequest::plain(BrokerFd(1), 11, 0, 0),
            || true,
            policy,
        )
    });
    let slot = &server_ring.header().slots[0];
    let entered = wait_until(limit, || {
        slot.done_futex.load(Ordering::SeqCst) == WAIT_SLEEPING
    });
    let client_spun = t1.elapsed();
    if !entered {
        server_ring.revoke();
        let _ = submitter.join();
        panic!("client did not enter futex wait within {limit:?} for budget {budget:?}");
    }
    let job = server_ring.try_claim().expect("job waiting");
    job.complete(Ok(IoctlResult { ret: 99 }));
    assert_eq!(submitter.join().unwrap().unwrap().ret, 99);
    assert!(
        client_spun >= budget && client_spun < limit,
        "client entered futex after {client_spun:?} for budget {budget:?}"
    );
}

#[test]
fn zero_time_budget_skips_spin_and_enters_futex_wait() {
    let mut polls = 0u32;
    assert!(!spin_until(SpinPolicy::Time(Duration::ZERO), || {
        polls += 1;
        false
    }));
    assert_eq!(polls, 0);

    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
    let zero = SpinPolicy::Time(Duration::ZERO);

    let sr = Arc::clone(&server_ring);
    let wake = Arc::new(AtomicBool::new(false));
    let w = Arc::clone(&wake);
    let worker_polls = Arc::new(AtomicU32::new(0));
    let wp = Arc::clone(&worker_polls);
    let waiter = thread::spawn(move || {
        sr.wait_for_work_with_policy(
            || {
                wp.fetch_add(1, Ordering::Relaxed);
                w.load(Ordering::SeqCst)
            },
            zero,
        );
    });
    while server_ring.header().server_sleepers.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    assert!(
        worker_polls.load(Ordering::Relaxed) <= 2,
        "zero budget polled should_wake {} times before futex wait",
        worker_polls.load(Ordering::Relaxed)
    );
    wake.store(true, Ordering::SeqCst);
    server_ring.wake_one_worker();
    waiter.join().unwrap();

    let cr = Arc::clone(&client_ring);
    let submitter = thread::spawn(move || {
        cr.submit_and_wait_with_policy(IoctlJobRequest::plain(BrokerFd(1), 13, 0, 0), || true, zero)
    });
    let slot = &server_ring.header().slots[0];
    while slot.done_futex.load(Ordering::SeqCst) != WAIT_SLEEPING {
        thread::yield_now();
    }
    let job = server_ring.try_claim().expect("job waiting");
    job.complete(Ok(IoctlResult { ret: 13 }));
    assert_eq!(submitter.join().unwrap().unwrap().ret, 13);
}

#[test]
fn revoke_during_time_spin_cancels_immediately() {
    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
    let long_budget = SpinPolicy::Time(Duration::from_secs(5));

    let sr = Arc::clone(&server_ring);
    let worker = thread::spawn(move || {
        sr.wait_for_work_with_policy(|| false, long_budget);
    });
    let cr = Arc::clone(&client_ring);
    let submitter = thread::spawn(move || {
        cr.submit_and_wait_with_policy(
            IoctlJobRequest::plain(BrokerFd(1), 19, 0, 0),
            || true,
            long_budget,
        )
    });

    let slot = &server_ring.header().slots[0];
    while slot.state.load(Ordering::SeqCst) != SLOT_SUBMITTED {
        thread::yield_now();
    }
    let t0 = Instant::now();
    server_ring.revoke();
    let res = submitter.join().unwrap();
    worker.join().unwrap();
    let elapsed = t0.elapsed();

    assert_eq!(res.unwrap_err(), BrokerError::NotActive);
    assert!(
        elapsed < Duration::from_secs(1),
        "revoke waited {elapsed:?} instead of cancelling during spin"
    );
}

#[test]
fn slot_cancelled_during_time_spin_returns_immediately() {
    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
    let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
    let long_budget = SpinPolicy::Time(Duration::from_secs(5));

    let cr = Arc::clone(&client_ring);
    let submitter = thread::spawn(move || {
        cr.submit_and_wait_with_policy(
            IoctlJobRequest::plain(BrokerFd(5), 1, 0, 0),
            || true,
            long_budget,
        )
    });

    let limit = Duration::from_secs(2);
    let submitted = wait_until(limit, || {
        server_ring.header().submit_seq.load(Ordering::SeqCst) != 0
    });
    if !submitted {
        server_ring.revoke();
        let _ = submitter.join();
        panic!("submitter did not publish submission within {limit:?}");
    }

    let slot = &server_ring.header().slots[0];
    let t0 = Instant::now();
    slot.state.store(SLOT_CANCELLED, Ordering::SeqCst);
    slot.done_futex.store(WAIT_REVOKED, Ordering::SeqCst);
    sys::futex_wake(&slot.done_futex, i32::MAX);
    let res = submitter.join().unwrap();
    let elapsed = t0.elapsed();

    assert_eq!(res.unwrap_err(), BrokerError::NotActive);
    assert!(
        elapsed < limit,
        "cancelled slot waited {elapsed:?} instead of returning during spin"
    );
}

#[test]
fn worker_revoke_during_time_spin_returns_immediately() {
    let server_ring = Arc::new(IoctlRing::create().unwrap());
    let long_budget = SpinPolicy::Time(Duration::from_secs(5));
    let entered = Arc::new(AtomicBool::new(false));

    let sr = Arc::clone(&server_ring);
    let e = Arc::clone(&entered);
    let worker = thread::spawn(move || {
        sr.wait_for_work_with_policy(
            || {
                e.store(true, Ordering::Release);
                false
            },
            long_budget,
        );
    });

    let limit = Duration::from_secs(2);
    let started = wait_until(limit, || entered.load(Ordering::Acquire));
    if !started {
        server_ring.revoke();
        let _ = worker.join();
        panic!("worker did not enter spin within {limit:?}");
    }

    let t0 = Instant::now();
    server_ring.revoke();
    worker.join().unwrap();
    let elapsed = t0.elapsed();

    assert!(
        elapsed < limit,
        "worker revoke waited {elapsed:?} instead of returning during spin"
    );
}
