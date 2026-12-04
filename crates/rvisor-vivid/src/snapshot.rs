//! Versioned binary encoding and decoding for Vivid machine state.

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
const SNAPSHOT_VERSION: u32 = 3;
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
    let mut out = Vec::with_capacity(39);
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
    // Each trailing part is omitted when nothing follows it, so a machine without it keeps the
    // bytes it had before the part existed.
    let has_net = cfg.net.is_some();
    match cfg.agent_channel {
        Some(ac) => {
            out.push(1);
            out.extend_from_slice(&ac.input_queue_size.to_le_bytes());
        }
        None if !cfg.extra_disks.is_empty() || !cfg.mapped.is_empty() || has_net => out.push(0),
        None => {}
    }
    if !cfg.extra_disks.is_empty() || !cfg.mapped.is_empty() || has_net {
        let count = u8::try_from(cfg.extra_disks.len())
            .map_err(|_| Error::SnapshotMalformed("extra disk count overflow"))?;
        out.push(count);
        for &disk in &cfg.extra_disks {
            push_disk(&mut out, disk);
        }
    }
    if !cfg.mapped.is_empty() || has_net {
        let count = u8::try_from(cfg.mapped.len())
            .map_err(|_| Error::SnapshotMalformed("mapped device count overflow"))?;
        out.push(count);
        for len in &cfg.mapped {
            out.extend_from_slice(&len.to_le_bytes());
        }
    }
    if let Some(net) = cfg.net {
        out.push(1);
        out.extend_from_slice(&net.mac);
        out.extend_from_slice(&net.mtu.to_le_bytes());
        out.extend_from_slice(&net.queue_size.to_le_bytes());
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

    fn has_remaining(&self) -> bool {
        self.pos < self.buf.len()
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
    let has_agent_channel = if r.has_remaining() {
        let enabled = r.read_bool("invalid has_agent_channel flag")?;
        if !enabled && !r.has_remaining() {
            return Err(Error::SnapshotMalformed(
                "non-canonical disabled agent_channel flag",
            ));
        }
        enabled
    } else {
        false
    };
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
    let mut extra_disks = Vec::new();
    if r.has_remaining() {
        let count = r.read_u8()?;
        if count == 0 && !r.has_remaining() {
            return Err(Error::SnapshotMalformed(
                "non-canonical empty extra disk list",
            ));
        }
        for _ in 0..count {
            extra_disks.push(read_disk(
                &mut r,
                "invalid extra disk read_only flag",
                "invalid extra disk queue_size",
            )?);
        }
    }
    let mut mapped = Vec::new();
    if r.has_remaining() {
        let count = r.read_u8()?;
        if count == 0 && !r.has_remaining() {
            return Err(Error::SnapshotMalformed(
                "non-canonical empty mapped device list",
            ));
        }
        for _ in 0..count {
            let len = r.read_u64()?;
            if len == 0 || !len.is_multiple_of(crate::pmem::PMEM_ALIGN) {
                return Err(Error::SnapshotMalformed("invalid mapped device length"));
            }
            mapped.push(len);
        }
    }
    let net = if r.has_remaining() {
        let enabled = r.read_bool("invalid has_net flag")?;
        if !enabled {
            return Err(Error::SnapshotMalformed("non-canonical disabled net flag"));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::VIRTIO_ID_BLOCK;
    use crate::console::VIRTIO_ID_CONSOLE;
    use crate::machine::VividArch;
    use crate::mmio::{
        INTERRUPT_VRING, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
        VIRTIO_F_VERSION_1,
    };
    use crate::pmem::PMEM_ALIGN;

    #[cfg(target_arch = "x86_64")]
    type HostArch = rvisor_kernel_platform::kvm::x86_64::X86_64;
    #[cfg(target_arch = "x86_64")]
    const OTHER_ARCH_MAGIC: &[u8; 8] = b"RVVMDA64";

    #[cfg(target_arch = "aarch64")]
    type HostArch = rvisor_kernel_platform::kvm::arm64::Arm64;
    #[cfg(target_arch = "aarch64")]
    const OTHER_ARCH_MAGIC: &[u8; 8] = b"RVVMDX64";

    fn sample_with_disk() -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
        let cfg = MachineSnapshotConfig {
            ram_bytes: 64 * 1024 * 1024,
            vcpus: 2,
            console_output_capacity: 4096,
            console_input_capacity: 2048,
            console_input_queue_size: 16,
            root_disk: Some(DiskSnapshotConfig {
                sectors: 128,
                read_only: true,
                queue_size: 64,
            }),
            agent_channel: None,
            extra_disks: Vec::new(),
            mapped: Vec::new(),
            net: None,
        };
        let platform_cfg = b"RVXC0001\x02\x00\x00\x00".to_vec();
        let isa = vec![0xaa, 0xbb, 0xcc, 0xdd];
        let devices = DeviceSnapshotState {
            serial: Serial8250State {
                dll: 0x01,
                dlm: 0x02,
                ier: 0x05,
                fifo_enabled: true,
                lcr: 0x83,
                mcr: 0x1b,
                scr: 0x5c,
            },
            transports: vec![
                MmioTransportState {
                    device_type: VIRTIO_ID_CONSOLE,
                    status: STATUS_ACKNOWLEDGE
                        | STATUS_DRIVER
                        | STATUS_FEATURES_OK
                        | STATUS_DRIVER_OK,
                    device_features_sel: 1,
                    driver_features_sel: 1,
                    driver_features: VIRTIO_F_VERSION_1,
                    unsupported_driver_features: false,
                    queue_sel: 1,
                    interrupt_status: INTERRUPT_VRING,
                    config_generation: 0,
                    queues: vec![
                        QueueState {
                            configured_size: 16,
                            ready: true,
                            faulted: false,
                            desc_table: GuestAddress(0x10_0000),
                            avail_ring: GuestAddress(0x10_1000),
                            used_ring: GuestAddress(0x10_2000),
                            next_avail: 3,
                            next_used: 3,
                        },
                        QueueState {
                            configured_size: 32,
                            ready: true,
                            faulted: false,
                            desc_table: GuestAddress(0x10_4000),
                            avail_ring: GuestAddress(0x10_5000),
                            used_ring: GuestAddress(0x10_6000),
                            next_avail: 42,
                            next_used: 42,
                        },
                    ],
                },
                MmioTransportState {
                    device_type: VIRTIO_ID_BLOCK,
                    status: STATUS_ACKNOWLEDGE
                        | STATUS_DRIVER
                        | STATUS_FEATURES_OK
                        | STATUS_DRIVER_OK,
                    device_features_sel: 0,
                    driver_features_sel: 0,
                    driver_features: VIRTIO_F_VERSION_1,
                    unsupported_driver_features: false,
                    queue_sel: 0,
                    interrupt_status: 0,
                    config_generation: 0,
                    queues: vec![QueueState {
                        configured_size: 64,
                        ready: true,
                        faulted: false,
                        desc_table: GuestAddress(0x20_0000),
                        avail_ring: GuestAddress(0x20_1000),
                        used_ring: GuestAddress(0x20_2000),
                        next_avail: 7,
                        next_used: 7,
                    }],
                },
            ],
        };
        (cfg, platform_cfg, isa, devices)
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn restore_touched_ranges_from_edited_state_without_kvm() {
        use crate::x86_64::{
            X86_64Machine,
            layout::{MMIO_WINDOW_END, MMIO_WINDOW_START, RAM_ALIGN},
        };
        use rvisor_kernel_core::PlatformError;

        let (mut cfg, platform, _, devices) = sample_with_disk();
        cfg.ram_bytes = MMIO_WINDOW_START + RAM_ALIGN;
        let view: Vec<u8> = [4096u32, 0, 0x4b56_4d00, 0x4b56_4d01]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let mut isa = b"RVVX0002".to_vec();
        push_section(&mut isa, &platform).unwrap();
        push_section(&mut isa, &[0; 48]).unwrap(); // clock
        push_section(&mut isa, &[0; 112]).unwrap(); // PIT
        for id in 0..3 {
            let mut chip = [0; 520];
            chip[0] = id;
            push_section(&mut isa, &chip).unwrap();
        }
        let mut clocks = Vec::new();
        let mut sregs = Vec::new();
        for _ in 0..2 {
            // mp_state, regs, sregs, xcrs, xsave, lapic, events, debugregs
            for len in [4, 144, 312, 392, 4096, 1024, 64, 128] {
                if len == 312 {
                    sregs.push(isa.len() + 4);
                }
                push_section(&mut isa, &vec![0; len]).unwrap();
            }
            let mut msrs = 2u32.to_le_bytes().to_vec();
            for index in [0x4b56_4d00u32, 0x4b56_4d01] {
                msrs.extend(index.to_le_bytes());
                clocks.push(isa.len() + 4 + msrs.len());
                msrs.extend(0u64.to_le_bytes());
            }
            push_section(&mut isa, &msrs).unwrap();
        }
        push_section(&mut isa, &1u32.to_le_bytes()).unwrap();
        let encode = |isa: &[u8]| {
            encode_snapshot(X86_64_MAGIC, &cfg, &platform, isa, &devices, &view).unwrap()
        };
        let ranges = |isa: &[u8]| X86_64Machine::restore_touched_ranges(&encode(isa));
        let high = MMIO_WINDOW_END;
        let hole = MMIO_WINDOW_START;
        for (values, expected) in [
            ([0, 0, 0, 0], vec![]),
            ([hole, 0x2000, high + RAM_ALIGN, u64::MAX], vec![]),
            ([0, 1, 0, 0], vec![(0, 4096)]), // enabled system time at GPA zero
            ([0, 0x6ff1, 0, 0], vec![]),     // system time would straddle
            ([0, 0x6fe1, 0, 0], vec![(0x6000, 4096)]), // the last address at which it fits
            ([0, 0x6fe3, 0, 0], vec![]),
            ([high + 0x1ff8, 0, 0, 0], vec![(hole + 0x1000, 8192)]),
            (
                [high + RAM_ALIGN - 1, 0, 0, 0],
                vec![(hole + RAM_ALIGN - 4096, 4096)],
            ),
            (
                [high + 0x2010, 0x3001, 0x4014, high + 0x2081],
                vec![(0x3000, 8192), (hole + 0x2000, 4096)],
            ),
        ] {
            for (&pos, value) in clocks.iter().zip(values) {
                isa[pos..pos + 8].copy_from_slice(&value.to_le_bytes());
            }
            assert_eq!(ranges(&isa), Ok(expected), "saved MSRs {values:x?}");
        }

        for &pos in &clocks {
            isa[pos..pos + 8].fill(0);
        }
        // CR3 is a source only in legacy PAE paging. Exercise the second vCPU alone.
        let sr = sregs[1];
        isa[sr + 240..sr + 248].copy_from_slice(&(high + 0x2340).to_le_bytes());
        for (pg, pae, long, expected) in [
            (true, true, false, vec![(hole + 0x2000, 4096)]),
            (true, true, true, vec![]),
            (false, true, false, vec![]),
            (true, false, false, vec![]),
        ] {
            // CR0.PE stays set: KVM refuses paging without protection.
            isa[sr + 224..sr + 232].copy_from_slice(&(u64::from(pg) << 31 | 1).to_le_bytes());
            isa[sr + 248..sr + 256].copy_from_slice(&(u64::from(pae) << 5).to_le_bytes());
            isa[sr + 264..sr + 272].copy_from_slice(&(u64::from(long) << 10).to_le_bytes());
            assert_eq!(ranges(&isa), Ok(expected));
        }

        // The ISA section has a valid envelope but an invalid TSC frequency.
        let end = isa.len();
        isa[end - 4..].fill(0);
        assert_eq!(
            ranges(&isa),
            Err(Error::Platform(PlatformError::InvalidArgument))
        );
        let mut state = encode(&isa);
        state[12] ^= 1;
        assert_eq!(
            X86_64Machine::restore_touched_ranges(&state),
            Err(Error::SnapshotMalformed("machine view digest mismatch"))
        );
    }

    #[test]
    fn snapshot_codec_round_trips_with_and_without_root_disk() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode with disk");
        let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
            .expect("decode with disk");
        assert_eq!(decoded.config, cfg);
        assert_eq!(decoded.platform_config, platform_cfg.as_slice());
        assert_eq!(decoded.isa_state, isa.as_slice());
        assert_eq!(decoded.machine_view, b"view");
        assert_eq!(decoded.devices, devices);

        let mut cfg_no_disk = cfg.clone();
        cfg_no_disk.root_disk = None;
        let mut dev_no_disk = devices;
        dev_no_disk.transports.truncate(1);
        let blob2 = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg_no_disk,
            &platform_cfg,
            &isa,
            &dev_no_disk,
            b"view",
        )
        .expect("encode without disk");
        let decoded2 = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob2)
            .expect("decode without disk");
        assert_eq!(decoded2.config, cfg_no_disk);
        assert_eq!(decoded2.devices, dev_no_disk);
    }

    #[test]
    fn snapshot_header_carries_sha256_of_magic_and_view() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        for (magic, view) in [(X86_64_MAGIC, b"view".as_slice()), (ARM64_MAGIC, &[][..])] {
            let blob = encode_snapshot(magic, &cfg, &platform_cfg, &isa, &devices, view).unwrap();
            let expected: [u8; 32] = Sha256::digest([magic.as_slice(), view].concat()).into();
            assert_eq!(&blob[12..44], expected);
            assert_eq!(snapshot_view_digest(&blob[..44]), Some(expected));
        }
    }

    #[test]
    fn snapshot_decoder_rejects_changed_digest_or_view() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let magic = HostArch::SNAPSHOT_MAGIC;
        let blob = encode_snapshot(magic, &cfg, &platform_cfg, &isa, &devices, b"view").unwrap();
        for pos in (12..44).chain([blob.len() - 1]) {
            let mut changed = blob.clone();
            changed[pos] ^= 1;
            assert_eq!(
                decode_snapshot(magic, HostArch::MAX_VCPUS, &changed),
                Err(Error::SnapshotMalformed("machine view digest mismatch"))
            );
        }
    }

    #[test]
    fn snapshot_decoder_rejects_other_architecture_magic() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let other_blob = encode_snapshot(
            OTHER_ARCH_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode other arch");
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &other_blob),
            Err(Error::SnapshotBadMagic)
        );
        let host_blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode host arch");
        assert_eq!(
            decode_snapshot(OTHER_ARCH_MAGIC, HostArch::MAX_VCPUS, &host_blob),
            Err(Error::SnapshotBadMagic)
        );
    }

    #[test]
    fn snapshot_decoder_rejects_every_truncation_trailing_bytes_and_bad_header() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");

        for cut in 0..44 {
            assert_eq!(snapshot_view_digest(&blob[..cut]), None, "cut={cut}");
        }
        for cut in 0..blob.len() {
            let err = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob[..cut])
                .expect_err("truncated must fail");
            assert_eq!(
                err,
                Error::SnapshotTruncated,
                "cut={cut} produced unexpected error {err:?}"
            );
        }

        let mut trailing = blob.clone();
        trailing.push(0);
        assert!(matches!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &trailing),
            Err(Error::SnapshotMalformed(_))
        ));

        let mut bad_magic = blob.clone();
        bad_magic[0] ^= 0xff;
        assert_eq!(snapshot_view_digest(&bad_magic), None);
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_magic),
            Err(Error::SnapshotBadMagic)
        );

        for ver in [0u32, 1, 2, 4, u32::MAX] {
            let mut bad_ver = blob.clone();
            bad_ver[8..12].copy_from_slice(&ver.to_le_bytes());
            assert_eq!(snapshot_view_digest(&bad_ver), None);
            assert_eq!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_ver),
                Err(Error::SnapshotUnsupportedVersion(ver))
            );
        }
    }

    #[test]
    fn snapshot_decoder_rejects_oversized_lengths_and_counts_without_allocating() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");

        // Oversized top-level section length prefixes (all 5 sections).
        let mut pos = HEADER_LEN;
        for sec_idx in 0..5 {
            let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().expect("u32")) as usize;
            for bad_len in [u32::MAX, u32::MAX - 1, (blob.len() as u32) + 1] {
                let mut tampered = blob.clone();
                tampered[pos..pos + 4].copy_from_slice(&bad_len.to_le_bytes());
                assert_eq!(
                    decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &tampered),
                    Err(Error::SnapshotTruncated),
                    "section {sec_idx} bad_len={bad_len:#x}"
                );
            }
            pos += 4 + len;
        }
        assert_eq!(pos, blob.len());

        // Oversized transport_count inside device state section.
        let dev_len_pos = {
            let mut p = HEADER_LEN;
            for _ in 0..3 {
                let l = u32::from_le_bytes(blob[p..p + 4].try_into().expect("u32")) as usize;
                p += 4 + l;
            }
            p
        };
        let transport_count_pos = dev_len_pos + 4 + 7;
        for bad_count in [0u32, 1, 3, u32::MAX] {
            let mut tampered = blob.clone();
            tampered[transport_count_pos..transport_count_pos + 4]
                .copy_from_slice(&bad_count.to_le_bytes());
            assert!(
                matches!(
                    decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &tampered),
                    Err(Error::SnapshotMalformed(_))
                ),
                "transport_count={bad_count}"
            );
        }

        // Oversized transport record length prefix.
        let t0_len_pos = transport_count_pos + 4;
        let mut bad_tlen = blob.clone();
        bad_tlen[t0_len_pos..t0_len_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_tlen),
            Err(Error::SnapshotTruncated)
        );

        // Oversized queue_count inside transport 0.
        let q_count_pos = t0_len_pos + 4 + 37;
        for bad_q in [3u32, 1024, u32::MAX] {
            let mut tampered = blob.clone();
            tampered[q_count_pos..q_count_pos + 4].copy_from_slice(&bad_q.to_le_bytes());
            assert!(
                matches!(
                    decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &tampered),
                    Err(Error::SnapshotMalformed(_))
                ),
                "queue_count={bad_q}"
            );
        }
    }

    #[test]
    fn config_mismatch_reports_exact_field_name() {
        let (base, _, _, _) = sample_with_disk();
        assert_eq!(check_config_match(&base, &base), Ok(()));

        let mut c = base.clone();
        c.ram_bytes += 2 * 1024 * 1024;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch { field: "ram_bytes" })
        );

        let mut c = base.clone();
        c.vcpus = 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch { field: "vcpus" })
        );

        let mut c = base.clone();
        c.console_output_capacity += 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "console.output_capacity"
            })
        );

        let mut c = base.clone();
        c.console_input_capacity += 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "console.input_capacity"
            })
        );

        let mut c = base.clone();
        c.console_input_queue_size *= 2;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "console.input_queue_size"
            })
        );

        let mut c = base.clone();
        c.root_disk = None;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch { field: "root_disk" })
        );
        assert_eq!(
            check_config_match(&c, &base),
            Err(Error::SnapshotConfigMismatch { field: "root_disk" })
        );

        let mut c = base.clone();
        c.root_disk.as_mut().expect("disk").sectors += 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "root_disk.sectors"
            })
        );

        let mut c = base.clone();
        c.root_disk.as_mut().expect("disk").read_only = false;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "root_disk.read_only"
            })
        );

        let mut c = base.clone();
        c.root_disk.as_mut().expect("disk").queue_size = 32;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "root_disk.queue_size"
            })
        );
    }

    #[test]
    fn snapshot_decoder_rejects_invalid_console_input_queue_size() {
        let (base_cfg, platform_cfg, isa, devices) = sample_with_disk();
        for bad in [0u16, 1, 3, 512, 257, u16::MAX] {
            let mut cfg = base_cfg.clone();
            cfg.console_input_queue_size = bad;
            let blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &devices,
                b"view",
            )
            .expect("encode");
            assert_eq!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob),
                Err(Error::SnapshotMalformed("invalid console input queue size")),
                "invalid console_input_queue_size={bad} must be refused"
            );
        }
        for good in [2u16, 4, 16, 256] {
            let mut cfg = base_cfg.clone();
            cfg.console_input_queue_size = good;
            let blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &devices,
                b"view",
            )
            .expect("encode");
            let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
                .expect("valid console_input_queue_size");
            assert_eq!(decoded.config.console_input_queue_size, good);
        }
    }

    #[test]
    fn snapshot_codec_round_trips_with_agent_channel_and_checks_config() {
        let (mut cfg, platform_cfg, isa, mut devices) = sample_with_disk();
        let agent_transport = devices.transports[0].clone();
        cfg.agent_channel = Some(AgentChannelConfig {
            input_queue_size: 32,
        });
        devices.transports.push(agent_transport);

        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode with agent");
        let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
            .expect("decode with agent");
        assert_eq!(decoded.config, cfg);
        assert_eq!(decoded.devices, devices);

        let mut no_agent = cfg.clone();
        no_agent.agent_channel = None;
        assert_eq!(
            check_config_match(&cfg, &no_agent),
            Err(Error::SnapshotConfigMismatch {
                field: "agent_channel"
            })
        );
        assert_eq!(
            check_config_match(&no_agent, &cfg),
            Err(Error::SnapshotConfigMismatch {
                field: "agent_channel"
            })
        );

        let mut other_q = cfg.clone();
        other_q.agent_channel = Some(AgentChannelConfig {
            input_queue_size: 16,
        });
        assert_eq!(
            check_config_match(&cfg, &other_q),
            Err(Error::SnapshotConfigMismatch {
                field: "agent_channel.input_queue_size"
            })
        );

        // Without root disk, agent channel is the second transport.
        let mut no_disk_cfg = cfg.clone();
        no_disk_cfg.root_disk = None;
        let mut no_disk_devs = devices.clone();
        no_disk_devs.transports.remove(1);
        let blob2 = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &no_disk_cfg,
            &platform_cfg,
            &isa,
            &no_disk_devs,
            b"view",
        )
        .expect("encode no disk with agent");
        let decoded2 = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob2)
            .expect("decode no disk with agent");
        assert_eq!(decoded2.config, no_disk_cfg);
        assert_eq!(decoded2.devices, no_disk_devs);

        for bad in [0u16, 1, 3, 257, u16::MAX] {
            let mut bad_cfg = cfg.clone();
            bad_cfg.agent_channel = Some(AgentChannelConfig {
                input_queue_size: bad,
            });
            let bad_blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &bad_cfg,
                &platform_cfg,
                &isa,
                &devices,
                b"view",
            )
            .expect("encode");
            assert_eq!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_blob),
                Err(Error::SnapshotMalformed(
                    "invalid agent channel input queue size"
                ))
            );
        }
    }

    fn sample_extra_disks(
        agent: bool,
    ) -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
        let (mut cfg, platform_cfg, isa, mut devices) = sample_with_disk();
        let block = devices.transports[1].clone();
        if agent {
            cfg.agent_channel = Some(AgentChannelConfig {
                input_queue_size: 64,
            });
            devices.transports.push(devices.transports[0].clone());
        }
        cfg.extra_disks = vec![
            DiskSnapshotConfig {
                sectors: 2048,
                read_only: true,
                queue_size: 64,
            },
            DiskSnapshotConfig {
                sectors: 4096,
                read_only: false,
                queue_size: 128,
            },
        ];
        devices.transports.push(block.clone());
        devices.transports.push(block);
        (cfg, platform_cfg, isa, devices)
    }

    fn config_section(blob: &[u8]) -> &[u8] {
        let len = u32::from_le_bytes(blob[44..48].try_into().unwrap()) as usize;
        &blob[48..48 + len]
    }

    fn with_config_section(blob: &[u8], section: &[u8]) -> Vec<u8> {
        let old_len = config_section(blob).len();
        let mut out = blob[..HEADER_LEN].to_vec();
        out.extend_from_slice(&u32::try_from(section.len()).unwrap().to_le_bytes());
        out.extend_from_slice(section);
        out.extend_from_slice(&blob[48 + old_len..]);
        out
    }

    #[test]
    fn snapshot_codec_round_trips_extra_disks_with_and_without_agent_channel() {
        for agent in [false, true] {
            let (cfg, platform_cfg, isa, devices) = sample_extra_disks(agent);
            let blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &devices,
                b"view",
            )
            .expect("encode");
            let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
                .expect("decode");
            assert_eq!(decoded.config, cfg, "agent={agent}");
            assert_eq!(decoded.devices, devices, "agent={agent}");

            // One transport per configured device: a state with one fewer is refused.
            let mut short = devices.clone();
            short.transports.pop();
            let short_blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &short,
                b"view",
            )
            .expect("encode short");
            assert_eq!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &short_blob),
                Err(Error::SnapshotMalformed("virtio transport count mismatch"))
            );
        }
    }

    #[test]
    fn snapshot_without_extra_disks_keeps_its_bytes_and_one_encoding() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        // ram, vcpus, two console capacities, console queue, root flag, root disk.
        assert_eq!(config_section(&blob).len(), 8 + 1 + 8 + 8 + 2 + 1 + 11);

        // The same machine spelled with an explicit "no agent channel" or "no extra disks"
        // is refused, so one machine has one encoding.
        let mut explicit_no_agent = config_section(&blob).to_vec();
        explicit_no_agent.push(0);
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &explicit_no_agent)
            ),
            Err(Error::SnapshotMalformed(
                "non-canonical disabled agent_channel flag"
            ))
        );
        let mut explicit_no_disks = explicit_no_agent.clone();
        explicit_no_disks.push(0);
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &explicit_no_disks)
            ),
            Err(Error::SnapshotMalformed(
                "non-canonical empty extra disk list"
            ))
        );
    }

    #[test]
    fn snapshot_decoder_rejects_bad_extra_disk_fields_and_truncated_lists() {
        let (cfg, platform_cfg, isa, devices) = sample_extra_disks(false);
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        let section = config_section(&blob).to_vec();
        // Trailer: agent flag (0), count (2), then two 11-byte disks.
        let trailer = section.len() - (1 + 1 + 2 * 11);
        assert_eq!(section[trailer..trailer + 2], [0, 2]);

        for cut in trailer + 2..section.len() {
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &section[..cut])
                ),
                Err(Error::SnapshotTruncated),
                "cut={cut}"
            );
        }

        let mut bad_flag = section.clone();
        bad_flag[trailer + 2 + 8] = 2;
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &bad_flag)
            ),
            Err(Error::SnapshotMalformed(
                "invalid extra disk read_only flag"
            ))
        );

        for bad in [0u16, 1, 3, u16::MAX] {
            let mut bad_queue = section.clone();
            bad_queue[trailer + 2 + 9..trailer + 2 + 11].copy_from_slice(&bad.to_le_bytes());
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &bad_queue)
                ),
                Err(Error::SnapshotMalformed("invalid extra disk queue_size")),
                "queue_size={bad}"
            );
        }

        // A count above what the transports carry is a mismatch, not an allocation.
        let mut many = section.clone();
        many[trailer + 1] = 255;
        many.extend(
            std::iter::repeat_n(section[trailer + 2..trailer + 13].to_vec(), 253).flatten(),
        );
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &many)
            ),
            Err(Error::SnapshotMalformed("virtio transport count mismatch"))
        );
    }

    #[test]
    fn config_match_names_the_extra_disk_field_that_differs() {
        let (cfg, ..) = sample_extra_disks(true);
        assert_eq!(check_config_match(&cfg, &cfg), Ok(()));

        let mut fewer = cfg.clone();
        fewer.extra_disks.pop();
        for (stored, target) in [(&cfg, &fewer), (&fewer, &cfg)] {
            assert_eq!(
                check_config_match(stored, target),
                Err(Error::SnapshotConfigMismatch {
                    field: "extra.disks"
                })
            );
        }

        let mut swapped = cfg.clone();
        swapped.extra_disks.swap(0, 1);
        assert_eq!(
            check_config_match(&cfg, &swapped),
            Err(Error::SnapshotConfigMismatch {
                field: "extra.disks.sectors"
            })
        );

        let mut writable = cfg.clone();
        writable.extra_disks[0].read_only = false;
        assert_eq!(
            check_config_match(&cfg, &writable),
            Err(Error::SnapshotConfigMismatch {
                field: "extra.disks.read_only"
            })
        );

        let mut other_queue = cfg.clone();
        other_queue.extra_disks[1].queue_size = 64;
        assert_eq!(
            check_config_match(&cfg, &other_queue),
            Err(Error::SnapshotConfigMismatch {
                field: "extra.disks.queue_size"
            })
        );
    }

    fn sample_mapped(
        agent: bool,
        disks: bool,
    ) -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
        let (mut cfg, platform_cfg, isa, mut devices) = if disks {
            sample_extra_disks(agent)
        } else {
            let mut sample = sample_with_disk();
            if agent {
                sample.0.agent_channel = Some(AgentChannelConfig {
                    input_queue_size: 64,
                });
                let console = sample.3.transports[0].clone();
                sample.3.transports.push(console);
            }
            sample
        };
        cfg.mapped = vec![PMEM_ALIGN, 3 * PMEM_ALIGN];
        let block = devices.transports[1].clone();
        devices.transports.push(block.clone());
        devices.transports.push(block);
        (cfg, platform_cfg, isa, devices)
    }

    #[test]
    fn snapshot_codec_round_trips_mapped_devices_with_and_without_disks_and_agent_channel() {
        for (agent, disks) in [(false, false), (false, true), (true, false), (true, true)] {
            let (cfg, platform_cfg, isa, devices) = sample_mapped(agent, disks);
            let blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &devices,
                b"view",
            )
            .expect("encode");
            let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
                .expect("decode");
            assert_eq!(decoded.config, cfg, "agent={agent} disks={disks}");
            assert_eq!(decoded.devices, devices, "agent={agent} disks={disks}");

            // The list is a count and one length each, after the disk list.
            let section = config_section(&blob);
            let mut list = vec![2u8];
            list.extend_from_slice(&PMEM_ALIGN.to_le_bytes());
            list.extend_from_slice(&(3 * PMEM_ALIGN).to_le_bytes());
            assert_eq!(section[section.len() - list.len()..], list);
            if !disks {
                let before = section.len() - list.len();
                assert_eq!(section[before - 1], 0, "an empty disk list is spelled out");
                if !agent {
                    assert_eq!(section[before - 2], 0, "and so is no agent channel");
                }
            }

            // One transport per configured device: a state with one fewer is refused.
            let mut short = devices.clone();
            short.transports.pop();
            let short_blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &short,
                b"view",
            )
            .expect("encode short");
            assert_eq!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &short_blob),
                Err(Error::SnapshotMalformed("virtio transport count mismatch")),
                "agent={agent} disks={disks}"
            );
        }
    }

    #[test]
    fn snapshot_decoder_rejects_bad_mapped_lengths_and_truncated_lists() {
        for disks in [false, true] {
            let (cfg, platform_cfg, isa, devices) = sample_mapped(false, disks);
            let blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &devices,
                b"view",
            )
            .expect("encode");
            let section = config_section(&blob).to_vec();
            // The mapped list: count (2), then two lengths.
            let list = section.len() - (1 + 2 * 8);
            assert_eq!(section[list], 2);

            for cut in list + 1..section.len() {
                assert_eq!(
                    decode_snapshot(
                        HostArch::SNAPSHOT_MAGIC,
                        HostArch::MAX_VCPUS,
                        &with_config_section(&blob, &section[..cut])
                    ),
                    Err(Error::SnapshotTruncated),
                    "disks={disks} cut={cut}"
                );
            }

            // Without the list, what is left is the same machine with no mapped device. With
            // disks that is a state with too many transports; without, an empty disk list that
            // nothing follows, which has a shorter spelling.
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &section[..list])
                ),
                Err(Error::SnapshotMalformed(if disks {
                    "virtio transport count mismatch"
                } else {
                    "non-canonical empty extra disk list"
                })),
                "disks={disks}"
            );
            let mut empty_list = section[..list].to_vec();
            empty_list.push(0);
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &empty_list)
                ),
                Err(Error::SnapshotMalformed(
                    "non-canonical empty mapped device list"
                )),
                "disks={disks}"
            );

            for bad in [0, 4096, PMEM_ALIGN - 1, PMEM_ALIGN + 4096, u64::MAX] {
                for which in 0..2 {
                    let mut bad_len = section.clone();
                    bad_len[list + 1 + which * 8..][..8].copy_from_slice(&bad.to_le_bytes());
                    assert_eq!(
                        decode_snapshot(
                            HostArch::SNAPSHOT_MAGIC,
                            HostArch::MAX_VCPUS,
                            &with_config_section(&blob, &bad_len)
                        ),
                        Err(Error::SnapshotMalformed("invalid mapped device length")),
                        "disks={disks} length={bad} which={which}"
                    );
                }
            }

            // A count above what the transports carry is a mismatch, not an allocation.
            let mut many = section.clone();
            many[list] = 255;
            many.extend(std::iter::repeat_n(PMEM_ALIGN.to_le_bytes(), 253).flatten());
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &many)
                ),
                Err(Error::SnapshotMalformed("virtio transport count mismatch")),
                "disks={disks}"
            );

            let mut trailing = section.clone();
            trailing.push(0);
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &trailing)
                ),
                Err(Error::SnapshotMalformed("non-canonical disabled net flag")),
                "disks={disks}"
            );
        }
    }

    #[test]
    fn config_match_names_the_mapped_field_that_differs() {
        let (cfg, ..) = sample_mapped(true, true);
        assert_eq!(check_config_match(&cfg, &cfg), Ok(()));

        let mut fewer = cfg.clone();
        fewer.mapped.pop();
        let mut none = cfg.clone();
        none.mapped.clear();
        for other in [&fewer, &none] {
            for (stored, target) in [(&cfg, other), (other, &cfg)] {
                assert_eq!(
                    check_config_match(stored, target),
                    Err(Error::SnapshotConfigMismatch {
                        field: "extra.mapped"
                    })
                );
            }
        }

        let mut swapped = cfg.clone();
        swapped.mapped.swap(0, 1);
        let mut longer = cfg.clone();
        longer.mapped[1] += PMEM_ALIGN;
        for other in [&swapped, &longer] {
            assert_eq!(
                check_config_match(&cfg, other),
                Err(Error::SnapshotConfigMismatch {
                    field: "extra.mapped.len"
                })
            );
        }
    }

    fn sample_net(
        agent: bool,
        disks: bool,
        mapped: bool,
    ) -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
        let (mut cfg, platform_cfg, isa, mut devices) = if mapped {
            sample_mapped(agent, disks)
        } else if disks {
            sample_extra_disks(agent)
        } else {
            let mut sample = sample_with_disk();
            if agent {
                sample.0.agent_channel = Some(AgentChannelConfig {
                    input_queue_size: 64,
                });
                let console = sample.3.transports[0].clone();
                sample.3.transports.push(console);
            }
            sample
        };
        cfg.net = Some(NetSnapshotConfig {
            mac: [0x02, 0x72, 0x76, 0x00, 0x00, 0x42],
            mtu: 1420,
            queue_size: 128,
        });
        let mut net_transport = devices.transports[0].clone();
        net_transport.device_type = crate::net::VIRTIO_ID_NET;
        devices.transports.push(net_transport);
        (cfg, platform_cfg, isa, devices)
    }

    #[test]
    fn snapshot_codec_round_trips_net_with_all_optional_combinations() {
        for agent in [false, true] {
            for disks in [false, true] {
                for mapped in [false, true] {
                    let (cfg, platform_cfg, isa, devices) = sample_net(agent, disks, mapped);
                    let blob = encode_snapshot(
                        HostArch::SNAPSHOT_MAGIC,
                        &cfg,
                        &platform_cfg,
                        &isa,
                        &devices,
                        b"view",
                    )
                    .expect("encode");
                    let decoded =
                        decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
                            .expect("decode");
                    assert_eq!(
                        decoded.config, cfg,
                        "agent={agent} disks={disks} mapped={mapped}"
                    );
                    assert_eq!(
                        decoded.devices, devices,
                        "agent={agent} disks={disks} mapped={mapped}"
                    );

                    // One fewer transport is rejected.
                    let mut short = devices.clone();
                    short.transports.pop();
                    let short_blob = encode_snapshot(
                        HostArch::SNAPSHOT_MAGIC,
                        &cfg,
                        &platform_cfg,
                        &isa,
                        &short,
                        b"view",
                    )
                    .expect("encode short");
                    assert_eq!(
                        decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &short_blob),
                        Err(Error::SnapshotMalformed("virtio transport count mismatch"))
                    );
                }
            }
        }
    }

    #[test]
    fn snapshot_decoder_rejects_malformed_net_fields_and_trailing_bytes() {
        let (cfg, platform_cfg, isa, devices) = sample_net(false, false, false);
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        let section = config_section(&blob).to_vec();
        // Net trailer is 11 bytes: flag(1) + mac(6) + mtu(2) + queue_size(2).
        let net_off = section.len() - 11;
        assert_eq!(section[net_off], 1);

        // Truncated net trailer.
        for cut in net_off + 1..section.len() {
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &section[..cut])
                ),
                Err(Error::SnapshotTruncated),
                "cut={cut}"
            );
        }

        // Invalid has_net flag (2).
        let mut bad_flag = section.clone();
        bad_flag[net_off] = 2;
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &bad_flag)
            ),
            Err(Error::SnapshotMalformed("invalid has_net flag"))
        );

        // Non-canonical disabled net flag (0).
        let mut disabled = section[..net_off + 1].to_vec();
        disabled[net_off] = 0;
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &disabled)
            ),
            Err(Error::SnapshotMalformed("non-canonical disabled net flag"))
        );

        // Zero MAC and multicast MAC.
        for bad_mac in [[0u8; 6], [0x01, 0x00, 0x00, 0x00, 0x00, 0x01]] {
            let mut bad = section.clone();
            bad[net_off + 1..net_off + 7].copy_from_slice(&bad_mac);
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &bad)
                ),
                Err(Error::SnapshotMalformed("invalid net MAC address"))
            );
        }

        // Invalid MTU (< 68).
        for bad_mtu in [0u16, 67] {
            let mut bad = section.clone();
            bad[net_off + 7..net_off + 9].copy_from_slice(&bad_mtu.to_le_bytes());
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &bad)
                ),
                Err(Error::SnapshotMalformed("invalid net MTU"))
            );
        }

        // Invalid queue_size.
        for bad_q in [0u16, 1, 3, 512] {
            let mut bad = section.clone();
            bad[net_off + 9..net_off + 11].copy_from_slice(&bad_q.to_le_bytes());
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &bad)
                ),
                Err(Error::SnapshotMalformed("invalid net queue_size"))
            );
        }

        // Trailing bytes after net.
        let mut trailing = section.clone();
        trailing.push(0);
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &trailing)
            ),
            Err(Error::SnapshotMalformed(
                "trailing bytes in machine config section"
            ))
        );
    }

    #[test]
    fn config_match_names_the_net_field_that_differs() {
        let (cfg, ..) = sample_net(false, false, false);
        assert_eq!(check_config_match(&cfg, &cfg), Ok(()));

        let mut none = cfg.clone();
        none.net = None;
        for (stored, target) in [(&cfg, &none), (&none, &cfg)] {
            assert_eq!(
                check_config_match(stored, target),
                Err(Error::SnapshotConfigMismatch { field: "net" })
            );
        }

        let mut bad_mac = cfg.clone();
        bad_mac.net.as_mut().unwrap().mac[5] ^= 1;
        assert_eq!(
            check_config_match(&cfg, &bad_mac),
            Err(Error::SnapshotConfigMismatch { field: "net.mac" })
        );

        let mut bad_mtu = cfg.clone();
        bad_mtu.net.as_mut().unwrap().mtu = 1500;
        assert_eq!(
            check_config_match(&cfg, &bad_mtu),
            Err(Error::SnapshotConfigMismatch { field: "net.mtu" })
        );

        let mut bad_q = cfg.clone();
        bad_q.net.as_mut().unwrap().queue_size = 64;
        assert_eq!(
            check_config_match(&cfg, &bad_q),
            Err(Error::SnapshotConfigMismatch {
                field: "net.queue_size"
            })
        );
    }
}
