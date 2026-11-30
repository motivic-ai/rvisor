//! Fixed-layout, little-endian, versioned wire protocol for `rvisor-warden-gpuio`.
//!
//! The broker contains zero driver ABI knowledge. Every control message uses an
//! explicit little-endian binary encoding with a fixed 24-byte header, protocol
//! version negotiation (`N` and `N - 1`), and strict payload bounds checks.

use rvisor_protocol::JobId;

use crate::error::{BrokerError, BrokerErrorCode, Result};

/// Wire magic bytes framing broker control messages (`"RVGI"`).
pub const BROKER_MAGIC: [u8; 4] = *b"RVGI";

/// Current broker wire protocol version (`N`).
pub const PROTOCOL_VERSION: u16 = 5;

/// Minimum supported broker wire protocol version (`N - 1`).
pub const MIN_SUPPORTED_PROTOCOL_VERSION: u16 = 4;

/// First protocol version with `MapTransientScatter` (multi-extent contiguous transient maps).
pub const MAP_TRANSIENT_SCATTER_MIN_VERSION: u16 = 5;

/// Maximum number of extent runs accepted in a single `MapTransientScatter` request.
pub const MAX_TRANSIENT_SCATTER_RUNS: usize = 256;

/// First protocol version with `PollNotifier` (an `N - 1` peer never gets readiness notifications).
pub const POLL_NOTIFIER_MIN_VERSION: u16 = 4;

/// First protocol version whose `Ioctl` requests carry [`IoctlPatch`]es.
pub const PATCHES_PROTOCOL_VERSION: u16 = 3;

/// `Ioctl` flag: apply the request's [`IoctlPatch`]es to a broker-private copy of the block.
pub const IOCTL_FLAG_PATCHED: u32 = 1 << 0;

/// Number of [`IoctlPatch`] entries carried by every `Ioctl` request (ring slot and UDS).
pub const MAX_IOCTL_PATCHES: usize = 2;

/// Largest block offset an [`IoctlPatch`] can encode.
pub const MAX_PATCH_OFFSET: usize = (1 << 28) - 1;

const PATCH_KIND_SHIFT: u32 = 28;
const PATCH_KIND_FD: u32 = 1;
const PATCH_KIND_PTR: u32 = 2;

/// One struct-embedded value the broker writes into its private copy of an ioctl block.
///
/// Stored in wire form (two little-endian `u32` words) so ring slots and UDS frames copy it
/// verbatim; [`IoctlPatch::kind`] validates it at the single point of use in the broker.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct IoctlPatch {
    pub word0: u32,
    pub word1: u32,
}

/// Decoded [`IoctlPatch`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IoctlPatchKind {
    None,
    /// Write broker descriptor `fd` as a 4-byte `int` at `offset`.
    Fd {
        offset: usize,
        fd: BrokerFd,
    },
    /// The 8-byte pointer at `offset` points into this same block; relocate it into the copy.
    Ptr {
        offset: usize,
    },
}

impl IoctlPatch {
    pub const NONE: Self = Self { word0: 0, word1: 0 };

    /// Patch writing broker descriptor `fd` at block offset `offset`.
    pub fn fd(offset: usize, fd: BrokerFd) -> Result<Self> {
        Ok(Self {
            word0: (PATCH_KIND_FD << PATCH_KIND_SHIFT) | patch_offset(offset)?,
            word1: fd.0,
        })
    }

    /// Patch relocating the self-referencing pointer at block offset `offset`.
    pub fn ptr(offset: usize) -> Result<Self> {
        Ok(Self {
            word0: (PATCH_KIND_PTR << PATCH_KIND_SHIFT) | patch_offset(offset)?,
            word1: 0,
        })
    }

    /// Validates and decodes the wire form.
    pub fn kind(self) -> Result<IoctlPatchKind> {
        let offset = (self.word0 & MAX_PATCH_OFFSET as u32) as usize;
        match (self.word0 >> PATCH_KIND_SHIFT, self.word1) {
            (0, 0) if offset == 0 => Ok(IoctlPatchKind::None),
            (PATCH_KIND_FD, fd) => Ok(IoctlPatchKind::Fd {
                offset,
                fd: BrokerFd(fd),
            }),
            (PATCH_KIND_PTR, 0) => Ok(IoctlPatchKind::Ptr { offset }),
            _ => Err(BrokerError::InvalidArgument(format!(
                "malformed ioctl patch {:#x}:{:#x}",
                self.word0, self.word1
            ))),
        }
    }
}

fn patch_offset(offset: usize) -> Result<u32> {
    if offset > MAX_PATCH_OFFSET {
        return Err(BrokerError::InvalidArgument(format!(
            "ioctl patch offset {offset} exceeds {MAX_PATCH_OFFSET}"
        )));
    }
    Ok(offset as u32)
}

/// Default fixed virtual address for the shared parameter arena (48 TiB, safe
/// in 48-bit Linux user VA space on both x86-64 and arm64).
pub const DEFAULT_ARENA_BASE: u64 = 0x0000_3000_0000_0000;

/// Default shared parameter arena size (16 MiB).
pub const DEFAULT_ARENA_SIZE: usize = 16 * 1024 * 1024;

/// Default maximum ioctl parameter length (1 MiB; rejects 1 GiB debug controls).
pub const DEFAULT_MAX_IOCTL_PARAM_LEN: u32 = 1024 * 1024;

/// Default bounded worker thread count for blocking host ioctls.
pub const DEFAULT_WORKER_COUNT: usize = 8;

/// Maximum UDS control frame payload length (64 KiB).
pub const MAX_CONTROL_PAYLOAD_LEN: u32 = 64 * 1024;

/// Maximum allowed UTF-8 length of a device path in `OpenDevice`.
pub const MAX_DEVICE_PATH_LEN: usize = 4096;

/// Header flag indicating 1 file descriptor accompanies the frame via `SCM_RIGHTS`.
pub const FLAG_HAS_ONE_FD: u32 = 1 << 0;

/// Header flag indicating 2 file descriptors accompany the frame via `SCM_RIGHTS`.
pub const FLAG_HAS_TWO_FDS: u32 = 1 << 1;

