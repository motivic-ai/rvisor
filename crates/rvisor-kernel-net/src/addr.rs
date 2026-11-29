//! Sandbox network addressing: 80-bit [`SandboxId`], bijective `/48` IPv6
//! derivation, MAC derivation, and fixed local IPv4 / loopback addresses.

use core::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::abi::SandboxEpoch;

/// Default `/48` ULA private prefix for sandbox-to-sandbox IPv6 addresses (`fd00:7276:0000::/48`).
pub const DEFAULT_PRIVATE_PREFIX: Ipv6Prefix48 = Ipv6Prefix48([0xfd, 0x00, 0x72, 0x76, 0x00, 0x00]);

/// Default `/48` ULA prefix for warden control endpoints (exec/PTY), strictly separate from
/// the sandbox data-plane prefix (`fd00:7276:0001::/48`).
pub const DEFAULT_CONTROL_PREFIX: Ipv6Prefix48 = Ipv6Prefix48([0xfd, 0x00, 0x72, 0x76, 0x00, 0x01]);

/// Fixed local IPv4 address assigned to every sandbox's `eth0` for egress port-block NAT (`100.64.0.2/32`).
pub const DEFAULT_LOCAL_IPV4: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);

/// Default IPv4 prefix length for the fixed local egress address (`/32`).
pub const DEFAULT_LOCAL_IPV4_PREFIX_LEN: u8 = 32;

/// IPv4 loopback address (`127.0.0.1/8`).
pub const LOOPBACK_IPV4: Ipv4Addr = Ipv4Addr::LOCALHOST;
pub const LOOPBACK_IPV4_PREFIX_LEN: u8 = 8;

/// IPv6 loopback address (`::1/128`).
pub const LOOPBACK_IPV6: Ipv6Addr = Ipv6Addr::LOCALHOST;
pub const LOOPBACK_IPV6_PREFIX_LEN: u8 = 128;

/// Default IPv6 prefix length assigned on `eth0` (`/48` deployment private fabric).
pub const DEFAULT_PRIVATE_IPV6_PREFIX_LEN: u8 = 48;

/// 80-bit globally unique job/sandbox identity: 16-bit log shard + 64-bit per-shard sequence.
///
/// Matches the 80-bit `rvisor_protocol::JobId` layout (`shard: u16`, `sequence: u64`)
/// and fits exactly into the 80 host bits of an IPv6 `/48` address, making IPv6
/// address assignment stateless, bijective, and invariant across live moves.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct JobId {
    pub shard: u16,
    pub sequence: u64,
}

/// Alias preserving compatibility for callers referencing the sandbox runtime identifier.
pub type SandboxId = JobId;

impl JobId {
    pub const WIRE_LEN: usize = 10;

    pub const ZERO: Self = Self {
        shard: 0,
        sequence: 0,
    };

    pub const fn new(shard: u16, sequence: u64) -> Self {
        Self { shard, sequence }
    }

    pub const fn is_zero(self) -> bool {
        self.shard == 0 && self.sequence == 0
    }

    /// Encode as 10 big-endian bytes (`shard_be[2] || sequence_be[8]`) for IPv6 host bits.
    pub const fn to_be_bytes(self) -> [u8; Self::WIRE_LEN] {
        let s = self.shard.to_be_bytes();
        let q = self.sequence.to_be_bytes();
        [s[0], s[1], q[0], q[1], q[2], q[3], q[4], q[5], q[6], q[7]]
    }

    /// Decode from 10 big-endian bytes.
    pub const fn from_be_bytes(bytes: [u8; Self::WIRE_LEN]) -> Self {
        let shard = u16::from_be_bytes([bytes[0], bytes[1]]);
        let sequence = u64::from_be_bytes([
            bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
        ]);
        Self { shard, sequence }
    }

    /// Encode as 10 little-endian bytes (matching `rvisor_protocol::JobId::to_le_bytes`).
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_LEN] {
        let s = self.shard.to_le_bytes();
        let q = self.sequence.to_le_bytes();
        [s[0], s[1], q[0], q[1], q[2], q[3], q[4], q[5], q[6], q[7]]
    }

    /// Decode from 10 little-endian bytes (matching `rvisor_protocol::JobId::from_le_bytes`).
    pub const fn from_le_bytes(bytes: [u8; Self::WIRE_LEN]) -> Self {
        let shard = u16::from_le_bytes([bytes[0], bytes[1]]);
        let sequence = u64::from_le_bytes([
            bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
        ]);
        Self { shard, sequence }
    }

    /// Derive a deterministic locally-administered unicast Ethernet MAC address.
    ///
    /// Bit 0 of octet 0 is cleared (unicast) and bit 1 is set (locally administered).
    pub const fn derive_mac(self) -> [u8; 6] {
        // Bijective SplitMix64 mixing so nearby sequential IDs get well-spread MACs.
        let mut x = self
            .sequence
            .wrapping_add(((self.shard as u64) << 48) ^ 0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        let bytes = x.to_be_bytes();
        [
            (bytes[0] & 0xfe) | 0x02,
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
        ]
    }
}

impl fmt::Display for SandboxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}-{:016x}", self.shard, self.sequence)
    }
}

