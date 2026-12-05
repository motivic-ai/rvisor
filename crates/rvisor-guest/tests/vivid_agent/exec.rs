use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use rustix::process::{Pid, Signal, getpgid, kill_process, test_kill_process};
use rvisor_guest::agent::AgentConfig;
use rvisor_protocol::{
    DEFAULT_EXEC_TIMEOUT_MS, MAX_EXEC_OUTPUT_BYTES, RuntimeControlMessage, RuntimeExec,
    RuntimeExecResult,
};

use crate::harness::{
    AgentSession, LONG_TIMEOUT_MS, PidGuard, SHORT_TIMEOUT_MS, TempDir, WAIT_DEADLINE,
    assert_failed_code, assert_pid_gone, assert_pid_reaped_now, detached_descendant_cmd, exited,
    make_fifo, parse_pid, release_fifo, require_sh, sh_exec, wait_for_file,
};

#[test]
fn separate_stdout_stderr_exit_signal_devnull_stdin_and_default_timeout() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    // 1. Separate stdout, stderr, and non-zero exit code.
    assert_eq!(
        session.exec(
            ver,
            7,
            sh_exec("printf out; printf err >&2; exit 23", LONG_TIMEOUT_MS),
        ),
        exited(23, b"out", b"err")
    );

    // 2. Exit by signal returns 128 + signo (SIGKILL = 9 -> 137).
    assert_eq!(
        session.exec(ver, 8, sh_exec("kill -9 $$", LONG_TIMEOUT_MS)),
        exited(128 + 9, b"", b"")
    );

    // 3. Stdin is /dev/null (reading stdin gets immediate EOF without blocking).
    assert_eq!(
        session.exec(
            ver,
            9,
            sh_exec(
                "cat; if read _; then printf data; else printf eof; fi",
                LONG_TIMEOUT_MS,
            ),
        ),
        exited(0, b"eof", b"")
    );

    // 4. Explicit DEFAULT_EXEC_TIMEOUT_MS from rvisor_protocol succeeds.
    assert_eq!(
        session.exec(
            ver,
            10,
            sh_exec("printf default-timeout", DEFAULT_EXEC_TIMEOUT_MS),
        ),
        exited(0, b"default-timeout", b"")
    );

    assert!(session.close_and_join().is_ok());
}