/// Mask of all defined header flag bits.
const KNOWN_HEADER_FLAGS: u32 = FLAG_HAS_ONE_FD | FLAG_HAS_TWO_FDS;

/// Returns `true` if `version` is within `[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]`.
pub const fn is_supported_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_PROTOCOL_VERSION && version <= PROTOCOL_VERSION
}

/// Negotiates the highest mutually supported protocol version within `[N - 1, N]`.
pub const fn negotiate_version(client_min: u16, client_max: u16) -> Option<u16> {
    if client_min > client_max {
        return None;
    }
    let lo = if client_min > MIN_SUPPORTED_PROTOCOL_VERSION {
        client_min
    } else {
        MIN_SUPPORTED_PROTOCOL_VERSION
    };
    let hi = if client_max < PROTOCOL_VERSION {
        client_max
    } else {
        PROTOCOL_VERSION
    };
    if lo <= hi { Some(hi) } else { None }
}

/// Opaque handle identifying a host file descriptor held by the broker.
///
/// The inner `u32` equals the raw OS descriptor number inside the broker process
/// so parameter blocks in the shared arena can embed broker FD numbers directly
/// without any broker-side ABI relocation.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct BrokerFd(pub u32);

/// Identifier for a broker-side transient mapping created by `MapTransient`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct TransientMappingId(pub u64);

/// Requested attachment role during initial handshake.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum AttachRole {
    /// Attach as the active warden (succeeds only when no active warden exists).
    Active = 1,
    /// Attach as the standby warden for two-phase zero-downtime upgrade.
    Standby = 2,
}

impl AttachRole {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Active),
            2 => Some(Self::Standby),
            _ => None,
        }
    }
}

/// Current role assigned to a connected warden.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum WardenRole {
    /// Active warden permitted to perform all broker operations.
    Active = 1,
    /// Standby warden restricted to read-only inspection (`GetState`, `Ping`, `ExportFd`)
    /// until promoted via `CommitActive`.
    Standby = 2,
    /// Former active warden superseded by `CommitActive`; may only inspect or `Detach`.
    Demoted = 3,
}

impl WardenRole {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Active),
            2 => Some(Self::Standby),
            3 => Some(Self::Demoted),
            _ => None,
        }
    }
}

/// Origin classification of a broker-held descriptor.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum FdKind {
    /// Opened directly by the broker via `OpenDevice`.
    Device = 1,
    /// Received from a warden over `SCM_RIGHTS` via `ImportFd`.
    Imported = 2,
}

impl FdKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Device),
            2 => Some(Self::Imported),
            _ => None,
        }
    }
}

/// Metadata for one open file descriptor reported by `GetState`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BrokerFdInfo {
    pub fd: BrokerFd,
    pub kind: FdKind,
    pub open_flags: u32,
    pub poll_armed_events: u32,
    pub poll_latched_events: u32,
}

/// Snapshot of broker state returned by `GetState`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrokerStateSnapshot {
    pub protocol_version: u16,
    pub job_id: JobId,
    pub epoch: u64,
    pub arena_base: u64,
    pub arena_size: u64,
    pub max_ioctl_param_len: u32,
    pub worker_count: u32,
    pub has_active: bool,
    pub has_standby: bool,
    pub your_role: WardenRole,
    pub transient_mapping_count: u32,
    pub fds: Vec<BrokerFdInfo>,
}

/// Reply payload returned on `Attach` (`Active` or `Standby`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AttachReply {
    pub negotiated_version: u16,
    pub epoch: u64,
    pub role: WardenRole,
    pub arena_base: u64,
    pub arena_size: u64,
    pub max_ioctl_param_len: u32,
    pub has_ring: bool,
}

/// Reply payload returned on `CommitActive`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CommitReply {
    pub epoch: u64,
    pub has_ring: bool,
}

/// Result of a successful host `ioctl` execution.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IoctlResult {
    /// Non-negative return value from `libc::ioctl`.
    pub ret: i32,
}

/// One file-backed extent run inside a [`Request::MapTransientScatter`] call.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TransientScatterRun {
    pub fd: BrokerFd,
    pub offset: u64,
    pub len: u64,
}

/// Result of `MapTransient` or `MapTransientScatter`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TransientMapInfo {
    pub mapping_id: TransientMappingId,
    pub broker_va: u64,
    pub len: u64,
}

/// Result of `TakePollLatch`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PollLatchResult {
    /// Bitmask of latched POSIX `POLL*` readiness events (0 if none latched).
    pub events: u32,
    /// Monotonic count of edge-triggered latch deliveries observed for this FD.
    pub latch_count: u64,
}

/// Fixed 24-byte little-endian frame header preceding every UDS control payload.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub flags: u32,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl FrameHeader {
    /// Fixed encoded size of [`FrameHeader`] in bytes.
    pub const WIRE_LEN: usize = 24;

    /// Returns the number of `SCM_RIGHTS` file descriptors expected with this frame.
    pub fn expected_fds(&self) -> Result<usize> {
        if (self.flags & !KNOWN_HEADER_FLAGS) != 0 {
            return Err(BrokerError::Protocol(format!(
                "unknown header flags: {:#x}",
                self.flags
            )));
        }
        match (
            (self.flags & FLAG_HAS_ONE_FD) != 0,
            (self.flags & FLAG_HAS_TWO_FDS) != 0,
        ) {
            (false, false) => Ok(0),
            (true, false) => Ok(1),
            (false, true) => Ok(2),
            (true, true) => Err(BrokerError::Protocol(
                "invalid header flags: both HAS_ONE_FD and HAS_TWO_FDS set".into(),
            )),
        }
    }

    /// Encodes the header into a 24-byte little-endian array.
    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&BROKER_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        out[16..24].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    /// Decodes a 24-byte little-endian header, validating magic and payload length cap.
    pub fn decode(bytes: &[u8; Self::WIRE_LEN]) -> Result<Self> {
        if bytes[0..4] != BROKER_MAGIC {
            return Err(BrokerError::Protocol(format!(
                "invalid broker frame magic: {:?}",
                &bytes[0..4]
            )));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        let msg_type = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let payload_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let correlation_id = u64::from_le_bytes(bytes[16..24].try_into().unwrap());

        if payload_len > MAX_CONTROL_PAYLOAD_LEN {
            return Err(BrokerError::Protocol(format!(
                "control frame payload_len {payload_len} exceeds max {MAX_CONTROL_PAYLOAD_LEN}"
            )));
        }
        let header = Self {
            version,
            msg_type,
            flags,
            payload_len,
            correlation_id,
        };
        let _ = header.expected_fds()?;
        Ok(header)
    }
}

