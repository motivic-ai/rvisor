//! Restart re-attach recovery (`probe_and_reattach`).

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Instant;

use rvisor_protocol::{ExitReason, ExitRecord, PROTOCOL_VERSION};
use rvisor_warden_control::{RuntimeControlMessage, RuntimeStatus, RuntimeTerminate};

use crate::journal::ActiveSandboxRecord;
use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame_with_version};

use super::control::SandboxControl;
use super::{
    EXIT_JOURNAL_GRACE_WAIT, EXITED_FOLLOWUP_TIMEOUT, REATTACH_PROBE_TIMEOUT, WARDEN_WRITE_TIMEOUT,
    ensure_unresponsive_process_terminated, exit_record_matches_active, peer_pid_of_unix_stream,
    process_start_ticks, read_exit_journal_for_active, synthesized_exit,
    try_read_followup_exited_for_active, wait_for_exit_journal_for_active,
};

/// Live warden recovered across a worker process restart.
pub struct ReattachedWarden {
    pub record: ActiveSandboxRecord,
    pub read_stream: UnixStream,
    pub reader: WardenFrameReader,
    pub control: Arc<SandboxControl>,
}

/// Outcome of probing a previously active sandbox during worker startup recovery.
pub enum RecoveryOutcome {
    StillAlive(ReattachedWarden),
    RecoveredExit {
        record: ExitRecord,
        consume_exit_journal: bool,
    },
}

/// Inspect a persisted active sandbox after a worker restart.
///
/// Prefers any atomic warden exit journal already written while the worker was
/// down; otherwise probes the warden's listening Unix control socket with
/// `QueryStatus` and either re-attaches (`Running`), terminates/cleans up an
/// unstarted `Idle` warden, reads the follow-up `Exited(ExitRecord)` frame /
/// exit journal on `Exited`, or synthesizes a terminal failure/kill `ExitRecord`.
pub fn probe_and_reattach(active: &ActiveSandboxRecord) -> RecoveryOutcome {
    probe_and_reattach_with_version(active, PROTOCOL_VERSION)
}

