use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
use rvisor_protocol::JobId;

use super::server::{
    SniConnection, forward_connected_to_peer, handle_sni_connection, spawn_splice,
};
use std::sync::mpsc;

use super::*;

/// Bounds a hang only; no assertion depends on anything finishing sooner.
const HANG: Duration = Duration::from_secs(60);

struct WatchedHandler {
    handle: JoinHandle<()>,
    returned: mpsc::Receiver<()>,
}

impl WatchedHandler {
    fn join(self) {
        let returned = self.returned.recv_timeout(HANG);
        assert_ne!(
            returned,
            Err(mpsc::RecvTimeoutError::Timeout),
            "handler hung"
        );
        self.handle.join().expect("handler panicked");
        returned.unwrap();
    }
}

fn watch_handler(
    done: &mpsc::Sender<WatchedHandler>,
    conn: SniConnection,
    run: impl FnOnce(SniConnection) + Send + 'static,
) -> io::Result<()> {
    let (finished, returned) = mpsc::channel();
    let handle = conn.spawn_with(move |conn| {
        run(conn);
        let _ = finished.send(());
    })?;
    done.send(WatchedHandler { handle, returned }).unwrap();
    Ok(())
}

/// Fails the first connection's start and keeps its stream open until the accept loop ends.
fn fail_first_handler(
    done: mpsc::Sender<WatchedHandler>,
) -> impl FnMut(SniConnection) -> io::Result<()> + Send + 'static {
    let mut held = Vec::new();
    move |conn| {
        if conn.conn_id == 1 {
            held.push(conn.client);
            return Err(io::Error::other("injected handler start failure"));
        }
        watch_handler(&done, conn, SniConnection::run)
    }
}

fn assert_closed(mut stream: &TcpStream) {
    stream.set_read_timeout(Some(HANG)).unwrap();
    let read = stream.read(&mut [0]).map_err(|e| e.kind());
    assert!(
        matches!(read, Ok(0) | Err(io::ErrorKind::ConnectionReset)),
        "{read:?}"
    );
}

fn accept_before_hang(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    assert_eq!(poll(&mut fds, Some(&HANG.try_into().unwrap())).unwrap(), 1);
    let (stream, _) = listener.accept().expect("connection ready");
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(HANG)).unwrap();
    stream
}

fn proxy_config() -> SniProxyConfig {
    SniProxyConfig {
        hello_read_timeout: HANG,
        backend_connect_timeout: HANG,
        ..Default::default()
    }
}

fn drain_before_hang(proxy: &mut SniProxyServer, timeout: Duration) -> DrainReport {
    let addr = proxy.local_addr();
    thread::scope(|scope| {
        let (done, returned) = mpsc::channel();
        scope.spawn(move || {
            if returned.recv_timeout(HANG) == Err(mpsc::RecvTimeoutError::Timeout) {
                // Rescue a broken wake so the test can join the accept thread and fail.
                let _ = TcpStream::connect_timeout(&addr, HANG);
                panic!("drain hung");
            }
        });
        let report = proxy.begin_drain(timeout);
        let _ = done.send(());
        report
    })
}

#[test]
fn zero_timeout_drain_joins_idle_accept_without_a_client() {
    let mut proxy =
        SniProxyServer::start(proxy_config(), Arc::new(InMemorySniDirectory::default())).unwrap();
    let report = drain_before_hang(&mut proxy, Duration::ZERO);
    assert!(proxy.accept_thread.is_none());
    assert!(proxy.shared.active.lock().unwrap().accept_stopped);
    assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 0));
    assert_eq!(proxy.metrics(), SniProxyMetrics::default());
}