/// Wire message type discriminants.
pub mod msg_type {
    // Requests (1..=99)
    pub const ATTACH: u16 = 1;
    pub const COMMIT_ACTIVE: u16 = 2;
    pub const DETACH: u16 = 3;
    pub const PING: u16 = 4;
    pub const GET_STATE: u16 = 5;
    pub const OPEN_DEVICE: u16 = 6;
    pub const CLOSE_FD: u16 = 7;
    pub const IOCTL: u16 = 8;
    pub const IMPORT_FD: u16 = 9;
    pub const EXPORT_FD: u16 = 10;
    pub const MAP_TRANSIENT: u16 = 11;
    pub const UNMAP_TRANSIENT: u16 = 12;
    pub const ARM_POLL: u16 = 13;
    pub const TAKE_POLL_LATCH: u16 = 14;
    pub const POLL_NOTIFIER: u16 = 15;
    pub const MAP_TRANSIENT_SCATTER: u16 = 16;

    // Responses (101..=199)
    pub const OK: u16 = 101;
    pub const ERROR: u16 = 102;
    pub const ATTACH_REPLY: u16 = 103;
    pub const COMMIT_REPLY: u16 = 104;
    pub const PONG: u16 = 105;
    pub const STATE: u16 = 106;
    pub const FD_RESULT: u16 = 107;
    pub const IOCTL_RESULT: u16 = 108;
    pub const TRANSIENT_MAPPED: u16 = 109;
    pub const POLL_LATCHED: u16 = 110;
    pub const FD_EXPORTED: u16 = 111;
    pub const POLL_NOTIFIER_FD: u16 = 112;
}

/// Control-plane requests sent from a warden to the broker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    Attach {
        role: AttachRole,
        min_version: u16,
        max_version: u16,
    },
    CommitActive,
    Detach,
    Ping {
        nonce: u64,
    },
    GetState,
    OpenDevice {
        path: String,
        flags: u32,
    },
    CloseFd {
        fd: BrokerFd,
    },
    Ioctl {
        fd: BrokerFd,
        request: u64,
        arena_offset: u64,
        arena_len: u32,
        flags: u32,
        /// Encoded only from [`PATCHES_PROTOCOL_VERSION`]; must be `NONE` below it.
        patches: [IoctlPatch; MAX_IOCTL_PATCHES],
    },
    ImportFd {
        flags: u32,
    },
    ExportFd {
        fd: BrokerFd,
    },
    MapTransient {
        fd: BrokerFd,
        offset: u64,
        len: u64,
        prot: u32,
    },
    /// Maps multiple broker-held backing runs contiguously into one broker VA span.
    /// Requires [`MAP_TRANSIENT_SCATTER_MIN_VERSION`].
    MapTransientScatter {
        prot: u32,
        runs: Vec<TransientScatterRun>,
    },
    UnmapTransient {
        mapping_id: TransientMappingId,
    },
    ArmPoll {
        fd: BrokerFd,
        events: u32,
    },
    TakePollLatch {
        fd: BrokerFd,
    },
    /// Asks for the read end of a pipe that gets a byte whenever a poll latch is set while
    /// this connection is `Active`, and reaches EOF when the connection ends. At most once
    /// per connection.
    PollNotifier,
}

/// Control-plane responses sent from the broker to a warden.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Response {
    Ok,
    Error {
        code: BrokerErrorCode,
        errno: i32,
        detail: String,
    },
    Attach(AttachReply),
    Commit(CommitReply),
    Pong {
        nonce: u64,
        epoch: u64,
    },
    State(BrokerStateSnapshot),
    Fd(BrokerFd),
    FdExported(BrokerFd),
    Ioctl(IoctlResult),
    TransientMapped(TransientMapInfo),
    PollLatched(PollLatchResult),
    PollNotifier,
}

