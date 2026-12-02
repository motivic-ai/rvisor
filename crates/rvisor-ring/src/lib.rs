#![deny(unsafe_op_in_unsafe_fn)]

//! High-performance, security-hardened shared-memory IPC primitives for rvisor.
//!
//! `rvisor-ring` is the shared IPC layer used by `rvisor-worker-pager`, `rvisor-worker-switch`,
//! `rvisor-warden-volume`, and `rvisor-warden-control`. All `unsafe` OS syscalls, `mmap`, atomic
//! shared-memory transfers, and `SCM_RIGHTS` ancillary control-message handling are isolated
//! inside this crate behind a 100% safe public Rust API so every consumer crate keeps
//! `#![forbid(unsafe_code)]`.
//!
//! # Capabilities
//!
//! - **Shared-memory framed SPSC rings** ([`ShmRing`], [`RingProducer`], [`RingConsumer`],
//!   [`MultiProducer`]): lock-free Acquire/Release circular rings backed by Linux `memfd_create`
//!   (sealed against shrinking with `F_SEAL_SHRINK`) and portable unlinked temp files on non-Linux
//!   Unix, hardened against untrusted peers corrupting shared memory.
//! - **Adaptive spin + kernel wakeup** ([`EventFd`], `wake_raw_fd`, `arm_wakeup`): zero-syscall
//!   hot path using Dekker-synchronized waiting bits with `eventfd(2)` on Linux (pipe fallback on
//!   non-Linux Unix) and external `poll`/`epoll` integration.
//! - **Bidirectional [`RingPair`] & [`RingEndpoint`]**: pairs request/response rings with a
//!   connected Unix domain socket and single-call cross-process handshake.
//! - **Unix `SCM_RIGHTS` + `SO_PEERCRED`** ([`send_fds`], [`recv_fds`], [`send_all_fds`],
//!   [`recv_all_fds`], [`peer_cred`]): `MSG_CMSG_CLOEXEC`-hardened fd passing with automatic
//!   chunking above [`MAX_FDS_PER_MSG`] (128).
//! - **Safe [`MemfdRegion`]**: RAII memfd wrapper whose [`MemfdRegion::read_at_private`] uses
//!   kernel `pread(2)` into a private `Vec<u8>`, preventing both data-race UB and `SIGBUS` under
//!   concurrent peer mutation or truncation.

pub mod error;
pub mod fdpass;
pub mod memfd;
pub mod nic;
pub mod pair;
pub mod ring;
pub mod wake;

pub use error::RingError;
pub use fdpass::{
    MAX_FDS_PER_MSG, PeerCred, peer_cred, recv_all_fds, recv_fds, send_all_fds, send_fds,
};
pub use memfd::MemfdRegion;
pub use nic::{
    MIN_NIC_FRAME_META_VERSION, NIC_DEFAULT_CAPACITY, NIC_DEFAULT_MAX_MSG_LEN,
    NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO,
    NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NIC_FRAME_META_LEN, NIC_FRAME_META_VERSION,
    NIC_MAX_GSO_PAYLOAD_LEN, NicFrameMeta,
};
pub use pair::{RingEndpoint, RingPair, RingPairConfig};
pub use ring::{
    DATA_OFFSET, DEFAULT_CAPACITY, DEFAULT_MAX_MSG_LEN, DEFAULT_SPIN_ITERS, FRAME_ALIGN,
    FRAME_HEADER_SIZE, HEADER_OFF_CAPACITY, HEADER_OFF_CONS_STATE, HEADER_OFF_DATA_OFFSET,
    HEADER_OFF_FLAGS, HEADER_OFF_HEAD, HEADER_OFF_MAGIC, HEADER_OFF_MAX_MSG_LEN,
    HEADER_OFF_PROD_STATE, HEADER_OFF_TAIL, HEADER_OFF_VERSION, MAX_CAPACITY, MIN_CAPACITY,
    MIN_RING_VERSION, MultiProducer, RING_MAGIC, RING_VERSION, RingConfig, RingConsumer,
    RingProducer, SPIN_CLOCK_CHECK_INTERVAL, ShmRing, SpinPolicy, StandbyRingConsumer,
    StandbyRingProducer, is_supported_ring_version,
};
pub use wake::EventFd;