#[test]
fn zero_timeout_drain_reaps_just_accepted_client() {
    let (started, handler) = mpsc::channel();
    let mut proxy = SniProxyServer::start_with_spawn(
        proxy_config(),
        Arc::new(InMemorySniDirectory::default()),
        move |conn| watch_handler(&started, conn, SniConnection::run),
    )
    .unwrap();
    let _idle_client = TcpStream::connect(proxy.local_addr()).unwrap();
    let handler = handler.recv_timeout(HANG).unwrap();
    let report = drain_before_hang(&mut proxy, Duration::ZERO);
    handler.join();
    assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 1));
    assert_eq!(proxy.active_connections(), 0);
    assert_eq!(proxy.metrics().connections_sni_parse_failed, 1);
}

#[test]
fn handler_start_failure_closes_client_and_leaves_nothing_to_drain() {
    let mut proxy = SniProxyServer::start_with_spawn(
        proxy_config(),
        Arc::new(InMemorySniDirectory::default()),
        fail_first_handler(mpsc::channel().0),
    )
    .unwrap();
    // The accept loop counts and unregisters before it shuts the socket down.
    assert_closed(&TcpStream::connect(proxy.local_addr()).unwrap());
    assert_eq!(proxy.active_connections(), 0);
    assert_eq!(
        proxy.metrics(),
        SniProxyMetrics {
            connections_accepted: 1,
            connections_handler_start_failed: 1,
            ..Default::default()
        }
    );
    let report = drain_before_hang(&mut proxy, HANG);
    assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 0));
}

#[test]
fn next_connection_routes_after_handler_start_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let directory = Arc::new(InMemorySniDirectory::default());
    directory.insert(
        "app.example",
        SniTarget {
            job_id: JobId::new(1, 1),
            backend_addr: listener.local_addr().unwrap(),
        },
    );
    let (done, handler_done) = mpsc::channel();
    let mut proxy =
        SniProxyServer::start_with_spawn(proxy_config(), directory, fail_first_handler(done))
            .unwrap();
    assert_closed(&TcpStream::connect(proxy.local_addr()).unwrap());

    let mut client = TcpStream::connect(proxy.local_addr()).unwrap();
    client.set_read_timeout(Some(HANG)).unwrap();
    let hello = build_tls_client_hello("app.example", 0, 0);
    client.write_all(&hello).unwrap();
    client.shutdown(Shutdown::Write).unwrap();

    let mut backend = accept_before_hang(&listener);
    let mut received = Vec::new();
    backend.read_to_end(&mut received).unwrap();
    let (header, len) = ProxyV2Header::decode(&received).unwrap();
    assert_eq!(header.src_addr, Some(client.local_addr().unwrap()));
    assert_eq!(&received[len..], hello);
    assert_eq!(proxy.metrics().connections_routed, 1);
    assert_eq!(proxy.active_connections(), 1);
    backend.write_all(b"ok").unwrap();
    drop(backend);
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"ok");

    handler_done.recv_timeout(HANG).unwrap().join();
    assert_eq!(proxy.active_connections(), 0);
    let metrics = proxy.metrics();
    assert_eq!(metrics.connections_accepted, 2);
    assert_eq!(metrics.connections_handler_start_failed, 1);
    assert_eq!(drain_before_hang(&mut proxy, HANG).forcibly_reset, 0);
}

struct InnerFailureTest {
    proxy: SniProxyServer,
    listener: TcpListener,
    done: mpsc::Receiver<WatchedHandler>,
    hello: Vec<u8>,
    // Duplicates of both sockets, alive across the peers' close checks.
    _held: mpsc::Receiver<TcpStream>,
}

impl InnerFailureTest {
    fn start(first: impl FnOnce(SniConnection, mpsc::Sender<TcpStream>) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let directory = Arc::new(InMemorySniDirectory::default());
        directory.insert(
            "app.example",
            SniTarget {
                job_id: JobId::new(1, 1),
                backend_addr: listener.local_addr().unwrap(),
            },
        );
        let (done, handler_done) = mpsc::channel();
        let (hold, held) = mpsc::channel();
        let mut first = Some((first, hold));
        let proxy = SniProxyServer::start_with_spawn(proxy_config(), directory, move |conn| {
            let failure = first.take();
            watch_handler(&done, conn, move |conn| match failure {
                Some((fail, hold)) => fail(conn, hold),
                None => conn.run(),
            })
        })
        .unwrap();
        Self {
            proxy,
            listener,
            done: handler_done,
            hello: build_tls_client_hello("app.example", 0, 0),
            _held: held,
        }
    }

