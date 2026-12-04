//! Deterministic binary codec (`RVGS`) for [`GpuSnapshotImage`].

use rvisor_kernel_core::{ExtentRun, GuestRange, RegionId};
use rvisor_protocol::BlobId;

use crate::nvidia::GpuUuid;
use crate::object_tree::{
    RmClientHandle, RmObjectHandle, RmObjectKind, RmObjectSnapshotEntry, RmObjectTreeSnapshot,
};
use crate::passthrough::BrokerFdId;
use crate::pinned::{AddressSpaceId, PinId, PinnedSnapshotRecord};

use super::{
    CheckpointArtifact, CheckpointStorageMode, CheckpointedProcess, GpuExtentRef, GpuHardwareSpec,
    GpuSnapshotState, SnapshotError,
};

/// Magic header for serialized [`GpuSnapshotImage`] binaries.
pub const GPU_SNAPSHOT_MAGIC: [u8; 4] = *b"RVGS";
/// Current binary format version for [`GpuSnapshotImage`].
pub const GPU_SNAPSHOT_VERSION: u16 = 1;

/// Complete serializable GPU snapshot image.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuSnapshotImage {
    pub hardware: GpuHardwareSpec,
    pub state: GpuSnapshotState,
    pub cuda_processes: Vec<CheckpointedProcess>,
    pub pinned_extents: Vec<PinnedSnapshotRecord>,
    /// Aggregated first-class custom-storage GPU extent references for manifest GC.
    pub custom_storage_extents: Vec<GpuExtentRef>,
}

impl GpuSnapshotImage {
    /// Encode the complete [`GpuSnapshotImage`] into a deterministic binary blob.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&GPU_SNAPSHOT_MAGIC);
        out.extend_from_slice(&GPU_SNAPSHOT_VERSION.to_le_bytes());

        // Hardware spec.
        write_str(&mut out, &self.hardware.model_name);
        out.extend_from_slice(&self.hardware.pci_vendor_id.to_le_bytes());
        out.extend_from_slice(&self.hardware.pci_device_id.to_le_bytes());
        write_str(&mut out, &self.hardware.driver_version);
        write_opt_str(&mut out, self.hardware.slice_profile.as_deref());
        write_u32(&mut out, self.hardware.gpu_uuids.len() as u32);
        for u in &self.hardware.gpu_uuids {
            out.extend_from_slice(u.as_bytes());
        }

        // Snapshot state.
        out.extend_from_slice(&self.state.headroom_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.tracked_vram_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.guest_ram_checkpoint_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.spilled_bytes.to_le_bytes());
        write_opt_u64(&mut out, self.state.spill_window_bytes);
        out.push(self.state.storage_mode as u8);
        out.push(u8::from(self.state.gate_armed));
        write_u32(&mut out, self.state.parked_tasks.len() as u32);
        for &tid in &self.state.parked_tasks {
            write_u32(&mut out, tid);
        }

        // Object tree snapshot.
        out.extend_from_slice(&self.state.object_tree.total_device_vram_bytes.to_le_bytes());
        out.extend_from_slice(&self.state.object_tree.total_uvm_bytes.to_le_bytes());
        write_u32(&mut out, self.state.object_tree.entries.len() as u32);
        for entry in &self.state.object_tree.entries {
            write_u32(&mut out, entry.client.0);
            write_u32(&mut out, entry.object.0);
            write_opt_u32(&mut out, entry.parent.map(|p| p.0));
            encode_rm_kind(&mut out, entry.kind);
            write_u32(&mut out, entry.extra_deps.len() as u32);
            for &(c, o) in &entry.extra_deps {
                write_u32(&mut out, c.0);
                write_u32(&mut out, o.0);
            }
        }