#[test]
fn workdir_env_overrides_and_failure_codes() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("env-wd");
    let workdir = tmp.path().join("work");
    fs::create_dir_all(&workdir).unwrap();
    let regular_file = tmp.path().join("not-a-dir");
    fs::write(&regular_file, b"hello").unwrap();
    let non_exec = tmp.path().join("no-exec");
    fs::write(&non_exec, b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
    let bad_elf = tmp.path().join("bad-elf");
    fs::write(&bad_elf, b"\x7fBAD_EXECUTABLE").unwrap();
    fs::set_permissions(&bad_elf, fs::Permissions::from_mode(0o755)).unwrap();
    let custom_bin = tmp.path().join("custom-bin");
    fs::create_dir_all(&custom_bin).unwrap();
    let custom_tool = custom_bin.join("vivid-test-tool");
    fs::write(&custom_tool, b"#!/bin/sh\nprintf custom-path-ok\n").unwrap();
    fs::set_permissions(&custom_tool, fs::Permissions::from_mode(0o755)).unwrap();

    let mut default_env = BTreeMap::new();
    default_env.insert("BASE".into(), "from-config".into());
    default_env.insert("OVERRIDE".into(), "old".into());
    let cfg = AgentConfig {
        default_env,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(1);

    // Workdir, default env, request env override, and default PATH all apply.
    let canonical_wd = fs::canonicalize(&workdir).unwrap();
    let expected = format!("from-config|new|space $ ;|{}", canonical_wd.display());
    assert_eq!(
        session.exec(
            ver,
            2,
            RuntimeExec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf '%s|%s|%s|%s' "$BASE" "$OVERRIDE" "$EXTRA" "$(pwd -P)""#.into(),
                ],
                env: vec![
                    ("OVERRIDE".into(), "new".into()),
                    ("EXTRA".into(), "space $ ;".into()),
                ],
                workdir: Some(workdir.to_str().unwrap().to_owned()),
                timeout_ms: LONG_TIMEOUT_MS,
            },
        ),
        exited(0, expected.as_bytes(), b"")
    );

    // Missing workdir (-ENOENT), non-directory workdir (-ENOTDIR), missing program (-ENOENT),
    // non-executable (-EACCES), bad executable format (-ENOEXEC).
    let cases = [
        (
            3,
            RuntimeExec {
                workdir: Some(tmp.path().join("does-not-exist").to_str().unwrap().into()),
                ..sh_exec("true", LONG_TIMEOUT_MS)
            },
            -2,
        ),
        (
            4,
            RuntimeExec {
                workdir: Some(regular_file.to_str().unwrap().into()),
                ..sh_exec("true", LONG_TIMEOUT_MS)
            },
            -20,
        ),
        (
            5,
            RuntimeExec {
                argv: vec![tmp.path().join("no-such-binary").to_str().unwrap().into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
            -2,
        ),
        (
            6,
            RuntimeExec {
                argv: vec![non_exec.to_str().unwrap().into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
            -13,
        ),
        (
            7,
            RuntimeExec {
                argv: vec![bad_elf.to_str().unwrap().into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
            -8,
        ),
    ];
    for (corr, req, code) in cases {
        assert_failed_code(session.exec(ver, corr, req), code);
    }

    // Request PATH override resolves executables from the overridden PATH.
    assert_eq!(
        session.exec(
            ver,
            8,
            RuntimeExec {
                argv: vec!["vivid-test-tool".into()],
                env: vec![("PATH".into(), custom_bin.to_str().unwrap().into())],
                workdir: None,
                timeout_ms: LONG_TIMEOUT_MS,
            },
        ),
        exited(0, b"custom-path-ok", b"")
    );

    assert!(session.close_and_join().is_ok());
}

#[test]
fn timeout_kills_command_and_all_descendants() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("timeout-pg");
    let pid_file = tmp.path().join("pids");
    let pid_tmp = tmp.path().join("pids.tmp");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "(read _ < '{fifo}') & p1=$!; \
         (read _ < '{fifo}') & p2=$!; \
         printf '%s\\n%s\\n%s\\n' \"$$\" \"$p1\" \"$p2\" > '{tmp}' && mv '{tmp}' '{pid}'; \
         wait",
        fifo = hold_fifo.display(),
        tmp = pid_tmp.display(),
        pid = pid_file.display(),
    );
    assert_failed_code(
        session.exec(ver, 11, sh_exec(&script, SHORT_TIMEOUT_MS)),
        -110,
    );

    let content = fs::read_to_string(&pid_file).expect("recorded pid file should exist");
    let pids: Vec<Pid> = content.lines().map(parse_pid).collect();
    assert_eq!(
        pids.len(),
        3,
        "expected shell + two child pids: {content:?}"
    );
    let mut guards = PidGuard::new();
    for &pid in &pids[1..] {
        guards.track(pid);
    }
    assert_pid_reaped_now(pids[0]);
    for &pid in &pids[1..] {
        assert_pid_gone(pid, WAIT_DEADLINE);
    }

    assert!(session.close_and_join().is_ok());
}

#[test]
fn daemonised_descendant_holding_pipes_timeout_and_normal_exit() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("daemon-pipes");
    let mut guards = PidGuard::new();

    // Case 1: Normal exit while a descendant in a different process group holds both pipes open.
    {
        let daemon_pid_file = tmp.path().join("norm-daemon.pid");
        let parent_pid_file = tmp.path().join("norm-parent.pid");
        let ready_fifo = tmp.path().join("norm-ready.fifo");
        let hold_fifo = tmp.path().join("norm-hold.fifo");
        make_fifo(&ready_fifo);
        make_fifo(&hold_fifo);

        let cfg = AgentConfig {
            max_concurrent_execs: 1,
            ..AgentConfig::default()
        };
        let mut session = AgentSession::start(cfg);
        let ver = session.handshake(1);

        let detach = detached_descendant_cmd(&daemon_pid_file, &ready_fifo, &hold_fifo);
        let script = format!(
            "printf '%s\\n' \"$$\" > '{ppid}.tmp' && mv '{ppid}.tmp' '{ppid}'; \
             printf parent-out; printf parent-err >&2; \
             {detach}; exit 42",
            ppid = parent_pid_file.display(),
        );
        session.send(
            ver,
            2,
            &RuntimeControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
        );
        // Track daemon PID before waiting for the reply so it is cleaned up if the test fails.
        let daemon_pid = parse_pid(&wait_for_file(&daemon_pid_file, WAIT_DEADLINE));
        guards.track(daemon_pid);

        assert_eq!(
            session.recv_exec(2),
            exited(42, b"parent-out", b"parent-err")
        );

        let parent_pid = parse_pid(&fs::read_to_string(&parent_pid_file).unwrap());
        assert_ne!(daemon_pid, parent_pid);
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive holding pipes"
        );
        assert_ne!(
            getpgid(Some(daemon_pid)).ok(),
            Some(parent_pid),
            "daemonised descendant must have left the parent's process group"
        );

        // Concurrency slot (limit 1) must be free immediately.
        assert_eq!(
            session.exec(ver, 3, sh_exec("printf slot-free", LONG_TIMEOUT_MS)),
            exited(0, b"slot-free", b"")
        );

        // serve must return cleanly when peer closes even while daemon holds pipes.
        assert!(session.close_and_join().is_ok());

        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }

    // Case 2: Timeout while a descendant in a different process group holds both pipes open.
    {
        let daemon_pid_file = tmp.path().join("to-daemon.pid");
        let parent_pid_file = tmp.path().join("to-parent.pid");
        let ready_fifo = tmp.path().join("to-ready.fifo");
        let daemon_hold = tmp.path().join("to-daemon-hold.fifo");
        let parent_hold = tmp.path().join("to-parent-hold.fifo");
        make_fifo(&ready_fifo);
        make_fifo(&daemon_hold);
        make_fifo(&parent_hold);

        let cfg = AgentConfig {
            max_concurrent_execs: 1,
            ..AgentConfig::default()
        };
        let mut session = AgentSession::start(cfg);
        let ver = session.handshake(10);

        let detach = detached_descendant_cmd(&daemon_pid_file, &ready_fifo, &daemon_hold);
        let script = format!(
            "printf '%s\\n' \"$$\" > '{ppid}.tmp' && mv '{ppid}.tmp' '{ppid}'; \
             {detach}; \
             read _ < '{phold}'",
            ppid = parent_pid_file.display(),
            phold = parent_hold.display(),
        );
        session.send(
            ver,
            11,
            &RuntimeControlMessage::Exec(sh_exec(&script, SHORT_TIMEOUT_MS)),
        );
        // Track daemon PID before waiting for the timeout reply.
        let daemon_pid = parse_pid(&wait_for_file(&daemon_pid_file, WAIT_DEADLINE));
        guards.track(daemon_pid);

        assert_failed_code(session.recv_exec(11), -110);

        let parent_pid = parse_pid(&fs::read_to_string(&parent_pid_file).unwrap());
        assert_ne!(daemon_pid, parent_pid);
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive after parent timeout"
        );
        assert_ne!(
            getpgid(Some(daemon_pid)).ok(),
            Some(parent_pid),
            "daemonised descendant must have left the parent's process group"
        );

        // Concurrency slot (limit 1) must be free immediately.
        assert_eq!(
            session.exec(ver, 12, sh_exec("printf slot-free-2", LONG_TIMEOUT_MS)),
            exited(0, b"slot-free-2", b"")
        );

        // serve must return cleanly when peer closes even while daemon holds pipes.
        assert!(session.close_and_join().is_ok());

        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }

    // Case 3: Session shutdown while an active exec has a detached descendant holding both pipes open.
    {
        let daemon_pid_file = tmp.path().join("sd-daemon.pid");
        let parent_pid_file = tmp.path().join("sd-parent.pid");
        let ready_fifo = tmp.path().join("sd-ready.fifo");
        let daemon_hold = tmp.path().join("sd-daemon-hold.fifo");
        let parent_hold = tmp.path().join("sd-parent-hold.fifo");
        make_fifo(&ready_fifo);
        make_fifo(&daemon_hold);
        make_fifo(&parent_hold);

        let mut session = AgentSession::start(AgentConfig::default());
        let ver = session.handshake(20);

        let detach = detached_descendant_cmd(&daemon_pid_file, &ready_fifo, &daemon_hold);
        let script = format!(
            "{detach}; \
             printf '%s\\n' \"$$\" > '{ppid}.tmp' && mv '{ppid}.tmp' '{ppid}'; \
             read _ < '{phold}'",
            ppid = parent_pid_file.display(),
            phold = parent_hold.display(),
        );
        session.send(
            ver,
            21,
            &RuntimeControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
        );

        let parent_pid = parse_pid(&wait_for_file(&parent_pid_file, WAIT_DEADLINE));
        let daemon_pid = parse_pid(&fs::read_to_string(&daemon_pid_file).unwrap());
        guards.track(daemon_pid);
        assert_ne!(daemon_pid, parent_pid);
        assert_ne!(getpgid(Some(daemon_pid)).ok(), Some(parent_pid));

        assert!(session.close_and_join().is_ok());
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive after session shutdown"
        );

        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }
}

