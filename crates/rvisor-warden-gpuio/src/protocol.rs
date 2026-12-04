//! Fixed-layout, little-endian, versioned wire protocol for `rvisor-warden-gpuio`.
//!
//! The broker contains zero driver ABI knowledge. Every control message uses an
//! explicit little-endian binary encoding with a fixed 24-byte header carrying
//! [`PROTOCOL_VERSION`] and strict payload bounds checks.

use rvisor_common::bin::{BinError, BinReader, BinWriter};
use rvisor_protocol::JobId;

use crate::error::{BrokerError, BrokerErrorCode, Result};

/// Wire magic bytes framing broker control messages (`"RVGI"`).
pub const BROKER_MAGIC: [u8; 4] = *b"RVGI";

/// Broker wire protocol version. Any other version is rejected.
pub const PROTOCOL_VERSION: u16 = 6;

/// Maximum number of extent runs accepted in a single `MapTransientScatter` request.
pub const MAX_TRANSIENT_SCATTER_RUNS: usize = 256;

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
    pub fn encode(&self, correlation_id: u64) -> Result<(FrameHeader, Vec<u8>)> {
        let mut buf = BinWriter::new();
        let mut flags = 0u32;
        let mtype = match self {
            Self::Attach { role } => {
                buf.put_u8(*role as u8);
                buf.put_u8(0); // reserved
                msg_type::ATTACH
            }
            Self::CommitActive => msg_type::COMMIT_ACTIVE,
            Self::Detach => msg_type::DETACH,
            Self::Ping { nonce } => {
                buf.put_u64(*nonce);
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
                buf.put_u32(*open_flags);
                buf.put_str_u32(path).map_err(bin_err)?;
                msg_type::OPEN_DEVICE
            }
            Self::CloseFd { fd } => {
                buf.put_u32(fd.0);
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
                buf.put_u32(fd.0);
                buf.put_u32(*ioctl_flags);
                buf.put_u64(*request);
                buf.put_u64(*arena_offset);
                buf.put_u32(*arena_len);
                for p in patches {
                    buf.put_u32(p.word0);
                    buf.put_u32(p.word1);
                }
                msg_type::IOCTL
            }
            Self::ImportFd { flags: imp_flags } => {
                flags |= FLAG_HAS_ONE_FD;
                buf.put_u32(*imp_flags);
                msg_type::IMPORT_FD
            }
            Self::ExportFd { fd } => {
                buf.put_u32(fd.0);
                msg_type::EXPORT_FD
            }
            Self::MapTransient {
                fd,
                offset,
                len,
                prot,
            } => {
                buf.put_u32(fd.0);
                buf.put_u32(*prot);
                buf.put_u64(*offset);
                buf.put_u64(*len);
                msg_type::MAP_TRANSIENT
            }
            Self::MapTransientScatter { prot, runs } => {
                if runs.is_empty() || runs.len() > MAX_TRANSIENT_SCATTER_RUNS {
                    return Err(BrokerError::InvalidArgument(format!(
                        "MapTransientScatter run count {} outside 1..={MAX_TRANSIENT_SCATTER_RUNS}",
                        runs.len()
                    )));
                }
                buf.put_u32(*prot);
                buf.put_u32(runs.len() as u32);
                for run in runs {
                    buf.put_u32(run.fd.0);
                    buf.put_u64(run.offset);
                    buf.put_u64(run.len);
                }
                msg_type::MAP_TRANSIENT_SCATTER
            }
            Self::UnmapTransient { mapping_id } => {
                buf.put_u64(mapping_id.0);
                msg_type::UNMAP_TRANSIENT
            }
            Self::ArmPoll { fd, events } => {
                buf.put_u32(fd.0);
                buf.put_u32(*events);
                msg_type::ARM_POLL
            }
            Self::TakePollLatch { fd } => {
                buf.put_u32(fd.0);
                msg_type::TAKE_POLL_LATCH
            }
            Self::PollNotifier => msg_type::POLL_NOTIFIER,
        };

        let payload = buf.into_vec();
        let payload_len = u32::try_from(payload.len())
            .map_err(|_| BrokerError::Protocol("request payload overflow".into()))?;
        if payload_len > MAX_CONTROL_PAYLOAD_LEN {
            return Err(BrokerError::Protocol(format!(
                "request payload length {payload_len} exceeds max {MAX_CONTROL_PAYLOAD_LEN}"
            )));
        }
        let header = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: mtype,
            flags,
            payload_len,
            correlation_id,
        };
        Ok((header, payload))
    }

    /// Decodes a request from its [`FrameHeader`] and payload bytes.
    pub fn decode(header: &FrameHeader, payload: &[u8]) -> Result<Self> {
        if header.version != PROTOCOL_VERSION {
            return Err(BrokerError::UnsupportedVersion {
                found: header.version,
                expected: PROTOCOL_VERSION,
            });
        }
        let header_fds = header.expected_fds()?;
        let required_fds = usize::from(header.msg_type == msg_type::IMPORT_FD);
        if header_fds != required_fds {
            return Err(BrokerError::Protocol(format!(
                "request msg_type {} expects {required_fds} fd(s), header declared {header_fds}",
                header.msg_type
            )));
        }
        let mut cur = BinReader::new(payload);
        let req = match header.msg_type {
            msg_type::ATTACH => {
                let role_raw = cur.get_u8().map_err(bin_err)?;
                let reserved = cur.get_u8().map_err(bin_err)?;
                if reserved != 0 {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved byte in Attach".into(),
                    ));
                }
                let role = AttachRole::from_u8(role_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("invalid AttachRole discriminant {role_raw}"))
                })?;
                Self::Attach { role }
            }
            msg_type::COMMIT_ACTIVE => Self::CommitActive,
            msg_type::DETACH => Self::Detach,
            msg_type::PING => Self::Ping {
                nonce: cur.get_u64().map_err(bin_err)?,
            },
            msg_type::GET_STATE => Self::GetState,
            msg_type::OPEN_DEVICE => {
                let flags = cur.get_u32().map_err(bin_err)?;
                let path = cur
                    .get_str_u32(MAX_DEVICE_PATH_LEN)
                    .map_err(bin_err)?
                    .to_owned();
                Self::OpenDevice { path, flags }
            }
            msg_type::CLOSE_FD => Self::CloseFd {
                fd: BrokerFd(cur.get_u32().map_err(bin_err)?),
            },
            msg_type::IOCTL => {
                let fd = BrokerFd(cur.get_u32().map_err(bin_err)?);
                let flags = cur.get_u32().map_err(bin_err)?;
                let request = cur.get_u64().map_err(bin_err)?;
                let arena_offset = cur.get_u64().map_err(bin_err)?;
                let arena_len = cur.get_u32().map_err(bin_err)?;
                let mut patches = [IoctlPatch::NONE; MAX_IOCTL_PATCHES];
                for p in &mut patches {
                    p.word0 = cur.get_u32().map_err(bin_err)?;
                    p.word1 = cur.get_u32().map_err(bin_err)?;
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
                flags: cur.get_u32().map_err(bin_err)?,
            },
            msg_type::EXPORT_FD => Self::ExportFd {
                fd: BrokerFd(cur.get_u32().map_err(bin_err)?),
            },
            msg_type::MAP_TRANSIENT => {
                let fd = BrokerFd(cur.get_u32().map_err(bin_err)?);
                let prot = cur.get_u32().map_err(bin_err)?;
                let offset = cur.get_u64().map_err(bin_err)?;
                let len = cur.get_u64().map_err(bin_err)?;
                Self::MapTransient {
                    fd,
                    offset,
                    len,
                    prot,
                }
            }
            msg_type::MAP_TRANSIENT_SCATTER => {
                let prot = cur.get_u32().map_err(bin_err)?;
                let count = cur.get_u32().map_err(bin_err)? as usize;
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
                    let fd = BrokerFd(cur.get_u32().map_err(bin_err)?);
                    let offset = cur.get_u64().map_err(bin_err)?;
                    let len = cur.get_u64().map_err(bin_err)?;
                    runs.push(TransientScatterRun { fd, offset, len });
                }
                Self::MapTransientScatter { prot, runs }
            }
            msg_type::UNMAP_TRANSIENT => Self::UnmapTransient {
                mapping_id: TransientMappingId(cur.get_u64().map_err(bin_err)?),
            },
            msg_type::ARM_POLL => Self::ArmPoll {
                fd: BrokerFd(cur.get_u32().map_err(bin_err)?),
                events: cur.get_u32().map_err(bin_err)?,
            },
            msg_type::TAKE_POLL_LATCH => Self::TakePollLatch {
                fd: BrokerFd(cur.get_u32().map_err(bin_err)?),
            },
            msg_type::POLL_NOTIFIER => Self::PollNotifier,
            other => {
                return Err(BrokerError::Protocol(format!(
                    "unknown request msg_type {other}"
                )));
            }
        };
        cur.finish_exact().map_err(bin_err)?;
        Ok(req)
    }
}

