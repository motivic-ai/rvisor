#![forbid(unsafe_code)]

//! Network stack and sockets for rvisor.
//!
//! Modular layout:
//! - [`abi`]: Linux socket constants, errnos, and narrow kernel-seam types.
//! - [`addr`]: 80-bit `JobId`/`SandboxId`, bijective `/48` IPv6 derivation, and MAC/IPv4 addressing.
//! - [`buf`]: 4 KiB CoW extent-backed socket buffers and 4 KiB-page-aligned columnar tables.
//! - [`icmp`]: ICMPv4 and ICMPv6 ping sockets and error propagation.
//! - [`iface`]: Per-sandbox interface (`lo`, `eth0`) and IPv4/IPv6 routing table with clone renumbering.
//! - [`nat`]: Per-sandbox egress port-block NAT (multi-region, RFC 1624 incremental checksums) and in-stack SNI/Host domain guardrail.
//! - [`netlink`]: `AF_NETLINK` / `NETLINK_ROUTE` wire codec and socket (`RTM_GETLINK`, `RTM_GETADDR`, `RTM_GETROUTE`).
//! - [`procfs`]: `/proc/net/*` and `/proc/sys/net/*` snapshot formatters and sysctls.
//! - [`sockabi`]: Linux socket binary wire codecs (`sockaddr_*`, `iovec`, `msghdr`, `cmsghdr`), flags, errnos, and ioctl constants.
//! - [`sockopt`]: Repo Rule 6 one-file-per-item socket option registry with build-time codegen.
//! - [`stack`]: Unified `NetStack`, durable/transient snapshots, clone eager reset, M8 schema upgrades, and `TestNet` packet harness.
//! - [`tcp`]: Production columnar, flow-hash-sharded RFC 9293 TCP stack (SACK, CUBIC/NewReno, RACK-TLP, PAWS, RFC 5961, PLPMTUD, SYN cookies, GSO).
//! - [`tls`]: Package T9 TLS 1.3 warden/worker split (Option A2, `ring`-backed record layer,
//!   remote signer, RFC 8446 server handshake, and PROXY v2 ingress router).
//! - [`udp`]: Columnar IPv4/IPv6/dual-stack UDP sockets with ICMP error delivery.
//! - [`unix`]: `AF_UNIX` sockets (`SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`), `SCM_RIGHTS`/`SCM_CREDENTIALS`,
//!   and the in-flight FD cycle collector (Hazard O:D11.4 safe).
//! - [`vfs_seam`]: `rvisor-kernel-fs` `Vfs`/`FileOps`/`AttrOps`/`ReadinessListener` socket & `/proc/net` integration (`NetSubsystem`).
//! - [`wire`]: Fast IPv4/IPv6/TCP/UDP/ICMP wire codecs, 4-lane SIMD-friendly checksums, and 16-byte `NicFrameMeta`.

pub mod abi;
pub mod addr;
pub mod buf;
pub mod icmp;
pub mod iface;
pub mod nat;
pub mod netlink;
pub mod procfs;
pub mod sockabi;
pub mod sockopt;
pub mod stack;
pub mod tcp;
pub mod tls;
pub mod udp;
pub mod unix;
pub mod vfs_seam;
pub mod wire;
