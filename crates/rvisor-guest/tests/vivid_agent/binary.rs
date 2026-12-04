use std::io::Read;
use std::process::{Command, Stdio};

use rvisor_guest::BINARY_VERSION_TAG;
use rvisor_protocol::{MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, WardenControlMessage};

use crate::harness::{
    ChildGuard, LONG_TIMEOUT_MS, agent_info, exited, recv_frame, require_sh, send_default_frame,
    send_frame, sh_exec,
};

#[test]
fn binary_stdio_roundtrip_and_version_flag() {
    if !require_sh() {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_rvisor-vivid-agent");

    for flag in ["-V", "--version"] {
        let out = Command::new(bin).arg(flag).output().expect("run version");
        assert!(out.status.success(), "{flag} failed: {:?}", out.status);
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("rvisor-vivid-agent {BINARY_VERSION_TAG}\n")
        );
    }

    let mut child = ChildGuard::new(
        Command::new(bin)
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-vivid-agent --stdio"),
    );

    let mut stdin = child.inner_mut().stdin.take().expect("stdin");
    let mut stdout = child.inner_mut().stdout.take().expect("stdout");

    send_default_frame(
        &mut stdin,
        1,
        &WardenControlMessage::Hello {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    );
    let (hdr, msg) = recv_frame(&mut stdout).expect("HelloAck from binary");
    assert_eq!(hdr.correlation_id, 1);
    let ver = match msg {
        WardenControlMessage::HelloAck {
            negotiated_protocol_version,
        } => negotiated_protocol_version,
        other => panic!("expected HelloAck, got {other:?}"),
    };
    assert_eq!(ver, PROTOCOL_VERSION);

    // Sent before the introduction is read, so a binary that sends none fails the next
    // assertion with this answer instead of leaving the pipe read waiting.
    send_frame(
        &mut stdin,
        ver,
        2,
        &WardenControlMessage::Exec(sh_exec("printf hello-vivid; exit 5", LONG_TIMEOUT_MS)),
    );
    let (hdr, msg) = recv_frame(&mut stdout).expect("AgentInfo from binary");
    assert_eq!((hdr.correlation_id, msg), (0, agent_info()));
    let (hdr, msg) = recv_frame(&mut stdout).expect("ExecResult from binary");
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(
        msg,
        WardenControlMessage::ExecResult(exited(5, b"hello-vivid", b""))
    );

    drop(stdin);
    let mut rest = Vec::new();
    let _ = stdout.read_to_end(&mut rest);
    assert!(rest.is_empty(), "unexpected trailing bytes: {rest:?}");

    let status = child.wait();
    assert!(status.success(), "expected exit 0, got {status:?}");
}

#[test]
fn binary_usage_errors_exit_nonzero_one_line() {
    let bin = env!("CARGO_BIN_EXE_rvisor-vivid-agent");

    for args in [
        &[][..],
        &["--unknown-flag"][..],
        &["--stdio", "--extra"][..],
    ] {
        let out = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run binary with bad args");
        assert!(
            !out.status.success(),
            "args {args:?} should exit non-zero, got {:?}",
            out.status
        );
        assert!(
            out.stdout.is_empty(),
            "args {args:?} wrote to stdout: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8(out.stderr).expect("utf-8 stderr");
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "args {args:?} expected one-line error on stderr, got: {stderr:?}"
        );
        assert!(
            lines[0].contains("--stdio"),
            "args {args:?} stderr should mention --stdio: {stderr:?}"
        );
    }
}