        // CUDA processes.
        write_u32(&mut out, self.cuda_processes.len() as u32);
        for proc_rec in &self.cuda_processes {
            write_u32(&mut out, proc_rec.tgid);
            write_opt_u32(&mut out, proc_rec.restore_thread_tid);
            write_bytes(&mut out, &proc_rec.artifact.opaque_driver_bytes);
            out.extend_from_slice(&proc_rec.artifact.guest_ram_bytes.to_le_bytes());
            write_u32(&mut out, proc_rec.artifact.custom_extents.len() as u32);
            for ext in &proc_rec.artifact.custom_extents {
                encode_gpu_extent_ref(&mut out, ext);
            }
        }

        // Pinned extents.
        write_u32(&mut out, self.pinned_extents.len() as u32);
        for rec in &self.pinned_extents {
            out.extend_from_slice(&rec.pin_id.0.to_le_bytes());
            write_u32(&mut out, rec.owner_fd.0);
            out.extend_from_slice(&rec.address_space.0.to_le_bytes());
            out.extend_from_slice(&rec.guest_range.start.to_le_bytes());
            out.extend_from_slice(&rec.guest_range.len.to_le_bytes());
            out.extend_from_slice(&rec.extent.region.0.to_le_bytes());
            out.extend_from_slice(&rec.extent.offset.to_le_bytes());
            out.extend_from_slice(&rec.extent.len.to_le_bytes());
            write_bytes(&mut out, &rec.bytes);
        }

        // Top-level custom storage extent refs.
        write_u32(&mut out, self.custom_storage_extents.len() as u32);
        for ext in &self.custom_storage_extents {
            encode_gpu_extent_ref(&mut out, ext);
        }