impl Request {
    /// Encodes this request into `(FrameHeader, payload)`.
    pub fn encode(&self, version: u16, correlation_id: u64) -> Result<(FrameHeader, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut flags = 0u32;
        let mtype = match self {
            Self::Attach {
                role,
                min_version,
                max_version,
            } => {
                buf.push(*role as u8);
                buf.push(0); // reserved
                buf.extend_from_slice(&min_version.to_le_bytes());
                buf.extend_from_slice(&max_version.to_le_bytes());
                msg_type::ATTACH
            }
            Self::CommitActive => msg_type::COMMIT_ACTIVE,
            Self::Detach => msg_type::DETACH,
            Self::Ping { nonce } => {
                buf.extend_from_slice(&nonce.to_le_bytes());
                msg_type::PING
            }
            Self::GetState => msg_type::GET_STATE,
            Self::OpenDevice {
                path,
                flags: open_flags,
            } => {
                if path.len() > MAX_DEVICE_PATH_LEN {
                    return Err(BrokerError::InvalidArgument(format!(
                        "device path length {} exceeds max {MAX_DEVICE_PATH_LEN}",
                        path.len()
                    )));
                }
                buf.extend_from_slice(&open_flags.to_le_bytes());
                put_str(&mut buf, path)?;
                msg_type::OPEN_DEVICE
            }
            Self::CloseFd { fd } => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                msg_type::CLOSE_FD
            }
            Self::Ioctl {
                fd,
                request,
                arena_offset,
                arena_len,
                flags: ioctl_flags,
                patches,
            } => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                buf.extend_from_slice(&ioctl_flags.to_le_bytes());
                buf.extend_from_slice(&request.to_le_bytes());
                buf.extend_from_slice(&arena_offset.to_le_bytes());
                buf.extend_from_slice(&arena_len.to_le_bytes());
                if version >= PATCHES_PROTOCOL_VERSION {
                    for p in patches {
                        buf.extend_from_slice(&p.word0.to_le_bytes());
                        buf.extend_from_slice(&p.word1.to_le_bytes());
                    }
                } else if patches.iter().any(|p| *p != IoctlPatch::NONE) {
                    return Err(BrokerError::InvalidArgument(format!(
                        "ioctl patches need protocol version {PATCHES_PROTOCOL_VERSION}"
                    )));
                }
                msg_type::IOCTL
            }
            Self::ImportFd { flags: imp_flags } => {
                flags |= FLAG_HAS_ONE_FD;
                buf.extend_from_slice(&imp_flags.to_le_bytes());
                msg_type::IMPORT_FD
            }
            Self::ExportFd { fd } => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                msg_type::EXPORT_FD
            }
            Self::MapTransient {
                fd,
                offset,
                len,
                prot,
            } => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                buf.extend_from_slice(&prot.to_le_bytes());
                buf.extend_from_slice(&offset.to_le_bytes());
                buf.extend_from_slice(&len.to_le_bytes());
                msg_type::MAP_TRANSIENT
            }
            Self::MapTransientScatter { prot, runs } => {
                if version < MAP_TRANSIENT_SCATTER_MIN_VERSION {
                    return Err(BrokerError::Protocol(format!(
                        "MapTransientScatter needs protocol version {MAP_TRANSIENT_SCATTER_MIN_VERSION}"
                    )));
                }
                if runs.is_empty() || runs.len() > MAX_TRANSIENT_SCATTER_RUNS {
                    return Err(BrokerError::InvalidArgument(format!(
                        "MapTransientScatter run count {} outside 1..={MAX_TRANSIENT_SCATTER_RUNS}",
                        runs.len()
                    )));
                }
                buf.extend_from_slice(&prot.to_le_bytes());
                buf.extend_from_slice(&(runs.len() as u32).to_le_bytes());
                for run in runs {
                    buf.extend_from_slice(&run.fd.0.to_le_bytes());
                    buf.extend_from_slice(&run.offset.to_le_bytes());
                    buf.extend_from_slice(&run.len.to_le_bytes());
                }
                msg_type::MAP_TRANSIENT_SCATTER
            }
            Self::UnmapTransient { mapping_id } => {
                buf.extend_from_slice(&mapping_id.0.to_le_bytes());
                msg_type::UNMAP_TRANSIENT
            }
            Self::ArmPoll { fd, events } => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                buf.extend_from_slice(&events.to_le_bytes());
                msg_type::ARM_POLL
            }
            Self::TakePollLatch { fd } => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                msg_type::TAKE_POLL_LATCH
            }
            Self::PollNotifier => msg_type::POLL_NOTIFIER,
        };

        let payload_len = u32::try_from(buf.len())
            .map_err(|_| BrokerError::Protocol("request payload overflow".into()))?;
        if payload_len > MAX_CONTROL_PAYLOAD_LEN {
            return Err(BrokerError::Protocol(format!(
                "request payload length {payload_len} exceeds max {MAX_CONTROL_PAYLOAD_LEN}"
            )));
        }
        let header = FrameHeader {
            version,
            msg_type: mtype,
            flags,
            payload_len,
            correlation_id,
        };
        Ok((header, buf))
    }

    /// Decodes a request from its [`FrameHeader`] and payload bytes.
    pub fn decode(header: &FrameHeader, payload: &[u8]) -> Result<Self> {
        let header_fds = header.expected_fds()?;
        let required_fds = usize::from(header.msg_type == msg_type::IMPORT_FD);
        if header_fds != required_fds {
            return Err(BrokerError::Protocol(format!(
                "request msg_type {} expects {required_fds} fd(s), header declared {header_fds}",
                header.msg_type
            )));
        }
        let mut cur = Cursor::new(payload);
        let req = match header.msg_type {
            msg_type::ATTACH => {
                let role_raw = cur.get_u8()?;
                let reserved = cur.get_u8()?;
                if reserved != 0 {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved byte in Attach".into(),
                    ));
                }
                let role = AttachRole::from_u8(role_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("invalid AttachRole discriminant {role_raw}"))
                })?;
                let min_version = cur.get_u16()?;
                let max_version = cur.get_u16()?;
                Self::Attach {
                    role,
                    min_version,
                    max_version,
                }
            }
            msg_type::COMMIT_ACTIVE => Self::CommitActive,
            msg_type::DETACH => Self::Detach,
            msg_type::PING => Self::Ping {
                nonce: cur.get_u64()?,
            },
            msg_type::GET_STATE => Self::GetState,
            msg_type::OPEN_DEVICE => {
                let flags = cur.get_u32()?;
                let path = cur.get_str(MAX_DEVICE_PATH_LEN)?;
                Self::OpenDevice { path, flags }
            }
            msg_type::CLOSE_FD => Self::CloseFd {
                fd: BrokerFd(cur.get_u32()?),
            },
            msg_type::IOCTL => {
                let fd = BrokerFd(cur.get_u32()?);
                let flags = cur.get_u32()?;
                let request = cur.get_u64()?;
                let arena_offset = cur.get_u64()?;
                let arena_len = cur.get_u32()?;
                let mut patches = [IoctlPatch::NONE; MAX_IOCTL_PATCHES];
                if header.version >= PATCHES_PROTOCOL_VERSION {
                    for p in &mut patches {
                        p.word0 = cur.get_u32()?;
                        p.word1 = cur.get_u32()?;
                    }
                }
                Self::Ioctl {
                    fd,
                    request,
                    arena_offset,
                    arena_len,
                    flags,
                    patches,
                }
            }
            msg_type::IMPORT_FD => Self::ImportFd {
                flags: cur.get_u32()?,
            },
            msg_type::EXPORT_FD => Self::ExportFd {
                fd: BrokerFd(cur.get_u32()?),
            },
            msg_type::MAP_TRANSIENT => {
                let fd = BrokerFd(cur.get_u32()?);
                let prot = cur.get_u32()?;
                let offset = cur.get_u64()?;
                let len = cur.get_u64()?;
                Self::MapTransient {
                    fd,
                    offset,
                    len,
                    prot,
                }
            }
            msg_type::MAP_TRANSIENT_SCATTER => {
                if header.version < MAP_TRANSIENT_SCATTER_MIN_VERSION {
                    return Err(BrokerError::Protocol(format!(
                        "MapTransientScatter needs protocol version {MAP_TRANSIENT_SCATTER_MIN_VERSION}"
                    )));
                }
                let prot = cur.get_u32()?;
                let count = cur.get_u32()? as usize;
                if count == 0 || count > MAX_TRANSIENT_SCATTER_RUNS {
                    return Err(BrokerError::Protocol(format!(
                        "MapTransientScatter run count {count} outside 1..={MAX_TRANSIENT_SCATTER_RUNS}"
                    )));
                }
                if count
                    .checked_mul(20)
                    .is_none_or(|need| need > cur.remaining())
                {
                    return Err(BrokerError::Protocol(format!(
                        "MapTransientScatter run count {count} exceeds remaining {} byte(s)",
                        cur.remaining()
                    )));
                }
                let mut runs = Vec::with_capacity(count);
                for _ in 0..count {
                    let fd = BrokerFd(cur.get_u32()?);
                    let offset = cur.get_u64()?;
                    let len = cur.get_u64()?;
                    runs.push(TransientScatterRun { fd, offset, len });
                }
                Self::MapTransientScatter { prot, runs }
            }
            msg_type::UNMAP_TRANSIENT => Self::UnmapTransient {
                mapping_id: TransientMappingId(cur.get_u64()?),
            },
            msg_type::ARM_POLL => Self::ArmPoll {
                fd: BrokerFd(cur.get_u32()?),
                events: cur.get_u32()?,
            },
            msg_type::TAKE_POLL_LATCH => Self::TakePollLatch {
                fd: BrokerFd(cur.get_u32()?),
            },
            msg_type::POLL_NOTIFIER => Self::PollNotifier,
            other => {
                return Err(BrokerError::Protocol(format!(
                    "unknown request msg_type {other}"
                )));
            }
        };
        cur.finish()?;
        Ok(req)
    }
}

