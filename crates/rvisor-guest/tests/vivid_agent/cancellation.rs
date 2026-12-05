use std::fs;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getpgid, getpgrp, kill_process, setpgid, test_kill_process};
use rvisor_guest::agent::AgentConfig;
use rvisor_protocol::{MAX_EXEC_TIMEOUT_MS, RuntimeControlMessage, RuntimeExec};

use crate::harness::{
    AgentSession, CANCEL_DEADLINE, LONG_TIMEOUT_MS, PidGuard, TempDir, WAIT_DEADLINE,
    assert_pid_gone, assert_pid_reaped_now, detached_descendant_cmd, exited, make_fifo, parse_pid,
    recv_frame, release_fifo, require_sh, sh_exec, wait_for_file,
};

#[test]
fn session_close_kills_and_reaps_running_command() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("session-close");
    let pid_file = tmp.path().join("pids");
    let pid_tmp = tmp.path().join("pids.tmp");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "(read _ < '{fifo}') & p1=$!; \
         printf '%s\\n%s\\n' \"$$\" \"$p1\" > '{tmp}' && mv '{tmp}' '{pid}'; \
         wait",
        fifo = hold_fifo.display(),
        tmp = pid_tmp.display(),
        pid = pid_file.display(),
    );
    session.send(
        ver,
        42,
        &RuntimeControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
    );

    let content = wait_for_file(&pid_file, WAIT_DEADLINE);
    let pids: Vec<Pid> = content.lines().map(parse_pid).collect();
    assert_eq!(pids.len(), 2, "expected shell and child pids: {content:?}");

    let res = session.close_and_join();
    assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");

    assert_pid_reaped_now(pids[0]);
    assert_pid_gone(pids[1], WAIT_DEADLINE);
}

fn find_thread_tid_by_comm(expected_comm: &str, timeout: Duration) -> io::Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    loop {
        for entry in fs::read_dir("/proc/self/task")? {
            let Ok(entry) = entry else { continue };
            if let Ok(comm) = fs::read_to_string(entry.path().join("comm"))
                && comm.trim_end_matches('\n') == expected_comm
            {
                return Ok(Some(entry.file_name().to_string_lossy().into_owned()));
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn read_voluntary_ctxt_switches(tid: &str) -> io::Result<Option<u64>> {
    let status = fs::read_to_string(format!("/proc/self/task/{tid}/status"))?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            let count = rest.trim().parse::<u64>().map_err(|err| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!("parse voluntary_ctxt_switches `{rest}`: {err}"),
                )
            })?;
            return Ok(Some(count));
        }
    }
    Ok(None)
}

