//! Versioned binary encoding and decoding for Vivid machine state.

#[cfg(test)]
mod tests;

use sha2::{Digest, Sha256};

use crate::agent_channel::AgentChannelConfig;
use crate::block::MIN_QUEUE_SIZE;
use crate::error::Error;
use crate::mem::GuestAddress;
use crate::mmio::MmioTransportState;
use crate::net::{MIN_NET_MTU, NET_QUEUE_MAX_SIZE};
use crate::queue::{MAX_QUEUE_SIZE, QueueState};
use crate::serial::Serial8250State;

pub(crate) const X86_64_MAGIC: &[u8; 8] = b"RVVMDX64";
pub(crate) const ARM64_MAGIC: &[u8; 8] = b"RVVMDA64";
const SNAPSHOT_VERSION: u32 = 4;
const HEADER_LEN: usize = 44;

const MAX_SNAPSHOT_TRANSPORTS: usize = 32;
const MAX_SNAPSHOT_QUEUES: usize = 2;
const QUEUE_ENCODED_BYTES: usize = 34;

/// Reads bytes 12..44 of a current Vivid snapshot header. Only a full decode verifies the digest.
pub fn snapshot_view_digest(header: &[u8]) -> Option<[u8; 32]> {
    let magic = header.get(..8)?;
    if (magic != X86_64_MAGIC && magic != ARM64_MAGIC)
        || header.get(8..12)? != SNAPSHOT_VERSION.to_le_bytes()
    {
        return None;
    }
    header.get(12..HEADER_LEN)?.try_into().ok()
}

