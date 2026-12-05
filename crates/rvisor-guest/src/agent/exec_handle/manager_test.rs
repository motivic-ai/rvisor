use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    MAX_EXEC_TIMEOUT_MS, RuntimeExec, RuntimeExecStart, RuntimeExecState, RuntimeExecStreamEvent,
    RuntimeExecStreamKind,
};

use super::{
    ERRNO_EBUSY, ERRNO_EINVAL, ERRNO_ENOENT, ExecSession, ManagedExecManager, PollTimeout,
    poll_wait,
};
use crate::agent::AgentConfig;

fn sh_start(script: &str, detached: bool, stream: bool) -> RuntimeExecStart {
    RuntimeExecStart {
        exec: RuntimeExec {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 5_000,
        },
        detached,
        stream,
        max_output_buffer_bytes: 0,
        stdin: None,
    }
}

#[test]
fn poll_wait_handles_infinite_deadline_and_post_exit_drain() {
    let t0 = Instant::now();
    let dl = t0 + Duration::from_millis(100);
    let dd = t0 + Duration::from_millis(120);

    // Detached (no deadline, not exited): infinite poll with zero wakeups.
    assert_eq!(poll_wait(t0, None, None), PollTimeout::Infinite);

    // Bounded (deadline set, not exited): remaining duration until expiry.
    assert_eq!(
        poll_wait(t0 + Duration::from_millis(30), Some(dl), None),
        PollTimeout::Duration(Duration::from_millis(70))
    );
    assert_eq!(poll_wait(dl, Some(dl), None), PollTimeout::Expired);

    // Post-exit drain ignores exec deadline and saturates at zero.
    assert_eq!(
        poll_wait(dl + Duration::from_millis(5), Some(dl), Some(dd)),
        PollTimeout::Duration(Duration::from_millis(15))
    );
    assert_eq!(
        poll_wait(dd + Duration::from_millis(10), Some(dl), Some(dd)),
        PollTimeout::Duration(Duration::ZERO)
    );
}

#[test]
fn session_subscribe_replays_truncation_chunks_and_live_done() {
    let pid = rustix::process::getpid();
    let session = Arc::new(ExecSession::new(7, 42, pid, 8));
    session.push_chunk(RuntimeExecStreamKind::Stdout, b"0123456789ab");
    // Ring holds "456789ab" (offsets 4..12).

    let mut rx = session.subscribe_with_capacity(0, 0, 16);
    session.push_chunk(RuntimeExecStreamKind::Stdout, b"cd");
    session.push_chunk(RuntimeExecStreamKind::Stderr, b"err!");
    session.finish(RuntimeExecState::Exited {
        exit_code: 0,
        signal: None,
    });

    let mut events = Vec::new();
    while let Some(ev) = rx.recv() {
        events.push(ev);
    }

    assert_eq!(
        events,
        vec![
            RuntimeExecStreamEvent::Truncated {
                exec_id: 7,
                stream: RuntimeExecStreamKind::Stdout,
                dropped_until: 4,
            },
            RuntimeExecStreamEvent::Chunk {
                exec_id: 7,
                stream: RuntimeExecStreamKind::Stdout,
                offset: 4,
                data: b"456789ab".to_vec(),
            },
            RuntimeExecStreamEvent::Chunk {
                exec_id: 7,
                stream: RuntimeExecStreamKind::Stdout,
                offset: 12,
                data: b"cd".to_vec(),
            },
            RuntimeExecStreamEvent::Chunk {
                exec_id: 7,
                stream: RuntimeExecStreamKind::Stderr,
                offset: 0,
                data: b"err!".to_vec(),
            },
            RuntimeExecStreamEvent::Done {
                exec_id: 7,
                state: RuntimeExecState::Exited {
                    exit_code: 0,
                    signal: None,
                },
            },
        ]
    );
}

#[test]
fn slow_subscriber_receives_truncation_and_guaranteed_done() {
    let pid = rustix::process::getpid();
    let session = Arc::new(ExecSession::new(9, 99, pid, 4096));
    let mut rx = session.subscribe_with_capacity(0, 0, 1);

    // Push more chunks than channel capacity (1) without draining rx.
    for i in 0..8u8 {
        session.push_chunk(RuntimeExecStreamKind::Stdout, &[b'a' + i; 4]);
    }
    session.finish(RuntimeExecState::Exited {
        exit_code: 0,
        signal: None,
    });

    let mut saw_truncated = false;
    let mut saw_done = false;
    while let Some(ev) = rx.recv() {
        match ev {
            RuntimeExecStreamEvent::Truncated {
                exec_id: 9,
                stream: RuntimeExecStreamKind::Stdout,
                ..
            } => saw_truncated = true,
            RuntimeExecStreamEvent::Done {
                exec_id: 9,
                state: RuntimeExecState::Exited { exit_code: 0, .. },
            } => saw_done = true,
            _ => {}
        }
    }
    assert!(
        saw_truncated,
        "expected Truncated event for slow subscriber"
    );
    assert!(saw_done, "expected terminal Done event");
}

#[test]
fn manager_validates_inputs_and_unknown_ids() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let mgr = ManagedExecManager::new(2, Arc::clone(&in_flight));
    let cfg = AgentConfig::default();

    // Invalid timeout_ms -> -EINVAL.
    let mut bad = sh_start("true", false, false);
    bad.exec.timeout_ms = MAX_EXEC_TIMEOUT_MS + 1;
    let err = mgr.start(bad, &cfg).err().expect("expected EINVAL");
    assert_eq!(err.0, ERRNO_EINVAL);

    // Unknown exec_id -> -ENOENT.
    assert_eq!(mgr.poll(999).unwrap_err().0, ERRNO_ENOENT);
    assert_eq!(mgr.output(999, 0, 0, 0).unwrap_err().0, ERRNO_ENOENT);
    assert_eq!(mgr.kill(999, 15).unwrap_err().0, ERRNO_ENOENT);
    assert_eq!(
        mgr.subscribe(999, 0, 0).err().expect("expected ENOENT").0,
        ERRNO_ENOENT
    );

    // Out-of-range signal -> -EINVAL.
    assert_eq!(mgr.kill(1, 0).unwrap_err().0, ERRNO_EINVAL);
    assert_eq!(mgr.kill(1, 65).unwrap_err().0, ERRNO_EINVAL);

    // Concurrency limit shared with in_flight -> -EBUSY.
    in_flight.store(2, std::sync::atomic::Ordering::Release);
    let err = mgr
        .start(sh_start("true", false, false), &cfg)
        .err()
        .expect("expected EBUSY");
    assert_eq!(err.0, ERRNO_EBUSY);
    in_flight.store(0, std::sync::atomic::Ordering::Release);
}
