use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock, Weak};
use std::thread;
use std::time::Duration;

use rvisor_kernel_table::QuiescenceDomain;
use rvisor_protocol::RuntimeExec;

use super::{ExecManager, ExecSession, MAX_RETAINED_COMPLETED};
use crate::exec::GuestExecutor;
use crate::exec::types::{
    ExecError, ExecId, ExecOutputStream, ExecStartOptions, ExecState, ExecStreamEvent,
    MAX_OUTPUT_BUFFER_BYTES, MIN_OUTPUT_BUFFER_BYTES,
};

fn dummy_executor(exited: bool) -> GuestExecutor {
    GuestExecutor::new(
        Weak::new(),
        QuiescenceDomain::new(),
        Arc::new(RwLock::new(!exited)),
        vec![],
        Arc::new(AtomicBool::new(exited)),
    )
}

fn valid_req() -> RuntimeExec {
    RuntimeExec {
        argv: vec!["/bin/true".into()],
        env: vec![],
        workdir: None,
        timeout_ms: 5_000,
    }
}

#[test]
fn exec_id_display_and_parse_roundtrip() {
    let id = ExecId::new(0x0123_4567_89ab_cdef);
    assert_eq!(id.as_u64(), 0x0123_4567_89ab_cdef);
    assert_eq!(id.to_string(), "exec-0123456789abcdef");
    assert_eq!(ExecId::from_str(&id.to_string()).unwrap(), id);
    assert_eq!(ExecId::from_str("exec-1").unwrap(), ExecId::new(1));

    for bad in [
        "",
        "0123456789abcdef",
        "exec-",
        "exec-zzzz",
        "exec-+1",
        "exec-0123456789abcdef0",
    ] {
        assert!(
            matches!(ExecId::from_str(bad), Err(ExecError::InvalidArgument(_))),
            "expected InvalidArgument for {bad:?}"
        );
    }
}

#[test]
fn exec_start_options_clamping_and_timeout_resolution() {
    let req = valid_req();
    let default_opts = ExecStartOptions::default();
    assert_eq!(
        default_opts.effective_timeout(&req),
        Some(Duration::from_millis(5_000))
    );

    let detached = ExecStartOptions::detached();
    assert_eq!(detached.effective_timeout(&req), None);

    let explicit = ExecStartOptions::with_timeout(Duration::from_secs(2));
    assert_eq!(
        explicit.effective_timeout(&req),
        Some(Duration::from_secs(2))
    );

    let small = ExecStartOptions {
        max_output_buffer_bytes: 128,
        ..ExecStartOptions::default()
    };
    assert_eq!(small.clamped_buffer_bytes(), MIN_OUTPUT_BUFFER_BYTES);

    let huge = ExecStartOptions {
        max_output_buffer_bytes: 128 * 1024 * 1024,
        ..ExecStartOptions::default()
    };
    assert_eq!(huge.clamped_buffer_bytes(), MAX_OUTPUT_BUFFER_BYTES);
}

#[test]
fn session_replay_then_live_stream_has_zero_gaps_or_duplicates() {
    let session = Arc::new(ExecSession::new(ExecId::new(1), 1024));
    session.push_chunk(ExecOutputStream::Stdout, b"part1-");
    session.push_chunk(ExecOutputStream::Stderr, b"err1-");

    let mut rx = session.subscribe(0, 0);

    session.push_chunk(ExecOutputStream::Stdout, b"part2");
    session.push_chunk(ExecOutputStream::Stderr, b"err2");
    session.finish(ExecState::Exited {
        exit_code: 0,
        signal: None,
    });

    let events: Vec<ExecStreamEvent> = rx.by_ref().collect();
    assert_eq!(
        events,
        vec![
            ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stdout,
                offset: 0,
                data: b"part1-".to_vec(),
            },
            ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stderr,
                offset: 0,
                data: b"err1-".to_vec(),
            },
            ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stdout,
                offset: 6,
                data: b"part2".to_vec(),
            },
            ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stderr,
                offset: 5,
                data: b"err2".to_vec(),
            },
            ExecStreamEvent::Exited {
                exit_code: 0,
                signal: None,
            },
        ]
    );
    assert_eq!(rx.recv(), None);
}

