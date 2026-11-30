#![forbid(unsafe_code)]

//! `NetStack::tcp_listen_any_destination`: a listener that takes connections addressed to hosts
//! the stack does not own and reports the dialled destination as the accepted socket's local
//! address. It exists for gateways outside the sandbox; no guest syscall reaches it.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{AF_INET, AF_INET6};
use rvisor_kernel_net::stack::TwoNodeLink;
use rvisor_kernel_net::tcp::{SocketAddr, TcpConfig, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::ip::IpAddrBytes;

const FOREIGN: SocketAddr = SocketAddr::v4(198, 51, 100, 7, 443);

fn connect(link: &mut TwoNodeLink, remote: SocketAddr) -> TcpSocketId {
    let sock = link.a.tcp_socket(AF_INET).unwrap();
    link.a.tcp_connect(sock, remote, link.now_us).unwrap();
    link.pump(16);
    sock
}

#[test]
fn accepts_a_foreign_destination_and_reports_it_as_the_local_address() {
    let mut link = TwoNodeLink::new(TcpConfig::default());
    let listener = link.b.tcp_socket(AF_INET).unwrap();
    link.b.tcp_listen_any_destination(listener, 16).unwrap();

    let client = connect(&mut link, FOREIGN);
    assert_eq!(link.a.tcp_state(client), Some(TcpState::Established));

    let (conn, peer) = link.b.tcp_accept(listener).unwrap();
    assert_eq!(link.b.tcp_getsockname(conn).unwrap(), FOREIGN);
    assert_eq!(peer, link.a.tcp_getsockname(client).unwrap());

    link.a
        .tcp_send(client, b"to the gateway", link.now_us)
        .unwrap();
    link.pump(16);
    let mut buf = [0u8; 64];
    let (n, _) = link.b.tcp_recv(conn, &mut buf, false, link.now_us).unwrap();
    assert_eq!(&buf[..n], b"to the gateway");

    link.b.tcp_send(conn, b"and back", link.now_us).unwrap();
    link.pump(16);
    let (n, _) = link
        .a
        .tcp_recv(client, &mut buf, false, link.now_us)
        .unwrap();
    assert_eq!(&buf[..n], b"and back");
    assert_eq!(link.a.tcp_getpeername(client).unwrap(), FOREIGN);
}

#[test]
fn one_listener_takes_every_address_and_port() {
    let mut link = TwoNodeLink::new(TcpConfig::default());
    let listener = link.b.tcp_socket(AF_INET).unwrap();
    link.b.tcp_listen_any_destination(listener, 16).unwrap();

    let dials = [
        SocketAddr::v4(198, 51, 100, 7, 443),
        SocketAddr::v4(198, 51, 100, 7, 80),
        SocketAddr::v4(203, 0, 113, 99, 65535),
        SocketAddr::v4(10, 0, 0, 2, 22),
    ];
    for dial in dials {
        let client = connect(&mut link, dial);
        assert_eq!(link.a.tcp_state(client), Some(TcpState::Established));
        let (conn, _) = link.b.tcp_accept(listener).unwrap();
        assert_eq!(link.b.tcp_getsockname(conn).unwrap(), dial);
    }
}

#[test]
fn a_bound_listener_wins_over_the_any_destination_listener() {
    let mut link = TwoNodeLink::new(TcpConfig::default());
    let any = link.b.tcp_socket(AF_INET).unwrap();
    link.b.tcp_listen_any_destination(any, 16).unwrap();
    let bound = link.b.tcp_socket(AF_INET).unwrap();
    let own = SocketAddr::v4(10, 0, 0, 2, 8080);
    link.b.tcp_bind(bound, own).unwrap();
    link.b.tcp_listen(bound, 16).unwrap();

    connect(&mut link, own);
    assert!(link.b.tcp_accept(bound).is_ok());
    assert_eq!(link.b.tcp_accept(any).unwrap_err(), Errno::EAGAIN);

    connect(&mut link, SocketAddr::v4(10, 0, 0, 2, 8081));
    assert!(link.b.tcp_accept(any).is_ok());
}

#[test]
fn without_it_a_foreign_destination_is_reset() {
    let mut link = TwoNodeLink::new(TcpConfig::default());
    let bound = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(bound, SocketAddr::v4(10, 0, 0, 2, 443))
        .unwrap();
    link.b.tcp_listen(bound, 16).unwrap();

    let client = connect(&mut link, FOREIGN);
    assert_ne!(link.a.tcp_state(client), Some(TcpState::Established));
    assert_eq!(link.b.tcp_accept(bound).unwrap_err(), Errno::EAGAIN);
}

#[test]
fn takes_no_port_and_cannot_be_bound_or_relistened() {
    let link = TwoNodeLink::new(TcpConfig::default());
    let any = link.b.tcp_socket(AF_INET).unwrap();
    link.b.tcp_listen_any_destination(any, 16).unwrap();
    assert_eq!(link.b.tcp_getsockname(any).unwrap().port, 0);
    assert_eq!(
        link.b.tcp_bind(any, SocketAddr::v4(10, 0, 0, 2, 80)),
        Err(Errno::EINVAL)
    );
    assert_eq!(link.b.tcp_listen(any, 16), Err(Errno::EINVAL));
    assert_eq!(
        link.b.tcp_listen_any_destination(any, 16),
        Err(Errno::EINVAL)
    );

    let bound = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(bound, SocketAddr::v4(10, 0, 0, 2, 80))
        .unwrap();
    assert_eq!(
        link.b.tcp_listen_any_destination(bound, 16),
        Err(Errno::EINVAL)
    );
}

#[test]
fn an_ipv4_listener_does_not_take_ipv6_destinations() {
    let mut link = TwoNodeLink::new(TcpConfig::default());
    let any = link.b.tcp_socket(AF_INET).unwrap();
    link.b.tcp_listen_any_destination(any, 16).unwrap();

    let mut dst = [0u8; 16];
    dst[..2].copy_from_slice(&[0x20, 0x01]);
    dst[15] = 7;
    let remote = SocketAddr::new(IpAddrBytes::v6(dst), 443);
    let client = link.a.tcp_socket(AF_INET6).unwrap();
    if link.a.tcp_connect(client, remote, link.now_us).is_ok() {
        link.pump(16);
    }
    assert_eq!(link.b.tcp_accept(any).unwrap_err(), Errno::EAGAIN);
}