        out
    }

    /// Decode a [`GpuSnapshotImage`] from bytes produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = ByteReader { buf: bytes, pos: 0 };
        let magic = r.read_fixed::<4>()?;
        if magic != GPU_SNAPSHOT_MAGIC {
            return Err(SnapshotError::CodecError(
                "invalid GPU snapshot magic".into(),
            ));
        }
        let version = r.read_u16()?;
        if version != GPU_SNAPSHOT_VERSION {
            return Err(SnapshotError::CodecError(format!(
                "unsupported GPU snapshot version {version}"
            )));
        }

        // Hardware spec.
        const MAX_SNAPSHOT_RECORDS: usize = 1_000_000;
        const GPU_EXTENT_REF_WIRE_LEN: usize = 33 + 24 + 16 + 4 + 8;

        let model_name = r.read_str()?;
        let pci_vendor_id = r.read_u16()?;
        let pci_device_id = r.read_u16()?;
        let driver_version = r.read_str()?;
        let slice_profile = r.read_opt_str()?;
        let (uuid_count, uuid_cap) =
            r.read_bounded_count(16, crate::nvidia::NV_MAX_DEVICES, "gpu_uuids")?;
        let mut gpu_uuids = Vec::with_capacity(uuid_cap);
        for _ in 0..uuid_count {
            gpu_uuids.push(GpuUuid(r.read_fixed::<16>()?));
        }
        let hardware = GpuHardwareSpec {
            model_name,
            pci_vendor_id,
            pci_device_id,
            driver_version,
            slice_profile,
            gpu_uuids,
        };

        // Snapshot state.
        let headroom_bytes = r.read_u64()?;
        let tracked_vram_bytes = r.read_u64()?;
        let guest_ram_checkpoint_bytes = r.read_u64()?;
        let spilled_bytes = r.read_u64()?;
        let spill_window_bytes = r.read_opt_u64()?;
        let storage_mode = match r.read_u8()? {
            0 => CheckpointStorageMode::GuestRam,
            1 => CheckpointStorageMode::CustomStorage,
            other => {
                return Err(SnapshotError::CodecError(format!(
                    "invalid storage mode {other}"
                )));
            }
        };
        let gate_armed = r.read_bool("gate_armed")?;
        let (parked_count, parked_cap) =
            r.read_bounded_count(4, MAX_SNAPSHOT_RECORDS, "parked_tasks")?;
        let mut parked_tasks = Vec::with_capacity(parked_cap);
        for _ in 0..parked_count {
            parked_tasks.push(r.read_u32()?);
        }

        // Object tree.
        let total_device_vram_bytes = r.read_u64()?;
        let total_uvm_bytes = r.read_u64()?;
        let (entry_count, entry_cap) =
            r.read_bounded_count(14, MAX_SNAPSHOT_RECORDS, "object_tree.entries")?;
        let mut entries = Vec::with_capacity(entry_cap);
        for _ in 0..entry_count {
            let client = RmClientHandle(r.read_u32()?);
            let object = RmObjectHandle(r.read_u32()?);
            let parent = r.read_opt_u32()?.map(RmObjectHandle);
            let kind = decode_rm_kind(&mut r)?;
            let (dep_count, dep_cap) =
                r.read_bounded_count(8, MAX_SNAPSHOT_RECORDS, "object_tree.extra_deps")?;
            let mut extra_deps = Vec::with_capacity(dep_cap);
            for _ in 0..dep_count {
                extra_deps.push((RmClientHandle(r.read_u32()?), RmObjectHandle(r.read_u32()?)));
            }
            entries.push(RmObjectSnapshotEntry {
                client,
                object,
                parent,
                kind,
                extra_deps,
            });
        }
        let object_tree = RmObjectTreeSnapshot {
            entries,
            total_device_vram_bytes,
            total_uvm_bytes,
        };

        // CUDA processes.
        let (proc_count, proc_cap) =
            r.read_bounded_count(21, MAX_SNAPSHOT_RECORDS, "cuda_processes")?;
        let mut cuda_processes = Vec::with_capacity(proc_cap);
        for _ in 0..proc_count {
            let tgid = r.read_u32()?;
            let restore_thread_tid = r.read_opt_u32()?;
            let opaque_driver_bytes = r.read_bytes()?;
            let guest_ram_bytes = r.read_u64()?;
            let (ext_count, ext_cap) = r.read_bounded_count(
                GPU_EXTENT_REF_WIRE_LEN,
                MAX_SNAPSHOT_RECORDS,
                "artifact.custom_extents",
            )?;
            let mut custom_extents = Vec::with_capacity(ext_cap);
            for _ in 0..ext_count {
                custom_extents.push(decode_gpu_extent_ref(&mut r)?);
            }
            cuda_processes.push(CheckpointedProcess {
                tgid,
                restore_thread_tid,
                artifact: CheckpointArtifact {
                    tgid,
                    opaque_driver_bytes,
                    guest_ram_bytes,
                    custom_extents,
                },
            });
        }

        // Pinned extents.
        let (pin_count, pin_cap) =
            r.read_bounded_count(64, MAX_SNAPSHOT_RECORDS, "pinned_extents")?;
        let mut pinned_extents = Vec::with_capacity(pin_cap);
        for _ in 0..pin_count {
            let pin_id = PinId(r.read_u64()?);
            let owner_fd = BrokerFdId(r.read_u32()?);
            let address_space = AddressSpaceId(r.read_u64()?);
            let guest_range = GuestRange::new(r.read_u64()?, r.read_u64()?);
            let extent = ExtentRun {
                region: RegionId(r.read_u64()?),
                offset: r.read_u64()?,
                len: r.read_u64()?,
            };
            let bytes = r.read_bytes()?;
            if guest_range.end().is_none()
                || guest_range.len != extent.len
                || extent.offset.checked_add(extent.len).is_none()
                || extent.len != bytes.len() as u64
            {
                return Err(SnapshotError::CodecError(
                    "malformed pinned_extent range or byte length mismatch".into(),
                ));
            }
            pinned_extents.push(PinnedSnapshotRecord {
                pin_id,
                owner_fd,
                address_space,
                guest_range,
                extent,
                bytes,
            });
        }

        // Custom storage extents.
        let (custom_count, custom_cap) = r.read_bounded_count(
            GPU_EXTENT_REF_WIRE_LEN,
            MAX_SNAPSHOT_RECORDS,
            "custom_storage_extents",
        )?;
        let mut custom_storage_extents = Vec::with_capacity(custom_cap);
        for _ in 0..custom_count {
            custom_storage_extents.push(decode_gpu_extent_ref(&mut r)?);
        }

        if r.pos != r.buf.len() {
            return Err(SnapshotError::CodecError(format!(
                "trailing {} byte(s) in GPU snapshot",
                r.buf.len() - r.pos
            )));
        }

        Ok(Self {
            hardware,
            state: GpuSnapshotState {
                headroom_bytes,
                tracked_vram_bytes,
                guest_ram_checkpoint_bytes,
                spilled_bytes,
                spill_window_bytes,
                storage_mode,
                gate_armed,
                parked_tasks,
                object_tree,
            },
            cuda_processes,
            pinned_extents,
            custom_storage_extents,
        })
    }
}

fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_opt_u32(out: &mut Vec<u8>, v: Option<u32>) {
    match v {
        Some(x) => {
            out.push(1);
            write_u32(out, x);
        }
        None => out.push(0),
    }
}

fn write_opt_u64(out: &mut Vec<u8>, v: Option<u64>) {
    match v {
        Some(x) => {
            out.push(1);
            out.extend_from_slice(&x.to_le_bytes());
        }
        None => out.push(0),
    }
}

fn write_bytes(out: &mut Vec<u8>, b: &[u8]) {
    write_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_bytes(out, s.as_bytes());
}

fn write_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(v) => {
            out.push(1);
            write_str(out, v);
        }
        None => out.push(0),
    }
}

fn encode_gpu_extent_ref(out: &mut Vec<u8>, ext: &GpuExtentRef) {
    out.extend_from_slice(&ext.blob_id.to_bytes());
    out.extend_from_slice(&ext.extent.region.0.to_le_bytes());
    out.extend_from_slice(&ext.extent.offset.to_le_bytes());
    out.extend_from_slice(&ext.extent.len.to_le_bytes());
    out.extend_from_slice(ext.gpu_uuid.as_bytes());
    write_u32(out, ext.tgid);
    out.extend_from_slice(&ext.byte_len.to_le_bytes());
}

fn encode_rm_kind(out: &mut Vec<u8>, kind: RmObjectKind) {
    match kind {
        RmObjectKind::RootClient => out.push(0),
        RmObjectKind::Device { virtual_gpu_index } => {
            out.push(1);
            write_u32(out, virtual_gpu_index);
        }
        RmObjectKind::SubDevice { virtual_gpu_index } => {
            out.push(2);
            write_u32(out, virtual_gpu_index);
        }
        RmObjectKind::ComputeContext => out.push(3),
        RmObjectKind::DeviceMemory { bytes } => {
            out.push(4);
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        RmObjectKind::HostPinnedMemory { pin_id } => {
            out.push(5);
            out.extend_from_slice(&pin_id.0.to_le_bytes());
        }
        RmObjectKind::UvmAllocation { bytes } => {
            out.push(6);
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        RmObjectKind::GraphicsContext => out.push(7),
        RmObjectKind::VideoContext => out.push(8),
        RmObjectKind::MigPartitionRef { gi_id, ci_id } => {
            out.push(9);
            write_u32(out, gi_id);
            write_u32(out, ci_id);
        }
        RmObjectKind::ImexSession => out.push(10),
        RmObjectKind::ShareableExportHandle => out.push(11),
        RmObjectKind::MulticastObject => out.push(12),
        RmObjectKind::EventOsDescriptor { broker_fd } => {
            out.push(13);
            write_u32(out, broker_fd.0);
        }
        RmObjectKind::MiscNonRestorable { class_id } => {
            out.push(14);
            write_u32(out, class_id);
        }
    }
}

struct ByteReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| SnapshotError::CodecError("length overflow".into()))?;
        if end > self.buf.len() {
            return Err(SnapshotError::CodecError(
                "unexpected EOF in snapshot".into(),
            ));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_fixed<const N: usize>(&mut self) -> Result<[u8; N], SnapshotError> {
        let s = self.read_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_bounded_count(
        &mut self,
        min_entry_bytes: usize,
        max_count: usize,
        field: &'static str,
    ) -> Result<(usize, usize), SnapshotError> {
        let count = self.read_u32()? as usize;
        if count > max_count {
            return Err(SnapshotError::CodecError(format!(
                "{field} count {count} exceeds cap {max_count}"
            )));
        }
        if let Some(max_possible) = self.remaining().checked_div(min_entry_bytes)
            && count > max_possible
        {
            return Err(SnapshotError::CodecError(format!(
                "{field} count {count} exceeds remaining payload capacity ({max_possible})"
            )));
        }
        Ok((count, count.min(1024)))
    }

    fn read_bool(&mut self, field: &'static str) -> Result<bool, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(SnapshotError::CodecError(format!(
                "invalid boolean byte {v} for {field}"
            ))),
        }
    }

    fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.read_fixed::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.read_fixed::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.read_fixed::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.read_fixed::<8>()?))
    }

    fn read_opt_u32(&mut self) -> Result<Option<u32>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u32()?)),
            v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
        }
    }

    fn read_opt_u64(&mut self) -> Result<Option<u64>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
        }
    }

    fn read_bytes(&mut self) -> Result<Vec<u8>, SnapshotError> {
        let len = self.read_u32()? as usize;
        Ok(self.read_slice(len)?.to_vec())
    }

    fn read_str(&mut self) -> Result<String, SnapshotError> {
        let bytes = self.read_bytes()?;
        String::from_utf8(bytes)
            .map_err(|_| SnapshotError::CodecError("invalid UTF-8 string".into()))
    }

    fn read_opt_str(&mut self) -> Result<Option<String>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str()?)),
            v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
        }
    }
}

