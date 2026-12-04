use std::net::Ipv4Addr;

use rvisor_protocol::{JobId, RequestId};

use super::replicated::ReplicatedAllocatorError;
use super::types::{
    AllocatorCommand, AllocatorError, AllocatorEvent, EgressBlock, IpDrainStatus, PoolId,
};

const CMD_WIRE_VERSION: u8 = 1;
/// A Raft entry `[REQUEST_WIRE_VERSION][request id: 16][command encoded at CMD_WIRE_VERSION]`.
pub(super) const REQUEST_WIRE_VERSION: u8 = 2;
pub(super) const REQUEST_HEADER_LEN: usize = 17;
const CMD_TAG_REGISTER_ADDRESS: u8 = 1;
const CMD_TAG_REGISTER_ADDRESSES: u8 = 2;
const CMD_TAG_ALLOCATE_INITIAL: u8 = 3;
const CMD_TAG_ALLOCATE_GROWTH: u8 = 4;
const CMD_TAG_ALLOCATE_CHUNK: u8 = 5;
const CMD_TAG_DETACH_BLOCK: u8 = 6;
const CMD_TAG_RELEASE_WORKER_CHUNK: u8 = 7;
const CMD_TAG_RELEASE_SANDBOX: u8 = 8;
const CMD_TAG_RELEASE_BLOCK: u8 = 9;
const CMD_TAG_REAP_EXPIRED_QUARANTINE: u8 = 10;
const CMD_TAG_BEGIN_IP_DRAIN: u8 = 11;
const CMD_TAG_RETIRE_DRAINED_IP: u8 = 12;

const POOL_TAG_SHARED: u8 = 0;
const POOL_TAG_TENANT: u8 = 1;

pub(super) const SLOT_TAG_FREE: u8 = 0;
pub(super) const SLOT_TAG_ASSIGNED: u8 = 1;
pub(super) const SLOT_TAG_QUARANTINED: u8 = 2;
pub(super) const SLOT_TAG_LEASED_CHUNK: u8 = 3;

const REPLY_OK: u8 = 0;
const REPLY_ERR: u8 = 1;
const REPLY_CODEC_ERR: u8 = 2;

const EV_TAG_ADDRESS_REGISTERED: u8 = 1;
const EV_TAG_ADDRESSES_REGISTERED: u8 = 2;
const EV_TAG_BLOCK_ALLOCATED: u8 = 3;
const EV_TAG_CHUNK_ALLOCATED: u8 = 4;
const EV_TAG_BLOCK_DETACHED: u8 = 5;
const EV_TAG_BLOCKS_RELEASED: u8 = 6;
const EV_TAG_QUARANTINE_REAPED: u8 = 7;
const EV_TAG_IP_DRAIN_STARTED: u8 = 8;
const EV_TAG_IP_RETIRED: u8 = 9;

const ERR_TAG_ADDRESS_ALREADY_REGISTERED: u8 = 1;
const ERR_TAG_POOL_NOT_FOUND: u8 = 2;
const ERR_TAG_POOL_EXHAUSTED: u8 = 3;
const ERR_TAG_BLOCK_NOT_FOUND: u8 = 4;
const ERR_TAG_BLOCK_NOT_ASSIGNED: u8 = 5;
const ERR_TAG_BLOCK_NOT_IN_WORKER_CHUNK: u8 = 6;
const ERR_TAG_INVALID_CONFIG: u8 = 7;
const ERR_TAG_REQUEST_ID_REUSED: u8 = 8;
const ERR_TAG_IP_NOT_REGISTERED: u8 = 9;
const ERR_TAG_IP_NOT_DRAINED: u8 = 10;

pub(super) const SNAP_MAGIC: [u8; 4] = *b"RVPB";
pub(super) const SNAP_VERSION: u16 = 3;
pub(super) const SNAP_HEADER_LEN: usize = 16;

