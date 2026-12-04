//! Stream-safe binary wire framing (`"RVMB"`, v3) for `rvisor-infra-membership`
//! TCP RPC servers and clients.
//!
//! Enforces [`MAX_MEMBERSHIP_FRAME_PAYLOAD`] (16 MiB) on both encode and decode
//! and caps initial streaming read allocations at 64 KiB (`Read::take`) so
//! spoofed or truncated frame headers can never cause upfront OOM allocations.

mod codec;
mod frame;
#[cfg(test)]
mod tests;

pub use codec::MembershipMessage;
pub use frame::{
    MAX_MEMBERSHIP_FRAME_PAYLOAD, MEMBERSHIP_FRAME_HEADER_LEN, MEMBERSHIP_FRAME_MAGIC,
    MEMBERSHIP_PROTOCOL_VERSION, MIN_SUPPORTED_MEMBERSHIP_PROTOCOL_VERSION, MembershipFrameHeader,
    is_supported_membership_version, read_membership_frame, read_membership_payload,
    write_membership_frame,
};
pub(crate) use frame::{MembershipIo, TcpFrameReadError, read_tcp_frame_with_deadlines};