#[test]
fn session_subscribe_emits_truncated_when_ring_evicted_older_bytes() {
    let session = Arc::new(ExecSession::new(ExecId::new(2), 8));
    session.push_chunk(ExecOutputStream::Stdout, b"0123456789ab");
    session.finish(ExecState::Exited {
        exit_code: 7,
        signal: None,
    });

    let events: Vec<ExecStreamEvent> = session.subscribe(0, 0).collect();
    assert_eq!(
        events,
        vec![
            ExecStreamEvent::Truncated {
                stream: ExecOutputStream::Stdout,
                dropped_until: 4,
            },
            ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stdout,
                offset: 4,
                data: b"456789ab".to_vec(),
            },
            ExecStreamEvent::Exited {
                exit_code: 7,
                signal: None,
            },
        ]
    );
}

#[test]
fn session_slow_subscriber_gets_truncated_and_still_receives_terminal_event() {
    let session = Arc::new(ExecSession::new(ExecId::new(3), 1024));
    // Capacity 1 forces lag immediately when multiple chunks arrive before reading.
    let mut rx = session.subscribe_with_capacity(0, 0, 1);

    session.push_chunk(ExecOutputStream::Stdout, b"aaaa");
    session.push_chunk(ExecOutputStream::Stdout, b"bbbb");
    session.push_chunk(ExecOutputStream::Stdout, b"cccc");
    session.finish(ExecState::Exited {
        exit_code: 0,
        signal: None,
    });

    let events: Vec<ExecStreamEvent> = rx.by_ref().collect();
    assert_eq!(
        events,
        vec![
            ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stdout,
                offset: 0,
                data: b"aaaa".to_vec(),
            },
            ExecStreamEvent::Truncated {
                stream: ExecOutputStream::Stdout,
                dropped_until: 12,
            },
            ExecStreamEvent::Exited {
                exit_code: 0,
                signal: None,
            },
        ]
    );
}

#[test]
fn session_wait_times_out_then_wakes_on_finish() {
    let session = Arc::new(ExecSession::new(ExecId::new(4), 1024));
    assert_eq!(
        session.wait(Some(Duration::from_millis(10))),
        Err(ExecError::TimedOut)
    );

    let bg = Arc::clone(&session);
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        bg.finish(ExecState::Exited {
            exit_code: 42,
            signal: None,
        });
    });

    let status = session.wait(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(
        status.state,
        ExecState::Exited {
            exit_code: 42,
            signal: None,
        }
    );
    handle.join().unwrap();
}

#[test]
fn manager_validates_inputs_and_handles_missing_ids() {
    let mgr = ExecManager::new(dummy_executor(true));
    let missing = ExecId::new(999);

    assert_eq!(mgr.poll(missing), Err(ExecError::NotFound(missing)));
    assert_eq!(mgr.wait(missing, None), Err(ExecError::NotFound(missing)));
    assert_eq!(
        mgr.output(missing, 0, 0, 64),
        Err(ExecError::NotFound(missing))
    );
    assert_eq!(
        mgr.kill(missing, 0),
        Err(ExecError::InvalidArgument(
            "signal number 0 out of range 1..=64".into()
        ))
    );
    assert_eq!(
        mgr.kill(missing, 65),
        Err(ExecError::InvalidArgument(
            "signal number 65 out of range 1..=64".into()
        ))
    );
    assert_eq!(mgr.kill(missing, 9), Err(ExecError::NotFound(missing)));

    let mut invalid = valid_req();
    invalid.argv.clear();
    assert!(matches!(
        mgr.start(invalid, ExecStartOptions::default()),
        Err(ExecError::InvalidArgument(_))
    ));
    assert_eq!(
        mgr.start(valid_req(), ExecStartOptions::default()).err(),
        Some(ExecError::SandboxExited)
    );
}

#[test]
fn manager_retention_evicts_oldest_completed_sessions() {
    let mgr = ExecManager::new(dummy_executor(false));
    let total = MAX_RETAINED_COMPLETED + 10;
    for i in 1..=total {
        let id = ExecId::new(i as u64);
        let session = Arc::new(ExecSession::new(id, 64));
        session.finish(ExecState::Exited {
            exit_code: 0,
            signal: None,
        });
        {
            let mut reg = mgr.inner.registry.lock().unwrap();
            reg.active_count += 1;
            reg.sessions.insert(id, session);
        }
        mgr.inner.mark_completed(id);
    }

    assert_eq!(mgr.list().len(), MAX_RETAINED_COMPLETED);
    for i in 1..=10 {
        let id = ExecId::new(i as u64);
        assert_eq!(mgr.poll(id), Err(ExecError::NotFound(id)));
    }
    for i in 11..=total {
        let id = ExecId::new(i as u64);
        assert!(mgr.poll(id).is_ok());
    }
}
