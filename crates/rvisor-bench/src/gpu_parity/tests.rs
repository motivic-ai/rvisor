use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, WardenControlMessage,
};

use crate::drain::ChildGuard;
use crate::gpu_snapshot::{TempDirGuard, realtime_ns};

use super::system::*;
use super::warden::*;
use super::*;

#[test]
fn start_time_follows_the_last_parenthesis_in_proc_stat() {
    let stat = "42 (cuda ) (helper) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 56789 23";
    assert_eq!(parse_proc_stat(stat), Some((4, 56789)));
    assert_eq!(parse_proc_stat("42 (cuda ) (helper) S 4"), None);
}

#[test]
fn device_used_bytes_requires_one_card_in_mib() {
    assert_eq!(parse_device_memory_bytes(" 12 \n"), Some(12 << 20));
    assert_eq!(parse_device_memory_bytes("0\n"), Some(0));
    for invalid in ["", "[N/A]", "12\n3\n", "18446744073709551615"] {
        assert_eq!(parse_device_memory_bytes(invalid), None);
    }
}

#[test]
fn a_child_not_reaped_in_time_stays_with_its_guard() {
    let mut child = ChildGuard::new(
        Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep"),
    );
    let pid = child.inner_mut().id();
    // The kill can win against a zero wait; then there is nothing to keep.
    if let Err(error) = child.kill_and_wait_for(Duration::ZERO) {
        assert!(
            error.contains(&format!("pid {pid} still running")),
            "{error}"
        );
        assert_eq!(child.inner_mut().id(), pid);
    }
    assert_eq!(child.kill_and_wait_for(Duration::from_secs(5)), Ok(()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_warden_that_exited_before_the_fault_fails_the_recording() {
    let mut child = ChildGuard::new(
        Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep"),
    );
    let pid = child.inner_mut().id();
    let mut tree = FaultTree::new();
    assert_eq!(record_tree(pid, &mut tree), Ok(()));
    assert_eq!(check_running(pid, &tree), Ok(()));
    child.inner_mut().kill().expect("kill sleep");
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(pidfd_exited(&tree[&pid].1, deadline), Ok(true));
    let error = check_running(pid, &tree).unwrap_err();
    assert!(error.contains("was not seen running"), "{error}");
    assert!(check_running(pid, &FaultTree::new()).is_err());
    assert_eq!(child.kill_and_wait_for(Duration::from_secs(5)), Ok(()));
    assert_eq!(child.kill_and_wait_for(Duration::from_secs(5)), Ok(()));
}

#[test]
fn used_and_total_memory_are_one_cards_mib_in_query_order() {
    assert_eq!(
        parse_device_used_and_total_bytes(" 12, 81920\n"),
        Some((12 << 20, 81920 << 20))
    );
    for invalid in [
        "12",
        "12,",
        "12, [N/A]",
        "12, 18446744073709551615",
        "12, 24\n2, 8",
        "12,\n24",
    ] {
        assert_eq!(parse_device_used_and_total_bytes(invalid), None);
    }
}

#[test]
fn insufficient_room_marks_each_clone_metric_and_preserves_the_row() {
    let mut row = RunRow::new("warden", 1 << 30, 0);
    let total = (2 << 30) + (512 << 20);
    assert!(clone_fits(&mut row, 1 << 30, 1 << 30, total));
    assert!(row.unavailable.is_empty());
    assert!(!clone_fits(&mut row, 1 << 30, 1 << 30, total - 1));
    let keys = [
        "clone_to_ready_ms",
        "clone_to_verified_ms",
        "clone_helper_resume_ms",
        "clone_disk_read_bytes",
        "clone_source_longest_gap_ms",
        "clone_device_used_bytes",
    ];
    assert_eq!(row.unavailable.len(), keys.len());
    for key in keys {
        let mut entries = METRICS.iter().filter(|m| m.0 == key);
        assert!(!entries.next().unwrap().1);
        assert!(entries.next().is_none(), "{key}");
        assert_eq!(
            row.unavailable[key],
            "1073741824 bytes used + 1073741824 probe bytes + 512 MiB exceeds 2684354559 bytes total"
        );
    }
    assert!(row.error.is_none());
}

#[test]
fn clone_requires_only_warden_and_excludes_restore_faults() {
    let mut cfg = GpuParityConfig {
        clone_live: true,
        ..GpuParityConfig::default()
    };
    for columns in [
        cfg.columns.clone(),
        vec!["native".into()],
        vec!["runsc".into(), "warden".into()],
    ] {
        cfg.columns = columns;
        assert_eq!(
            cfg.validate().unwrap_err(),
            "--clone requires --columns to be exactly warden"
        );
    }
    cfg.columns = vec!["warden".into()];
    assert_eq!(cfg.validate(), Ok(()));
    cfg.restore_fault = Some(RestoreFault::Terminate);
    assert_eq!(
        cfg.validate().unwrap_err(),
        "--clone cannot be used with --restore-fault"
    );
}

#[test]
fn clone_gap_ends_at_the_first_source_launch_strictly_after_verification() {
    let lines: Vec<_> = [
        (10, 1010),
        (210, 1210),
        (220, 1220),
        (230, 1230),
        (275, 1280),
        (500, 1500),
    ]
    .into_iter()
    .enumerate()
    .map(|(seq, (mono, real))| (real * 1_000_000, op(seq as u64, mono, real)))
    .collect();
    let request = 1_215_000_000;
    let verified = 1_230_000_000;
    assert_eq!(clone_source_gap(&lines[..4], 2, request, verified), None);
    assert_eq!(
        clone_source_gap(&lines, 2, request, verified),
        Some(Ok(45.0))
    );
}

#[test]
fn clone_gap_rejects_backwards_realtime_in_the_request_window() {
    let lines: Vec<_> = [100, 101, 10, 11, 12, 21]
        .into_iter()
        .enumerate()
        .map(|(i, real)| (real * 1_000_000, op(i as u64, i as u64 + 1, real)))
        .collect();
    let request = 12_000_000;
    let verified = 20_000_000;
    assert!(matches!(
        clone_source_gap(&lines, 2, request, verified),
        Some(Err(_))
    ));
    assert!(matches!(
        clone_source_gap(&lines, 1, 100_000_000, 101_000_000),
        Some(Err(_))
    ));
    assert_eq!(clone_source_gap(&lines[..5], 5, request, verified), None);
    assert_eq!(
        clone_source_gap(&lines, 5, request, verified),
        Some(Ok(1.0))
    );
    assert!(matches!(
        clone_source_gap(&lines, 5, request, request - 1),
        Some(Err(_))
    ));
}

#[test]
fn clone_launch_must_succeed_and_complete_strictly_after_the_cutoff() {
    let lines = [
        (99_000_000, op(1, 1, 10)),
        (99_000_001, "OP seq=2 launch=failed FAIL".into()),
        (99_000_002, op(3, 3, 11)),
    ];
    assert!(!launch_after(&lines[..2], 10_000_000));
    assert!(launch_after(&lines, 10_000_000));
}

#[test]
fn clone_exit_requires_its_job_id_and_the_zero_grace_kill() {
    let job_id = JobId::new(22, 200);
    let exit = ExitRecord {
        record_version: rvisor_protocol::RECORD_VERSION,
        job_id,
        reason: ExitReason::Killed,
        worker_id: 5,
        epoch: PlacementEpoch(5),
        attempt: Attempt(5),
        exit_code: 9,
        exited_at_unix_ms: 0,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert_eq!(check_clone_exit(exit, job_id), Ok(()));
    assert!(check_clone_exit(exit, JobId::new(22, 100)).is_err());
    assert!(
        check_clone_exit(
            ExitRecord {
                reason: ExitReason::Exited,
                ..exit
            },
            job_id
        )
        .is_err()
    );
}

#[test]
fn a_wall_clock_step_seen_by_any_stream_fails_the_clone() {
    let limit = CLOCK_STEP_LIMIT.as_nanos() as u64;
    assert_eq!(check_steady_clock("x", []), Ok(()));
    assert_eq!(
        check_steady_clock("x", [(5, 1_000), (9, 1_004 + limit), (20, 1_015)]),
        Ok(())
    );
    assert!(check_steady_clock("x", [(5, 1_000), (9, 1_005 + limit)]).is_err());
    assert!(check_steady_clock("x", [(5, 1_000 + limit), (9, 1_003)]).is_err());

    // The host's own samples: the spread between any two, in either order.
    let range = [7, 7 + i128::from(limit), 9]
        .into_iter()
        .fold(None, |range, offset| Some(widen(range, (offset, offset))));
    assert_eq!(check_clock_range(range), Ok(()));
    let error = check_clock_range(Some(widen(range, (6, 6)))).unwrap_err();
    assert!(
        error.contains("the host's wall clock may have moved by"),
        "{error}"
    );
    let above = 8 + i128::from(limit);
    assert!(check_clock_range(Some(widen(range, (above, above)))).is_err());
    assert!(check_clock_range(None).is_err());
    // A sample is the interval its two monotonic readings leave for the offset, so a step
    // just over the limit is not hidden by where the wall-clock reading fell between them.
    let ns = Duration::from_nanos;
    const T0: u64 = 1_000_000_000_000;
    let spread = |step: u64| {
        let steady = clock_offsets(ns(1_000_000_000), T0 + 1_000_010_000, ns(1_000_020_000));
        let stepped = clock_offsets(
            ns(2_000_000_000),
            T0 + 2_000_750_000 - step,
            ns(2_000_800_000),
        );
        check_clock_range(Some(widen(steady, stepped.unwrap())))
    };
    assert_eq!(spread(99_000_000), Ok(()));
    assert!(spread(100_500_000).is_err());
    assert_eq!(clock_offsets(ns(5), 9, ns(1_000_006)), None);
    assert_eq!(clock_offsets(ns(5), 9, ns(1_000_005)), Some((-999_996, 4)));
    let watch = ClockWatch::start().unwrap();
    let sampled = watch.first_sample;
    assert_eq!(
        watch.check(sampled - Duration::from_nanos(1)),
        Err("the clock watch started after the source".into())
    );
    assert_eq!(watch.check(sampled), Ok(()));
    assert_eq!(watch.check(sampled + Duration::from_nanos(1)), Ok(()));

    let (watch, source_start, source) = start_watched(true, || Ok(Instant::now())).unwrap();
    assert!(source_start <= source);
    assert_eq!(watch.unwrap().check(source_start), Ok(()));
    let (watch, _, ()) = start_watched(false, || Ok(())).unwrap();
    assert!(watch.is_none());
    let failed = start_watched(true, || Err::<(), _>("no source".to_owned()));
    assert_eq!(failed.err(), Some("no source".to_owned()));

    // The clone's check is stamped 12 s back; its next launch is not.
    let clone = [
        (0, op(7, 139_000, 127_000)),
        (0, "FULL seq=7 launches=8 mismatches=0 mono_done_ns=140000000000 real_done_ns=128000000000 ok".to_owned()),
        (0, "READY pid=1 mib=64".to_owned()),
        (0, op(8, 140_300, 140_300)),
    ];
    assert_eq!(
        check_steady_clock("the clone", line_stamps(&clone[..3])),
        Ok(())
    );
    let error = check_steady_clock("the clone", line_stamps(&clone)).unwrap_err();
    assert!(error.contains("on the clone"), "{error}");

    // A source launch stamped 12 s ahead of the one before it fails the gap.
    let source = [
        (0, op(0, 10, 1_010)),
        (0, op(1, 20, 13_020)),
        (0, op(2, 30, 13_030)),
    ];
    assert!(matches!(
        clone_source_gap(&source, 1, 1_015_000_000, 1_016_000_000),
        Some(Err(e)) if e.contains("on the source")
    ));

    // So does one with steady stamps that the harness read on a clock 12 s away: the clock
    // stepped while the line was on its way.
    const MS: u64 = 1_000_000;
    let read = |at_ms: u64| {
        [
            (1_010 * MS, op(0, 10, 1_010)),
            (at_ms * MS, op(1, 20, 1_020)),
        ]
    };
    assert_eq!(check_clocks("the source", &read(1_021)), Ok(()));
    assert_eq!(check_clocks("the source", &read(1_120)), Ok(()));
    assert_eq!(check_clocks("the source", &read(920)), Ok(()));
    assert!(check_clocks("the source", &read(1_121)).is_err());
    assert!(check_clocks("the source", &read(919)).is_err());
    assert!(matches!(
        clone_source_gap(&read(13_021), 1, 1_015 * MS, 1_016 * MS),
        Some(Err(e)) if e.contains("was read at")
    ));
}

#[test]
fn clone_checks_after_ready() {
    use std::sync::mpsc::{self, RecvTimeoutError};

    const MS: u64 = 1_000_000;
    let base = (realtime_ns() / 1_000_000_000 - 1) * 1000;
    let launch = |seq, offset: u64| op(seq, base + offset, base + offset);
    let src = [launch(7, 0), launch(8, 10), launch(9, 35)];
    let dst = [launch(8, 12), full(8, base + 20, 0), launch(9, 22)];
    let early_start = Instant::now();
    let clock = ClockWatch::start().unwrap();
    let source_start = Instant::now();

    let verify = |src: &[String], dst: &[String], floor_seq, start, timeout| {
        let source = Arc::new(Mutex::new(stamped_lines(src)));
        let log = Arc::new(Mutex::new(stamped_lines(dst)));
        let mut row = RunRow::new("warden", 1 << 30, 0);
        let result = thread::scope(|scope| {
            let (stop, stopped) = mpsc::channel::<()>();
            let result = verify_restore(
                &log,
                RestoreReady {
                    floor_seq,
                    source_line: 1,
                    request: (base + 4) * MS,
                    ready_ms: 2.0,
                    message_to_ready_ms: 1.0,
                    helper_ms: 1.0,
                    backing: "",
                },
                RestoreTarget::Clone {
                    row: &mut row,
                    source: &source,
                    clock: &clock,
                    source_start: start,
                },
                || (0, Some(0.0)),
                |_, _, _| unreachable!("only a stop restore reads these counters"),
                || {
                    // The post-sample wait takes its log position after this call returns.
                    let log = Arc::clone(&log);
                    scope.spawn(move || {
                        let mut seq = 10;
                        while stopped.recv_timeout(Duration::from_millis(2))
                            == Err(RecvTimeoutError::Timeout)
                        {
                            let now = realtime_ns();
                            log.lock().unwrap().push((now, op(seq, now / MS, now / MS)));
                            seq += 1;
                        }
                    });
                    Ok(64)
                },
                timeout,
            );
            drop(stop);
            result
        });
        (row, result)
    };

    let (long, short) = (Duration::from_secs(30), Duration::from_millis(50));
    let (row, result) = verify(&src, &dst, 7, source_start, long);
    result.unwrap();
    assert_eq!(row.values["clone_to_verified_ms"], 16.0);
    assert_eq!(row.values["clone_source_longest_gap_ms"], 25.0);

    let missing = [dst[0].clone(), dst[2].clone()];
    let failed = [dst[0].clone(), full(8, base + 20, 1), dst[2].clone()];
    for (source, clone, floor, timeout, expected) in [
        (
            &src[..],
            &missing[..],
            7,
            short,
            "waiting for a launch and a full check on the destination",
        ),
        (
            &src[..],
            &failed[..],
            7,
            long,
            "full check on the destination failed",
        ),
        (
            &src[..],
            &dst[..],
            8,
            long,
            "first launch is seq 8, not after the source's last (8)",
        ),
        (
            &src[..2],
            &dst[..],
            7,
            short,
            "waiting for a source launch after clone verification",
        ),
    ] {
        let error = verify(source, clone, floor, source_start, timeout)
            .1
            .unwrap_err();
        assert!(error.contains(expected), "{error}");
    }

    let (row, result) = verify(&src, &dst, 7, early_start, long);
    assert_eq!(
        result.unwrap_err(),
        "the clock watch started after the source"
    );
    assert!(row.values.is_empty());
}

#[test]
fn restore_fault_requires_a_reply_after_injection() {
    use RestoreFault::{StallBroker, Terminate};
    let job_id = JobId::new(22, 100);
    let error = |id| {
        Ok((
            id,
            WardenControlMessage::Error {
                code: -1,
                message: "resume failed".into(),
            },
        ))
    };
    let exited = Ok((
        2,
        WardenControlMessage::Exited(rvisor_protocol::ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: 2,
            epoch: PlacementEpoch(2),
            attempt: Attempt(2),
            exit_code: 9,
            exited_at_unix_ms: 0,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        }),
    ));
    let elapsed = Some(Duration::from_secs(2));
    for fault in [StallBroker, Terminate] {
        let verdict = |reply, time, limit| fault_verdict(fault, job_id, &reply, time, limit);
        assert_eq!(verdict(error(RESTORE_START_ID), elapsed, None), Ok(()));
        assert_eq!(
            verdict(
                error(RESTORE_START_ID),
                elapsed,
                Some(Duration::from_secs(3))
            ),
            Ok(())
        );
        assert_eq!(verdict(error(RESTORE_START_ID), elapsed, elapsed), Ok(()));
        assert_eq!(
            verdict(
                error(RESTORE_START_ID),
                elapsed,
                Some(Duration::from_secs(1))
            ),
            Err("answered 2000 ms after the fault, limit 1000 ms".into())
        );
        let wrong = verdict(error(2), elapsed, None).unwrap_err();
        assert!(
            wrong.contains("id 2") && wrong.contains("resume failed"),
            "{wrong}"
        );
        assert_eq!(
            verdict(Err("read timed out".into()), elapsed, None),
            Err("read timed out".into())
        );
        let early = verdict(error(RESTORE_START_ID), None, None).unwrap_err();
        assert!(
            early.contains("before the fault") && early.contains("resume failed"),
            "{early}"
        );
        for message in [
            WardenControlMessage::Ready,
            WardenControlMessage::GuestReady,
        ] {
            let name = format!("{message:?}");
            assert!(
                verdict(Ok((RESTORE_START_ID, message)), elapsed, None)
                    .unwrap_err()
                    .contains(&name)
            );
        }
    }
    assert_eq!(
        fault_verdict(Terminate, job_id, &exited, elapsed, None),
        Ok(())
    );
    for (fault, expected_job) in [(StallBroker, job_id), (Terminate, JobId::new(22, 101))] {
        let wrong = fault_verdict(fault, expected_job, &exited, elapsed, None).unwrap_err();
        assert!(
            wrong.contains("id 2") && wrong.contains("Exited"),
            "{wrong}"
        );
    }
}

#[test]
fn the_live_restore_row_has_the_live_restores_own_reads() {
    let restored = |bytes| Restored {
        request: 0,
        ready_ms: 1.0,
        first_op: 1,
        verified: 2,
        lines: Vec::new(),
        disk_read_bytes: Some(bytes),
    };
    let mut row = RunRow::new("warden", 1 << 30, 0);
    set_restore_scores(&mut row, &restored(1.0), &restored(2.0));
    assert_eq!(row.values.get("live_restore_disk_read_bytes"), Some(&2.0));
}

fn op(seq: u64, mono_ms: u64, real_ms: u64) -> String {
    format!(
        "OP seq={seq} launches={} mono_start_ns={} mono_done_ns={} real_done_ns={} digest=00000000deadbeef ok",
        (seq + 1) % 256,
        mono_ms * 1_000_000 - 500_000,
        mono_ms * 1_000_000,
        real_ms * 1_000_000
    )
}

fn full(seq: u64, done_ms: u64, mismatches: u64) -> String {
    let done_ns = done_ms * 1_000_000;
    let status = if mismatches == 0 { "ok" } else { "FAIL" };
    format!(
        "FULL seq={seq} launches={} mismatches={mismatches} mono_done_ns={done_ns} real_done_ns={done_ns} {status}",
        (seq + 1) % 256
    )
}

fn stamped_lines(lines: &[String]) -> Vec<(u64, String)> {
    lines
        .iter()
        .map(|line| {
            (
                kv_u64(line, "real_done_ns").unwrap_or_default(),
                line.clone(),
            )
        })
        .collect()
}

#[test]
fn probe_lines_parse_and_a_failed_or_torn_line_is_a_failure() {
    assert_eq!(
        parse_probe_line("READY pid=7 mib=64 dev_bytes=67108864 cuda_driver=13040"),
        ProbeLine::Ready {
            pid: 7,
            dev_bytes: 67108864
        }
    );
    assert_eq!(
        parse_probe_line(&op(3, 40, 1040)),
        ProbeLine::Op {
            seq: 3,
            mono_done_ns: 40_000_000,
            real_done_ns: 1_040_000_000
        }
    );
    assert_eq!(
        parse_probe_line(
            "FULL seq=3 launches=4 mismatches=0 mono_done_ns=41000000 real_done_ns=1041000000 ok"
        ),
        ProbeLine::Full {
            seq: 3,
            mismatches: 0,
            real_done_ns: 1_041_000_000,
            ok: true
        }
    );
    assert!(matches!(
        parse_probe_line("FULL seq=3 launches=4 mismatches=9 mono_done_ns=1 real_done_ns=2 FAIL"),
        ProbeLine::Full {
            ok: false,
            mismatches: 9,
            ..
        }
    ));
    assert!(matches!(
        parse_probe_line("OP seq=4 launches=5 launch=CUDA_ERROR_UNKNOWN (999) mismatches=0 FAIL"),
        ProbeLine::Failed(_)
    ));
    assert!(matches!(
        parse_probe_line("OP seq=4 launches=5 mono_start_ns=1 real_done_ns=2 ok"),
        ProbeLine::Failed(_)
    ));
    assert_eq!(parse_probe_line("  child alloc: x"), ProbeLine::Other);
}

#[test]
fn live_interruption_is_the_longest_gap_across_the_checkpoint_on_the_probe_clock() {
    // Launches every 10 ms; the checkpoint is requested at 1025 and acknowledged at 1500.
    // One launch slips in after the request (1030), then nothing until 1530.
    let lines: Vec<(u64, String)> = [
        (0, 10, 1010),
        (1, 20, 1020),
        (2, 30, 1030),
        (3, 530, 1530),
        (4, 540, 1540),
    ]
    .iter()
    .map(|&(s, m, r)| (0, op(s, m, r)))
    .collect();
    let ops = ops_of(&lines);
    let ms = live_interruption_ms(&ops, 1_025_000_000, 1_500_000_000).unwrap();
    assert!((ms - 500.0).abs() < 1e-9, "{ms}");
    assert_eq!(ops_completed_between(&ops, 1_025_000_000, 1_500_000_000), 1);

    // Nothing completed after the acknowledgement: not a zero, an error.
    assert!(live_interruption_ms(&ops[..3], 1_025_000_000, 1_500_000_000).is_err());
    // Nothing completed before the request.
    assert!(live_interruption_ms(&ops, 1_000_000_000, 1_500_000_000).is_err());
    // A sequence jump means the log lost launches or the state went back.
    let mut jumped = ops.clone();
    jumped[3].0 = 7;
    assert!(live_interruption_ms(&jumped, 1_025_000_000, 1_500_000_000).is_err());
}

#[test]
fn live_interruption_rejects_reversed_checkpoint_endpoints() {
    let ops = [(0, 1, 998), (1, 2, 999), (2, 3, 1000), (3, 4, 511)];
    let backwards = Err("the wall clock went backwards across the checkpoint".into());
    assert_eq!(live_interruption_ms(&ops, 1000, 500), backwards);
    // The last launch before the request is recorded after the first one past the reply.
    assert_eq!(live_interruption_ms(&ops, 600, 600), backwards);
    // Request and acknowledgment select the same launch.
    let ops = [(0, 1, 998), (1, 2, 1000), (2, 3, 1001)];
    assert_eq!(live_interruption_ms(&ops, 1000, 999), backwards);
    assert_eq!(live_interruption_ms(&ops, 1000, 1000), Ok(0.000001));
}

#[test]
fn live_interruption_rejects_a_sequence_that_wraps() {
    let ops = [(u64::MAX, 1, 10), (0, 2, 30)];
    assert_eq!(
        live_interruption_ms(&ops, 10, 20),
        Err(format!(
            "launch sequence jumps from {} to 0 across the checkpoint",
            u64::MAX
        ))
    );
}

fn sample_report() -> GpuParityReport {
    let mut ok = RunRow::new("warden", 1 << 30, 0);
    ok.set("live_interruption_ms", 4000.0);
    ok.set("stop_snapshot_bytes", (1u64 << 30) as f64);
    let mut ok2 = RunRow::new("warden", 1 << 30, 1);
    ok2.set("live_interruption_ms", 5000.0);
    let mut failed = RunRow::new("warden", 1 << 30, 2);
    failed.set("live_interruption_ms", 1.0);
    failed.set("fault_after_ms", 30042.0);
    failed.error = Some("restore \"timed out\"".to_owned());
    let mut native = RunRow::new("native", 1 << 30, 0);
    native.set("live_interruption_ms", 900.0);
    native.lacks(&["stop_to_durable_ms"], NO_NATIVE_SNAPSHOT);
    GpuParityReport {
        kernel: "7.0.0".to_owned(),
        driver_version: Some("615.71.09".to_owned()),
        gpu_name: None,
        probe_sha256: Some("ab".to_owned()),
        runsc_version: None,
        clone_live: false,
        restore_fault: None,
        cache: "dropped",
        columns: COLUMNS.iter().map(|c| (*c).to_owned()).collect(),
        column_unavailable: BTreeMap::from([("runsc".to_owned(), "not installed".to_owned())]),
        rows: vec![native, ok, ok2, failed],
    }
}

#[test]
fn a_cell_is_a_median_with_its_range_and_never_counts_a_failed_or_missing_repeat() {
    let mut report = sample_report();
    assert_eq!(
        report.cell("warden", 1 << 30, "live_interruption_ms"),
        "5000.0 [4000.0 .. 5000.0] (n=2)"
    );
    assert_eq!(
        report.cell("native", 1 << 30, "stop_to_durable_ms"),
        format!("unavailable: {NO_NATIVE_SNAPSHOT}")
    );
    assert_eq!(
        report.cell("runsc", 1 << 30, "live_interruption_ms"),
        "unavailable: not installed"
    );
    assert_eq!(
        report.cell("native", 1 << 30, "restore_to_ready_ms"),
        UNEXPLAINED
    );
    assert_eq!(
        report.unexplained_scores(),
        [
            ("native".to_owned(), 1 << 30, "restore_to_ready_ms"),
            ("native".to_owned(), 1 << 30, "restore_to_verified_ms")
        ]
    );
    assert_eq!(
        report.cell("runsc", 2 << 30, "live_interruption_ms"),
        "unavailable: not installed"
    );
    assert_eq!(report.cell("warden", 2 << 30, "live_interruption_ms"), "");
    assert_eq!(
        report.cell("warden", 1 << 30, "restore_to_ready_ms"),
        "failed (see raw rows)"
    );
    assert_eq!(report.cell("warden", 1 << 30, "driver_lock_ms"), "");
    assert!(!report.passed());

    let table = report.render_table();
    assert!(table.contains("| **score** live_interruption_ms | 900.0 [900.0 .. 900.0] (n=1) | unavailable: not installed | 5000.0 [4000.0 .. 5000.0] (n=2) |"));
    assert!(table.contains("column runsc unavailable: not installed\n"));
    assert!(table.contains(
        "| **score** restore_to_ready_ms | MISSING: no value and no reason | unavailable: not installed | failed (see raw rows) |"
    ));
    assert!(!table.contains("driver_lock_ms"));
    assert!(!table.contains("fault_after_ms"));
    assert!(table.contains("| stop_snapshot_bytes |  | unavailable: not installed | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=1) |"));
    assert!(table.contains("- warden 1 GiB run 2: restore \"timed out\""));

    assert!(!table.contains("restore fault:"));
    assert!(report.to_json().contains("\"restore_fault\":null"));
    let mut config = GpuParityConfig {
        restore_fault: Some(RestoreFault::StallBroker),
        restore_fault_after: Duration::from_secs(10),
        ..GpuParityConfig::default()
    };
    assert_eq!(
        config.fault_description().as_deref(),
        Some("stall-broker after 10 s")
    );
    config.restore_fault_reply_within = Some(Duration::from_secs(3));
    report.restore_fault = config.fault_description();
    assert!(
        report
            .render_table()
            .lines()
            .any(|line| line == "restore fault: stall-broker after 10 s, reply within 3 s")
    );
    let json = report.to_json();
    assert!(json.contains("\"restore_fault\":\"stall-broker after 10 s, reply within 3 s\""));
    assert!(json.contains("\"fault_after_ms\":30042"));
    assert!(json.contains("\"error\":\"restore \\\"timed out\\\"\""));
    assert!(json.contains("\"column_unavailable\":{\"runsc\":\"not installed\"}"));
}

#[test]
fn the_first_full_check_is_timed_from_the_launch_it_follows() {
    let log = stamped_lines(&[
        "READY pid=1 mib=64 dev_bytes=67108864 cuda_driver=13040".to_owned(),
        op(6, 90, 900),
        op(7, 100, 1_000),
        full(7, 1_250, 0),
        op(8, 110, 1_260),
        op(9, 120, 1_270),
        full(9, 9_000, 0),
    ]);
    assert_eq!(first_full_check_ms(&log), Some(250.0));
    assert_eq!(first_full_check_ms(&stamped_lines(&[op(0, 1, 1)])), None);
    assert_eq!(first_full_check_ms(&stamped_lines(&[full(0, 5, 0)])), None);
    assert_eq!(
        first_full_check_ms(&stamped_lines(&[op(0, 1, 1), full(1, 5, 0)])),
        None
    );
}

#[test]
fn a_probe_that_cannot_be_built_is_the_reason_of_every_requested_column() {
    let mut report = sample_report();
    report.rows.clear();
    report.column_unavailable.clear();
    report.columns.retain(|c| c != "runsc");
    let report = report.without_probe("CUDA headers not found");
    let reason = "unavailable: the probe was not built: CUDA headers not found";
    assert_eq!(
        report.cell("native", 1 << 30, "live_interruption_ms"),
        reason
    );
    assert_eq!(
        report.cell("warden", 1 << 30, "restore_to_ready_ms"),
        reason
    );
    assert!(!report.column_unavailable.contains_key("runsc"));
    assert!(!report.passed());
    let table = report.render_table();
    assert!(
        table.contains(&format!("column native {reason}\n")),
        "{table}"
    );
    assert!(
        table.contains(&format!("column warden {reason}\n")),
        "{table}"
    );
}

#[test]
fn a_report_passes_only_with_every_requested_column_and_no_failed_repeat() {
    let mut report = sample_report();
    report.rows.retain(|r| r.error.is_none());
    assert!(!report.passed(), "an unavailable column is not a pass");
    report.column_unavailable.clear();
    assert!(
        !report.passed(),
        "a score with neither a value nor a reason is not a pass"
    );
    for row in &mut report.rows {
        row.lacks(
            &[
                "stop_to_durable_ms",
                "restore_to_ready_ms",
                "restore_to_verified_ms",
            ],
            "not run in this test",
        );
    }
    assert!(report.unexplained_scores().is_empty());
    assert!(report.passed());
    report.rows.clear();
    assert!(!report.passed(), "no rows is not a pass");
}

#[test]
fn config_rejects_unknown_columns_zero_runs_and_tiny_sizes() {
    assert!(GpuParityConfig::default().validate().is_ok());
    let bad = |f: fn(&mut GpuParityConfig)| {
        let mut c = GpuParityConfig::default();
        f(&mut c);
        c.validate().is_err()
    };
    assert!(bad(|c| c.runs = 0));
    assert!(bad(|c| c.columns = vec!["kvm".to_owned()]));
    assert!(bad(|c| c.columns.clear()));
    assert!(bad(|c| c.vram_sizes = vec![4096]));
}

#[test]
fn fsync_new_files_takes_what_is_new_or_changed_since_the_listing() {
    let tmp = TempDirGuard::new("rvisor-gpu-parity-test").unwrap();
    fs::create_dir_all(tmp.path().join("a/b")).unwrap();
    fs::write(tmp.path().join("a/old"), [0u8; 10]).unwrap();
    fs::write(tmp.path().join("a/grows"), [0u8; 3]).unwrap();
    let before = list_files(tmp.path()).unwrap();
    // No sleep: a file written right after the listing still counts.
    fs::write(tmp.path().join("a/b/new"), [0u8; 7]).unwrap();
    fs::write(tmp.path().join("top"), [0u8; 5]).unwrap();
    fs::write(tmp.path().join("a/grows"), [0u8; 4]).unwrap();
    let (files, bytes, _) = fsync_new_files(tmp.path(), &before).unwrap();
    assert_eq!(
        files,
        [
            tmp.path().join("a/b/new"),
            tmp.path().join("a/grows"),
            tmp.path().join("top")
        ]
    );
    assert_eq!(bytes, 16);
    let (again, _, _) = fsync_new_files(tmp.path(), &list_files(tmp.path()).unwrap()).unwrap();
    assert!(again.is_empty());
}

#[test]
fn backing_counters_come_from_the_wardens_line_by_exact_field_name() {
    let line = "backend=Auto page_in_calls=342059 pages_faulted=14513055 blob_reads=231014 bytes_read=59445473280 zero_faults=111045 warm_cache_hits=0";
    let got: Vec<Option<f64>> = BACKING_COUNTERS
        .iter()
        .map(|(_, key)| backing_counter(line, key))
        .collect();
    assert_eq!(
        got,
        [
            Some(342059.0),
            Some(14513055.0),
            Some(231014.0),
            Some(59445473280.0),
            None
        ]
    );
    assert_eq!(
        backing_counter(&format!("{line} longest_gap_ms=412"), "longest_gap_ms"),
        Some(412.0)
    );
    assert_eq!(backing_counter(line, "reads"), None);
    assert_eq!(backing_counter("", "blob_reads"), None);
}

#[test]
fn a_cache_drop_covers_everything_gained_since_the_listing_whoever_wrote_it() {
    let tmp = TempDirGuard::new("rvisor-gpu-parity-test").unwrap();
    fs::write(tmp.path().join("image"), [0u8; 10]).unwrap();
    let image = list_files(tmp.path()).unwrap();
    fs::create_dir(tmp.path().join("d")).unwrap();
    fs::write(tmp.path().join("first-snapshot"), [0u8; 20]).unwrap();
    fs::write(tmp.path().join("d/second-snapshot"), [0u8; 30]).unwrap();
    let dropped = drop_caches_since(&[(tmp.path(), &image)], false).unwrap();
    assert_eq!(dropped, 50.0);
    let all = drop_caches_since(&[(tmp.path(), &Listing::new())], false).unwrap();
    assert_eq!(all, 60.0);
}
