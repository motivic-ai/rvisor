//! Versioned binary encoding and decoding for Vivid machine state.

use crate::agent_channel::AgentChannelConfig;
use crate::block::MIN_QUEUE_SIZE;
use crate::error::Error;
use crate::mem::GuestAddress;
use crate::mmio::MmioTransportState;
use crate::queue::{MAX_QUEUE_SIZE, QueueState};
use crate::serial::Serial8250State;

const SNAPSHOT_VERSION: u32 = 1;

const MAX_SNAPSHOT_TRANSPORTS: usize = 3;
const MAX_SNAPSHOT_QUEUES: usize = 2;
const QUEUE_ENCODED_BYTES: usize = 34;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RootDiskSnapshotConfig {
    pub sectors: u64,
    pub read_only: bool,
    pub queue_size: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MachineSnapshotConfig {
    pub ram_bytes: u64,
    pub vcpus: u8,
    pub console_output_capacity: usize,
    pub console_input_capacity: usize,
    pub console_input_queue_size: u16,
    pub root_disk: Option<RootDiskSnapshotConfig>,
    pub agent_channel: Option<AgentChannelConfig>,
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
    pub devices: DeviceSnapshotState,
}

fn push_section(out: &mut Vec<u8>, data: &[u8]) -> Result<(), Error> {
    let len = u32::try_from(data.len())
        .map_err(|_| Error::SnapshotMalformed("section exceeds u32 byte length"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(())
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
            out.extend_from_slice(&disk.sectors.to_le_bytes());
            out.push(u8::from(disk.read_only));
            out.extend_from_slice(&disk.queue_size.to_le_bytes());
        }
    }
    // Omit when disabled so snapshots without an agent channel remain byte-identical to v1.
    if let Some(ac) = cfg.agent_channel {
        out.push(1);
        out.extend_from_slice(&ac.input_queue_size.to_le_bytes());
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
) -> Result<Vec<u8>, Error> {
    let cfg_sec = encode_config_section(config)?;
    let dev_sec = encode_devices_section(devices)?;

    let mut out = Vec::with_capacity(
        magic.len()
            + 4
            + 16
            + cfg_sec.len()
            + platform_config.len()
            + isa_state.len()
            + dev_sec.len(),
    );
    out.extend_from_slice(magic);
    out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    push_section(&mut out, &cfg_sec)?;
    push_section(&mut out, platform_config)?;
    push_section(&mut out, isa_state)?;
    push_section(&mut out, &dev_sec)?;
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
        let sectors = r.read_u64()?;
        let read_only = r.read_bool("invalid root_disk read_only flag")?;
        let queue_size = r.read_u16()?;
        if queue_size < MIN_QUEUE_SIZE
            || !queue_size.is_power_of_two()
            || queue_size > MAX_QUEUE_SIZE
        {
            return Err(Error::SnapshotMalformed("invalid root_disk queue_size"));
        }
        Some(RootDiskSnapshotConfig {
            sectors,
            read_only,
            queue_size,
        })
    } else {
        None
    };
    let agent_channel = if r.has_remaining() {
        let enabled = r.read_bool("invalid has_agent_channel flag")?;
        if !enabled {
            return Err(Error::SnapshotMalformed(
                "non-canonical disabled agent_channel flag",
            ));
        }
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
    r.finish("trailing bytes in machine config section")?;
    Ok(MachineSnapshotConfig {
        ram_bytes,
        vcpus,
        console_output_capacity,
        console_input_capacity,
        console_input_queue_size,
        root_disk,
        agent_channel,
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

    let cfg_sec = r.read_section()?;
    let platform_config = r.read_section()?;
    let isa_state = r.read_section()?;
    let dev_sec = r.read_section()?;
    r.finish("trailing bytes after snapshot sections")?;

    let config = decode_config_section(cfg_sec, max_vcpus)?;
    let expected_transports =
        1 + usize::from(config.root_disk.is_some()) + usize::from(config.agent_channel.is_some());
    let devices = decode_devices_section(dev_sec, expected_transports)?;

    Ok(DecodedSnapshot {
        config,
        platform_config,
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
        (Some(s), Some(t)) => {
            if s.sectors != t.sectors {
                return Err(Error::SnapshotConfigMismatch {
                    field: "root_disk.sectors",
                });
            }
            if s.read_only != t.read_only {
                return Err(Error::SnapshotConfigMismatch {
                    field: "root_disk.read_only",
                });
            }
            if s.queue_size != t.queue_size {
                return Err(Error::SnapshotConfigMismatch {
                    field: "root_disk.queue_size",
                });
            }
        }
    }
    match (stored.agent_channel, target.agent_channel) {
        (None, None) => Ok(()),
        (Some(_), None) | (None, Some(_)) => Err(Error::SnapshotConfigMismatch {
            field: "agent_channel",
        }),
        (Some(s), Some(t)) => {
            if s.input_queue_size != t.input_queue_size {
                return Err(Error::SnapshotConfigMismatch {
                    field: "agent_channel.input_queue_size",
                });
            }
            Ok(())
        }
    }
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
            root_disk: Some(RootDiskSnapshotConfig {
                sectors: 128,
                read_only: true,
                queue_size: 64,
            }),
            agent_channel: None,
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

    #[test]
    fn snapshot_codec_round_trips_with_and_without_root_disk() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
        )
        .expect("encode with disk");
        let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
            .expect("decode with disk");
        assert_eq!(decoded.config, cfg);
        assert_eq!(decoded.platform_config, platform_cfg.as_slice());
        assert_eq!(decoded.isa_state, isa.as_slice());
        assert_eq!(decoded.devices, devices);

        let mut cfg_no_disk = cfg;
        cfg_no_disk.root_disk = None;
        let mut dev_no_disk = devices;
        dev_no_disk.transports.truncate(1);
        let blob2 = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg_no_disk,
            &platform_cfg,
            &isa,
            &dev_no_disk,
        )
        .expect("encode without disk");
        let decoded2 = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob2)
            .expect("decode without disk");
        assert_eq!(decoded2.config, cfg_no_disk);
        assert_eq!(decoded2.devices, dev_no_disk);
    }

    #[test]
    fn snapshot_decoder_rejects_other_architecture_magic() {
        let (cfg, platform_cfg, isa, devices) = sample_with_disk();
        let other_blob = encode_snapshot(OTHER_ARCH_MAGIC, &cfg, &platform_cfg, &isa, &devices)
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
        )
        .expect("encode");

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
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_magic),
            Err(Error::SnapshotBadMagic)
        );

        for ver in [0u32, 2, u32::MAX] {
            let mut bad_ver = blob.clone();
            bad_ver[8..12].copy_from_slice(&ver.to_le_bytes());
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
        )
        .expect("encode");

        // Oversized top-level section length prefixes (all 4 sections).
        let mut pos = 12usize;
        for sec_idx in 0..4 {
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
            let mut p = 12usize;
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

        let mut c = base;
        c.ram_bytes += 2 * 1024 * 1024;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch { field: "ram_bytes" })
        );

        let mut c = base;
        c.vcpus = 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch { field: "vcpus" })
        );

        let mut c = base;
        c.console_output_capacity += 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "console.output_capacity"
            })
        );

        let mut c = base;
        c.console_input_capacity += 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "console.input_capacity"
            })
        );

        let mut c = base;
        c.console_input_queue_size *= 2;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "console.input_queue_size"
            })
        );

        let mut c = base;
        c.root_disk = None;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch { field: "root_disk" })
        );
        assert_eq!(
            check_config_match(&c, &base),
            Err(Error::SnapshotConfigMismatch { field: "root_disk" })
        );

        let mut c = base;
        c.root_disk.as_mut().expect("disk").sectors += 1;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "root_disk.sectors"
            })
        );

        let mut c = base;
        c.root_disk.as_mut().expect("disk").read_only = false;
        assert_eq!(
            check_config_match(&base, &c),
            Err(Error::SnapshotConfigMismatch {
                field: "root_disk.read_only"
            })
        );

        let mut c = base;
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
            let mut cfg = base_cfg;
            cfg.console_input_queue_size = bad;
            let blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &devices,
            )
            .expect("encode");
            assert_eq!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob),
                Err(Error::SnapshotMalformed("invalid console input queue size")),
                "invalid console_input_queue_size={bad} must be refused"
            );
        }
        for good in [2u16, 4, 16, 256] {
            let mut cfg = base_cfg;
            cfg.console_input_queue_size = good;
            let blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &cfg,
                &platform_cfg,
                &isa,
                &devices,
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
        )
        .expect("encode with agent");
        let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
            .expect("decode with agent");
        assert_eq!(decoded.config, cfg);
        assert_eq!(decoded.devices, devices);

        let mut no_agent = cfg;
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

        let mut other_q = cfg;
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
        let mut no_disk_cfg = cfg;
        no_disk_cfg.root_disk = None;
        let mut no_disk_devs = devices.clone();
        no_disk_devs.transports.remove(1);
        let blob2 = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &no_disk_cfg,
            &platform_cfg,
            &isa,
            &no_disk_devs,
        )
        .expect("encode no disk with agent");
        let decoded2 = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob2)
            .expect("decode no disk with agent");
        assert_eq!(decoded2.config, no_disk_cfg);
        assert_eq!(decoded2.devices, no_disk_devs);

        for bad in [0u16, 1, 3, 257, u16::MAX] {
            let mut bad_cfg = cfg;
            bad_cfg.agent_channel = Some(AgentChannelConfig {
                input_queue_size: bad,
            });
            let bad_blob = encode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                &bad_cfg,
                &platform_cfg,
                &isa,
                &devices,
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
}