impl Response {
    /// Encodes this response into `(FrameHeader, payload)` with the specified attached FD count.
    pub fn encode(
        &self,
        version: u16,
        correlation_id: u64,
        fd_count: usize,
    ) -> Result<(FrameHeader, Vec<u8>)> {
        let flags = match fd_count {
            0 => 0,
            1 => FLAG_HAS_ONE_FD,
            2 => FLAG_HAS_TWO_FDS,
            n => {
                return Err(BrokerError::Internal(format!(
                    "unsupported response fd_count {n}"
                )));
            }
        };
        let mut buf = Vec::new();
        let mtype = match self {
            Self::Ok => msg_type::OK,
            Self::Error {
                code,
                errno,
                detail,
            } => {
                buf.extend_from_slice(&(*code as u32).to_le_bytes());
                buf.extend_from_slice(&errno.to_le_bytes());
                put_str(&mut buf, detail)?;
                msg_type::ERROR
            }
            Self::Attach(r) => {
                buf.extend_from_slice(&r.negotiated_version.to_le_bytes());
                buf.push(r.role as u8);
                buf.push(u8::from(r.has_ring));
                buf.extend_from_slice(&r.max_ioctl_param_len.to_le_bytes());
                buf.extend_from_slice(&r.epoch.to_le_bytes());
                buf.extend_from_slice(&r.arena_base.to_le_bytes());
                buf.extend_from_slice(&r.arena_size.to_le_bytes());
                msg_type::ATTACH_REPLY
            }
            Self::Commit(c) => {
                buf.extend_from_slice(&c.epoch.to_le_bytes());
                buf.push(u8::from(c.has_ring));
                buf.extend_from_slice(&[0u8; 3]);
                msg_type::COMMIT_REPLY
            }
            Self::Pong { nonce, epoch } => {
                buf.extend_from_slice(&nonce.to_le_bytes());
                buf.extend_from_slice(&epoch.to_le_bytes());
                msg_type::PONG
            }
            Self::State(s) => {
                buf.extend_from_slice(&s.protocol_version.to_le_bytes());
                buf.push(s.your_role as u8);
                let role_bits = u8::from(s.has_active) | (u8::from(s.has_standby) << 1);
                buf.push(role_bits);
                buf.extend_from_slice(&s.max_ioctl_param_len.to_le_bytes());
                buf.extend_from_slice(&s.job_id.to_le_bytes());
                buf.extend_from_slice(&[0u8; 6]); // align following u64 fields
                buf.extend_from_slice(&s.epoch.to_le_bytes());
                buf.extend_from_slice(&s.arena_base.to_le_bytes());
                buf.extend_from_slice(&s.arena_size.to_le_bytes());
                buf.extend_from_slice(&s.worker_count.to_le_bytes());
                buf.extend_from_slice(&s.transient_mapping_count.to_le_bytes());
                let fd_count = u32::try_from(s.fds.len())
                    .map_err(|_| BrokerError::Protocol("fd table length overflow".into()))?;
                buf.extend_from_slice(&fd_count.to_le_bytes());
                for info in &s.fds {
                    buf.extend_from_slice(&info.fd.0.to_le_bytes());
                    buf.push(info.kind as u8);
                    buf.extend_from_slice(&[0u8; 3]);
                    buf.extend_from_slice(&info.open_flags.to_le_bytes());
                    buf.extend_from_slice(&info.poll_armed_events.to_le_bytes());
                    buf.extend_from_slice(&info.poll_latched_events.to_le_bytes());
                }
                msg_type::STATE
            }
            Self::Fd(fd) => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                msg_type::FD_RESULT
            }
            Self::FdExported(fd) => {
                buf.extend_from_slice(&fd.0.to_le_bytes());
                msg_type::FD_EXPORTED
            }
            Self::Ioctl(res) => {
                buf.extend_from_slice(&res.ret.to_le_bytes());
                msg_type::IOCTL_RESULT
            }
            Self::TransientMapped(info) => {
                buf.extend_from_slice(&info.mapping_id.0.to_le_bytes());
                buf.extend_from_slice(&info.broker_va.to_le_bytes());
                buf.extend_from_slice(&info.len.to_le_bytes());
                msg_type::TRANSIENT_MAPPED
            }
            Self::PollLatched(latch) => {
                buf.extend_from_slice(&latch.events.to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes());
                buf.extend_from_slice(&latch.latch_count.to_le_bytes());
                msg_type::POLL_LATCHED
            }
            Self::PollNotifier => msg_type::POLL_NOTIFIER_FD,
        };

