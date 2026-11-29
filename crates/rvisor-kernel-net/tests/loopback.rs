#![forbid(unsafe_code)]

//! Loopback delivery: a frame left in the loopback queue waits for a call that loops a frame
//! of its own, so a writer and a reader that wait on each other can wait for ever.

use rvisor_kernel_net::abi::AF_INET;
use rvisor_kernel_net::stack::TestNet;
use rvisor_kernel_net::tcp::SocketAddr;
use rvisor_kernel_net::wire::ip::IpAddrBytes;

#[test]
fn loopback_bulk_never_strands_frames_in_the_loopback_queue() {
    let net = TestNet::new_default();
    let stack = &net.stack;
    let srv = stack.tcp_socket(AF_INET).unwrap();
    stack
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 7300))
        .unwrap();
    stack.tcp_listen(srv, 4).unwrap();
    let cli = stack.tcp_socket(AF_INET).unwrap();
    let now = net.now_us;
    stack
        .tcp_connect(cli, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 7300), now)
        .unwrap();
    let (acc, _) = stack.tcp_accept(srv).unwrap();

    // Writer and reader in one thread and no timers: every frame must be delivered by the call
    // that queued it or by one before the next call.
    let total = 32usize << 20;
    let chunk = vec![7u8; 16 * 1024];
    let mut rbuf = vec![0u8; 1 << 20];
    let (mut sent, mut received, mut idle_rounds) = (0, 0, 0);
    while received < total {
        let before = received;
        while sent < total {
            match stack.tcp_send(cli, &chunk[..chunk.len().min(total - sent)], now) {
                Ok((n, _)) if n > 0 => sent += n,
                _ => break,
            }
        }
        while let Ok((n, _)) = stack.tcp_recv(acc, &mut rbuf, false, now) {
            if n == 0 {
                break;
            }
            received += n;
        }
        idle_rounds = if received == before {
            idle_rounds + 1
        } else {
            0
        };
        assert!(idle_rounds < 8, "stalled at {received} of {total} B");
    }
}