    fn connect(&self) -> (TcpStream, TcpStream) {
        let mut client = TcpStream::connect(self.proxy.local_addr()).unwrap();
        client.set_read_timeout(Some(HANG)).unwrap();
        client.write_all(&self.hello).unwrap();
        (client, accept_before_hang(&self.listener))
    }

    fn assert_forwarded_hello(&self, client: &TcpStream, backend: &mut TcpStream) {
        let mut expected =
            ProxyV2Header::proxy(client.local_addr().unwrap(), self.proxy.local_addr())
                .unwrap()
                .encode();
        expected.extend_from_slice(&self.hello);
        let mut received = vec![0; expected.len()];
        backend.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
    }

    fn assert_handler_returned(&self) {
        self.done.recv_timeout(HANG).unwrap().join();
        assert_eq!(self.proxy.active_connections(), 0);
    }

    fn after_backend_registration_failure() -> Self {
        let test = Self::start(|conn, hold| {
            hold.send(conn.client.try_clone().expect("duplicate client"))
                .unwrap();
            handle_sni_connection(
                conn,
                move |backend| {
                    // A failed duplicate must not pass for the injected failure.
                    hold.send(backend.try_clone().expect("duplicate backend"))
                        .unwrap();
                    Err(io::Error::other("injected backend clone failure"))
                },
                spawn_splice,
            )
        });
        let (client, backend) = test.connect();
        // The backend stays silent. Even a single byte of the PROXY header fails this read.
        assert_closed(&backend);
        assert_closed(&client);
        test.assert_handler_returned();
        assert_eq!(
            test.proxy.metrics(),
            SniProxyMetrics {
                connections_accepted: 1,
                connections_backend_registration_failed: 1,
                ..Default::default()
            }
        );
        test
    }
}

#[test]
fn backend_registration_failure_closes_both_legs_before_forwarding() {
    let mut test = InnerFailureTest::after_backend_registration_failure();
    let report = drain_before_hang(&mut test.proxy, HANG);
    assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 0));
}

#[test]
fn forced_drain_ends_next_silent_backend_after_registration_failure() {
    let mut test = InnerFailureTest::after_backend_registration_failure();
    let (client, mut backend) = test.connect();
    test.assert_forwarded_hello(&client, &mut backend);
    client.shutdown(Shutdown::Write).unwrap();
    // Wait for the upload splice's FIN, keeping the backend write side open through join.
    assert_eq!(backend.read(&mut [0]).unwrap(), 0);
    let report = drain_before_hang(&mut test.proxy, Duration::ZERO);
    assert_eq!((report.drained_gracefully, report.forcibly_reset), (0, 1));
    test.assert_handler_returned();
    assert_closed(&client);
}

#[derive(Clone, Copy, PartialEq)]
enum SpliceFailure {
    ClientClone,
    BackendClone,
    ThreadStart,
}

#[test]
fn splice_client_clone_failure_closes_both_legs_counts_hello_and_allows_next_route() {
    assert_splice_failure(SpliceFailure::ClientClone);
}

#[test]
fn splice_backend_clone_failure_closes_both_legs_counts_hello_and_allows_next_route() {
    assert_splice_failure(SpliceFailure::BackendClone);
}

#[test]
fn splice_start_failure_closes_both_legs_counts_hello_and_allows_next_route() {
    assert_splice_failure(SpliceFailure::ThreadStart);
}