        let payload_len = u32::try_from(buf.len())
            .map_err(|_| BrokerError::Protocol("response payload overflow".into()))?;
        if payload_len > MAX_CONTROL_PAYLOAD_LEN {
            return Err(BrokerError::Protocol(format!(
                "response payload length {payload_len} exceeds max {MAX_CONTROL_PAYLOAD_LEN}"
            )));
        }
        let header = FrameHeader {
            version,
            msg_type: mtype,
            flags,
            payload_len,
            correlation_id,
        };
        Ok((header, buf))
    }

    /// Decodes a response from its [`FrameHeader`] and payload bytes.
    pub fn decode(header: &FrameHeader, payload: &[u8]) -> Result<Self> {
        let header_fds = header.expected_fds()?;
        let mut cur = Cursor::new(payload);
        let resp = match header.msg_type {
            msg_type::OK => Self::Ok,
            msg_type::ERROR => {
                let code_raw = cur.get_u32()?;
                let code = BrokerErrorCode::from_u32(code_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("unknown BrokerErrorCode {code_raw}"))
                })?;
                let errno = cur.get_i32()?;
                let detail = cur.get_str(4096)?;
                Self::Error {
                    code,
                    errno,
                    detail,
                }
            }
            msg_type::ATTACH_REPLY => {
                let negotiated_version = cur.get_u16()?;
                let role_raw = cur.get_u8()?;
                let role = WardenRole::from_u8(role_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("invalid WardenRole discriminant {role_raw}"))
                })?;
                let has_ring = cur.get_bool()?;
                let max_ioctl_param_len = cur.get_u32()?;
                let epoch = cur.get_u64()?;
                let arena_base = cur.get_u64()?;
                let arena_size = cur.get_u64()?;
                Self::Attach(AttachReply {
                    negotiated_version,
                    epoch,
                    role,
                    arena_base,
                    arena_size,
                    max_ioctl_param_len,
                    has_ring,
                })
            }
            msg_type::COMMIT_REPLY => {
                let epoch = cur.get_u64()?;
                let has_ring = cur.get_bool()?;
                let pad = cur.get_array::<3>()?;
                if pad != [0, 0, 0] {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved padding in CommitReply".into(),
                    ));
                }
                Self::Commit(CommitReply { epoch, has_ring })
            }
            msg_type::PONG => Self::Pong {
                nonce: cur.get_u64()?,
                epoch: cur.get_u64()?,
            },
            msg_type::STATE => {
                let protocol_version = cur.get_u16()?;
                let role_raw = cur.get_u8()?;
                let your_role = WardenRole::from_u8(role_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("invalid WardenRole discriminant {role_raw}"))
                })?;
                let role_bits = cur.get_u8()?;
                if (role_bits & !0b11) != 0 {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved bits in State role_bits".into(),
                    ));
                }
                let has_active = (role_bits & 1) != 0;
                let has_standby = (role_bits & 2) != 0;
                let max_ioctl_param_len = cur.get_u32()?;
                let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                let pad = cur.get_array::<6>()?;
                if pad != [0u8; 6] {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved padding after job_id in State".into(),
                    ));
                }
                let epoch = cur.get_u64()?;
                let arena_base = cur.get_u64()?;
                let arena_size = cur.get_u64()?;
                let worker_count = cur.get_u32()?;
                let transient_mapping_count = cur.get_u32()?;
                let fd_count = cur.get_u32()? as usize;
                // Bound allocation by remaining bytes (each entry is 20 bytes).
                if fd_count > cur.remaining() / 20 {
                    return Err(BrokerError::Protocol(
                        "State fd_count exceeds remaining payload".into(),
                    ));
                }
                let mut fds = Vec::with_capacity(fd_count);
                for _ in 0..fd_count {
                    let fd = BrokerFd(cur.get_u32()?);
                    let kind_raw = cur.get_u8()?;
                    let kind = FdKind::from_u8(kind_raw).ok_or_else(|| {
                        BrokerError::Protocol(format!("invalid FdKind discriminant {kind_raw}"))
                    })?;
                    let pad = cur.get_array::<3>()?;
                    if pad != [0, 0, 0] {
                        return Err(BrokerError::Protocol(
                            "non-zero reserved padding in BrokerFdInfo".into(),
                        ));
                    }
                    let open_flags = cur.get_u32()?;
                    let poll_armed_events = cur.get_u32()?;
                    let poll_latched_events = cur.get_u32()?;
                    fds.push(BrokerFdInfo {
                        fd,
                        kind,
                        open_flags,
                        poll_armed_events,
                        poll_latched_events,
                    });
                }
                Self::State(BrokerStateSnapshot {
                    protocol_version,
                    job_id,
                    epoch,
                    arena_base,
                    arena_size,
                    max_ioctl_param_len,
                    worker_count,
                    has_active,
                    has_standby,
                    your_role,
                    transient_mapping_count,
                    fds,
                })
            }
            msg_type::FD_RESULT => Self::Fd(BrokerFd(cur.get_u32()?)),
            msg_type::FD_EXPORTED => Self::FdExported(BrokerFd(cur.get_u32()?)),
            msg_type::IOCTL_RESULT => Self::Ioctl(IoctlResult {
                ret: cur.get_i32()?,
            }),
            msg_type::TRANSIENT_MAPPED => Self::TransientMapped(TransientMapInfo {
                mapping_id: TransientMappingId(cur.get_u64()?),
                broker_va: cur.get_u64()?,
                len: cur.get_u64()?,
            }),
            msg_type::POLL_LATCHED => {
                let events = cur.get_u32()?;
                let reserved = cur.get_u32()?;
                if reserved != 0 {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved field in PollLatched".into(),
                    ));
                }
                let latch_count = cur.get_u64()?;
                Self::PollLatched(PollLatchResult {
                    events,
                    latch_count,
                })
            }
            msg_type::POLL_NOTIFIER_FD => Self::PollNotifier,
            other => {
                return Err(BrokerError::Protocol(format!(
                    "unknown response msg_type {other}"
                )));
            }
        };
        cur.finish()?;
        let required_fds = match &resp {
            Self::Attach(r) => {
                if r.has_ring {
                    2
                } else {
                    1
                }
            }
            Self::Commit(c) => usize::from(c.has_ring),
            Self::FdExported(_) | Self::PollNotifier => 1,
            Self::Ok
            | Self::Error { .. }
            | Self::Pong { .. }
            | Self::State(_)
            | Self::Fd(_)
            | Self::Ioctl(_)
            | Self::TransientMapped(_)
            | Self::PollLatched(_) => 0,
        };
        if header_fds != required_fds {
            return Err(BrokerError::Protocol(format!(
                "response msg_type {} expects {required_fds} fd(s), header declared {header_fds}",
                header.msg_type
            )));
        }
        Ok(resp)
    }

    /// Converts an error response into [`BrokerError`].
    pub fn from_error(err: &BrokerError) -> Self {
        let (code, errno, detail) = err.to_wire();
        Self::Error {
            code,
            errno,
            detail,
        }
    }
}

