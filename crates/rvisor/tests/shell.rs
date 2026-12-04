#![forbid(unsafe_code)]
#![cfg(unix)]

//! `rvisor shell`, `rvisor attach` and `rvisor output`: the real binary, on a pseudo-terminal
//! or on pipes, against the in-process simulator's console (a scripted shell behind the
//! `rvisor-console/1` upgrade; `crates/rvisor/src/sim/console.rs`).

mod pty;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use pty::{Proc, Pty, Screen};
use rustix::process::Signal;
use rustix::termios::LocalModes;
use rvisor::sim::{SimConfig, SimServer};
use rvisor_sdk::{Client, CreateSandboxRequest, ExitReason, JobId, SandboxInfo};

const SPEC: &str = "5ca1ab1e5ca1ab1e5ca1ab1e5ca1ab1e5ca1ab1e5ca1ab1e5ca1ab1e5ca1ab1e";
const API_KEY: &str = "shell-test-key";

struct Stack {
    sim: SimServer,
    client: Client,
}

impl Stack {
    fn start() -> Self {
        Self::with_heartbeat(SimConfig::default().console_heartbeat)
    }

    fn with_heartbeat(console_heartbeat: Duration) -> Self {
        let sim = SimServer::start(SimConfig {
            api_key: Some(API_KEY.to_owned()),
            console_heartbeat,
            ..SimConfig::default()
        })
        .expect("start sim");
        let client =
            Client::new(rvisor_sdk::ClientConfig::new(sim.api_url()).with_api_key(API_KEY))
                .expect("client");
        Self { sim, client }
    }

    fn rvisor(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rvisor"));
        command
            .args(args)
            .env("RVISOR_API_URL", self.sim.api_url())
            .env("RVISOR_API_KEY", API_KEY)
            .env("RVISOR_SPEC_DIGEST", SPEC)
            .env_remove("RVISOR_SHELL_SPEC_DIGEST");
        command
    }

    fn only_sandbox(&self) -> SandboxInfo {
        let mut all = self.client.list_sandboxes().expect("list");
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }

    /// The sandbox has exited, by itself or by `kill_on_close`. The client asks for its
    /// termination on every way out but the sandbox's own exit.
    fn assert_nothing_left(&self, terminated: bool) -> SandboxInfo {
        let deadline = Instant::now() + pty::WAIT;
        loop {
            let sandbox = self.only_sandbox();
            if sandbox.exit.is_some() {
                let sent = self.sim.terminate_requests();
                if terminated {
                    assert!(sent >= 1, "client sent no terminate");
                } else {
                    assert_eq!(sent, 0, "client terminated a sandbox that had exited");
                }
                return sandbox;
            }
            assert!(
                Instant::now() < deadline,
                "sandbox still running: {sandbox:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn is_raw(pty: &Pty) -> bool {
    !pty.termios()
        .local_modes
        .intersects(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG)
}

fn assert_restored(pty: &Pty, before: &rustix::termios::Termios) {
    let after = pty.termios();
    assert_eq!(after.local_modes, before.local_modes);
    assert_eq!(after.input_modes, before.input_modes);
    assert_eq!(after.output_modes, before.output_modes);
    assert_eq!(after.control_modes, before.control_modes);
    assert!(!is_raw(pty));
}

fn shell_on_pty(stack: &Stack, pty: &Pty) -> (Proc, Screen, usize) {
    let screen = pty.screen();
    let child = pty.spawn(&mut stack.rvisor(&["shell"]));
    let at = screen.wait_for(0, b"sim$ ");
    (child, screen, at)
}

#[test]
fn shell_on_a_terminal_is_raw_unbuffered_resizable_and_exits_with_the_remote_status() {
    let stack = Stack::start();
    let mut pty = Pty::open(30, 100);
    let before = pty.termios();
    let (mut child, screen, at) = shell_on_pty(&stack, &pty);

    let at = screen.wait_for(at, b"[resize 30x100]\r\n");
    assert!(
        is_raw(&pty),
        "terminal is not in raw mode during the session"
    );

    // The terminal does not echo in raw mode, so this byte comes back only if the client
    // sent it on without waiting for a newline.
    pty.send(b"x");
    let at = screen.wait_for(at, b"x");

    pty.set_size(41, 132);
    child.signal(Signal::WINCH);
    let at = screen.wait_for(at, b"[resize 41x132]\r\n");

    pty.send(b"\x03echo two words\r");
    let at = screen.wait_for(at, b"^C\r\nsim$ echo two words\r\ntwo words\r\nsim$ ");

    // Nothing is typed after the command that ends the shell: the client must not wait for
    // a key before it exits.
    pty.send(b"exit 7\r");
    let started = Instant::now();
    assert_eq!(child.wait().code(), Some(7));
    assert!(started.elapsed() < Duration::from_secs(5));
    screen.wait_for(at, b"exit 7\r\n");
    assert_restored(&pty, &before);

    let sandbox = stack.assert_nothing_left(false);
    let exit = sandbox.exit.expect("exit record");
    assert_eq!((exit.reason, exit.exit_code), (ExitReason::Exited, 7));
    assert_eq!(stack.sim.kill_on_close_kills(), 0);
}

#[test]
fn shell_reports_death_by_signal_as_128_plus_the_signal() {
    let stack = Stack::start();
    let mut pty = Pty::open(24, 80);
    let (mut child, _screen, _) = shell_on_pty(&stack, &pty);
    pty.send(b"signal 9\r");
    assert_eq!(child.wait().code(), Some(137));
    stack.assert_nothing_left(false);
}

#[test]
fn sigterm_restores_the_terminal_and_terminates_the_sandbox() {
    for (signal, status) in [(Signal::TERM, 143), (Signal::INT, 130), (Signal::HUP, 129)] {
        let stack = Stack::start();
        let pty = Pty::open(24, 80);
        let before = pty.termios();
        let (mut child, _screen, _) = shell_on_pty(&stack, &pty);
        assert!(is_raw(&pty));

        child.signal(signal);
        assert_eq!(child.wait().code(), Some(status), "{signal:?}");
        assert_restored(&pty, &before);
        stack.assert_nothing_left(true);
    }
}

#[test]
fn a_dropped_connection_restores_the_terminal_and_terminates_the_sandbox() {
    let stack = Stack::start();
    let mut pty = Pty::open(24, 80);
    let before = pty.termios();
    let (mut child, screen, at) = shell_on_pty(&stack, &pty);

    pty.send(b"drop\r");
    assert_eq!(child.wait().code(), Some(255));
    screen.wait_for(at, b"console stream ended without an exit frame");
    assert_restored(&pty, &before);
    stack.assert_nothing_left(true);
}

#[test]
fn a_flood_is_held_back_by_a_stalled_terminal_and_ctrl_c_still_gets_through() {
    let stack = Stack::start();
    let mut pty = Pty::open(24, 80);
    let mut child = pty.spawn(&mut stack.rvisor(&["shell"]));
    let mut master = pty.master.try_clone().expect("dup pty master");
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while !seen.ends_with(b"[resize 24x80]\r\n") {
            match master.read(&mut buf) {
                Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                _ => return,
            }
        }
        let _ = tx.send(());
    });
    rx.recv_timeout(pty::WAIT)
        .expect("the prompt and the window size did not show");

    // 1 GiB, far more than every buffer between the simulator and this terminal holds.
    // Nobody reads the terminal for a while, so the client must stop taking output; the
    // Ctrl-C typed meanwhile has to pass in the other direction and stop the flood. What
    // arrives after it is what the socket and pty buffers held, not the flood.
    pty.send(b"flood 1048576\r");
    thread::sleep(Duration::from_millis(500));
    pty.send(b"\x03");
    let screen = pty.screen();
    let end = screen.wait_for(0, b"^C\r\nsim$ ");
    assert!(end < 32 << 20, "{end} bytes arrived before the Ctrl-C took");

    pty.send(b"exit\r");
    assert_eq!(child.wait().code(), Some(0));
    stack.assert_nothing_left(false);
}

fn run_piped(stack: &Stack, args: &[&str], input: &[u8]) -> (Option<i32>, Vec<u8>, String) {
    let mut child = Proc(
        stack
            .rvisor(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn"),
    );
    let mut stdout = child.0.stdout.take().unwrap();
    let mut stderr = child.0.stderr.take().unwrap();
    let out = thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });
    let err = thread::spawn(move || {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).map(|_| buf)
    });
    let mut stdin = child.0.stdin.take().unwrap();
    let _ = stdin.write_all(input);
    drop(stdin);
    let status = child.wait();
    (
        status.code(),
        out.join().unwrap().expect("read stdout"),
        String::from_utf8_lossy(&err.join().unwrap().expect("read stderr")).into_owned(),
    )
}