fn assert_splice_failure(failure: SpliceFailure) {
    let mut test = InnerFailureTest::start(move |conn, hold| {
        hold.send(conn.client.try_clone().expect("duplicate client"))
            .unwrap();
        let mut registration = true;
        let client_addr = conn.client_addr;
        handle_sni_connection(
            conn,
            |socket| {
                if registration {
                    registration = false;
                    hold.send(socket.try_clone().expect("duplicate backend"))
                        .unwrap();
                } else {
                    let stage = if socket.peer_addr().unwrap() == client_addr {
                        SpliceFailure::ClientClone
                    } else {
                        SpliceFailure::BackendClone
                    };
                    if stage == failure {
                        return Err(io::Error::other("injected splice clone failure"));
                    }
                }
                Ok(socket.try_clone().expect("uninjected clone must succeed"))
            },
            |_, _| {
                assert!(
                    failure == SpliceFailure::ThreadStart,
                    "expected clone failure"
                );
                Err(io::Error::other("injected splice start failure"))
            },
        )
    });
    let (client, mut backend) = test.connect();
    test.assert_forwarded_hello(&client, &mut backend);
    assert_closed(&backend);
    assert_closed(&client);
    test.assert_handler_returned();
    assert_eq!(
        test.proxy.metrics(),
        SniProxyMetrics {
            connections_accepted: 1,
            connections_routed: 1,
            connections_splice_start_failed: 1,
            bytes_client_to_backend: test.hello.len() as u64,
            ..Default::default()
        }
    );

    let (mut client, mut backend) = test.connect();
    test.assert_forwarded_hello(&client, &mut backend);
    client.write_all(b"up").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut upload = Vec::new();
    backend.read_to_end(&mut upload).unwrap();
    assert_eq!(upload, b"up");
    backend.write_all(b"down").unwrap();
    backend.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"down");
    test.assert_handler_returned();
    assert_eq!(
        test.proxy.metrics(),
        SniProxyMetrics {
            connections_accepted: 2,
            connections_routed: 2,
            connections_splice_start_failed: 1,
            bytes_client_to_backend: 2 * test.hello.len() as u64 + 2,
            bytes_backend_to_client: 4,
            ..Default::default()
        }
    );
    assert_eq!(drain_before_hang(&mut test.proxy, HANG).forcibly_reset, 0);
}

fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect_timeout(&listener.local_addr().unwrap(), HANG).unwrap();
    (stream, accept_before_hang(&listener))
}

fn with_peer_forward(
    client_timeout: Option<Duration>,
    check: impl FnOnce(TcpStream, TcpStream, mpsc::Receiver<(u64, u64)>),
) {
    let (client_leg, mut client) = tcp_pair();
    let (peer_leg, peer) = tcp_pair();
    client_leg.set_read_timeout(client_timeout).unwrap();
    // Queue bytes before starting even the upload with a short read timeout.
    client.write_all(b"up").unwrap();
    let client_copy = client_leg.try_clone().expect("duplicate client");
    let peer_copy = peer_leg.try_clone().expect("duplicate peer");
    // Keep both originals through the close checks. Dropping the external
    // endpoints on a failed check also releases the scoped forwarding thread.
    thread::scope(|scope| {
        let (done, result) = mpsc::channel();
        scope.spawn(move || {
            let counts = forward_connected_to_peer(client_copy, peer_copy).unwrap();
            let _ = done.send(counts);
        });
        check(client, peer, result);
    });
}

#[test]
fn peer_forward_client_read_timeout_closes_waiting_peer() {
    with_peer_forward(
        Some(Duration::from_millis(25)),
        |client, mut peer, result| {
            let mut up = [0; 2];
            peer.read_exact(&mut up).unwrap();
            assert_eq!(&up, b"up");
            assert_closed(&peer);
            assert_closed(&client);
            assert_eq!(result.recv_timeout(HANG).unwrap(), (2, 0));
            let _ = peer.write_all(b"reply after EOF");
        },
    );
}

#[test]
fn peer_forward_reset_closes_idle_client() {
    with_peer_forward(None, |client, mut peer, result| {
        let mut up = [0; 2];
        peer.read_exact(&mut up).unwrap();
        assert_eq!(&up, b"up");
        peer.write_all(b"down").unwrap();
        let mut down = [0; 4];
        (&client).read_exact(&mut down).unwrap();
        assert_eq!(&down, b"down");
        socket2::SockRef::from(&peer)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(peer);
        assert_closed(&client);
        assert_eq!(result.recv_timeout(HANG).unwrap(), (2, 4));
    });
}