#[test]
fn post_exit_drain_returns_all_buffered_output_over_50_runs() {
    if !require_sh() {
        return;
    }

    const ITERATIONS: usize = 60;
    let tmp = TempDir::new("post-exit-drain");
    let expected_stdout: Vec<u8> = (0..(80 * 1024 + 37))
        .map(|i| ((i * 31 + 17) % 251) as u8)
        .collect();
    let expected_stderr: Vec<u8> = (0..(48 * 1024 + 19))
        .map(|i| ((i * 37 + 91) % 251) as u8)
        .collect();
    let stdout_file = tmp.path().join("stdout.bin");
    let stderr_file = tmp.path().join("stderr.bin");
    fs::write(&stdout_file, &expected_stdout).unwrap();
    fs::write(&stderr_file, &expected_stderr).unwrap();

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    for i in 0..ITERATIONS {
        let req = RuntimeExec {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "cat \"$1\"; exec cat \"$2\" >&2".into(),
                "--".into(),
                stdout_file.to_str().unwrap().into(),
                stderr_file.to_str().unwrap().into(),
            ],
            env: Vec::new(),
            workdir: None,
            timeout_ms: LONG_TIMEOUT_MS,
        };
        match session.exec(ver, 100 + i as u64, req) {
            RuntimeExecResult::Exited {
                exit_code,
                stdout,
                stderr,
            } => {
                assert_eq!(exit_code, 0, "iteration {i}: unexpected exit_code");
                assert_eq!(
                    stdout.len(),
                    expected_stdout.len(),
                    "iteration {i}: stdout truncated ({} != {})",
                    stdout.len(),
                    expected_stdout.len()
                );
                assert_eq!(
                    stderr.len(),
                    expected_stderr.len(),
                    "iteration {i}: stderr truncated ({} != {})",
                    stderr.len(),
                    expected_stderr.len()
                );
                assert_eq!(stdout, expected_stdout, "iteration {i}: stdout mismatch");
                assert_eq!(stderr, expected_stderr, "iteration {i}: stderr mismatch");
            }
            other => panic!("iteration {i}: expected Exited, got {other:?}"),
        }
    }

    assert!(session.close_and_join().is_ok());
}

