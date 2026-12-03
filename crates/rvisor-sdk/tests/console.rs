#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_sdk::console::{
    FRAME_EXIT, FRAME_OUTPUT, FRAME_RESIZE, FRAME_START, FRAME_STDIN, FRAME_STDIN_EOF,
    MAX_FRAME_PAYLOAD,
};
use rvisor_sdk::{
    AttachOptions, Client, ClientConfig, ConsoleEvent, ConsoleExit, Error, ExitReason, JobId,
};

const SWITCH: &[u8] =
    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: rvisor-console/1\r\n\r\n";

/// Accept one connection, read the request head and hand both to `serve`.
fn serve_once<T: Send + 'static>(
    serve: impl FnOnce(String, TcpStream) -> T + Send + 'static,
) -> (Client, JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).expect("request head");
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let body_len = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
            .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
        let mut body = vec![0; body_len];
        stream.read_exact(&mut body).unwrap();
        serve(head, stream)
    });
    let client = Client::new(ClientConfig::new(url).with_api_key("console-test-key")).unwrap();
    (client, handle)
}

fn frame(frame_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![frame_type];
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header).expect("frame header");
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    assert!(len <= MAX_FRAME_PAYLOAD, "client sent a {len}-byte frame");
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).expect("frame payload");
    (header[0], payload)
}

fn exit_frame(reason: ExitReason, code: i32) -> Vec<u8> {
    let mut payload = vec![reason as u8];
    payload.extend_from_slice(&code.to_le_bytes());
    frame(FRAME_EXIT, &payload)
}

fn attach(
    client: &Client,
    options: AttachOptions,
) -> rvisor_sdk::Result<rvisor_sdk::ConsoleSession> {
    client.attach_console(JobId::new(3, 41), &options)
}

#[test]
fn attach_sends_the_upgrade_and_reads_frames_that_share_a_segment_with_the_101() {
    let (client, server) = serve_once(|head, mut stream| {
        let mut hello = SWITCH.to_vec();
        hello.extend(frame(FRAME_START, &7u64.to_le_bytes()));
        hello.extend(frame(FRAME_OUTPUT, b"\xff\x00prompt> "));
        hello.extend(frame(200, b"a frame type from the future"));
        hello.extend(frame(FRAME_OUTPUT, b"more"));
        hello.extend(exit_frame(ExitReason::Exited, 42));
        stream.write_all(&hello).unwrap();
        head
    });
    let mut session = attach(
        &client,
        AttachOptions {
            offset: 7,
            kill_on_close: true,
            heartbeat_timeout: None,
        },
    )
    .expect("attach");
    assert_eq!(session.recv().unwrap(), ConsoleEvent::Start { offset: 7 });
    assert_eq!(
        session.recv().unwrap(),
        ConsoleEvent::Output(b"\xff\x00prompt> ")
    );
    assert_eq!(session.recv().unwrap(), ConsoleEvent::Output(b"more"));
    let ConsoleEvent::Exit(exit) = session.recv().unwrap() else {
        panic!("expected the exit");
    };
    assert_eq!(
        exit,
        ConsoleExit {
            reason: ExitReason::Exited as u8,
            code: 42
        }
    );
    assert_eq!(exit.status(), 42);

    let head = server.join().unwrap();
    let lower = head.to_ascii_lowercase();
    assert!(
        head.starts_with(
            "GET /v1/sandboxes/job-001g000000000019/attach?offset=7&kill_on_close=1 HTTP/1.1\r\n"
        ),
        "{head}"
    );
    assert!(lower.contains("\r\nconnection: upgrade\r\n"), "{head}");
    assert!(
        lower.contains("\r\nupgrade: rvisor-console/1\r\n"),
        "{head}"
    );
    assert!(
        lower.contains("\r\nauthorization: bearer console-test-key\r\n"),
        "{head}"
    );
}