impl AllocatorCommand {
    /// Encode the Raft entry for `self` at `now_ms` tagged with `request_id`: once the entry
    /// commits, re-proposing the same command with the same id (at any `now_ms`) returns the
    /// original reply instead of applying again; the same id on a different command gets
    /// [`AllocatorError::RequestIdReused`].
    ///
    /// Replicas older than this format decode such an entry as a codec error and skip it, so
    /// every replica must run a binary that reads it before the first one is proposed.
    pub fn encode_request(&self, now_ms: u64, request_id: RequestId) -> Result<Vec<u8>, String> {
        let cmd = self.encode(now_ms)?;
        let mut out = Vec::with_capacity(REQUEST_HEADER_LEN + cmd.len());
        out.push(REQUEST_WIRE_VERSION);
        out.extend_from_slice(&request_id);
        out.extend_from_slice(&cmd);
        Ok(out)
    }

    /// Encode `(now_ms, self)` into a compact, deterministic little-endian binary Raft entry payload.
    pub fn encode(&self, now_ms: u64) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(48);
        out.push(CMD_WIRE_VERSION);
        out.extend_from_slice(&now_ms.to_le_bytes());
        match self {
            Self::RegisterAddress {
                pool,
                ip,
                region_id,
            } => {
                out.push(CMD_TAG_REGISTER_ADDRESS);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&region_id.to_le_bytes());
            }
            Self::RegisterAddresses {
                pool,
                ips,
                region_id,
            } => {
                let count = u32::try_from(ips.len())
                    .map_err(|_| "RegisterAddresses ip count exceeds u32::MAX".to_owned())?;
                out.push(CMD_TAG_REGISTER_ADDRESSES);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&region_id.to_le_bytes());
                out.extend_from_slice(&count.to_le_bytes());
                for ip in ips {
                    out.extend_from_slice(&ip.octets());
                }
            }
            Self::AllocateInitial { pool, job_id } => {
                out.push(CMD_TAG_ALLOCATE_INITIAL);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&job_id.to_le_bytes());
            }
            Self::AllocateGrowth { pool, job_id } => {
                out.push(CMD_TAG_ALLOCATE_GROWTH);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&job_id.to_le_bytes());
            }
            Self::AllocateChunk {
                worker_id,
                pool,
                chunk_size,
            } => {
                out.push(CMD_TAG_ALLOCATE_CHUNK);
                out.extend_from_slice(&worker_id.to_le_bytes());
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&chunk_size.to_le_bytes());
            }
            Self::DetachBlock {
                job_id,
                ip,
                block_index,
                worker_id,
            } => {
                out.push(CMD_TAG_DETACH_BLOCK);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&block_index.to_le_bytes());
                out.extend_from_slice(&worker_id.to_le_bytes());
            }
            Self::ReleaseWorkerChunk {
                worker_id,
                pool,
                chunk_blocks,
                was_used,
            } => {
                let count = u32::try_from(chunk_blocks.len())
                    .map_err(|_| "ReleaseWorkerChunk block count exceeds u32::MAX".to_owned())?;
                out.push(CMD_TAG_RELEASE_WORKER_CHUNK);
                out.extend_from_slice(&worker_id.to_le_bytes());
                encode_pool_id(*pool, &mut out);
                out.push(u8::from(*was_used));
                out.extend_from_slice(&count.to_le_bytes());
                for &(ip, idx) in chunk_blocks {
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
            }
            Self::ReleaseSandbox { job_id, was_used } => {
                out.push(CMD_TAG_RELEASE_SANDBOX);
                out.extend_from_slice(&job_id.to_le_bytes());
                out.push(u8::from(*was_used));
            }
            Self::ReleaseBlock {
                ip,
                block_index,
                was_used,
            } => {
                out.push(CMD_TAG_RELEASE_BLOCK);
                out.extend_from_slice(&ip.octets());
                out.extend_from_slice(&block_index.to_le_bytes());
                out.push(u8::from(*was_used));
            }
            Self::ReapExpiredQuarantine => {
                out.push(CMD_TAG_REAP_EXPIRED_QUARANTINE);
            }
            Self::BeginIpDrain { pool, public_ip } => {
                out.push(CMD_TAG_BEGIN_IP_DRAIN);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&public_ip.octets());
            }
            Self::RetireDrainedIp { pool, public_ip } => {
                out.push(CMD_TAG_RETIRE_DRAINED_IP);
                encode_pool_id(*pool, &mut out);
                out.extend_from_slice(&public_ip.octets());
            }
        }
        Ok(out)
    }

    /// Decode `(now_ms, AllocatorCommand)` from bytes produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<(u64, Self), String> {
        let mut r = BinReader::new(bytes);
        let ver = r.read_u8()?;
        if ver != CMD_WIRE_VERSION {
            return Err(format!("unsupported allocator command wire version: {ver}"));
        }
        let now_ms = r.read_u64()?;
        let cmd = match r.read_u8()? {
            CMD_TAG_REGISTER_ADDRESS => {
                let pool = r.read_pool_id()?;
                let ip = r.read_ipv4()?;
                let region_id = r.read_u16()?;
                Self::RegisterAddress {
                    pool,
                    ip,
                    region_id,
                }
            }
            CMD_TAG_REGISTER_ADDRESSES => {
                let pool = r.read_pool_id()?;
                let region_id = r.read_u16()?;
                let count = r.read_u32()? as usize;
                if count > r.remaining() / 4 {
                    return Err("RegisterAddresses count exceeds remaining bytes".into());
                }
                let mut ips = Vec::with_capacity(count);
                for _ in 0..count {
                    ips.push(r.read_ipv4()?);
                }
                Self::RegisterAddresses {
                    pool,
                    ips,
                    region_id,
                }
            }
            CMD_TAG_ALLOCATE_INITIAL => {
                let pool = r.read_pool_id()?;
                let job_id = r.read_job_id()?;
                Self::AllocateInitial { pool, job_id }
            }
            CMD_TAG_ALLOCATE_GROWTH => {
                let pool = r.read_pool_id()?;
                let job_id = r.read_job_id()?;
                Self::AllocateGrowth { pool, job_id }
            }
            CMD_TAG_ALLOCATE_CHUNK => {
                let worker_id = r.read_u64()?;
                let pool = r.read_pool_id()?;
                let chunk_size = r.read_u16()?;
                Self::AllocateChunk {
                    worker_id,
                    pool,
                    chunk_size,
                }
            }
            CMD_TAG_DETACH_BLOCK => {
                let job_id = r.read_job_id()?;
                let ip = r.read_ipv4()?;
                let block_index = r.read_u16()?;
                let worker_id = r.read_u64()?;
                Self::DetachBlock {
                    job_id,
                    ip,
                    block_index,
                    worker_id,
                }
            }
            CMD_TAG_RELEASE_WORKER_CHUNK => {
                let worker_id = r.read_u64()?;
                let pool = r.read_pool_id()?;
                let was_used = r.read_bool()?;
                let count = r.read_u32()? as usize;
                if count > r.remaining() / 6 {
                    return Err("ReleaseWorkerChunk count exceeds remaining bytes".into());
                }
                let mut chunk_blocks = Vec::with_capacity(count);
                for _ in 0..count {
                    let ip = r.read_ipv4()?;
                    let idx = r.read_u16()?;
                    chunk_blocks.push((ip, idx));
                }
                Self::ReleaseWorkerChunk {
                    worker_id,
                    pool,
                    chunk_blocks,
                    was_used,
                }
            }
            CMD_TAG_RELEASE_SANDBOX => {
                let job_id = r.read_job_id()?;
                let was_used = r.read_bool()?;
                Self::ReleaseSandbox { job_id, was_used }
            }
            CMD_TAG_RELEASE_BLOCK => {
                let ip = r.read_ipv4()?;
                let block_index = r.read_u16()?;
                let was_used = r.read_bool()?;
                Self::ReleaseBlock {
                    ip,
                    block_index,
                    was_used,
                }
            }
            CMD_TAG_REAP_EXPIRED_QUARANTINE => Self::ReapExpiredQuarantine,
            CMD_TAG_BEGIN_IP_DRAIN => {
                let pool = r.read_pool_id()?;
                let public_ip = r.read_ipv4()?;
                Self::BeginIpDrain { pool, public_ip }
            }
            CMD_TAG_RETIRE_DRAINED_IP => {
                let pool = r.read_pool_id()?;
                let public_ip = r.read_ipv4()?;
                Self::RetireDrainedIp { pool, public_ip }
            }
            other => return Err(format!("unknown allocator command tag: {other}")),
        };
        r.finish()?;
        Ok((now_ms, cmd))
    }
}