/// A 48-bit IPv6 prefix (`bytes[0..6]`) used to derive bijective 128-bit IPv6 addresses
/// from 80-bit [`SandboxId`] values (`prefix[6] || shard[2] || sequence[8]`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Ipv6Prefix48(pub [u8; 6]);

impl Ipv6Prefix48 {
    /// Construct from three 16-bit IPv6 segments (e.g. `0xfd00, 0x7276, 0x0000`).
    pub const fn from_segments(a: u16, b: u16, c: u16) -> Self {
        let ab = a.to_be_bytes();
        let bb = b.to_be_bytes();
        let cb = c.to_be_bytes();
        Self([ab[0], ab[1], bb[0], bb[1], cb[0], cb[1]])
    }

    pub const fn octets(self) -> [u8; 6] {
        self.0
    }

    /// Returns `true` if this prefix lies inside the RFC 4193 ULA space (`fc00::/7`).
    pub const fn is_ula(self) -> bool {
        (self.0[0] & 0xfe) == 0xfc
    }

    /// Network base address (`prefix::`).
    pub const fn network_addr(self) -> Ipv6Addr {
        Ipv6Addr::from_bits(u128::from_be_bytes([
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5], 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0,
        ]))
    }

    /// Bijectively map an 80-bit [`SandboxId`] into a 128-bit [`Ipv6Addr`] under this `/48`.
    pub const fn derive_ipv6(self, id: SandboxId) -> Ipv6Addr {
        let id_bytes = id.to_be_bytes();
        Ipv6Addr::from_bits(u128::from_be_bytes([
            self.0[0],
            self.0[1],
            self.0[2],
            self.0[3],
            self.0[4],
            self.0[5],
            id_bytes[0],
            id_bytes[1],
            id_bytes[2],
            id_bytes[3],
            id_bytes[4],
            id_bytes[5],
            id_bytes[6],
            id_bytes[7],
            id_bytes[8],
            id_bytes[9],
        ]))
    }

    /// Inverse of [`Self::derive_ipv6`]: returns `Some(id)` iff `addr` falls within this `/48`.
    pub const fn extract_sandbox_id(self, addr: Ipv6Addr) -> Option<SandboxId> {
        let o = addr.octets();
        if o[0] != self.0[0]
            || o[1] != self.0[1]
            || o[2] != self.0[2]
            || o[3] != self.0[3]
            || o[4] != self.0[4]
            || o[5] != self.0[5]
        {
            return None;
        }
        Some(SandboxId::from_be_bytes([
            o[6], o[7], o[8], o[9], o[10], o[11], o[12], o[13], o[14], o[15],
        ]))
    }

    /// Returns `true` if `addr` belongs to this `/48`.
    pub const fn contains(self, addr: Ipv6Addr) -> bool {
        self.extract_sandbox_id(addr).is_some()
    }
}

/// Complete network addressing identity of a sandbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct SandboxNetworkIdentity {
    pub sandbox_id: SandboxId,
    pub private_prefix: Ipv6Prefix48,
    pub control_prefix: Ipv6Prefix48,
    pub ipv6_addr: Ipv6Addr,
    pub control_ipv6_addr: Ipv6Addr,
    pub local_ipv4: Ipv4Addr,
    pub mac: [u8; 6],
    pub epoch: SandboxEpoch,
}

impl SandboxNetworkIdentity {
    /// Derive a sandbox's network identity using the default prefixes and local IPv4 address.
    pub const fn new_default(sandbox_id: SandboxId) -> Self {
        Self::new(
            sandbox_id,
            DEFAULT_PRIVATE_PREFIX,
            DEFAULT_CONTROL_PREFIX,
            DEFAULT_LOCAL_IPV4,
            SandboxEpoch::INITIAL,
        )
    }

    /// Derive a sandbox's network identity under explicit prefixes and local IPv4 address.
    pub const fn new(
        sandbox_id: SandboxId,
        private_prefix: Ipv6Prefix48,
        control_prefix: Ipv6Prefix48,
        local_ipv4: Ipv4Addr,
        epoch: SandboxEpoch,
    ) -> Self {
        Self {
            sandbox_id,
            private_prefix,
            control_prefix,
            ipv6_addr: private_prefix.derive_ipv6(sandbox_id),
            control_ipv6_addr: control_prefix.derive_ipv6(sandbox_id),
            local_ipv4,
            mac: sandbox_id.derive_mac(),
            epoch,
        }
    }

    /// Renumber this identity for a clone: assigns a new [`SandboxId`], recomputes the
    /// sandbox IPv6, control IPv6, and MAC addresses, keeps `local_ipv4` fixed, and bumps
    /// [`SandboxEpoch`].
    pub fn renumber_for_clone(&mut self, new_sandbox_id: SandboxId) {
        self.sandbox_id = new_sandbox_id;
        self.ipv6_addr = self.private_prefix.derive_ipv6(new_sandbox_id);
        self.control_ipv6_addr = self.control_prefix.derive_ipv6(new_sandbox_id);
        self.mac = new_sandbox_id.derive_mac();
        self.epoch = self.epoch.next();
    }
}
