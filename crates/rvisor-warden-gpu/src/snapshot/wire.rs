//! Deterministic binary codec (`RVGS`) for [`GpuSnapshotImage`].

use rvisor_common::bin::{BinError, BinReader, BinWriter};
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
        let mut out = BinWriter::new();
        out.put_bytes(&GPU_SNAPSHOT_MAGIC);
        out.put_u16(GPU_SNAPSHOT_VERSION);

        // Hardware spec.
        write_str(&mut out, &self.hardware.model_name);
        out.put_u16(self.hardware.pci_vendor_id);
        out.put_u16(self.hardware.pci_device_id);
        write_str(&mut out, &self.hardware.driver_version);
        write_opt_str(&mut out, self.hardware.slice_profile.as_deref());
        out.put_u32(self.hardware.gpu_uuids.len() as u32);
        for u in &self.hardware.gpu_uuids {
            out.put_bytes(u.as_bytes());
        }

        // Snapshot state.
        out.put_u64(self.state.headroom_bytes);
        out.put_u64(self.state.tracked_vram_bytes);
        out.put_u64(self.state.guest_ram_checkpoint_bytes);
        out.put_u64(self.state.spilled_bytes);
        write_opt_u64(&mut out, self.state.spill_window_bytes);
        out.put_u8(self.state.storage_mode as u8);
        out.put_bool(self.state.gate_armed);
        out.put_u32(self.state.parked_tasks.len() as u32);
        for &tid in &self.state.parked_tasks {
            out.put_u32(tid);
        }

        // Object tree snapshot.
        out.put_u64(self.state.object_tree.total_device_vram_bytes);
        out.put_u64(self.state.object_tree.total_uvm_bytes);
        out.put_u32(self.state.object_tree.entries.len() as u32);
        for entry in &self.state.object_tree.entries {
            out.put_u32(entry.client.0);
            out.put_u32(entry.object.0);
            write_opt_u32(&mut out, entry.parent.map(|p| p.0));
            encode_rm_kind(&mut out, entry.kind);
            out.put_u32(entry.extra_deps.len() as u32);
            for &(c, o) in &entry.extra_deps {
                out.put_u32(c.0);
                out.put_u32(o.0);
            }
        }

        // CUDA processes.
        out.put_u32(self.cuda_processes.len() as u32);
        for proc_rec in &self.cuda_processes {
            out.put_u32(proc_rec.tgid);
            write_opt_u32(&mut out, proc_rec.restore_thread_tid);
            write_bytes(&mut out, &proc_rec.artifact.opaque_driver_bytes);
            out.put_u64(proc_rec.artifact.guest_ram_bytes);
            out.put_u32(proc_rec.artifact.custom_extents.len() as u32);
            for ext in &proc_rec.artifact.custom_extents {
                encode_gpu_extent_ref(&mut out, ext);
            }
        }

        // Pinned extents.
        out.put_u32(self.pinned_extents.len() as u32);
        for rec in &self.pinned_extents {
            out.put_u64(rec.pin_id.0);
            out.put_u32(rec.owner_fd.0);
            out.put_u64(rec.address_space.0);
            out.put_u64(rec.guest_range.start);
            out.put_u64(rec.guest_range.len);
            out.put_u64(rec.extent.region.0);
            out.put_u64(rec.extent.offset);
            out.put_u64(rec.extent.len);
            write_bytes(&mut out, &rec.bytes);
        }

        // Top-level custom storage extent refs.
        out.put_u32(self.custom_storage_extents.len() as u32);
        for ext in &self.custom_storage_extents {
            encode_gpu_extent_ref(&mut out, ext);
        }

        out.into_vec()
    }

    /// Decode a [`GpuSnapshotImage`] from bytes produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = BinReader::new(bytes);
        let magic = r.get_exact::<4>().map_err(bin_err)?;
        if magic != GPU_SNAPSHOT_MAGIC {
            return Err(SnapshotError::CodecError(
                "invalid GPU snapshot magic".into(),
            ));
        }
        let version = r.get_u16().map_err(bin_err)?;
        if version != GPU_SNAPSHOT_VERSION {
            return Err(SnapshotError::CodecError(format!(
                "unsupported GPU snapshot version {version}"
            )));
        }

        // Hardware spec.
        const MAX_SNAPSHOT_RECORDS: usize = 1_000_000;
        const GPU_EXTENT_REF_WIRE_LEN: usize = 33 + 24 + 16 + 4 + 8;

        let model_name = read_str(&mut r)?;
        let pci_vendor_id = r.get_u16().map_err(bin_err)?;
        let pci_device_id = r.get_u16().map_err(bin_err)?;
        let driver_version = read_str(&mut r)?;
        let slice_profile = read_opt_str(&mut r)?;
        let (uuid_count, uuid_cap) =
            read_bounded_count(&mut r, crate::nvidia::NV_MAX_DEVICES, 16, "gpu_uuids")?;
        let mut gpu_uuids = Vec::with_capacity(uuid_cap);
        for _ in 0..uuid_count {
            gpu_uuids.push(GpuUuid(r.get_exact::<16>().map_err(bin_err)?));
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
        let headroom_bytes = r.get_u64().map_err(bin_err)?;
        let tracked_vram_bytes = r.get_u64().map_err(bin_err)?;
        let guest_ram_checkpoint_bytes = r.get_u64().map_err(bin_err)?;
        let spilled_bytes = r.get_u64().map_err(bin_err)?;
        let spill_window_bytes = read_opt_u64(&mut r)?;
        let storage_mode = match r.get_u8().map_err(bin_err)? {
            0 => CheckpointStorageMode::GuestRam,
            1 => CheckpointStorageMode::CustomStorage,
            other => {
                return Err(SnapshotError::CodecError(format!(
                    "invalid storage mode {other}"
                )));
            }
        };
        let gate_armed = r.get_bool().map_err(bin_err)?;
        let (parked_count, parked_cap) =
            read_bounded_count(&mut r, MAX_SNAPSHOT_RECORDS, 4, "parked_tasks")?;
        let mut parked_tasks = Vec::with_capacity(parked_cap);
        for _ in 0..parked_count {
            parked_tasks.push(r.get_u32().map_err(bin_err)?);
        }

        // Object tree.
        let total_device_vram_bytes = r.get_u64().map_err(bin_err)?;
        let total_uvm_bytes = r.get_u64().map_err(bin_err)?;
        let (entry_count, entry_cap) =
            read_bounded_count(&mut r, MAX_SNAPSHOT_RECORDS, 14, "object_tree.entries")?;
        let mut entries = Vec::with_capacity(entry_cap);
        for _ in 0..entry_count {
            let client = RmClientHandle(r.get_u32().map_err(bin_err)?);
            let object = RmObjectHandle(r.get_u32().map_err(bin_err)?);
            let parent = read_opt_u32(&mut r)?.map(RmObjectHandle);
            let kind = decode_rm_kind(&mut r)?;
            let (dep_count, dep_cap) =
                read_bounded_count(&mut r, MAX_SNAPSHOT_RECORDS, 8, "object_tree.extra_deps")?;
            let mut extra_deps = Vec::with_capacity(dep_cap);
            for _ in 0..dep_count {
                extra_deps.push((
                    RmClientHandle(r.get_u32().map_err(bin_err)?),
                    RmObjectHandle(r.get_u32().map_err(bin_err)?),
                ));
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
            read_bounded_count(&mut r, MAX_SNAPSHOT_RECORDS, 21, "cuda_processes")?;
        let mut cuda_processes = Vec::with_capacity(proc_cap);
        for _ in 0..proc_count {
            let tgid = r.get_u32().map_err(bin_err)?;
            let restore_thread_tid = read_opt_u32(&mut r)?;
            let opaque_driver_bytes = read_bytes(&mut r)?;
            let guest_ram_bytes = r.get_u64().map_err(bin_err)?;
            let (ext_count, ext_cap) = read_bounded_count(
                &mut r,
                MAX_SNAPSHOT_RECORDS,
                GPU_EXTENT_REF_WIRE_LEN,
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
            read_bounded_count(&mut r, MAX_SNAPSHOT_RECORDS, 64, "pinned_extents")?;
        let mut pinned_extents = Vec::with_capacity(pin_cap);
        for _ in 0..pin_count {
            let pin_id = PinId(r.get_u64().map_err(bin_err)?);
            let owner_fd = BrokerFdId(r.get_u32().map_err(bin_err)?);
            let address_space = AddressSpaceId(r.get_u64().map_err(bin_err)?);
            let guest_range =
                GuestRange::new(r.get_u64().map_err(bin_err)?, r.get_u64().map_err(bin_err)?);
            let extent = ExtentRun {
                region: RegionId(r.get_u64().map_err(bin_err)?),
                offset: r.get_u64().map_err(bin_err)?,
                len: r.get_u64().map_err(bin_err)?,
            };
            let bytes = read_bytes(&mut r)?;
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
        let (custom_count, custom_cap) = read_bounded_count(
            &mut r,
            MAX_SNAPSHOT_RECORDS,
            GPU_EXTENT_REF_WIRE_LEN,
            "custom_storage_extents",
        )?;
        let mut custom_storage_extents = Vec::with_capacity(custom_cap);
        for _ in 0..custom_count {
            custom_storage_extents.push(decode_gpu_extent_ref(&mut r)?);
        }

        r.finish_exact().map_err(bin_err)?;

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

fn bin_err(e: BinError) -> SnapshotError {
    SnapshotError::CodecError(e.to_string())
}

fn read_bounded_count(
    r: &mut BinReader<'_>,
    max_count: usize,
    min_entry_bytes: usize,
    label: &str,
) -> Result<(usize, usize), SnapshotError> {
    let count = r.get_u32().map_err(bin_err)? as usize;
    if count > max_count {
        return Err(SnapshotError::CodecError(format!(
            "{label} count {count} exceeds cap {max_count}"
        )));
    }
    if min_entry_bytes > 0 {
        let needed = count.checked_mul(min_entry_bytes).ok_or_else(|| {
            SnapshotError::CodecError(format!("{label} count {count} overflows byte length"))
        })?;
        if needed > r.remaining() {
            let max_possible = r.remaining() / min_entry_bytes;
            return Err(SnapshotError::CodecError(format!(
                "{label} count {count} exceeds remaining payload capacity ({max_possible})"
            )));
        }
    }
    Ok((count, count.min(1024)))
}

fn write_opt_u32(out: &mut BinWriter, v: Option<u32>) {
    match v {
        Some(x) => {
            out.put_u8(1);
            out.put_u32(x);
        }
        None => out.put_u8(0),
    }
}

fn write_opt_u64(out: &mut BinWriter, v: Option<u64>) {
    match v {
        Some(x) => {
            out.put_u8(1);
            out.put_u64(x);
        }
        None => out.put_u8(0),
    }
}

fn write_bytes(out: &mut BinWriter, b: &[u8]) {
    out.put_u32(b.len() as u32);
    out.put_bytes(b);
}

fn write_str(out: &mut BinWriter, s: &str) {
    write_bytes(out, s.as_bytes());
}

fn write_opt_str(out: &mut BinWriter, s: Option<&str>) {
    match s {
        Some(v) => {
            out.put_u8(1);
            write_str(out, v);
        }
        None => out.put_u8(0),
    }
}

fn read_opt_u32(r: &mut BinReader<'_>) -> Result<Option<u32>, SnapshotError> {
    match r.get_u8().map_err(bin_err)? {
        0 => Ok(None),
        1 => Ok(Some(r.get_u32().map_err(bin_err)?)),
        v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
    }
}

fn read_opt_u64(r: &mut BinReader<'_>) -> Result<Option<u64>, SnapshotError> {
    match r.get_u8().map_err(bin_err)? {
        0 => Ok(None),
        1 => Ok(Some(r.get_u64().map_err(bin_err)?)),
        v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
    }
}

fn read_bytes(r: &mut BinReader<'_>) -> Result<Vec<u8>, SnapshotError> {
    let len = r.get_u32().map_err(bin_err)? as usize;
    Ok(r.get_slice(len).map_err(bin_err)?.to_vec())
}

fn read_str(r: &mut BinReader<'_>) -> Result<String, SnapshotError> {
    let bytes = read_bytes(r)?;
    String::from_utf8(bytes).map_err(|_| SnapshotError::CodecError("invalid UTF-8 string".into()))
}

fn read_opt_str(r: &mut BinReader<'_>) -> Result<Option<String>, SnapshotError> {
    match r.get_u8().map_err(bin_err)? {
        0 => Ok(None),
        1 => Ok(Some(read_str(r)?)),
        v => Err(SnapshotError::CodecError(format!("invalid option tag {v}"))),
    }
}

fn encode_gpu_extent_ref(out: &mut BinWriter, ext: &GpuExtentRef) {
    out.put_bytes(&ext.blob_id.to_bytes());
    out.put_u64(ext.extent.region.0);
    out.put_u64(ext.extent.offset);
    out.put_u64(ext.extent.len);
    out.put_bytes(ext.gpu_uuid.as_bytes());
    out.put_u32(ext.tgid);
    out.put_u64(ext.byte_len);
}

fn encode_rm_kind(out: &mut BinWriter, kind: RmObjectKind) {
    match kind {
        RmObjectKind::RootClient => out.put_u8(0),
        RmObjectKind::Device { virtual_gpu_index } => {
            out.put_u8(1);
            out.put_u32(virtual_gpu_index);
        }
        RmObjectKind::SubDevice { virtual_gpu_index } => {
            out.put_u8(2);
            out.put_u32(virtual_gpu_index);
        }
        RmObjectKind::ComputeContext => out.put_u8(3),
        RmObjectKind::DeviceMemory { bytes } => {
            out.put_u8(4);
            out.put_u64(bytes);
        }
        RmObjectKind::HostPinnedMemory { pin_id } => {
            out.put_u8(5);
            out.put_u64(pin_id.0);
        }
        RmObjectKind::UvmAllocation { bytes } => {
            out.put_u8(6);
            out.put_u64(bytes);
        }
        RmObjectKind::GraphicsContext => out.put_u8(7),
        RmObjectKind::VideoContext => out.put_u8(8),
        RmObjectKind::MigPartitionRef { gi_id, ci_id } => {
            out.put_u8(9);
            out.put_u32(gi_id);
            out.put_u32(ci_id);
        }
        RmObjectKind::ImexSession => out.put_u8(10),
        RmObjectKind::ShareableExportHandle => out.put_u8(11),
        RmObjectKind::MulticastObject => out.put_u8(12),
        RmObjectKind::EventOsDescriptor { broker_fd } => {
            out.put_u8(13);
            out.put_u32(broker_fd.0);
        }
        RmObjectKind::MiscNonRestorable { class_id } => {
            out.put_u8(14);
            out.put_u32(class_id);
        }
    }
}

fn decode_gpu_extent_ref(r: &mut BinReader<'_>) -> Result<GpuExtentRef, SnapshotError> {
    let blob_id = BlobId::from_bytes(r.get_exact::<33>().map_err(bin_err)?);
    let extent = ExtentRun {
        region: RegionId(r.get_u64().map_err(bin_err)?),
        offset: r.get_u64().map_err(bin_err)?,
        len: r.get_u64().map_err(bin_err)?,
    };
    let gpu_uuid = GpuUuid(r.get_exact::<16>().map_err(bin_err)?);
    let tgid = r.get_u32().map_err(bin_err)?;
    let byte_len = r.get_u64().map_err(bin_err)?;
    Ok(GpuExtentRef {
        blob_id,
        extent,
        gpu_uuid,
        tgid,
        byte_len,
    })
}

fn decode_rm_kind(r: &mut BinReader<'_>) -> Result<RmObjectKind, SnapshotError> {
    match r.get_u8().map_err(bin_err)? {
        0 => Ok(RmObjectKind::RootClient),
        1 => Ok(RmObjectKind::Device {
            virtual_gpu_index: r.get_u32().map_err(bin_err)?,
        }),
        2 => Ok(RmObjectKind::SubDevice {
            virtual_gpu_index: r.get_u32().map_err(bin_err)?,
        }),
        3 => Ok(RmObjectKind::ComputeContext),
        4 => Ok(RmObjectKind::DeviceMemory {
            bytes: r.get_u64().map_err(bin_err)?,
        }),
        5 => Ok(RmObjectKind::HostPinnedMemory {
            pin_id: PinId(r.get_u64().map_err(bin_err)?),
        }),
        6 => Ok(RmObjectKind::UvmAllocation {
            bytes: r.get_u64().map_err(bin_err)?,
        }),
        7 => Ok(RmObjectKind::GraphicsContext),
        8 => Ok(RmObjectKind::VideoContext),
        9 => Ok(RmObjectKind::MigPartitionRef {
            gi_id: r.get_u32().map_err(bin_err)?,
            ci_id: r.get_u32().map_err(bin_err)?,
        }),
        10 => Ok(RmObjectKind::ImexSession),
        11 => Ok(RmObjectKind::ShareableExportHandle),
        12 => Ok(RmObjectKind::MulticastObject),
        13 => Ok(RmObjectKind::EventOsDescriptor {
            broker_fd: BrokerFdId(r.get_u32().map_err(bin_err)?),
        }),
        14 => Ok(RmObjectKind::MiscNonRestorable {
            class_id: r.get_u32().map_err(bin_err)?,
        }),
        tag => Err(SnapshotError::CodecError(format!(
            "unknown RmObjectKind tag {tag}"
        ))),
    }
}

#[cfg(test)]
#[path = "wire_test.rs"]
mod tests;