#[test]
fn shell_without_a_terminal_forwards_stdin_its_end_and_the_exit_status() {
    let stack = Stack::start();
    let (status, stdout, stderr) = run_piped(&stack, &["shell"], b"echo \xff\xfe bytes\nexit 3\n");
    assert_eq!(status, Some(3), "{stderr}");
    // No terminal, so no size is sent, and the output is passed through byte for byte
    // (the simulated console echoes its input like a terminal would).
    assert_eq!(
        stdout,
        b"sim$ echo \xff\xfe bytes\r\n\xef\xbf\xbd\xef\xbf\xbd bytes\r\nsim$ exit 3\r\n"
    );
    stack.assert_nothing_left(false);

    let stack = Stack::start();
    let (status, stdout, stderr) = run_piped(&stack, &["shell"], b"echo last\n");
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(stdout, b"sim$ echo last\r\nlast\r\nsim$ ");
    let sandbox = stack.assert_nothing_left(false);
    assert_eq!(sandbox.exit.unwrap().reason, ExitReason::Exited);
}

#[test]
fn shell_needs_a_spec_digest_and_refuses_what_the_server_would_ignore() {
    let stack = Stack::start();
    let out = stack
        .rvisor(&["shell"])
        .env_remove("RVISOR_SPEC_DIGEST")
        .env_remove("RVISOR_SHELL_SPEC_DIGEST")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("RVISOR_SPEC_DIGEST"));
    for args in [
        &["shell", "--image", "ubuntu", "--spec-digest", SPEC][..],
        &["shell", "--", "ls"],
        &["shell", "--env", "TERM=dumb"],
        &["shell", "--image", "ubuntu", "--env", "=empty"],
        &["shell", "--url", "rvrp://127.0.0.1:9"],
    ] {
        let out = stack.rvisor(args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
    assert!(stack.client.list_sandboxes().unwrap().is_empty());
}

#[test]
fn shell_with_image_and_command_creates_and_runs_over_pty() {
    let stack = Stack::start();
    let mut pty = Pty::open(24, 80);
    let screen = pty.screen();
    let mut cmd = stack.rvisor(&[
        "shell",
        "--image",
        "ubuntu",
        "--env",
        "TERM=xterm-256color",
        "--",
        "/bin/bash",
        "-i",
    ]);
    let mut child = pty.spawn(&mut cmd);
    let at = screen.wait_for(0, b"sim$ ");
    pty.send(b"echo hello-image\r");
    let _at = screen.wait_for(at, b"hello-image");
    pty.send(b"exit 9\r");
    assert_eq!(child.wait().code(), Some(9));
    let info = stack.assert_nothing_left(false);
    assert_eq!(info.image.as_deref(), Some("ubuntu"));
}

fn create(stack: &Stack, wait_ready: bool) -> JobId {
    stack
        .client
        .create_sandbox(&CreateSandboxRequest::new().with_wait_ready(wait_ready))
        .expect("create")
        .job_id
}

#[test]
fn attach_leaves_the_sandbox_alone_and_output_replays_what_it_wrote() {
    let stack = Stack::start();
    // A create that does not wait for the sandbox to be ready can return before it is
    // placed, and an attach then is refused; `rvisor shell` waits.
    let id = (create(&stack, false)).to_string();
    let (status, _, stderr) = run_piped(&stack, &["sandbox", "attach", &id], b"");
    assert_eq!(status, Some(1));
    assert!(stderr.contains("409"), "{stderr}");

    let mut pty = Pty::open(24, 80);
    let before = pty.termios();
    let screen = pty.screen();
    let mut child = pty.spawn(&mut stack.rvisor(&["sandbox", "attach", &id]));
    let at = screen.wait_for(0, b"sim$ ");
    pty.send(b"echo kept\r");
    screen.wait_for(at, b"kept\r\nsim$ ");
    child.signal(Signal::TERM);
    assert_eq!(child.wait().code(), Some(143));
    assert_restored(&pty, &before);
    thread::sleep(Duration::from_millis(300));
    assert!(
        stack.only_sandbox().exit.is_none(),
        "attach ended the sandbox"
    );
    assert_eq!(stack.sim.terminate_requests(), 0);

    let said = b"sim$ [resize 24x80]\r\necho kept\r\nkept\r\nsim$ ";
    let (status, stdout, stderr) = run_piped(&stack, &["sandbox", "logs", &id], b"");
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(stdout, said);
    let (_, tail, _) = run_piped(&stack, &["logs", &id, "--offset", "21"], b"");
    assert_eq!(tail, &said[21..]);

    // A second attach replays from the offset it asks for, then carries on; the end of its
    // stdin ends the simulated shell, and with it the sandbox.
    let (status, stdout, stderr) =
        run_piped(&stack, &["sandbox", "attach", &id, "--offset", "21"], b"");
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(stdout, [&said[21..], b"sim$ "].concat());
    assert_eq!(stack.sim.terminate_requests(), 0);

    // Attached after the exit: everything it wrote, then its exit status.
    let (status, stdout, stderr) = run_piped(&stack, &["sandbox", "attach", &id], b"");
    assert_eq!(status, Some(0), "{stderr}");
    assert_eq!(stdout, [&said[..], b"sim$ "].concat());
    let (status, _, _) = run_piped(&stack, &["sandbox", "attach", "job-004g0000000000z7"], b"");
    assert_eq!(status, Some(3));
}

#[test]
fn attach_with_kill_on_close_ends_the_sandbox_when_the_client_dies() {
    let stack = Stack::start();
    let id = (create(&stack, true)).to_string();
    let pty = Pty::open(24, 80);
    let screen = pty.screen();
    let mut child = pty.spawn(&mut stack.rvisor(&["sandbox", "attach", &id, "--kill-on-close"]));
    screen.wait_for(0, b"sim$ ");
    child.0.kill().expect("SIGKILL the client");
    child.wait();

    let deadline = Instant::now() + pty::WAIT;
    while stack.only_sandbox().exit.is_none() {
        assert!(Instant::now() < deadline, "sandbox outlived its client");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(stack.sim.kill_on_close_kills(), 1);
    assert_eq!(stack.sim.terminate_requests(), 0);
}

#[test]
fn a_server_silent_after_heartbeats_is_given_up_on_and_the_sandbox_terminated() {
    let stack = Stack::with_heartbeat(Duration::from_millis(50));
    let mut pty = Pty::open(24, 80);
    let before = pty.termios();
    let screen = pty.screen();
    let mut child = pty.spawn(&mut stack.rvisor(&["shell", "--heartbeat-timeout", "500ms"]));
    let at = screen.wait_for(0, b"[resize 24x80]\r\n");
    // Quiet for a few heartbeat periods: heartbeats keep it alive.
    thread::sleep(Duration::from_millis(800));
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "gave up on a live server"
    );

    pty.send(b"silence\r");
    let started = Instant::now();
    assert_eq!(child.wait().code(), Some(255));
    assert!(started.elapsed() < Duration::from_secs(5));
    screen.wait_for(at, b"the connection is dead");
    assert_restored(&pty, &before);
    stack.assert_nothing_left(true);
}

#[test]
fn a_server_that_sends_no_heartbeats_is_not_given_up_on_while_quiet() {
    let stack = Stack::with_heartbeat(Duration::ZERO);
    let mut pty = Pty::open(24, 80);
    let screen = pty.screen();
    let mut child = pty.spawn(&mut stack.rvisor(&["shell", "--heartbeat-timeout", "200ms"]));
    let at = screen.wait_for(0, b"[resize 24x80]\r\n");
    thread::sleep(Duration::from_millis(1000));
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "gave up on a quiet server"
    );
    pty.send(b"exit 4\r");
    assert_eq!(child.wait().code(), Some(4));
    screen.wait_for(at, b"exit 4\r\n");
    stack.assert_nothing_left(false);
}