#[test]
fn idle_exec_has_no_periodic_wakeups() {
    if !require_sh() {
        return;
    }
    if let Err(err) = fs::read_dir("/proc/self/task") {
        eprintln!("skipping test: /proc/self/task is not readable: {err}");
        return;
    }

    const CORR_ID: u64 = 4242;
    const THREAD_COMM: &str = "vivid-exec-4242";
    const SAMPLE_WINDOW: Duration = Duration::from_millis(1_200);
    const MAX_SWITCHES: u64 = 20;

    let tmp = TempDir::new("idle-wakeups");
    let hold_fifo = tmp.path().join("hold.fifo");
    let ready_file = tmp.path().join("ready");
    make_fifo(&hold_fifo);

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let script = format!(
        "printf ok > '{r}.tmp' && mv '{r}.tmp' '{r}'; read _ < '{fifo}'; printf done",
        r = ready_file.display(),
        fifo = hold_fifo.display(),
    );
    session.send(
        ver,
        CORR_ID,
        &RuntimeControlMessage::Exec(sh_exec(&script, LONG_TIMEOUT_MS)),
    );
    wait_for_file(&ready_file, WAIT_DEADLINE);

    // Let the exec thread settle into poll before sampling.
    thread::sleep(Duration::from_millis(50));

    let tid = match find_thread_tid_by_comm(THREAD_COMM, WAIT_DEADLINE) {
        Ok(Some(tid)) => tid,
        Ok(None) => panic!("exec thread `{THREAD_COMM}` not found under /proc/self/task"),
        Err(err) => {
            release_fifo(&hold_fifo);
            let _ = recv_frame(session.client());
            let _ = session.close_and_join();
            eprintln!("skipping test: could not read /proc/self/task: {err}");
            return;
        }
    };

    let before = match read_voluntary_ctxt_switches(&tid) {
        Ok(Some(v)) => v,
        Ok(None) => {
            release_fifo(&hold_fifo);
            let _ = recv_frame(session.client());
            let _ = session.close_and_join();
            eprintln!(
                "skipping test: voluntary_ctxt_switches missing in /proc/self/task/{tid}/status"
            );
            return;
        }
        Err(err) => panic!("failed reading /proc/self/task/{tid}/status before sleep: {err}"),
    };

    thread::sleep(SAMPLE_WINDOW);

    let after = read_voluntary_ctxt_switches(&tid)
        .expect("read /proc/self/task/<tid>/status after sleep")
        .expect("voluntary_ctxt_switches present after sleep");

    release_fifo(&hold_fifo);
    assert_eq!(session.recv_exec(CORR_ID), exited(0, b"done", b""));
    assert!(session.close_and_join().is_ok());

    let delta = after.saturating_sub(before);
    eprintln!(
        "idle_exec_has_no_periodic_wakeups: tid={tid} before={before} after={after} delta={delta} window={SAMPLE_WINDOW:?}"
    );
    assert!(
        delta < MAX_SWITCHES,
        "exec thread made {delta} voluntary context switches over {SAMPLE_WINDOW:?} \
         (before={before}, after={after}); expected < {MAX_SWITCHES}"
    );
}

#[test]
fn cancel_blocked_silent_child_without_timer() {
    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("cancel-silent");
    let mut guards = PidGuard::new();

    // 1. Plain blocked, silent child with maximum timeout (1 hour).
    {
        let pid_file = tmp.path().join("plain.pid");
        let hold_fifo = tmp.path().join("plain-hold.fifo");
        make_fifo(&hold_fifo);

        let mut session = AgentSession::start(AgentConfig::default());
        let ver = session.handshake(1);

        let script = format!(
            "printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; read _ < '{fifo}'",
            pid = pid_file.display(),
            fifo = hold_fifo.display(),
        );
        session.send(
            ver,
            2,
            &RuntimeControlMessage::Exec(sh_exec(&script, MAX_EXEC_TIMEOUT_MS)),
        );

        let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
        guards.track(child_pid);

        let res = session.close_and_join_timeout(CANCEL_DEADLINE, "plain");
        assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
        assert_pid_reaped_now(child_pid);
    }

    // 2. Blocked, silent child that already closed stdout and stderr (only pidfd in poll set).
    {
        let pid_file = tmp.path().join("closed-pipes.pid");
        let hold_fifo = tmp.path().join("closed-pipes-hold.fifo");
        make_fifo(&hold_fifo);

        let mut session = AgentSession::start(AgentConfig::default());
        let ver = session.handshake(10);

        let script = format!(
            "exec >/dev/null 2>&1; \
             printf '%s\\n' \"$$\" > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'; \
             read _ < '{fifo}'",
            pid = pid_file.display(),
            fifo = hold_fifo.display(),
        );
        session.send(
            ver,
            11,
            &RuntimeControlMessage::Exec(sh_exec(&script, MAX_EXEC_TIMEOUT_MS)),
        );

        let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
        guards.track(child_pid);
        thread::sleep(Duration::from_millis(50));

        let res = session.close_and_join_timeout(CANCEL_DEADLINE, "closed pipes");
        assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
        assert_pid_reaped_now(child_pid);
    }

    // 3. Blocked, silent child with a detached descendant holding pipes open (no pipe EOF on kill;
    // waking poll depends strictly on the child's pidfd, with a 1-hour exec timeout).
    {
        let daemon_pid_file = tmp.path().join("daemon.pid");
        let parent_pid_file = tmp.path().join("parent.pid");
        let ready_fifo = tmp.path().join("ready.fifo");
        let daemon_hold = tmp.path().join("daemon-hold.fifo");
        let parent_hold = tmp.path().join("parent-hold.fifo");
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
            &RuntimeControlMessage::Exec(sh_exec(&script, MAX_EXEC_TIMEOUT_MS)),
        );

        let parent_pid = parse_pid(&wait_for_file(&parent_pid_file, WAIT_DEADLINE));
        let daemon_pid = parse_pid(&fs::read_to_string(&daemon_pid_file).unwrap());
        guards.track(parent_pid);
        guards.track(daemon_pid);

        let res = session.close_and_join_timeout(CANCEL_DEADLINE, "detached pipes");
        assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
        assert_pid_reaped_now(parent_pid);
        assert!(
            test_kill_process(daemon_pid).is_ok(),
            "daemonised descendant should still be alive"
        );
        let _ = kill_process(daemon_pid, Signal::KILL);
        assert_pid_gone(daemon_pid, WAIT_DEADLINE);
    }
}