pub(super) fn encode_pool_id(pool: PoolId, out: &mut Vec<u8>) {
    match pool {
        PoolId::Shared => out.push(POOL_TAG_SHARED),
        PoolId::Tenant(tid) => {
            out.push(POOL_TAG_TENANT);
            out.extend_from_slice(&tid.to_le_bytes());
        }
    }
}

fn encode_egress_block(b: &EgressBlock, out: &mut Vec<u8>) {
    out.extend_from_slice(&b.public_ip.octets());
    out.extend_from_slice(&b.block_index.to_le_bytes());
    out.extend_from_slice(&b.port_start.to_le_bytes());
    out.extend_from_slice(&b.port_count.to_le_bytes());
    out.extend_from_slice(&b.region_id.to_le_bytes());
    encode_pool_id(b.pool, out);
}

pub(super) fn encode_apply_reply(res: Result<AllocatorEvent, AllocatorError>) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    match res {
        Ok(ev) => {
            out.push(REPLY_OK);
            match ev {
                AllocatorEvent::AddressRegistered {
                    pool,
                    ip,
                    blocks_added,
                } => {
                    out.push(EV_TAG_ADDRESS_REGISTERED);
                    encode_pool_id(pool, &mut out);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&(blocks_added as u64).to_le_bytes());
                }
                AllocatorEvent::AddressesRegistered {
                    pool,
                    ips_added,
                    blocks_added,
                } => {
                    out.push(EV_TAG_ADDRESSES_REGISTERED);
                    encode_pool_id(pool, &mut out);
                    out.extend_from_slice(&(ips_added as u64).to_le_bytes());
                    out.extend_from_slice(&(blocks_added as u64).to_le_bytes());
                }
                AllocatorEvent::BlockAllocated(block) => {
                    out.push(EV_TAG_BLOCK_ALLOCATED);
                    encode_egress_block(&block, &mut out);
                }
                AllocatorEvent::ChunkAllocated { worker_id, blocks } => {
                    out.push(EV_TAG_CHUNK_ALLOCATED);
                    out.extend_from_slice(&worker_id.to_le_bytes());
                    out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
                    for b in &blocks {
                        encode_egress_block(b, &mut out);
                    }
                }
                AllocatorEvent::BlockDetached {
                    job_id,
                    worker_id,
                    block,
                } => {
                    out.push(EV_TAG_BLOCK_DETACHED);
                    out.extend_from_slice(&job_id.to_le_bytes());
                    out.extend_from_slice(&worker_id.to_le_bytes());
                    encode_egress_block(&block, &mut out);
                }
                AllocatorEvent::BlocksReleased {
                    released,
                    quarantined,
                } => {
                    out.push(EV_TAG_BLOCKS_RELEASED);
                    out.push(u8::from(quarantined));
                    out.extend_from_slice(&(released.len() as u32).to_le_bytes());
                    for b in &released {
                        encode_egress_block(b, &mut out);
                    }
                }
                AllocatorEvent::QuarantineReaped { reclaimed_blocks } => {
                    out.push(EV_TAG_QUARANTINE_REAPED);
                    out.extend_from_slice(&(reclaimed_blocks as u64).to_le_bytes());
                }
                AllocatorEvent::IpDrainStarted(status) => {
                    out.push(EV_TAG_IP_DRAIN_STARTED);
                    out.extend_from_slice(&status.public_ip.octets());
                    out.push(u8::from(status.registered));
                    out.push(u8::from(status.draining));
                    out.extend_from_slice(&(status.active_blocks as u64).to_le_bytes());
                    out.extend_from_slice(&(status.quarantined_blocks as u64).to_le_bytes());
                }
                AllocatorEvent::IpRetired { pool, public_ip } => {
                    out.push(EV_TAG_IP_RETIRED);
                    encode_pool_id(pool, &mut out);
                    out.extend_from_slice(&public_ip.octets());
                }
            }
        }
        Err(err) => {
            out.push(REPLY_ERR);
            match err {
                AllocatorError::AddressAlreadyRegistered(ip) => {
                    out.push(ERR_TAG_ADDRESS_ALREADY_REGISTERED);
                    out.extend_from_slice(&ip.octets());
                }
                AllocatorError::PoolNotFound(pool) => {
                    out.push(ERR_TAG_POOL_NOT_FOUND);
                    encode_pool_id(pool, &mut out);
                }
                AllocatorError::PoolExhausted(pool) => {
                    out.push(ERR_TAG_POOL_EXHAUSTED);
                    encode_pool_id(pool, &mut out);
                }
                AllocatorError::BlockNotFound(ip, idx) => {
                    out.push(ERR_TAG_BLOCK_NOT_FOUND);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
                AllocatorError::BlockNotAssigned(ip, idx) => {
                    out.push(ERR_TAG_BLOCK_NOT_ASSIGNED);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&idx.to_le_bytes());
                }
                AllocatorError::BlockNotInWorkerChunk {
                    ip,
                    block_index,
                    expected_worker_id,
                } => {
                    out.push(ERR_TAG_BLOCK_NOT_IN_WORKER_CHUNK);
                    out.extend_from_slice(&ip.octets());
                    out.extend_from_slice(&block_index.to_le_bytes());
                    out.extend_from_slice(&expected_worker_id.to_le_bytes());
                }
                AllocatorError::InvalidConfig => {
                    out.push(ERR_TAG_INVALID_CONFIG);
                }
                AllocatorError::RequestIdReused => {
                    out.push(ERR_TAG_REQUEST_ID_REUSED);
                }
                AllocatorError::IpNotRegistered(ip) => {
                    out.push(ERR_TAG_IP_NOT_REGISTERED);
                    out.extend_from_slice(&ip.octets());
                }
                AllocatorError::IpNotDrained {
                    public_ip,
                    active_blocks,
                    quarantined_blocks,
                } => {
                    out.push(ERR_TAG_IP_NOT_DRAINED);
                    out.extend_from_slice(&public_ip.octets());
                    out.extend_from_slice(&(active_blocks as u64).to_le_bytes());
                    out.extend_from_slice(&(quarantined_blocks as u64).to_le_bytes());
                }
            }
        }
    }
    out
}