#[test]
fn normal_exit_long_after_closing_both_pipes() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("close-pipes-then-exit");
    let pid_file = tmp.path().join("child.pid");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);
    let mut guards = PidGuard::new();

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "exec >&- 2>&-; \
         printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
         read _ < '{fifo}'; \
         exit 3",
        pid = pid_file.display(),
        fifo = hold_fifo.display(),
    );
    session.send(
        ver,
        2,
        &RuntimeControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
    );

    let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
    guards.track(child_pid);

    // Wait longer than POST_EXIT_DRAIN so both pipes hit EOF long before exit.
    thread::sleep(Duration::from_millis(100));
    assert!(
        test_kill_process(child_pid).is_ok(),
        "child should still be blocked on FIFO after closing both pipes"
    );

    release_fifo(&hold_fifo);
    assert_eq!(session.recv_exec(2), exited(3, b"", b""));
    assert_pid_reaped_now(child_pid);

    assert!(session.close_and_join().is_ok());
}

#[test]
fn output_cap_simultaneous_1mib_and_over_limit_reaps_child() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("output-cap");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    // 1. Exactly 1 MiB on stdout AND 1 MiB on stderr simultaneously succeeds.
    match session.exec(
        ver,
        1,
        sh_exec(
            "(dd if=/dev/zero bs=1024 count=1024 2>/dev/null) & \
             (dd if=/dev/zero bs=1024 count=1024 >&2 2>/dev/null) & \
             wait",
            LONG_TIMEOUT_MS,
        ),
    ) {
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout,
            stderr,
        } => {
            assert_eq!(stdout.len(), MAX_EXEC_OUTPUT_BYTES);
            assert_eq!(stderr.len(), MAX_EXEC_OUTPUT_BYTES);
        }
        other => panic!("expected Exited with 1 MiB stdout+stderr, got {other:?}"),
    }

    // 2. Over 1 MiB on stdout returns -E2BIG (-7) and reaps the child (checked via kill -0).
    let out_pid_file = tmp.path().join("over-out.pid");
    let out_script = format!(
        "printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
         dd if=/dev/zero bs=1024 count=1024 2>/dev/null; \
         printf x; \
         read _ < '{fifo}'",
        pid = out_pid_file.display(),
        fifo = hold_fifo.display(),
    );
    assert_failed_code(
        session.exec(ver, 2, sh_exec(&out_script, LONG_TIMEOUT_MS)),
        -7,
    );
    assert_pid_reaped_now(parse_pid(
        &fs::read_to_string(&out_pid_file).expect("stdout overflow pid"),
    ));

    // 3. Over 1 MiB on stderr returns -E2BIG (-7) and reaps the child (checked via kill -0).
    let err_pid_file = tmp.path().join("over-err.pid");
    let err_script = format!(
        "printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
         dd if=/dev/zero bs=1024 count=1024 >&2 2>/dev/null; \
         printf x >&2; \
         read _ < '{fifo}'",
        pid = err_pid_file.display(),
        fifo = hold_fifo.display(),
    );
    assert_failed_code(
        session.exec(ver, 3, sh_exec(&err_script, LONG_TIMEOUT_MS)),
        -7,
    );
    assert_pid_reaped_now(parse_pid(
        &fs::read_to_string(&err_pid_file).expect("stderr overflow pid"),
    ));

    assert!(session.close_and_join().is_ok());
}

