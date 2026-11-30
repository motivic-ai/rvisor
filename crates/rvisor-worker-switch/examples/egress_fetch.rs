#![forbid(unsafe_code)]

//! A guest-side `NetStack` behind a `Switch` with the host-socket uplink fetches a page from a
//! real internet host by name: the name is resolved through the switch's DNS proxy, the egress
//! policy allows that one domain, and the uplink connects from an ordinary host socket.
//!
//! ```sh
//! cargo run -p rvisor-worker-switch --example egress_fetch -- example.com [/path] [resolver:53]
//! ```
//! The resolver defaults to the first `nameserver` in `/etc/resolv.conf`.

#[path = "../tests/support/mod.rs"]
mod support;

use std::net::SocketAddr as StdSocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_kernel_net::tcp::SocketAddr;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_worker_switch::{EgressPolicy, HostUplinkConfig, UdpUpstreamResolver};
use support::World;

fn system_resolver() -> StdSocketAddr {
    let conf = std::fs::read_to_string("/etc/resolv.conf").expect("read /etc/resolv.conf");
    let ip = conf
        .lines()
        .find_map(|l| l.strip_prefix("nameserver"))
        .map(str::trim)
        .expect("a nameserver in /etc/resolv.conf");
    StdSocketAddr::new(ip.parse().expect("nameserver address"), 53)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let name = args.first().map_or("example.com", String::as_str);
    let path = args.get(1).map_or("/", String::as_str);
    let resolver = args
        .get(2)
        .map_or_else(system_resolver, |r| r.parse().expect("resolver ip:port"));

    let world = World::new(
        HostUplinkConfig::default(),
        Arc::new(UdpUpstreamResolver::new(resolver, Duration::from_secs(5))),
    );
    let sandbox = world.sandbox(EgressPolicy::allow_domains([name]));

    let started = Instant::now();
    let addrs = sandbox.resolve(name);
    println!("resolved {name} via the switch DNS proxy (upstream {resolver}): {addrs:?}");
    let ip = *addrs.first().expect("an A record");

    let sock = sandbox.connect(SocketAddr::new(IpAddrBytes::from_v4(ip), 80));
    println!(
        "connected to {ip}:80 through the uplink in {:?}",
        started.elapsed()
    );
    let request = format!("GET {path} HTTP/1.1\r\nHost: {name}\r\nConnection: close\r\n\r\n");
    sandbox.send_all(sock, request.as_bytes());
    let response = sandbox.recv_to_end(sock);
    sandbox.close(sock);

    let text = String::from_utf8_lossy(&response);
    let head = text.split("\r\n\r\n").next().unwrap_or_default();
    println!("{head}");
    println!(
        "-- {} bytes in {:?}; uplink: {:?}",
        response.len(),
        started.elapsed(),
        world.stats()
    );
}
