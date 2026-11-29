#![forbid(unsafe_code)]

//! Keystroke echo round trip through `rvisor shell` on a pseudo-terminal against the
//! simulator's console on loopback, beside the same round trip through the SDK alone and
//! the echo of a pseudo-terminal's own line discipline.
//!
//! `cargo bench -p rvisor --bench shell_echo [-- <round trips>]`

#[cfg(unix)]
#[path = "../tests/pty/mod.rs"]
mod pty;

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() {
    use std::io::Read;
    use std::time::{Duration, Instant};

    use rvisor::sim::{SimConfig, SimServer};
    use rvisor_sdk::{AttachOptions, Client, ClientConfig, ConsoleEvent, CreateSandboxRequest};

    let rounds: usize = std::env::args()
        .skip(1)
        .find_map(|a| a.parse().ok())
        .unwrap_or(3000);

    fn report(name: &str, mut samples: Vec<Duration>) {
        samples.sort();
        let at = |q: f64| samples[((samples.len() as f64 * q) as usize).min(samples.len() - 1)];
        let us = |d: Duration| d.as_secs_f64() * 1e6;
        println!(
            "{name:<22} n={:<6} p50={:>8.1} us  p99={:>8.1} us  max={:>8.1} us",
            samples.len(),
            us(at(0.50)),
            us(at(0.99)),
            us(samples[samples.len() - 1]),
        );
    }

    let sim = SimServer::start(SimConfig::default()).expect("start sim");
    let client = Client::new(ClientConfig::new(sim.api_url())).expect("client");

    let id = client
        .create_sandbox(&CreateSandboxRequest::new().with_wait_ready(true))
        .expect("create")
        .job_id;
    let mut session = client
        .attach_console(id, &AttachOptions::default())
        .expect("attach");
    let writer = session.writer();
    while !matches!(session.recv().expect("recv"), ConsoleEvent::Output(b) if b.ends_with(b"$ ")) {}
    let mut sdk = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t = Instant::now();
        writer.send_stdin(b"a").expect("send");
        while !matches!(session.recv().expect("recv"), ConsoleEvent::Output(b"a")) {}
        sdk.push(t.elapsed());
    }
    writer.close_stdin().expect("eof");
    drop(session);

    let mut buf = [0u8; 4096];
    let mut echo_only = pty::Pty::open(24, 80);
    let mut kernel = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t = Instant::now();
        echo_only.send(b"a");
        let n = echo_only.master.read(&mut buf).expect("read pty");
        assert_eq!(&buf[..n], b"a");
        kernel.push(t.elapsed());
    }

    let mut pty = pty::Pty::open(24, 80);
    let mut child = pty.spawn(
        std::process::Command::new(env!("CARGO_BIN_EXE_rvisor"))
            .arg("shell")
            .env("RVISOR_API_URL", sim.api_url())
            .env("RVISOR_SPEC_DIGEST", "5ca1ab1e".repeat(8)),
    );
    let mut seen = Vec::new();
    while !seen.ends_with(b"[resize 24x80]\r\n") {
        let n = pty.master.read(&mut buf).expect("read pty");
        seen.extend_from_slice(&buf[..n]);
    }
    let mut shell = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t = Instant::now();
        pty.send(b"a");
        let n = pty.master.read(&mut buf).expect("read pty");
        assert_eq!(&buf[..n], b"a");
        shell.push(t.elapsed());
    }
    pty.send(b"\rexit\r");
    assert_eq!(child.wait().code(), Some(0));

    report("pty echo (no process)", kernel);
    report("sdk (no client)", sdk);
    report("rvisor shell on a pty", shell);
}