#[test]
fn writer_frames_stdin_resize_and_end_of_file() {
    let big = vec![b'z'; MAX_FRAME_PAYLOAD + 10];
    let expect_big = big.clone();
    let (client, server) = serve_once(move |_, mut stream| {
        stream.write_all(SWITCH).unwrap();
        assert_eq!(read_frame(&mut stream), (FRAME_STDIN, b"k".to_vec()));
        assert_eq!(
            read_frame(&mut stream),
            (FRAME_RESIZE, vec![50, 0, 0x2c, 0x01])
        );
        let (kind, first) = read_frame(&mut stream);
        let (kind2, second) = read_frame(&mut stream);
        assert_eq!((kind, kind2), (FRAME_STDIN, FRAME_STDIN));
        assert_eq!(first.len(), MAX_FRAME_PAYLOAD);
        assert_eq!([first, second].concat(), expect_big);
        assert_eq!(read_frame(&mut stream), (FRAME_STDIN_EOF, Vec::new()));
        stream
            .write_all(&exit_frame(ExitReason::Signaled, 15))
            .unwrap();
    });
    let mut session = attach(&client, AttachOptions::default()).expect("attach");
    let writer = session.writer();
    writer.send_stdin(b"k").unwrap();
    writer.resize(50, 300).unwrap();
    writer.send_stdin(&big).unwrap();
    writer.close_stdin().unwrap();
    let ConsoleEvent::Exit(exit) = session.recv().unwrap() else {
        panic!("expected the exit");
    };
    assert_eq!(exit.status(), 128 + 15);
    server.join().unwrap();
}

#[test]
fn a_writer_sends_while_the_session_blocks_in_recv() {
    let (client, server) = serve_once(|_, mut stream| {
        stream.write_all(SWITCH).unwrap();
        for _ in 0..3 {
            let (kind, payload) = read_frame(&mut stream);
            assert_eq!(kind, FRAME_STDIN);
            stream.write_all(&frame(FRAME_OUTPUT, &payload)).unwrap();
        }
        stream
            .write_all(&exit_frame(ExitReason::Exited, 0))
            .unwrap();
    });
    let mut session = attach(&client, AttachOptions::default()).expect("attach");
    let writer = session.writer();
    let reader = thread::spawn(move || {
        let mut seen = Vec::new();
        loop {
            match session.recv().unwrap() {
                ConsoleEvent::Output(bytes) => seen.extend_from_slice(bytes),
                ConsoleEvent::Exit(exit) => return (seen, exit.status()),
                ConsoleEvent::Start { .. } => {}
            }
        }
    });
    for key in [b"a", b"b", b"c"] {
        thread::sleep(Duration::from_millis(20));
        writer.send_stdin(key).unwrap();
    }
    assert_eq!(reader.join().unwrap(), (b"abc".to_vec(), 0));
    server.join().unwrap();
}

#[test]
fn a_stream_that_ends_without_an_exit_is_an_error_and_shutdown_unblocks_recv() {
    let (client, server) = serve_once(|_, mut stream| {
        stream.write_all(SWITCH).unwrap();
        stream.write_all(&frame(FRAME_OUTPUT, b"partial")).unwrap();
        let _ = stream.shutdown(Shutdown::Both);
    });
    let mut session = attach(&client, AttachOptions::default()).expect("attach");
    assert_eq!(session.recv().unwrap(), ConsoleEvent::Output(b"partial"));
    let err = session.recv().unwrap_err();
    assert!(
        matches!(&err, Error::Transport(e) if e.kind() == std::io::ErrorKind::UnexpectedEof),
        "{err:?}"
    );
    server.join().unwrap();

    let (client, server) = serve_once(|_, mut stream| {
        stream.write_all(SWITCH).unwrap();
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
    });
    let mut session = attach(&client, AttachOptions::default()).expect("attach");
    let writer = session.writer();
    let reader = thread::spawn(move || session.recv().map(|_| ()));
    thread::sleep(Duration::from_millis(50));
    writer.shutdown();
    assert!(reader.join().unwrap().is_err());
    server.join().unwrap();
}