pub(crate) fn view_digest(magic: &[u8; 8], view: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(magic)
        .chain_update(view)
        .finalize()
        .into()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DiskSnapshotConfig {
    pub sectors: u64,
    pub read_only: bool,
    pub queue_size: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NetSnapshotConfig {
    pub mac: [u8; 6],
    pub mtu: u16,
    pub queue_size: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MachineSnapshotConfig {
    pub ram_bytes: u64,
    pub vcpus: u8,
    pub console_output_capacity: usize,
    pub console_input_capacity: usize,
    pub console_input_queue_size: u16,
    pub root_disk: Option<DiskSnapshotConfig>,
    pub agent_channel: Option<AgentChannelConfig>,
    pub extra_disks: Vec<DiskSnapshotConfig>,
    /// Bytes of each mapped device's memory.
    pub mapped: Vec<u64>,
    pub net: Option<NetSnapshotConfig>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeviceSnapshotState {
    pub serial: Serial8250State,
    pub transports: Vec<MmioTransportState>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DecodedSnapshot<'a> {
    pub config: MachineSnapshotConfig,
    pub platform_config: &'a [u8],
    pub isa_state: &'a [u8],
    pub machine_view: &'a [u8],
    pub devices: DeviceSnapshotState,
}

fn push_section(out: &mut Vec<u8>, data: &[u8]) -> Result<(), Error> {
    let len = u32::try_from(data.len())
        .map_err(|_| Error::SnapshotMalformed("section exceeds u32 byte length"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(())
}

fn push_disk(out: &mut Vec<u8>, disk: DiskSnapshotConfig) {
    out.extend_from_slice(&disk.sectors.to_le_bytes());
    out.push(u8::from(disk.read_only));
    out.extend_from_slice(&disk.queue_size.to_le_bytes());
}

fn encode_config_section(cfg: &MachineSnapshotConfig) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(43);
    out.extend_from_slice(&cfg.ram_bytes.to_le_bytes());
    out.push(cfg.vcpus);
    let con_out = u64::try_from(cfg.console_output_capacity)
        .map_err(|_| Error::SnapshotMalformed("console output capacity overflow"))?;
    let con_in = u64::try_from(cfg.console_input_capacity)
        .map_err(|_| Error::SnapshotMalformed("console input capacity overflow"))?;
    out.extend_from_slice(&con_out.to_le_bytes());
    out.extend_from_slice(&con_in.to_le_bytes());
    out.extend_from_slice(&cfg.console_input_queue_size.to_le_bytes());
    match cfg.root_disk {
        None => out.push(0),
        Some(disk) => {
            out.push(1);
            push_disk(&mut out, disk);
        }
    }
    match cfg.agent_channel {
        None => out.push(0),
        Some(ac) => {
            out.push(1);
            out.extend_from_slice(&ac.input_queue_size.to_le_bytes());
        }
    }
    let extra_disk_count = u8::try_from(cfg.extra_disks.len())
        .map_err(|_| Error::SnapshotMalformed("extra disk count overflow"))?;
    out.push(extra_disk_count);
    for &disk in &cfg.extra_disks {
        push_disk(&mut out, disk);
    }
    let mapped_count = u8::try_from(cfg.mapped.len())
        .map_err(|_| Error::SnapshotMalformed("mapped device count overflow"))?;
    out.push(mapped_count);
    for len in &cfg.mapped {
        out.extend_from_slice(&len.to_le_bytes());
    }
    match cfg.net {
        None => out.push(0),
        Some(net) => {
            out.push(1);
            out.extend_from_slice(&net.mac);
            out.extend_from_slice(&net.mtu.to_le_bytes());
            out.extend_from_slice(&net.queue_size.to_le_bytes());
        }
    }
    Ok(out)
}

fn encode_transport_record(t: &MmioTransportState) -> Result<Vec<u8>, Error> {
    let queue_count = u32::try_from(t.queues.len())
        .map_err(|_| Error::SnapshotMalformed("virtqueue count overflow"))?;
    let mut out = Vec::with_capacity(41 + t.queues.len() * QUEUE_ENCODED_BYTES);
    out.extend_from_slice(&t.device_type.to_le_bytes());
    out.extend_from_slice(&t.status.to_le_bytes());
    out.extend_from_slice(&t.device_features_sel.to_le_bytes());
    out.extend_from_slice(&t.driver_features_sel.to_le_bytes());
    out.extend_from_slice(&t.driver_features.to_le_bytes());
    out.push(u8::from(t.unsupported_driver_features));
    out.extend_from_slice(&t.queue_sel.to_le_bytes());
    out.extend_from_slice(&t.interrupt_status.to_le_bytes());
    out.extend_from_slice(&t.config_generation.to_le_bytes());
    out.extend_from_slice(&queue_count.to_le_bytes());
    for q in &t.queues {
        out.extend_from_slice(&q.configured_size.to_le_bytes());
        out.push(u8::from(q.ready));
        out.push(u8::from(q.faulted));
        out.extend_from_slice(&q.desc_table.raw().to_le_bytes());
        out.extend_from_slice(&q.avail_ring.raw().to_le_bytes());
        out.extend_from_slice(&q.used_ring.raw().to_le_bytes());
        out.extend_from_slice(&q.next_avail.to_le_bytes());
        out.extend_from_slice(&q.next_used.to_le_bytes());
    }
    Ok(out)
}

fn encode_devices_section(devices: &DeviceSnapshotState) -> Result<Vec<u8>, Error> {
    let s = &devices.serial;
    let mut out = Vec::with_capacity(256);
    out.push(s.dll);
    out.push(s.dlm);
    out.push(s.ier);
    out.push(u8::from(s.fifo_enabled));
    out.push(s.lcr);
    out.push(s.mcr);
    out.push(s.scr);

    let count = u32::try_from(devices.transports.len())
        .map_err(|_| Error::SnapshotMalformed("transport count overflow"))?;
    out.extend_from_slice(&count.to_le_bytes());
    for t in &devices.transports {
        let rec = encode_transport_record(t)?;
        push_section(&mut out, &rec)?;
    }
    Ok(out)
}

pub(crate) fn encode_snapshot(
    magic: &[u8; 8],
    config: &MachineSnapshotConfig,
    platform_config: &[u8],
    isa_state: &[u8],
    devices: &DeviceSnapshotState,
    machine_view: &[u8],
) -> Result<Vec<u8>, Error> {
    let cfg_sec = encode_config_section(config)?;
    let dev_sec = encode_devices_section(devices)?;

    let mut out = Vec::with_capacity(
        HEADER_LEN
            + 20
            + machine_view.len()
            + cfg_sec.len()
            + platform_config.len()
            + isa_state.len()
            + dev_sec.len(),
    );
    out.extend_from_slice(magic);
    out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    out.extend_from_slice(&view_digest(magic, machine_view));
    push_section(&mut out, &cfg_sec)?;
    push_section(&mut out, platform_config)?;
    push_section(&mut out, isa_state)?;
    push_section(&mut out, &dev_sec)?;
    push_section(&mut out, machine_view)?;
    Ok(out)
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::SnapshotTruncated)?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or(Error::SnapshotTruncated)?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, Error> {
        let b = self.read_exact(1)?;
        b.first().copied().ok_or(Error::SnapshotTruncated)
    }

    fn read_bool(&mut self, field: &'static str) -> Result<bool, Error> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::SnapshotMalformed(field)),
        }
    }

    fn read_u16(&mut self) -> Result<u16, Error> {
        let b = self.read_exact(2)?;
        let arr: [u8; 2] = b.try_into().map_err(|_| Error::SnapshotTruncated)?;
        Ok(u16::from_le_bytes(arr))
    }

    fn read_u32(&mut self) -> Result<u32, Error> {
        let b = self.read_exact(4)?;
        let arr: [u8; 4] = b.try_into().map_err(|_| Error::SnapshotTruncated)?;
        Ok(u32::from_le_bytes(arr))
    }

    fn read_u64(&mut self) -> Result<u64, Error> {
        let b = self.read_exact(8)?;
        let arr: [u8; 8] = b.try_into().map_err(|_| Error::SnapshotTruncated)?;
        Ok(u64::from_le_bytes(arr))
    }

    fn read_section(&mut self) -> Result<&'a [u8], Error> {
        let len = usize::try_from(self.read_u32()?).map_err(|_| Error::SnapshotTruncated)?;
        self.read_exact(len)
    }

    fn finish(self, msg: &'static str) -> Result<(), Error> {
        if self.pos != self.buf.len() {
            return Err(Error::SnapshotMalformed(msg));
        }
        Ok(())
    }
}

fn read_disk(
    r: &mut Reader<'_>,
    bad_read_only: &'static str,
    bad_queue_size: &'static str,
) -> Result<DiskSnapshotConfig, Error> {
    let sectors = r.read_u64()?;
    let read_only = r.read_bool(bad_read_only)?;
    let queue_size = r.read_u16()?;
    if queue_size < MIN_QUEUE_SIZE || !queue_size.is_power_of_two() || queue_size > MAX_QUEUE_SIZE {
        return Err(Error::SnapshotMalformed(bad_queue_size));
    }
    Ok(DiskSnapshotConfig {
        sectors,
        read_only,
        queue_size,
    })
}

fn decode_config_section(bytes: &[u8], max_vcpus: u8) -> Result<MachineSnapshotConfig, Error> {
    let mut r = Reader::new(bytes);
    let ram_bytes = r.read_u64()?;
    let vcpus = r.read_u8()?;
    if vcpus == 0 || vcpus > max_vcpus {
        return Err(Error::SnapshotMalformed("invalid vCPU count in snapshot"));
    }
    let con_out_raw = r.read_u64()?;
    let con_in_raw = r.read_u64()?;
    let console_output_capacity = usize::try_from(con_out_raw)
        .ok()
        .filter(|&n| n > 0)
        .ok_or(Error::SnapshotMalformed("invalid console output capacity"))?;
    let console_input_capacity = usize::try_from(con_in_raw)
        .ok()
        .filter(|&n| n > 0)
        .ok_or(Error::SnapshotMalformed("invalid console input capacity"))?;
    let console_input_queue_size = r.read_u16()?;
    if console_input_queue_size < 2
        || !console_input_queue_size.is_power_of_two()
        || console_input_queue_size > crate::console::QUEUE_MAX_SIZE
    {
        return Err(Error::SnapshotMalformed("invalid console input queue size"));
    }
    let has_root_disk = r.read_bool("invalid has_root_disk flag")?;
    let root_disk = if has_root_disk {
        Some(read_disk(
            &mut r,
            "invalid root_disk read_only flag",
            "invalid root_disk queue_size",
        )?)
    } else {
        None
    };
    let has_agent_channel = r.read_bool("invalid has_agent_channel flag")?;
    let agent_channel = if has_agent_channel {
        let input_queue_size = r.read_u16()?;
        if input_queue_size < 2
            || !input_queue_size.is_power_of_two()
            || input_queue_size > crate::console::QUEUE_MAX_SIZE
        {
            return Err(Error::SnapshotMalformed(
                "invalid agent channel input queue size",
            ));
        }
        Some(AgentChannelConfig { input_queue_size })
    } else {
        None
    };
    let extra_disk_count = r.read_u8()?;
    let mut extra_disks = Vec::new();
    for _ in 0..extra_disk_count {
        extra_disks.push(read_disk(
            &mut r,
            "invalid extra disk read_only flag",
            "invalid extra disk queue_size",
        )?);
    }
    let mapped_count = r.read_u8()?;
    let mut mapped = Vec::new();
    for _ in 0..mapped_count {
        let len = r.read_u64()?;
        if len == 0 || !len.is_multiple_of(crate::pmem::PMEM_ALIGN) {
            return Err(Error::SnapshotMalformed("invalid mapped device length"));
        }
        mapped.push(len);
    }
    let has_net = r.read_bool("invalid has_net flag")?;
    let net = if has_net {
        let mac_bytes = r.read_exact(6)?;
        let mac: [u8; 6] = mac_bytes.try_into().map_err(|_| Error::SnapshotTruncated)?;
        if mac == [0u8; 6] || (mac[0] & 1) != 0 {
            return Err(Error::SnapshotMalformed("invalid net MAC address"));
        }
        let mtu = r.read_u16()?;
        if mtu < MIN_NET_MTU {
            return Err(Error::SnapshotMalformed("invalid net MTU"));
        }
        let queue_size = r.read_u16()?;
        if queue_size < 2 || !queue_size.is_power_of_two() || queue_size > NET_QUEUE_MAX_SIZE {
            return Err(Error::SnapshotMalformed("invalid net queue_size"));
        }
        Some(NetSnapshotConfig {
            mac,
            mtu,
            queue_size,
        })
    } else {
        None
    };
    r.finish("trailing bytes in machine config section")?;
    Ok(MachineSnapshotConfig {
        ram_bytes,
        vcpus,
        console_output_capacity,
        console_input_capacity,
        console_input_queue_size,
        root_disk,
        agent_channel,
        extra_disks,
        mapped,
        net,
    })
}

fn decode_transport_record(bytes: &[u8]) -> Result<MmioTransportState, Error> {
    let mut r = Reader::new(bytes);
    let device_type = r.read_u32()?;
    let status = r.read_u32()?;
    let device_features_sel = r.read_u32()?;
    let driver_features_sel = r.read_u32()?;
    let driver_features = r.read_u64()?;
    let unsupported_driver_features = r.read_bool("invalid unsupported_driver_features flag")?;
    let queue_sel = r.read_u32()?;
    let interrupt_status = r.read_u32()?;
    let config_generation = r.read_u32()?;
    let queue_count = usize::try_from(r.read_u32()?)
        .map_err(|_| Error::SnapshotMalformed("virtqueue count exceeds bound"))?;
    if queue_count > MAX_SNAPSHOT_QUEUES {
        return Err(Error::SnapshotMalformed("virtqueue count exceeds bound"));
    }
    let mut queues = Vec::with_capacity(queue_count);
    for _ in 0..queue_count {
        let configured_size = r.read_u32()?;
        let ready = r.read_bool("invalid virtqueue ready flag")?;
        let faulted = r.read_bool("invalid virtqueue faulted flag")?;
        let desc_table = GuestAddress(r.read_u64()?);
        let avail_ring = GuestAddress(r.read_u64()?);
        let used_ring = GuestAddress(r.read_u64()?);
        let next_avail = r.read_u16()?;
        let next_used = r.read_u16()?;
        queues.push(QueueState {
            configured_size,
            ready,
            faulted,
            desc_table,
            avail_ring,
            used_ring,
            next_avail,
            next_used,
        });
    }
    r.finish("trailing bytes in virtio transport record")?;
    Ok(MmioTransportState {
        device_type,
        status,
        device_features_sel,
        driver_features_sel,
        driver_features,
        unsupported_driver_features,
        queue_sel,
        interrupt_status,
        config_generation,
        queues,
    })
}

fn decode_devices_section(
    bytes: &[u8],
    expected_transports: usize,
) -> Result<DeviceSnapshotState, Error> {
    let mut r = Reader::new(bytes);
    let dll = r.read_u8()?;
    let dlm = r.read_u8()?;
    let ier = r.read_u8()?;
    if (ier & !0x0f) != 0 {
        return Err(Error::SnapshotMalformed("invalid 8250 IER reserved bits"));
    }
    let fifo_enabled = r.read_bool("invalid 8250 fifo_enabled flag")?;
    let lcr = r.read_u8()?;
    let mcr = r.read_u8()?;
    if (mcr & !0x1f) != 0 {
        return Err(Error::SnapshotMalformed("invalid 8250 MCR reserved bits"));
    }
    let scr = r.read_u8()?;

    let transport_count = usize::try_from(r.read_u32()?)
        .map_err(|_| Error::SnapshotMalformed("virtio transport count exceeds bound"))?;
    if transport_count > MAX_SNAPSHOT_TRANSPORTS || transport_count != expected_transports {
        return Err(Error::SnapshotMalformed("virtio transport count mismatch"));
    }

    let mut transports = Vec::with_capacity(transport_count);
    for _ in 0..transport_count {
        let rec = r.read_section()?;
        transports.push(decode_transport_record(rec)?);
    }
    r.finish("trailing bytes in device state section")?;
    Ok(DeviceSnapshotState {
        serial: Serial8250State {
            dll,
            dlm,
            ier,
            fifo_enabled,
            lcr,
            mcr,
            scr,
        },
        transports,
    })
}

pub(crate) fn decode_snapshot<'a>(
    expected_magic: &[u8; 8],
    max_vcpus: u8,
    bytes: &'a [u8],
) -> Result<DecodedSnapshot<'a>, Error> {
    let mut r = Reader::new(bytes);
    let magic = r.read_exact(expected_magic.len())?;
    if magic != expected_magic {
        return Err(Error::SnapshotBadMagic);
    }
    let version = r.read_u32()?;
    if version != SNAPSHOT_VERSION {
        return Err(Error::SnapshotUnsupportedVersion(version));
    }

    let digest = r.read_exact(32)?;
    let cfg_sec = r.read_section()?;
    let platform_config = r.read_section()?;
    let isa_state = r.read_section()?;
    let dev_sec = r.read_section()?;
    let machine_view = r.read_section()?;
    r.finish("trailing bytes after snapshot sections")?;

    if digest != view_digest(expected_magic, machine_view) {
        return Err(Error::SnapshotMalformed("machine view digest mismatch"));
    }
    let config = decode_config_section(cfg_sec, max_vcpus)?;
    let expected_transports = 1
        + usize::from(config.root_disk.is_some())
        + usize::from(config.agent_channel.is_some())
        + config.extra_disks.len()
        + config.mapped.len()
        + usize::from(config.net.is_some());
    let devices = decode_devices_section(dev_sec, expected_transports)?;

    Ok(DecodedSnapshot {
        config,
        platform_config,
        machine_view,
        isa_state,
        devices,
    })
}