#[test]
fn concurrency_limit_and_out_of_order_correlation_ids() {
    if !require_sh() {
        return;
    }

    const LIMIT: usize = 3;
    let tmp = TempDir::new("concurrency");
    let gates: Vec<PathBuf> = (1..=LIMIT)
        .map(|i| {
            let p = tmp.path().join(format!("gate-{i}.fifo"));
            make_fifo(&p);
            p
        })
        .collect();
    let readies: Vec<PathBuf> = (1..=LIMIT)
        .map(|i| tmp.path().join(format!("ready-{i}")))
        .collect();

    let cfg = AgentConfig {
        max_concurrent_execs: LIMIT,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(1);

    let labels = ["first", "second", "third"];
    for i in 0..LIMIT {
        let script = format!(
            "printf ok > '{r}.tmp' && mv '{r}.tmp' '{r}'; read _ < '{g}'; printf '{l}'",
            r = readies[i].display(),
            g = gates[i].display(),
            l = labels[i],
        );
        session.send(
            ver,
            101 + i as u64,
            &RuntimeControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
        );
    }

    for ready in &readies {
        wait_for_file(ready, WAIT_DEADLINE);
    }

    // All LIMIT slots are occupied: a 4th exec immediately fails with -EBUSY (-16).
    assert_failed_code(
        session.exec(ver, 104, sh_exec("printf busy", LONG_TIMEOUT_MS)),
        -16,
    );

    // Unblock in reverse order (103, 102, 101) and verify exact out-of-order delivery.
    for (idx, expected_corr, expected_out) in [
        (2usize, 103u64, b"third".as_slice()),
        (1usize, 102u64, b"second".as_slice()),
        (0usize, 101u64, b"first".as_slice()),
    ] {
        release_fifo(&gates[idx]);
        assert_eq!(
            session.recv_exec(expected_corr),
            exited(0, expected_out, b"")
        );
    }

    // Slots are released once commands finish.
    assert_eq!(
        session.exec(ver, 105, sh_exec("printf after", LONG_TIMEOUT_MS)),
        exited(0, b"after", b"")
    );

    assert!(session.close_and_join().is_ok());
}