#[test]
fn an_oversized_frame_is_a_protocol_error() {
    let (client, server) = serve_once(|_, mut stream| {
        let mut bytes = SWITCH.to_vec();
        bytes.push(FRAME_OUTPUT);
        bytes.extend_from_slice(&(MAX_FRAME_PAYLOAD as u32 + 1).to_le_bytes());
        stream.write_all(&bytes).unwrap();
    });
    let mut session = attach(&client, AttachOptions::default()).expect("attach");
    assert!(matches!(session.recv(), Err(Error::Protocol(_))));
    server.join().unwrap();
}

fn refuse(status_line: &'static str, body: &'static str) -> Error {
    let (client, server) = serve_once(move |_, mut stream| {
        let resp = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });
    let err = attach(&client, AttachOptions::default())
        .err()
        .expect("attach must fail");
    server.join().unwrap();
    err
}

#[test]
fn a_refused_attach_is_the_servers_ordinary_error() {
    assert!(
        refuse(
            "404 Not Found",
            r#"{"error":"not_found","message":"sandbox not found"}"#
        )
        .is_not_found()
    );
    assert!(
        refuse(
            "501 Not Implemented",
            r#"{"error":"not_implemented","message":"worker too old"}"#
        )
        .is_not_implemented()
    );
    let err = refuse(
        "409 Conflict",
        r#"{"error":"no_console","message":"job has no console"}"#,
    );
    assert_eq!(err.status_code(), Some(409));
    assert!(err.to_string().contains("job has no console"), "{err}");
    assert_eq!(
        refuse(
            "401 Unauthorized",
            r#"{"error":"unauthorized","message":"bad key"}"#
        )
        .status_code(),
        Some(401)
    );
    assert!(matches!(
        refuse("200 OK", "{}"),
        Error::HttpStatus { status: 200, .. }
    ));
}

#[test]
fn a_101_for_another_protocol_is_refused() {
    let (client, server) = serve_once(|_, mut stream| {
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .unwrap();
    });
    assert!(matches!(
        attach(&client, AttachOptions::default()),
        Err(Error::Protocol(_))
    ));
    server.join().unwrap();
}

#[test]
fn sandbox_output_returns_bytes_and_offsets() {
    let (client, server) = serve_once(|head, mut stream| {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Rvisor-Output-Offset: 4096\r\nX-Rvisor-Output-Next: 4101\r\nContent-Length: 5\r\nConnection: close\r\n\r\n\xff\x00\x1b[m",
            )
            .unwrap();
        head
    });
    let out = client.sandbox_output(JobId::new(0, 9), 12).expect("output");
    assert_eq!((out.offset, out.next), (4096, 4101));
    assert_eq!(out.data, b"\xff\x00\x1b[m");
    let head = server.join().unwrap();
    assert!(
        head.starts_with("GET /v1/sandboxes/job-0000000000000009/output?offset=12 HTTP/1.1\r\n"),
        "{head}"
    );
}

#[test]
fn exit_status_follows_the_exit_record() {
    let status = |reason: ExitReason, code| {
        ConsoleExit {
            reason: reason as u8,
            code,
        }
        .status()
    };
    assert_eq!(status(ExitReason::Exited, 0), 0);
    assert_eq!(status(ExitReason::Exited, 255), 255);
    assert_eq!(status(ExitReason::Signaled, 9), 137);
    assert_eq!(status(ExitReason::Killed, 0), 137);
    assert_eq!(status(ExitReason::Failed, 0), 1);
    assert_eq!(status(ExitReason::Moved, 0), 1);
    assert_eq!(
        ConsoleExit {
            reason: 77,
            code: 0
        }
        .status(),
        1
    );
}