pub(crate) fn check_config_match(
    stored: &MachineSnapshotConfig,
    target: &MachineSnapshotConfig,
) -> Result<(), Error> {
    if stored.ram_bytes != target.ram_bytes {
        return Err(Error::SnapshotConfigMismatch { field: "ram_bytes" });
    }
    if stored.vcpus != target.vcpus {
        return Err(Error::SnapshotConfigMismatch { field: "vcpus" });
    }
    if stored.console_output_capacity != target.console_output_capacity {
        return Err(Error::SnapshotConfigMismatch {
            field: "console.output_capacity",
        });
    }
    if stored.console_input_capacity != target.console_input_capacity {
        return Err(Error::SnapshotConfigMismatch {
            field: "console.input_capacity",
        });
    }
    if stored.console_input_queue_size != target.console_input_queue_size {
        return Err(Error::SnapshotConfigMismatch {
            field: "console.input_queue_size",
        });
    }
    match (stored.root_disk, target.root_disk) {
        (None, None) => {}
        (Some(_), None) | (None, Some(_)) => {
            return Err(Error::SnapshotConfigMismatch { field: "root_disk" });
        }
        (Some(s), Some(t)) => check_disk_match(
            s,
            t,
            [
                "root_disk.sectors",
                "root_disk.read_only",
                "root_disk.queue_size",
            ],
        )?,
    }
    match (stored.agent_channel, target.agent_channel) {
        (None, None) => {}
        (Some(_), None) | (None, Some(_)) => {
            return Err(Error::SnapshotConfigMismatch {
                field: "agent_channel",
            });
        }
        (Some(s), Some(t)) => {
            if s.input_queue_size != t.input_queue_size {
                return Err(Error::SnapshotConfigMismatch {
                    field: "agent_channel.input_queue_size",
                });
            }
        }
    }
    if stored.extra_disks.len() != target.extra_disks.len() {
        return Err(Error::SnapshotConfigMismatch {
            field: "extra.disks",
        });
    }
    for (&s, &t) in stored.extra_disks.iter().zip(&target.extra_disks) {
        check_disk_match(
            s,
            t,
            [
                "extra.disks.sectors",
                "extra.disks.read_only",
                "extra.disks.queue_size",
            ],
        )?;
    }
    if stored.mapped.len() != target.mapped.len() {
        return Err(Error::SnapshotConfigMismatch {
            field: "extra.mapped",
        });
    }
    if stored.mapped != target.mapped {
        return Err(Error::SnapshotConfigMismatch {
            field: "extra.mapped.len",
        });
    }
    match (stored.net, target.net) {
        (None, None) => {}
        (Some(_), None) | (None, Some(_)) => {
            return Err(Error::SnapshotConfigMismatch { field: "net" });
        }
        (Some(s), Some(t)) => {
            if s.mac != t.mac {
                return Err(Error::SnapshotConfigMismatch { field: "net.mac" });
            }
            if s.mtu != t.mtu {
                return Err(Error::SnapshotConfigMismatch { field: "net.mtu" });
            }
            if s.queue_size != t.queue_size {
                return Err(Error::SnapshotConfigMismatch {
                    field: "net.queue_size",
                });
            }
        }
    }
    Ok(())
}

fn check_disk_match(
    stored: DiskSnapshotConfig,
    target: DiskSnapshotConfig,
    [sectors, read_only, queue_size]: [&'static str; 3],
) -> Result<(), Error> {
    if stored.sectors != target.sectors {
        return Err(Error::SnapshotConfigMismatch { field: sectors });
    }
    if stored.read_only != target.read_only {
        return Err(Error::SnapshotConfigMismatch { field: read_only });
    }
    if stored.queue_size != target.queue_size {
        return Err(Error::SnapshotConfigMismatch { field: queue_size });
    }
    Ok(())
}