#[test]
fn cancel_child_in_different_process_group() {
    // Re-exec helper mode: move this direct child into the target process group
    // (leaving its spawned pgid), publish our PID, and block on the FIFO until killed.
    if let Ok(target) = std::env::var("RVISOR_SETPGID_TARGET") {
        setpgid(None, Some(parse_pid(&target))).expect("setpgid");
        let pid_file = PathBuf::from(std::env::var("RVISOR_SETPGID_PID_FILE").unwrap());
        let tmp = pid_file.with_extension("tmp");
        fs::write(&tmp, format!("{}\n", std::process::id())).expect("write pid");
        fs::rename(&tmp, &pid_file).expect("rename pid");
        let _ = fs::File::open(std::env::var("RVISOR_SETPGID_FIFO").unwrap());
        return;
    }

    if !require_sh() {
        return;
    }

    let tmp = TempDir::new("cancel-setpgid");
    let pid_file = tmp.path().join("child.pid");
    let hold_fifo = tmp.path().join("hold.fifo");
    make_fifo(&hold_fifo);
    let mut guards = PidGuard::new();

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    let exe = std::env::current_exe().expect("current_exe");
    let target_pgid = getpgrp();
    let req = RuntimeExec {
        argv: vec![
            exe.to_str().unwrap().into(),
            "--exact".into(),
            "cancellation::cancel_child_in_different_process_group".into(),
        ],
        env: vec![
            (
                "RVISOR_SETPGID_TARGET".into(),
                target_pgid.as_raw_nonzero().to_string(),
            ),
            (
                "RVISOR_SETPGID_PID_FILE".into(),
                pid_file.to_str().unwrap().into(),
            ),
            (
                "RVISOR_SETPGID_FIFO".into(),
                hold_fifo.to_str().unwrap().into(),
            ),
        ],
        workdir: None,
        timeout_ms: MAX_EXEC_TIMEOUT_MS,
    };
    session.send(ver, 2, &RuntimeControlMessage::Exec(req));

    let child_pid = parse_pid(&wait_for_file(&pid_file, WAIT_DEADLINE));
    guards.track(child_pid);
    assert_ne!(
        getpgid(Some(child_pid)).ok(),
        Some(child_pid),
        "direct child must have moved out of its spawned process group"
    );

    let res = session.close_and_join_timeout(CANCEL_DEADLINE, "setpgid child");
    assert!(res.is_ok(), "expected clean EOF shutdown, got {res:?}");
    assert_pid_reaped_now(child_pid);
}