#[test]
fn a_heartbeat_is_no_bytes_and_arms_the_liveness_timeout() {
    let (client, server) = serve_once(|_, mut stream| {
        let mut hello = SWITCH.to_vec();
        hello.extend(frame(FRAME_START, &0u64.to_le_bytes()));
        hello.extend(frame(FRAME_OUTPUT, b"$ "));
        hello.extend(frame(FRAME_OUTPUT, b""));
        hello.extend(frame(FRAME_OUTPUT, b"after"));
        hello.extend(frame(FRAME_OUTPUT, b""));
        stream.write_all(&hello).unwrap();
        // Then silence, with the connection held open.
        let _ = stream.read(&mut [0u8; 1]);
    });
    let mut session = attach(
        &client,
        AttachOptions {
            heartbeat_timeout: Some(Duration::from_millis(300)),
            ..AttachOptions::default()
        },
    )
    .expect("attach");
    assert_eq!(session.recv().unwrap(), ConsoleEvent::Start { offset: 0 });
    assert_eq!(session.recv().unwrap(), ConsoleEvent::Output(b"$ "));
    assert!(!session.heartbeat_armed());
    assert_eq!(session.recv().unwrap(), ConsoleEvent::Output(b"after"));
    assert!(session.heartbeat_armed());
    let started = Instant::now();
    let Err(Error::Transport(e)) = session.recv() else {
        panic!("a silent server after heartbeats must be declared dead");
    };
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert!(started.elapsed() < Duration::from_secs(5));
    session.writer().shutdown();
    server.join().unwrap();
}

#[test]
fn a_server_that_sends_no_heartbeats_is_never_declared_dead_for_being_quiet() {
    let (client, server) = serve_once(|_, mut stream| {
        let mut hello = SWITCH.to_vec();
        hello.extend(frame(FRAME_START, &0u64.to_le_bytes()));
        stream.write_all(&hello).unwrap();
        thread::sleep(Duration::from_millis(800));
        stream
            .write_all(&exit_frame(ExitReason::Exited, 0))
            .unwrap();
    });
    let mut session = attach(
        &client,
        AttachOptions {
            heartbeat_timeout: Some(Duration::from_millis(200)),
            ..AttachOptions::default()
        },
    )
    .expect("attach");
    assert_eq!(session.recv().unwrap(), ConsoleEvent::Start { offset: 0 });
    assert!(matches!(session.recv().unwrap(), ConsoleEvent::Exit(_)));
    server.join().unwrap();
}

#[test]
fn create_interactive_sandbox_reads_the_job_id_and_buffered_first_output() {
    let (client, server) = serve_once(|head, mut stream| {
        assert!(
            head.starts_with("POST /v1/sandboxes?stream_shell=1&offset=3&kill_on_close=1 HTTP/1.1")
        );
        let mut resp=b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: rvisor-console/1\r\nX-Rvisor-Job-Id: job-001g000000000019\r\n\r\n".to_vec();
        resp.extend(frame(FRAME_OUTPUT, b"prompt"));
        stream.write_all(&resp).unwrap();
    });
    let (id, session) = client
        .create_interactive_sandbox(
            &rvisor_sdk::CreateSandboxRequest::new(),
            &AttachOptions {
                offset: 3,
                kill_on_close: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(id, JobId::new(3, 41));
    assert_eq!(
        session.unwrap().recv().unwrap(),
        ConsoleEvent::Output(b"prompt")
    );
    server.join().unwrap();
}

#[test]
fn create_interactive_sandbox_accepts_the_existing_job_from_a_plain_server() {
    let (client, server) = serve_once(|_, mut stream| {
        let json = r#"{"job_id":"job-001g000000000019","state":"running"}"#;
        write!(
            stream,
            "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        )
        .unwrap();
    });
    let (id, session) = client
        .create_interactive_sandbox(
            &rvisor_sdk::CreateSandboxRequest::new(),
            &AttachOptions::default(),
        )
        .unwrap();
    assert_eq!(id, JobId::new(3, 41));
    assert!(session.is_none());
    server.join().unwrap();
}