pub(super) fn encode_codec_err_reply(msg: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + msg.len());
    out.push(REPLY_CODEC_ERR);
    let len = u16::try_from(msg.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&msg.as_bytes()[..usize::from(len)]);
    out
}

pub(super) fn decode_apply_reply(bytes: &[u8]) -> Result<AllocatorEvent, ReplicatedAllocatorError> {
    let mut r = BinReader::new(bytes);
    let status = r.read_u8().map_err(ReplicatedAllocatorError::Codec)?;
    match status {
        REPLY_OK => {
            let ev_tag = r.read_u8().map_err(ReplicatedAllocatorError::Codec)?;
            let ev = match ev_tag {
                EV_TAG_ADDRESS_REGISTERED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let blocks_added =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::AddressRegistered {
                        pool,
                        ip,
                        blocks_added,
                    }
                }
                EV_TAG_ADDRESSES_REGISTERED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let ips_added = r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    let blocks_added =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::AddressesRegistered {
                        pool,
                        ips_added,
                        blocks_added,
                    }
                }
                EV_TAG_BLOCK_ALLOCATED => {
                    let block = r
                        .read_egress_block()
                        .map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorEvent::BlockAllocated(block)
                }
                EV_TAG_CHUNK_ALLOCATED => {
                    let worker_id = r.read_u64().map_err(ReplicatedAllocatorError::Codec)?;
                    let count = r.read_u32().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    if count > r.remaining() / 13 {
                        return Err(ReplicatedAllocatorError::Codec(
                            "ChunkAllocated block count exceeds reply length".into(),
                        ));
                    }
                    let mut blocks = Vec::with_capacity(count);
                    for _ in 0..count {
                        blocks.push(
                            r.read_egress_block()
                                .map_err(ReplicatedAllocatorError::Codec)?,
                        );
                    }
                    AllocatorEvent::ChunkAllocated { worker_id, blocks }
                }
                EV_TAG_BLOCK_DETACHED => {
                    let job_id = r.read_job_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let worker_id = r.read_u64().map_err(ReplicatedAllocatorError::Codec)?;
                    let block = r
                        .read_egress_block()
                        .map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorEvent::BlockDetached {
                        job_id,
                        worker_id,
                        block,
                    }
                }
                EV_TAG_BLOCKS_RELEASED => {
                    let quarantined = r.read_bool().map_err(ReplicatedAllocatorError::Codec)?;
                    let count = r.read_u32().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    if count > r.remaining() / 13 {
                        return Err(ReplicatedAllocatorError::Codec(
                            "BlocksReleased count exceeds reply length".into(),
                        ));
                    }
                    let mut released = Vec::with_capacity(count);
                    for _ in 0..count {
                        released.push(
                            r.read_egress_block()
                                .map_err(ReplicatedAllocatorError::Codec)?,
                        );
                    }
                    AllocatorEvent::BlocksReleased {
                        released,
                        quarantined,
                    }
                }
                EV_TAG_QUARANTINE_REAPED => {
                    let reclaimed_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::QuarantineReaped { reclaimed_blocks }
                }
                EV_TAG_IP_DRAIN_STARTED => {
                    let public_ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let registered = r.read_bool().map_err(ReplicatedAllocatorError::Codec)?;
                    let draining = r.read_bool().map_err(ReplicatedAllocatorError::Codec)?;
                    let active_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    let quarantined_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorEvent::IpDrainStarted(IpDrainStatus {
                        public_ip,
                        registered,
                        draining,
                        active_blocks,
                        quarantined_blocks,
                    })
                }
                EV_TAG_IP_RETIRED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    let public_ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorEvent::IpRetired { pool, public_ip }
                }
                other => {
                    return Err(ReplicatedAllocatorError::Codec(format!(
                        "unknown allocator event tag: {other}"
                    )));
                }
            };
            r.finish().map_err(ReplicatedAllocatorError::Codec)?;
            Ok(ev)
        }
        REPLY_ERR => {
            let err_tag = r.read_u8().map_err(ReplicatedAllocatorError::Codec)?;
            let err = match err_tag {
                ERR_TAG_ADDRESS_ALREADY_REGISTERED => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::AddressAlreadyRegistered(ip)
                }
                ERR_TAG_POOL_NOT_FOUND => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::PoolNotFound(pool)
                }
                ERR_TAG_POOL_EXHAUSTED => {
                    let pool = r.read_pool_id().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::PoolExhausted(pool)
                }
                ERR_TAG_BLOCK_NOT_FOUND => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let idx = r.read_u16().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::BlockNotFound(ip, idx)
                }
                ERR_TAG_BLOCK_NOT_ASSIGNED => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let idx = r.read_u16().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::BlockNotAssigned(ip, idx)
                }
                ERR_TAG_BLOCK_NOT_IN_WORKER_CHUNK => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let block_index = r.read_u16().map_err(ReplicatedAllocatorError::Codec)?;
                    let expected_worker_id =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::BlockNotInWorkerChunk {
                        ip,
                        block_index,
                        expected_worker_id,
                    }
                }
                ERR_TAG_INVALID_CONFIG => AllocatorError::InvalidConfig,
                ERR_TAG_REQUEST_ID_REUSED => AllocatorError::RequestIdReused,
                ERR_TAG_IP_NOT_REGISTERED => {
                    let ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    AllocatorError::IpNotRegistered(ip)
                }
                ERR_TAG_IP_NOT_DRAINED => {
                    let public_ip = r.read_ipv4().map_err(ReplicatedAllocatorError::Codec)?;
                    let active_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    let quarantined_blocks =
                        r.read_u64().map_err(ReplicatedAllocatorError::Codec)? as usize;
                    AllocatorError::IpNotDrained {
                        public_ip,
                        active_blocks,
                        quarantined_blocks,
                    }
                }
                other => {
                    return Err(ReplicatedAllocatorError::Codec(format!(
                        "unknown allocator error tag: {other}"
                    )));
                }
            };
            r.finish().map_err(ReplicatedAllocatorError::Codec)?;
            Err(ReplicatedAllocatorError::Allocator(err))
        }
        REPLY_CODEC_ERR => {
            let len = usize::from(r.read_u16().map_err(ReplicatedAllocatorError::Codec)?);
            let slice = r.read_slice(len).map_err(ReplicatedAllocatorError::Codec)?;
            let msg = String::from_utf8_lossy(slice).into_owned();
            Err(ReplicatedAllocatorError::Codec(msg))
        }
        other => Err(ReplicatedAllocatorError::Codec(format!(
            "unknown allocator reply status: {other}"
        ))),
    }
}