#[test]
fn tilde_dot_at_the_start_of_a_line_leaves_and_tilde_tilde_sends_a_tilde() {
    let stack = Stack::start();
    let mut pty = Pty::open(24, 80);
    let before = pty.termios();
    let (mut child, screen, at) = shell_on_pty(&stack, &pty);
    let at = screen.wait_for(at, b"[resize 24x80]\r\n");

    pty.send(b"~~x\r");
    let at = screen.wait_for(at, b"~x\r\nsim: ~x: command not found\r\n");
    pty.send(b"echo a~.b\r");
    let at = screen.wait_for(at, b"a~.b\r\nsim$ ");
    pty.send(b"~.");
    assert_eq!(child.wait().code(), Some(255));
    screen.wait_for(at, b"closed (~.)");
    assert_restored(&pty, &before);
    stack.assert_nothing_left(true);
}

#[test]
fn tilde_dot_detaches_an_attach_and_leaves_the_sandbox_running() {
    let stack = Stack::start();
    let id = (create(&stack, true)).to_string();
    let mut pty = Pty::open(24, 80);
    let before = pty.termios();
    let screen = pty.screen();
    let mut child = pty.spawn(&mut stack.rvisor(&["sandbox", "attach", &id]));
    screen.wait_for(0, b"sim$ ");
    pty.send(b"\r~.");
    assert_eq!(child.wait().code(), Some(255));
    assert_restored(&pty, &before);
    thread::sleep(Duration::from_millis(300));
    assert!(
        stack.only_sandbox().exit.is_none(),
        "detaching ended the sandbox"
    );
    assert_eq!(stack.sim.terminate_requests(), 0);
}