#[test]
fn peer_forward_preserves_half_close_and_reply() {
    with_peer_forward(None, |mut client, mut peer, result| {
        client.shutdown(Shutdown::Write).unwrap();
        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"up");
        peer.write_all(b"reply").unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        bytes.clear();
        client.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"reply");
        assert_eq!(result.recv_timeout(HANG).unwrap(), (2, 5));
    });
}

#[test]
fn incremental_sni_handles_pq_client_hello_byte_by_byte_and_multi_record() {
    let wire = build_tls_client_hello("App.Sandbox-42.rvisor.dev", 1900, 900);
    assert!(wire.len() > 2_000, "PQ ClientHello should exceed 2 KiB");

    for len in 0..wire.len() {
        let status = parse_client_hello_sni(&wire[..len]);
        assert_eq!(status, SniParseStatus::NeedMoreBytes, "failed at len={len}");
    }
    assert_eq!(
        parse_client_hello_sni(&wire),
        SniParseStatus::Found("app.sandbox-42.rvisor.dev".to_owned())
    );
}

#[test]
fn proxy_v2_ipv4_and_ipv6_roundtrip() {
    let v4 = ProxyV2Header::proxy(
        "203.0.113.7:54321".parse().unwrap(),
        "198.51.100.1:443".parse().unwrap(),
    )
    .unwrap();
    let raw4 = v4.encode();
    assert_eq!(raw4.len(), 28);
    assert_eq!(&raw4[..12], &PROXY_V2_SIGNATURE);
    assert_eq!(ProxyV2Header::decode(&raw4).unwrap(), (v4, 28));

    let v6 = ProxyV2Header::proxy(
        "[2001:db8::1]:12345".parse().unwrap(),
        "[2001:db8::2]:443".parse().unwrap(),
    )
    .unwrap();
    let raw6 = v6.encode();
    assert_eq!(raw6.len(), 52);
    assert_eq!(ProxyV2Header::decode(&raw6).unwrap(), (v6, 52));
}

#[test]
fn glb_consistent_hash_ring_selects_distinct_primary_secondary_and_drains() {
    let nodes = vec![
        ProxyNode {
            node_id: "edge-a".into(),
            addr: "127.0.0.1:10001".parse().unwrap(),
            draining: false,
        },
        ProxyNode {
            node_id: "edge-b".into(),
            addr: "127.0.0.1:10002".parse().unwrap(),
            draining: false,
        },
        ProxyNode {
            node_id: "edge-c".into(),
            addr: "127.0.0.1:10003".parse().unwrap(),
            draining: false,
        },
    ];
    let mut ring = ConsistentHashRing::new(nodes, 128);
    let flow = b"203.0.113.10:50000->198.51.100.1:443";
    let (pri, sec) = ring.select_primary_secondary(flow).unwrap();
    let sec = sec.expect("secondary must exist with 3 nodes");
    assert_ne!(pri.node_id, sec.node_id);

    assert_eq!(
        ring.glb_decide(flow, &pri.node_id, false),
        GlbDecision::HandleLocally
    );
    assert_eq!(
        ring.glb_decide(flow, &sec.node_id, false),
        GlbDecision::ForwardToPeer(pri.clone())
    );

    // Drain primary: primary forwards new flows to secondary, while existing flows stay local!
    ring.set_draining(&pri.node_id, true);
    assert_eq!(
        ring.glb_decide(flow, &pri.node_id, true),
        GlbDecision::HandleLocally
    );
    assert_eq!(
        ring.glb_decide(flow, &pri.node_id, false),
        GlbDecision::ForwardToPeer(sec.clone())
    );
    assert_eq!(
        ring.glb_decide(flow, &sec.node_id, false),
        GlbDecision::HandleLocally
    );
}