pub(super) struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(super) fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub(super) fn read_slice(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "binary reader offset overflow".to_owned())?;
        if end > self.buf.len() {
            return Err(format!(
                "truncated binary payload: need {len} bytes at offset {}, only {} remain",
                self.pos,
                self.remaining()
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let slice = self.read_slice(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    pub(super) fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_bool(&mut self) -> Result<bool, String> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(format!("invalid boolean byte: {other}")),
        }
    }

    pub(super) fn read_u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    pub(super) fn read_u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    pub(super) fn read_u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    pub(super) fn read_ipv4(&mut self) -> Result<Ipv4Addr, String> {
        Ok(Ipv4Addr::from(self.read_array::<4>()?))
    }

    pub(super) fn read_job_id(&mut self) -> Result<JobId, String> {
        Ok(JobId::from_le_bytes(self.read_array::<10>()?))
    }

    pub(super) fn read_pool_id(&mut self) -> Result<PoolId, String> {
        match self.read_u8()? {
            POOL_TAG_SHARED => Ok(PoolId::Shared),
            POOL_TAG_TENANT => Ok(PoolId::Tenant(self.read_u64()?)),
            other => Err(format!("unknown PoolId tag: {other}")),
        }
    }

    pub(super) fn read_egress_block(&mut self) -> Result<EgressBlock, String> {
        let public_ip = self.read_ipv4()?;
        let block_index = self.read_u16()?;
        let port_start = self.read_u16()?;
        let port_count = self.read_u16()?;
        let region_id = self.read_u16()?;
        let pool = self.read_pool_id()?;
        Ok(EgressBlock {
            public_ip,
            block_index,
            port_start,
            port_count,
            region_id,
            pool,
        })
    }

    pub(super) fn finish(&self) -> Result<(), String> {
        if self.pos != self.buf.len() {
            return Err(format!(
                "trailing {} unexpected bytes in binary payload",
                self.buf.len() - self.pos
            ));
        }
        Ok(())
    }
}

/// Pure-Rust IEEE 802.3 CRC-32 checksum used to protect `RVPB` snapshots.
pub(super) fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}