impl Response {
    /// Encodes this response into `(FrameHeader, payload)` with the specified attached FD count.
    pub fn encode(&self, correlation_id: u64, fd_count: usize) -> Result<(FrameHeader, Vec<u8>)> {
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
        let mut buf = BinWriter::new();
        let mtype = match self {
            Self::Ok => msg_type::OK,
            Self::Error {
                code,
                errno,
                detail,
            } => {
                buf.put_u32(*code as u32);
                buf.put_i32(*errno);
                buf.put_str_u32(detail).map_err(bin_err)?;
                msg_type::ERROR
            }
            Self::Attach(r) => {
                buf.put_u8(r.role as u8);
                buf.put_bool(r.has_ring);
                buf.put_bytes(&[0u8; 2]);
                buf.put_u32(r.max_ioctl_param_len);
                buf.put_u64(r.epoch);
                buf.put_u64(r.arena_base);
                buf.put_u64(r.arena_size);
                msg_type::ATTACH_REPLY
            }
            Self::Commit(c) => {
                buf.put_u64(c.epoch);
                buf.put_bool(c.has_ring);
                buf.put_bytes(&[0u8; 3]);
                msg_type::COMMIT_REPLY
            }
            Self::Pong { nonce, epoch } => {
                buf.put_u64(*nonce);
                buf.put_u64(*epoch);
                msg_type::PONG
            }
            Self::State(s) => {
                buf.put_u16(s.protocol_version);
                buf.put_u8(s.your_role as u8);
                let role_bits = u8::from(s.has_active) | (u8::from(s.has_standby) << 1);
                buf.put_u8(role_bits);
                buf.put_u32(s.max_ioctl_param_len);
                buf.put_bytes(&s.job_id.to_le_bytes());
                buf.put_bytes(&[0u8; 6]); // align following u64 fields
                buf.put_u64(s.epoch);
                buf.put_u64(s.arena_base);
                buf.put_u64(s.arena_size);
                buf.put_u32(s.worker_count);
                buf.put_u32(s.transient_mapping_count);
                let fd_count = u32::try_from(s.fds.len())
                    .map_err(|_| BrokerError::Protocol("fd table length overflow".into()))?;
                buf.put_u32(fd_count);
                for info in &s.fds {
                    buf.put_u32(info.fd.0);
                    buf.put_u8(info.kind as u8);
                    buf.put_bytes(&[0u8; 3]);
                    buf.put_u32(info.open_flags);
                    buf.put_u32(info.poll_armed_events);
                    buf.put_u32(info.poll_latched_events);
                }
                msg_type::STATE
            }
            Self::Fd(fd) => {
                buf.put_u32(fd.0);
                msg_type::FD_RESULT
            }
            Self::FdExported(fd) => {
                buf.put_u32(fd.0);
                msg_type::FD_EXPORTED
            }
            Self::Ioctl(res) => {
                buf.put_i32(res.ret);
                msg_type::IOCTL_RESULT
            }
            Self::TransientMapped(info) => {
                buf.put_u64(info.mapping_id.0);
                buf.put_u64(info.broker_va);
                buf.put_u64(info.len);
                msg_type::TRANSIENT_MAPPED
            }
            Self::PollLatched(latch) => {
                buf.put_u32(latch.events);
                buf.put_u32(0);
                buf.put_u64(latch.latch_count);
                msg_type::POLL_LATCHED
            }
            Self::PollNotifier => msg_type::POLL_NOTIFIER_FD,
        };

        let payload = buf.into_vec();
        let payload_len = u32::try_from(payload.len())
            .map_err(|_| BrokerError::Protocol("response payload overflow".into()))?;
        if payload_len > MAX_CONTROL_PAYLOAD_LEN {
            return Err(BrokerError::Protocol(format!(
                "response payload length {payload_len} exceeds max {MAX_CONTROL_PAYLOAD_LEN}"
            )));
        }
        let header = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: mtype,
            flags,
            payload_len,
            correlation_id,
        };
        Ok((header, payload))
    }

    /// Decodes a response from its [`FrameHeader`] and payload bytes.
    pub fn decode(header: &FrameHeader, payload: &[u8]) -> Result<Self> {
        if header.version != PROTOCOL_VERSION {
            return Err(BrokerError::UnsupportedVersion {
                found: header.version,
                expected: PROTOCOL_VERSION,
            });
        }
        let header_fds = header.expected_fds()?;
        let mut cur = BinReader::new(payload);
        let resp = match header.msg_type {
            msg_type::OK => Self::Ok,
            msg_type::ERROR => {
                let code_raw = cur.get_u32().map_err(bin_err)?;
                let code = BrokerErrorCode::from_u32(code_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("unknown BrokerErrorCode {code_raw}"))
                })?;
                let errno = cur.get_i32().map_err(bin_err)?;
                let detail = cur.get_str_u32(4096).map_err(bin_err)?.to_owned();
                Self::Error {
                    code,
                    errno,
                    detail,
                }
            }
            msg_type::ATTACH_REPLY => {
                let role_raw = cur.get_u8().map_err(bin_err)?;
                let role = WardenRole::from_u8(role_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("invalid WardenRole discriminant {role_raw}"))
                })?;
                let has_ring = cur.get_bool().map_err(bin_err)?;
                let pad = cur.get_exact::<2>().map_err(bin_err)?;
                if pad != [0, 0] {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved padding in AttachReply".into(),
                    ));
                }
                let max_ioctl_param_len = cur.get_u32().map_err(bin_err)?;
                let epoch = cur.get_u64().map_err(bin_err)?;
                let arena_base = cur.get_u64().map_err(bin_err)?;
                let arena_size = cur.get_u64().map_err(bin_err)?;
                Self::Attach(AttachReply {
                    epoch,
                    role,
                    arena_base,
                    arena_size,
                    max_ioctl_param_len,
                    has_ring,
                })
            }
            msg_type::COMMIT_REPLY => {
                let epoch = cur.get_u64().map_err(bin_err)?;
                let has_ring = cur.get_bool().map_err(bin_err)?;
                let pad = cur.get_exact::<3>().map_err(bin_err)?;
                if pad != [0, 0, 0] {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved padding in CommitReply".into(),
                    ));
                }
                Self::Commit(CommitReply { epoch, has_ring })
            }
            msg_type::PONG => Self::Pong {
                nonce: cur.get_u64().map_err(bin_err)?,
                epoch: cur.get_u64().map_err(bin_err)?,
            },
            msg_type::STATE => {
                let protocol_version = cur.get_u16().map_err(bin_err)?;
                let role_raw = cur.get_u8().map_err(bin_err)?;
                let your_role = WardenRole::from_u8(role_raw).ok_or_else(|| {
                    BrokerError::Protocol(format!("invalid WardenRole discriminant {role_raw}"))
                })?;
                let role_bits = cur.get_u8().map_err(bin_err)?;
                if (role_bits & !0b11) != 0 {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved bits in State role_bits".into(),
                    ));
                }
                let has_active = (role_bits & 1) != 0;
                let has_standby = (role_bits & 2) != 0;
                let max_ioctl_param_len = cur.get_u32().map_err(bin_err)?;
                let job_id =
                    JobId::from_le_bytes(cur.get_exact::<{ JobId::WIRE_LEN }>().map_err(bin_err)?);
                let pad = cur.get_exact::<6>().map_err(bin_err)?;
                if pad != [0u8; 6] {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved padding after job_id in State".into(),
                    ));
                }
                let epoch = cur.get_u64().map_err(bin_err)?;
                let arena_base = cur.get_u64().map_err(bin_err)?;
                let arena_size = cur.get_u64().map_err(bin_err)?;
                let worker_count = cur.get_u32().map_err(bin_err)?;
                let transient_mapping_count = cur.get_u32().map_err(bin_err)?;
                let fd_count = cur.get_u32().map_err(bin_err)? as usize;
                // Bound allocation by remaining bytes (each entry is 20 bytes).
                if fd_count > cur.remaining() / 20 {
                    return Err(BrokerError::Protocol(
                        "State fd_count exceeds remaining payload".into(),
                    ));
                }
                let mut fds = Vec::with_capacity(fd_count);
                for _ in 0..fd_count {
                    let fd = BrokerFd(cur.get_u32().map_err(bin_err)?);
                    let kind_raw = cur.get_u8().map_err(bin_err)?;
                    let kind = FdKind::from_u8(kind_raw).ok_or_else(|| {
                        BrokerError::Protocol(format!("invalid FdKind discriminant {kind_raw}"))
                    })?;
                    let pad = cur.get_exact::<3>().map_err(bin_err)?;
                    if pad != [0, 0, 0] {
                        return Err(BrokerError::Protocol(
                            "non-zero reserved padding in BrokerFdInfo".into(),
                        ));
                    }
                    let open_flags = cur.get_u32().map_err(bin_err)?;
                    let poll_armed_events = cur.get_u32().map_err(bin_err)?;
                    let poll_latched_events = cur.get_u32().map_err(bin_err)?;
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
            msg_type::FD_RESULT => Self::Fd(BrokerFd(cur.get_u32().map_err(bin_err)?)),
            msg_type::FD_EXPORTED => Self::FdExported(BrokerFd(cur.get_u32().map_err(bin_err)?)),
            msg_type::IOCTL_RESULT => Self::Ioctl(IoctlResult {
                ret: cur.get_i32().map_err(bin_err)?,
            }),
            msg_type::TRANSIENT_MAPPED => Self::TransientMapped(TransientMapInfo {
                mapping_id: TransientMappingId(cur.get_u64().map_err(bin_err)?),
                broker_va: cur.get_u64().map_err(bin_err)?,
                len: cur.get_u64().map_err(bin_err)?,
            }),
            msg_type::POLL_LATCHED => {
                let events = cur.get_u32().map_err(bin_err)?;
                let reserved = cur.get_u32().map_err(bin_err)?;
                if reserved != 0 {
                    return Err(BrokerError::Protocol(
                        "non-zero reserved field in PollLatched".into(),
                    ));
                }
                let latch_count = cur.get_u64().map_err(bin_err)?;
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
        cur.finish_exact().map_err(bin_err)?;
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

fn bin_err(e: BinError) -> BrokerError {
    BrokerError::Protocol(e.to_string())
}

#[cfg(test)]
#[path = "protocol_test.rs"]
mod tests;