fn put_str(buf: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u32::try_from(s.len())
        .map_err(|_| BrokerError::Protocol("string length overflow".into()))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| BrokerError::Protocol("cursor overflow".into()))?;
        if end > self.bytes.len() {
            return Err(BrokerError::Protocol(format!(
                "truncated frame: needed {n} bytes at offset {}, len {}",
                self.pos,
                self.bytes.len()
            )));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn get_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let s = self.take(N)?;
        Ok(s.try_into().unwrap())
    }

    fn get_u8(&mut self) -> Result<u8> {
        Ok(self.get_array::<1>()?[0])
    }

    fn get_bool(&mut self) -> Result<bool> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(BrokerError::Protocol(format!("invalid bool byte {v}"))),
        }
    }

    fn get_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }

    fn get_str(&mut self, max_len: usize) -> Result<String> {
        let len = self.get_u32()? as usize;
        if len > max_len {
            return Err(BrokerError::Protocol(format!(
                "string length {len} exceeds limit {max_len}"
            )));
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| BrokerError::Protocol("invalid UTF-8 string in frame".into()))
    }

    fn finish(self) -> Result<()> {
        if self.remaining() != 0 {
            return Err(BrokerError::Protocol(format!(
                "unexpected {} trailing bytes in frame",
                self.remaining()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_negotiation_supports_n_and_n_minus_1() {
        assert_eq!(negotiate_version(4, 5), Some(5));
        assert_eq!(negotiate_version(4, 4), Some(4));
        assert_eq!(negotiate_version(5, 5), Some(5));
        assert_eq!(negotiate_version(1, 9), Some(5));
        assert_eq!(negotiate_version(3, 3), None);
        assert_eq!(negotiate_version(6, 7), None);
        assert_eq!(negotiate_version(5, 4), None);
        assert!(is_supported_version(PROTOCOL_VERSION));
        assert!(is_supported_version(MIN_SUPPORTED_PROTOCOL_VERSION));
        assert!(!is_supported_version(0));
        assert!(!is_supported_version(PROTOCOL_VERSION + 1));
    }

    #[test]
    fn request_and_response_roundtrip() {
        let requests = vec![
            Request::Attach {
                role: AttachRole::Active,
                min_version: 3,
                max_version: 4,
            },
            Request::Attach {
                role: AttachRole::Standby,
                min_version: 3,
                max_version: 3,
            },
            Request::CommitActive,
            Request::Detach,
            Request::Ping { nonce: 0xdead_beef },
            Request::GetState,
            Request::OpenDevice {
                path: "/dev/null".into(),
                flags: libc::O_RDWR as u32,
            },
            Request::CloseFd { fd: BrokerFd(7) },
            Request::Ioctl {
                fd: BrokerFd(9),
                request: 0x541B,
                arena_offset: 4096,
                arena_len: 128,
                flags: 0,
                patches: [IoctlPatch::NONE; MAX_IOCTL_PATCHES],
            },
            Request::Ioctl {
                fd: BrokerFd(9),
                request: 0x541B,
                arena_offset: 4096,
                arena_len: 128,
                flags: IOCTL_FLAG_PATCHED,
                patches: [
                    IoctlPatch::ptr(16).unwrap(),
                    IoctlPatch::fd(80, BrokerFd(9)).unwrap(),
                ],
            },
            Request::ImportFd { flags: 0 },
            Request::ExportFd { fd: BrokerFd(11) },
            Request::MapTransient {
                fd: BrokerFd(12),
                offset: 4096,
                len: 8192,
                prot: 3,
            },
            Request::MapTransientScatter {
                prot: 3,
                runs: vec![
                    TransientScatterRun {
                        fd: BrokerFd(12),
                        offset: 4096,
                        len: 8192,
                    },
                    TransientScatterRun {
                        fd: BrokerFd(14),
                        offset: 0,
                        len: 4096,
                    },
                ],
            },
            Request::UnmapTransient {
                mapping_id: TransientMappingId(42),
            },
            Request::ArmPoll {
                fd: BrokerFd(13),
                events: 1,
            },
            Request::TakePollLatch { fd: BrokerFd(13) },
            Request::PollNotifier,
        ];

        for (i, req) in requests.iter().enumerate() {
            let (hdr, payload) = req.encode(PROTOCOL_VERSION, i as u64).unwrap();
            let raw_hdr = hdr.encode();
            let decoded_hdr = FrameHeader::decode(&raw_hdr).unwrap();
            assert_eq!(decoded_hdr, hdr);
            let decoded = Request::decode(&decoded_hdr, &payload).unwrap();
            assert_eq!(&decoded, req);
        }

        let responses = vec![
            Response::Ok,
            Response::Error {
                code: BrokerErrorCode::OsError,
                errno: libc::ENOTTY,
                detail: "inappropriate ioctl".into(),
            },
            Response::Attach(AttachReply {
                negotiated_version: 4,
                epoch: 1,
                role: WardenRole::Active,
                arena_base: DEFAULT_ARENA_BASE,
                arena_size: DEFAULT_ARENA_SIZE as u64,
                max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
                has_ring: true,
            }),
            Response::Commit(CommitReply {
                epoch: 2,
                has_ring: true,
            }),
            Response::Pong {
                nonce: 99,
                epoch: 2,
            },
            Response::State(BrokerStateSnapshot {
                protocol_version: 4,
                job_id: JobId::new(1, 42),
                epoch: 3,
                arena_base: DEFAULT_ARENA_BASE,
                arena_size: 4096 * 16,
                max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
                worker_count: 8,
                has_active: true,
                has_standby: true,
                your_role: WardenRole::Standby,
                transient_mapping_count: 1,
                fds: vec![BrokerFdInfo {
                    fd: BrokerFd(15),
                    kind: FdKind::Device,
                    open_flags: 2,
                    poll_armed_events: 1,
                    poll_latched_events: 1,
                }],
            }),
            Response::Fd(BrokerFd(17)),
            Response::FdExported(BrokerFd(18)),
            Response::Ioctl(IoctlResult { ret: 4 }),
            Response::TransientMapped(TransientMapInfo {
                mapping_id: TransientMappingId(5),
                broker_va: 0x7000_0000_0000,
                len: 4096,
            }),
            Response::PollLatched(PollLatchResult {
                events: 1,
                latch_count: 3,
            }),
            Response::PollNotifier,
        ];

        for (i, resp) in responses.iter().enumerate() {
            let fd_count = match resp {
                Response::Attach(r) => {
                    if r.has_ring {
                        2
                    } else {
                        1
                    }
                }
                Response::Commit(c) => usize::from(c.has_ring),
                Response::FdExported(_) | Response::PollNotifier => 1,
                _ => 0,
            };
            let (hdr, payload) = resp.encode(PROTOCOL_VERSION, i as u64, fd_count).unwrap();
            let decoded_hdr = FrameHeader::decode(&hdr.encode()).unwrap();
            let decoded = Response::decode(&decoded_hdr, &payload).unwrap();
            assert_eq!(&decoded, resp);
        }
    }

    #[test]
    fn ioctl_patches_roundtrip_reject_malformed_and_need_v3() {
        let fd = IoctlPatch::fd(0, BrokerFd(7)).unwrap();
        assert_eq!(
            fd.kind().unwrap(),
            IoctlPatchKind::Fd {
                offset: 0,
                fd: BrokerFd(7)
            }
        );
        assert_eq!(
            IoctlPatch::ptr(24).unwrap().kind().unwrap(),
            IoctlPatchKind::Ptr { offset: 24 }
        );
        assert_eq!(IoctlPatch::NONE.kind().unwrap(), IoctlPatchKind::None);
        assert!(IoctlPatch::fd(MAX_PATCH_OFFSET + 1, BrokerFd(1)).is_err());
        for bad in [
            IoctlPatch { word0: 4, word1: 0 },
            IoctlPatch { word0: 0, word1: 4 },
            IoctlPatch {
                word0: 3 << 28,
                word1: 0,
            },
            IoctlPatch {
                word0: 2 << 28,
                word1: 1,
            },
        ] {
            assert!(bad.kind().is_err(), "{bad:?}");
        }

        let req = Request::Ioctl {
            fd: BrokerFd(3),
            request: 1,
            arena_offset: 0,
            arena_len: 64,
            flags: IOCTL_FLAG_PATCHED,
            patches: [fd, IoctlPatch::NONE],
        };
        assert!(matches!(
            req.encode(PATCHES_PROTOCOL_VERSION - 1, 1),
            Err(BrokerError::InvalidArgument(_))
        ));
        let (hdr, payload) = Request::Ioctl {
            fd: BrokerFd(3),
            request: 1,
            arena_offset: 0,
            arena_len: 64,
            flags: 0,
            patches: [IoctlPatch::NONE; MAX_IOCTL_PATCHES],
        }
        .encode(PATCHES_PROTOCOL_VERSION - 1, 1)
        .unwrap();
        assert_eq!(payload.len(), 28);
        assert!(Request::decode(&hdr, &payload).is_ok());
    }

    #[test]
    fn header_rejects_bad_magic_and_oversized_payload() {
        let mut raw = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: msg_type::PING,
            flags: 0,
            payload_len: 8,
            correlation_id: 1,
        }
        .encode();
        raw[0] = b'X';
        assert!(matches!(
            FrameHeader::decode(&raw),
            Err(BrokerError::Protocol(_))
        ));

        let mut big = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: msg_type::PING,
            flags: 0,
            payload_len: MAX_CONTROL_PAYLOAD_LEN + 1,
            correlation_id: 1,
        }
        .encode();
        big[0..4].copy_from_slice(&BROKER_MAGIC);
        assert!(matches!(
            FrameHeader::decode(&big),
            Err(BrokerError::Protocol(_))
        ));
    }

    #[test]
    fn map_transient_scatter_validates_version_and_run_bounds() {
        let req = Request::MapTransientScatter {
            prot: 3,
            runs: vec![TransientScatterRun {
                fd: BrokerFd(1),
                offset: 0,
                len: 4096,
            }],
        };
        assert!(matches!(
            req.encode(MAP_TRANSIENT_SCATTER_MIN_VERSION - 1, 1),
            Err(BrokerError::Protocol(_))
        ));

        let empty = Request::MapTransientScatter {
            prot: 3,
            runs: Vec::new(),
        };
        assert!(matches!(
            empty.encode(PROTOCOL_VERSION, 1),
            Err(BrokerError::InvalidArgument(_))
        ));

        let too_many = Request::MapTransientScatter {
            prot: 3,
            runs: vec![
                TransientScatterRun {
                    fd: BrokerFd(1),
                    offset: 0,
                    len: 4096,
                };
                MAX_TRANSIENT_SCATTER_RUNS + 1
            ],
        };
        assert!(matches!(
            too_many.encode(PROTOCOL_VERSION, 1),
            Err(BrokerError::InvalidArgument(_))
        ));
    }
}