/// Inspect a persisted active sandbox after a worker restart using an explicit
/// negotiated warden control-socket protocol version (`N` or `N - 1`).
pub fn probe_and_reattach_with_version(
    active: &ActiveSandboxRecord,
    warden_protocol_version: u16,
) -> RecoveryOutcome {
    if let Some(rec) = read_exit_journal_for_active(active) {
        return RecoveryOutcome::RecoveredExit {
            record: rec,
            consume_exit_journal: true,
        };
    }

    let mut saw_socket_eof = false;
    let mut connected_peer_pid = 0u32;
    if let Ok(mut stream) = UnixStream::connect(&active.control_socket_path) {
        connected_peer_pid = peer_pid_of_unix_stream(&stream);
        let _ = stream.set_read_timeout(Some(REATTACH_PROBE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REATTACH_PROBE_TIMEOUT));
        let mut reader = WardenFrameReader::new();
        if write_warden_frame_with_version(
            &mut stream,
            warden_protocol_version,
            &RuntimeControlMessage::QueryStatus,
            1,
        )
        .is_ok()
        {
            let probe_deadline = Instant::now() + REATTACH_PROBE_TIMEOUT;
            loop {
                let rem = probe_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let _ = stream.set_read_timeout(Some(rem));
                match reader.read_next(&mut stream) {
                    Ok(FrameRead::Frame(_, RuntimeControlMessage::GuestReady)) => continue,
                    Ok(FrameRead::Frame(
                        _,
                        RuntimeControlMessage::Status(RuntimeStatus::Running),
                    )) => {
                        if let Ok(write_stream) = stream.try_clone() {
                            let _ = write_stream.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));
                            let control = Arc::new(SandboxControl::with_stream_and_version(
                                write_stream,
                                warden_protocol_version,
                            ));
                            control.mark_ready();
                            let mut record = active.clone();
                            if record.process_pid == 0 && connected_peer_pid != 0 {
                                record.process_pid = connected_peer_pid;
                                record.process_start_ticks =
                                    process_start_ticks(connected_peer_pid).unwrap_or(0);
                            }
                            return RecoveryOutcome::StillAlive(ReattachedWarden {
                                record,
                                read_stream: stream,
                                reader,
                                control,
                            });
                        }
                        break;
                    }
                    Ok(FrameRead::Frame(_, RuntimeControlMessage::Status(RuntimeStatus::Idle))) => {
                        // A warden reporting `Idle` either never started or reset to `Idle`
                        // after a failed cold boot. Never mark it `Running`; ask it to
                        // terminate cleanly and recover any exit record or synthesize `Failed`.
                        let _ = write_warden_frame_with_version(
                            &mut stream,
                            warden_protocol_version,
                            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
                            2,
                        );
                        if let Some(rec) = try_read_followup_exited_for_active(
                            &mut stream,
                            &mut reader,
                            active,
                            EXITED_FOLLOWUP_TIMEOUT,
                        ) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        if let Some(rec) =
                            wait_for_exit_journal_for_active(active, EXIT_JOURNAL_GRACE_WAIT)
                        {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        drop(stream);
                        ensure_unresponsive_process_terminated(active, connected_peer_pid);
                        if let Some(rec) = read_exit_journal_for_active(active) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        return RecoveryOutcome::RecoveredExit {
                            record: synthesized_exit(active, ExitReason::Failed, -1),
                            consume_exit_journal: false,
                        };
                    }
                    Ok(FrameRead::Frame(_, RuntimeControlMessage::Exited(rec)))
                        if exit_record_matches_active(&rec, active) =>
                    {
                        return RecoveryOutcome::RecoveredExit {
                            record: rec,
                            consume_exit_journal: true,
                        };
                    }
                    Ok(FrameRead::Frame(
                        _,
                        RuntimeControlMessage::Status(RuntimeStatus::Exited),
                    )) => {
                        // Real `rvisor-warden-control` immediately sends a follow-up
                        // `Exited(ExitRecord)` frame right after `Status(Exited)`.
                        if let Some(rec) = try_read_followup_exited_for_active(
                            &mut stream,
                            &mut reader,
                            active,
                            EXITED_FOLLOWUP_TIMEOUT,
                        ) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        // Fall back to waiting briefly for the warden's atomic exit-journal rename.
                        if let Some(rec) =
                            wait_for_exit_journal_for_active(active, EXIT_JOURNAL_GRACE_WAIT)
                        {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        drop(stream);
                        ensure_unresponsive_process_terminated(active, connected_peer_pid);
                        if let Some(rec) = read_exit_journal_for_active(active) {
                            return RecoveryOutcome::RecoveredExit {
                                record: rec,
                                consume_exit_journal: true,
                            };
                        }
                        // Never fabricate a clean `ExitReason::Exited, exit_code: 0` when no
                        // real `ExitRecord` was obtained.
                        return RecoveryOutcome::RecoveredExit {
                            record: synthesized_exit(active, ExitReason::Failed, -1),
                            consume_exit_journal: false,
                        };
                    }
                    Ok(FrameRead::Eof) => {
                        saw_socket_eof = true;
                        break;
                    }
                    _ => break,
                }
            }
        }
    }

    // Re-check exit journal (with a brief grace wait on EOF for the atomic rename race).
    let recovered = if saw_socket_eof {
        wait_for_exit_journal_for_active(active, EXIT_JOURNAL_GRACE_WAIT)
    } else {
        read_exit_journal_for_active(active)
    };
    if let Some(rec) = recovered {
        return RecoveryOutcome::RecoveredExit {
            record: rec,
            consume_exit_journal: true,
        };
    }

    // Never report a silent placement as `Killed` (or remove its files) while its
    // supervised process may still be alive (#2551).
    ensure_unresponsive_process_terminated(active, connected_peer_pid);
    if let Some(rec) = read_exit_journal_for_active(active) {
        return RecoveryOutcome::RecoveredExit {
            record: rec,
            consume_exit_journal: true,
        };
    }

    RecoveryOutcome::RecoveredExit {
        record: synthesized_exit(active, ExitReason::Killed, -1),
        consume_exit_journal: false,
    }
}
