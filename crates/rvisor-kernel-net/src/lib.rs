#![forbid(unsafe_code)]

//! Network stack and sockets for rvisor.
//!
//! Modular layout (leaving clean room for T2 TCP/IP stack, T8 network snapshots,
//! and T9 TLS record layer alongside T3/T4):
//! - [`abi`]: Linux socket constants, errnos, and narrow kernel-seam types.
//! - [`addr`]: 80-bit `SandboxId`, bijective `/48` IPv6 derivation, and MAC/IPv4 addressing.
//! - [`iface`]: Per-sandbox interface (`lo`, `eth0`) and IPv4/IPv6 routing table with clone renumbering.
//! - [`netlink`]: `AF_NETLINK` / `NETLINK_ROUTE` wire codec and socket (`RTM_GETLINK`, `RTM_GETADDR`, `RTM_GETROUTE`).
//! - [`sockopt`]: Repo Rule 6 one-file-per-item socket option registry with build-time codegen.
//! - [`unix`]: `AF_UNIX` sockets (`SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`), `SCM_RIGHTS`/`SCM_CREDENTIALS`,
//!   and the in-flight FD cycle collector (Hazard O:D11.4 safe).

pub mod abi;
pub mod addr;
pub mod buf;
pub mod icmp;
pub mod iface;
pub mod nat;
pub mod netlink;
pub mod procfs;
pub mod sockopt;
pub mod stack;
pub mod tcp;
pub mod udp;
pub mod unix;
pub mod wire;