fn decode_gpu_extent_ref(r: &mut ByteReader<'_>) -> Result<GpuExtentRef, SnapshotError> {
    let blob_id = BlobId::from_bytes(r.read_fixed::<33>()?);
    let extent = ExtentRun {
        region: RegionId(r.read_u64()?),
        offset: r.read_u64()?,
        len: r.read_u64()?,
    };
    let gpu_uuid = GpuUuid(r.read_fixed::<16>()?);
    let tgid = r.read_u32()?;
    let byte_len = r.read_u64()?;
    Ok(GpuExtentRef {
        blob_id,
        extent,
        gpu_uuid,
        tgid,
        byte_len,
    })
}

fn decode_rm_kind(r: &mut ByteReader<'_>) -> Result<RmObjectKind, SnapshotError> {
    match r.read_u8()? {
        0 => Ok(RmObjectKind::RootClient),
        1 => Ok(RmObjectKind::Device {
            virtual_gpu_index: r.read_u32()?,
        }),
        2 => Ok(RmObjectKind::SubDevice {
            virtual_gpu_index: r.read_u32()?,
        }),
        3 => Ok(RmObjectKind::ComputeContext),
        4 => Ok(RmObjectKind::DeviceMemory {
            bytes: r.read_u64()?,
        }),
        5 => Ok(RmObjectKind::HostPinnedMemory {
            pin_id: PinId(r.read_u64()?),
        }),
        6 => Ok(RmObjectKind::UvmAllocation {
            bytes: r.read_u64()?,
        }),
        7 => Ok(RmObjectKind::GraphicsContext),
        8 => Ok(RmObjectKind::VideoContext),
        9 => Ok(RmObjectKind::MigPartitionRef {
            gi_id: r.read_u32()?,
            ci_id: r.read_u32()?,
        }),
        10 => Ok(RmObjectKind::ImexSession),
        11 => Ok(RmObjectKind::ShareableExportHandle),
        12 => Ok(RmObjectKind::MulticastObject),
        13 => Ok(RmObjectKind::EventOsDescriptor {
            broker_fd: BrokerFdId(r.read_u32()?),
        }),
        14 => Ok(RmObjectKind::MiscNonRestorable {
            class_id: r.read_u32()?,
        }),
        tag => Err(SnapshotError::CodecError(format!(
            "unknown RmObjectKind tag {tag}"
        ))),
    }
}