#[test]
fn refused_console_requests_are_retried_or_explained() {
    let stack = Stack::start();
    let id = (create(&stack, true)).to_string();

    stack.sim.refuse_console(2, 503, "worker_unavailable");
    let (status, _, stderr) = run_piped(&stack, &["logs", &id], b"");
    assert_eq!(status, Some(0), "a busy worker twice is retried: {stderr}");

    stack.sim.refuse_console(100, 503, "worker_unavailable");
    let (status, _, stderr) = run_piped(&stack, &["sandbox", "attach", &id], b"");
    assert_eq!(status, Some(1));
    assert!(stderr.contains("busy or restarting"), "{stderr}");

    // Only `worker_unavailable` is the worker being busy or restarting.
    stack.sim.refuse_console(1, 503, "too_many_attaches");
    let (status, _, stderr) = run_piped(&stack, &["logs", &id], b"");
    assert_eq!(status, Some(1), "another 503 is not retried: {stderr}");
    assert!(!stderr.contains("busy or restarting"), "{stderr}");

    stack.sim.refuse_console(1, 501, "not_implemented");
    let (status, _, stderr) = run_piped(&stack, &["sandbox", "attach", &id], b"");
    assert_eq!(status, Some(4));
    assert!(stderr.contains("predates the console"), "{stderr}");

    stack.sim.refuse_console(1, 409, "worker_job_not_found");
    let (status, _, stderr) = run_piped(&stack, &["logs", &id], b"");
    assert_eq!(status, Some(1));
    assert!(stderr.contains("--peer-key-file"), "{stderr}");

    let (status, _, stderr) = run_piped(
        &stack,
        &["sandbox", "attach", &id, "--heartbeat-timeout", "1e20"],
        b"",
    );
    assert_eq!(status, Some(2), "{stderr}");

    // And `rvisor shell`, right after its create.
    let stack = Stack::start();
    stack.sim.refuse_console(3, 503, "worker_unavailable");
    let (status, stdout, stderr) = run_piped(&stack, &["shell"], b"exit 6\n");
    assert_eq!(status, Some(6), "{stderr}");
    assert!(stdout.ends_with(b"exit 6\r\n"));
}

#[test]
fn shell_falls_back_to_the_stacks_shell_spec() {
    let stack = Stack::start();
    let mut command = stack.rvisor(&["shell"]);
    command
        .env_remove("RVISOR_SPEC_DIGEST")
        .env("RVISOR_SHELL_SPEC_DIGEST", SPEC);
    let mut child = Proc(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert_eq!(child.wait().code(), Some(0));
    assert_eq!(stack.client.list_sandboxes().unwrap().len(), 1);
}

#[test]
fn a_signal_during_the_attach_retries_ends_them_and_the_sandbox() {
    let stack = Stack::start();
    stack.sim.refuse_console(1000, 503, "worker_unavailable");
    let mut child = Proc(
        stack
            .rvisor(&["shell"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + pty::WAIT;
    while stack.client.list_sandboxes().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "no sandbox was created");
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(200));
    child.signal(Signal::INT);
    let started = Instant::now();
    assert_eq!(child.wait().code(), Some(130));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    stack.assert_nothing_left(true);
}
