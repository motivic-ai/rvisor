#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::time::{Duration, Instant};

use rvisor_protocol::RuntimeExec;
use rvisor_warden::exec::{ExecOutputStream, ExecStartOptions, ExecState, ExecStreamEvent};
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};

#[path = "common/busybox.rs"]
mod busybox;

fn sandbox(init: &str) -> Option<(RunningSandbox, busybox::RootDir)> {
    let _ = rvisor_warden::runtime::ensure_host_initialized();
    let root = busybox::RootDir::with_busybox(&busybox::busybox()?, &["sh", "sleep", "cat", "ps"]);
    let sandbox = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        ResolvedColdBoot {
            rootfs: None,
            elf_bytes: Vec::new(),
            argv: vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                init.as_bytes().to_vec(),
            ],
            envp: vec![b"PATH=/bin".to_vec()],
            execfn: b"/bin/sh".to_vec(),
            tty: false,
        },
        SandboxFsConfig::with_root(RootSource::HostDir(root.0.clone())),
    )
    .unwrap();
    Some((sandbox, root))
}

fn sh_cmd(script: &str) -> RuntimeExec {
    RuntimeExec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: vec![],
        workdir: None,
        timeout_ms: 30_000,
    }
}

#[test]
fn fire_and_forget_exec_survives_handle_drop() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };

    let handle = sandbox
        .start_exec(
            sh_cmd("sleep 0.1; echo detached-out; echo detached-err >&2; exit 7"),
            ExecStartOptions::detached(),
        )
        .unwrap();
    let id = handle.id();
    // Dropping ExecHandle must not kill or cancel the running command.
    drop(handle);

    let mgr = sandbox.exec_manager();
    let polled = mgr.poll(id).unwrap();
    assert_eq!(polled.id, id);

    let done = mgr.wait(id, Some(Duration::from_secs(10))).unwrap();
    assert_eq!(
        done.state,
        ExecState::Exited {
            exit_code: 7,
            signal: None,
        }
    );

    let out = mgr.output(id, 0, 0, 4096).unwrap();
    assert!(out.done);
    assert_eq!(out.stdout_offset, 0);
    assert_eq!(out.stdout, b"detached-out\n");
    assert_eq!(out.stderr_offset, 0);
    assert_eq!(out.stderr, b"detached-err\n");
}

#[test]
fn live_stream_delivers_chunks_before_exit_without_gaps_or_duplicates() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };

    let handle = sandbox
        .start_exec(
            sh_cmd("echo chunk1; sleep 0.4; echo chunk2 >&2; echo chunk3; exit 0"),
            ExecStartOptions::detached(),
        )
        .unwrap();
    let mut stream = handle.stream(0, 0).unwrap();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut expected_stdout_off = 0u64;
    let mut expected_stderr_off = 0u64;
    let mut saw_chunk1_while_running = false;
    let mut terminal = None;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match stream.recv_timeout(rem) {
            Ok(ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stdout,
                offset,
                data,
            }) => {
                assert_eq!(offset, expected_stdout_off, "stdout offset gap/dup");
                expected_stdout_off += data.len() as u64;
                stdout.extend_from_slice(&data);
                if stdout == b"chunk1\n" {
                    let st = handle.poll().unwrap();
                    if matches!(st.state, ExecState::Running { .. }) {
                        saw_chunk1_while_running = true;
                    }
                }
            }
            Ok(ExecStreamEvent::Chunk {
                stream: ExecOutputStream::Stderr,
                offset,
                data,
            }) => {
                assert_eq!(offset, expected_stderr_off, "stderr offset gap/dup");
                expected_stderr_off += data.len() as u64;
                stderr.extend_from_slice(&data);
            }
            Ok(ExecStreamEvent::Truncated { .. }) => {
                panic!("unexpected truncation on small output");
            }
            Ok(ev @ ExecStreamEvent::Exited { .. }) => {
                terminal = Some(ev);
                break;
            }
            Ok(ev @ ExecStreamEvent::Failed { .. }) => {
                panic!("unexpected failure event: {ev:?}");
            }
            Err(e) => panic!("stream ended prematurely: {e:?}"),
        }
    }

    assert!(
        saw_chunk1_while_running,
        "expected to receive chunk1 before process exit"
    );
    assert_eq!(
        terminal,
        Some(ExecStreamEvent::Exited {
            exit_code: 0,
            signal: None,
        })
    );
    assert_eq!(stdout, b"chunk1\nchunk3\n");
    assert_eq!(stderr, b"chunk2\n");
}

#[test]
fn kill_terminates_running_exec_with_sigkill_and_sigterm() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };

    // SIGKILL (9) -> exit_code 137, signal Some(9)
    let h_kill = sandbox
        .start_exec(sh_cmd("exec sleep 60"), ExecStartOptions::detached())
        .unwrap();
    let start = Instant::now();
    h_kill.kill(9).unwrap();
    let status = h_kill.wait(Some(Duration::from_secs(5))).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "SIGKILL took too long: {:?}",
        start.elapsed()
    );
    assert_eq!(
        status.state,
        ExecState::Exited {
            exit_code: 137,
            signal: Some(9),
        }
    );
    // Killing an already exited exec is idempotent.
    h_kill.kill(9).unwrap();

    // SIGTERM (15) -> exit_code 143, signal Some(15)
    let h_term = sandbox
        .start_exec(sh_cmd("exec sleep 60"), ExecStartOptions::detached())
        .unwrap();
    let start = Instant::now();
    h_term.kill(15).unwrap();
    let status = h_term.wait(Some(Duration::from_secs(5))).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "SIGTERM took too long: {:?}",
        start.elapsed()
    );
    assert_eq!(
        status.state,
        ExecState::Exited {
            exit_code: 143,
            signal: Some(15),
        }
    );
}

#[test]
fn incremental_offset_reads_reconstruct_exact_output() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };

    let handle = sandbox
        .start_exec(
            sh_cmd("echo abcdefghij; echo 0123456789 >&2"),
            ExecStartOptions::default(),
        )
        .unwrap();
    let status = handle.wait(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(
        status.state,
        ExecState::Exited {
            exit_code: 0,
            signal: None,
        }
    );

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut out_off = 0u64;
    let mut err_off = 0u64;

    loop {
        let slice = handle.output(out_off, err_off, 3).unwrap();
        assert!(slice.done);
        assert_eq!(slice.stdout_offset, out_off);
        assert_eq!(slice.stderr_offset, err_off);
        if slice.stdout.is_empty() && slice.stderr.is_empty() {
            break;
        }
        stdout.extend_from_slice(&slice.stdout);
        stderr.extend_from_slice(&slice.stderr);
        out_off = slice.stdout_next_offset;
        err_off = slice.stderr_next_offset;
    }

    assert_eq!(stdout, b"abcdefghij\n");
    assert_eq!(stderr, b"0123456789\n");
}
