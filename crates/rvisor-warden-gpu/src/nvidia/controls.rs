//! Real-layout RM controls whose parameters the proxy rewrites: GPU enumeration and
//! identity, where the guest sees only its assigned GPUs under virtual ids and device
//! instances, and controls whose parameters point at further buffers.
//!
//! gVisor (`frontend.go` `ctrlGpuGetIDInfo`, `ctrlClientSystemGetBuildVersion`)
//! forwards the enumeration controls unexamined (`rmControlSimple`) and lets the
//! sandbox see every host GPU; this proxy is stricter and filters them.
//!
//! The extractor fails generation for a Simple control whose struct names a UUID, GPU id
//! or client handle (by type or field name) unless its `IDENTITY_FIELDS_HANDLED` entry
//! says which handler here takes it; identities in fields it cannot recognise (opaque
//! GSS/BINAPI blobs) are covered only by this handler list.

use core::mem::{offset_of, size_of_val};

use crate::abi::RmControlSpec;
use crate::abi::constants as c;
use crate::abi::structs::{
    Nv0000CtrlGpuActiveDevice, Nv0000CtrlGpuAsyncAttachIdParams, Nv0000CtrlGpuAttachIdsParams,
    Nv0000CtrlGpuDetachIdsParams, Nv0000CtrlGpuGetActiveDeviceIdsParams,
    Nv0000CtrlGpuGetAttachedIdsParams, Nv0000CtrlGpuGetIdInfoParams,
    Nv0000CtrlGpuGetIdInfoV2Params, Nv0000CtrlGpuGetPciInfoParams, Nv0000CtrlGpuGetProbedIdsParams,
    Nv0000CtrlGpuGetProbedIdsParamsV580, Nv0000CtrlGpuGetUuidFromGpuIdParams,
    Nv0000CtrlGpuGetUuidInfoParams, Nv0000CtrlGpuQueryDrainStateParams,
    Nv0000CtrlGpuWaitAttachIdParams, Nv0000CtrlSystemGetBuildVersionParams,
    Nv0000CtrlSystemGetP2pCapsMatrixParams, Nv0000CtrlSystemGetP2pCapsParams,
    Nv0000SyncGpuBoostGroupConfig, Nv0000SyncGpuBoostGroupInfoParams,
    Nv0041CtrlGetSurfaceInfoParams, Nv0080CtrlFifoGetChannellistParams,
    Nv0080CtrlGpuGetClasslistParams, Nv2080CtrlBiosGetInfoParams, Nv2080CtrlBusGetInfoParams,
    Nv2080CtrlBusGetInfoV2Params, Nv2080CtrlFifoDisableChannelsParams,
    Nv2080CtrlGpuExecRegOpsParams, Nv2080CtrlGpuGetGidInfoParams, Nv2080CtrlGpuGetIdParams,
    Nv2080CtrlGpuRegOp, Nv2080CtrlGrGetInfoParams, Nvc637CtrlGetUuidParams,
    Nvc638CtrlGetUuidParams, Nvos54Parameters, NvxxxxCtrlXxxInfo,
};
use crate::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use crate::passthrough::{BrokerTransport, GuestMemory, PassthroughFd, StagedBlock};

use super::staged::{Result, check_layout, invalid, read_guest, read_u64};
use super::{AssignedGpu, GpuUuid, NvidiaProxy, PciLocation};

const PARAMS_OFF: usize = offset_of!(Nvos54Parameters, params);
const STATUS_OFF: usize = offset_of!(Nvos54Parameters, status);
const INVALID_ID: u32 = c::NV0000_CTRL_GPU_INVALID_ID;
/// What the driver answers for a GPU id it does not know.
const UNKNOWN_GPU: u32 = c::NV_ERR_INVALID_ARGUMENT;
/// `NVXXXX_CTRL_XXX_INFO`, the element of the info-list controls.
const INFO: usize = NvxxxxCtrlXxxInfo::SIZE;

fn u32_at(buf: &[u8], off: usize) -> u32 {
    read_u64(buf, off) as u32
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn ids(buf: &[u8]) -> Vec<u32> {
    buf.as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect()
}

fn put_ids(buf: &mut [u8], ids: &[u32]) {
    let mut ids = ids.iter().copied().chain(core::iter::repeat(INVALID_ID));
    for slot in buf.as_chunks_mut::<4>().0 {
        *slot = ids.next().unwrap_or(INVALID_ID).to_le_bytes();
    }
}

/// A nested-parameter control as the driver will see it: the guest's bytes with the
/// guest's ids replaced, or the status to answer without calling the driver.
type Inbound = core::result::Result<Vec<u8>, u32>;

impl<B: BrokerTransport> NvidiaProxy<B> {
    /// Handles the controls of this module; `None` for any other command.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn translated_control<M: GuestMemory>(
        &self,
        spec: &RmControlSpec,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        primary: &[u8],
        p: &Nvos54Parameters,
    ) -> Option<Result<i32>> {
        let call = Call {
            spec,
            fd,
            request,
            addr,
            primary,
            p,
        };
        let r = match p.cmd {
            c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS => self.attached_ids(&call, mem),
            c::NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS => self.device_ids(&call, mem),
            c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS => self.probed_ids(&call, mem),
            c::NV0000_CTRL_CMD_GPU_GET_ID_INFO => self.id_info(&call, mem),
            c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 => self.id_info_v2(&call, mem),
            c::NV0000_CTRL_CMD_GPU_GET_PCI_INFO => self.gpu_id_first(
                &call,
                mem,
                Nv0000CtrlGpuGetPciInfoParams::C_NAME,
                Nv0000CtrlGpuGetPciInfoParams::SIZE,
                offset_of!(Nv0000CtrlGpuGetPciInfoParams, gpu_id),
            ),
            c::NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE => self.gpu_id_first(
                &call,
                mem,
                Nv0000CtrlGpuQueryDrainStateParams::C_NAME,
                Nv0000CtrlGpuQueryDrainStateParams::SIZE,
                offset_of!(Nv0000CtrlGpuQueryDrainStateParams, gpu_id),
            ),
            c::NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID => self.gpu_id_first(
                &call,
                mem,
                Nv0000CtrlGpuAsyncAttachIdParams::C_NAME,
                Nv0000CtrlGpuAsyncAttachIdParams::SIZE,
                offset_of!(Nv0000CtrlGpuAsyncAttachIdParams, gpu_id),
            ),
            c::NV0000_CTRL_CMD_GPU_WAIT_ATTACH_ID => self.gpu_id_first(
                &call,
                mem,
                Nv0000CtrlGpuWaitAttachIdParams::C_NAME,
                Nv0000CtrlGpuWaitAttachIdParams::SIZE,
                offset_of!(Nv0000CtrlGpuWaitAttachIdParams, gpu_id),
            ),
            c::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => self.gpu_id_first(
                &call,
                mem,
                Nv0000CtrlGpuGetUuidFromGpuIdParams::C_NAME,
                Nv0000CtrlGpuGetUuidFromGpuIdParams::SIZE,
                offset_of!(Nv0000CtrlGpuGetUuidFromGpuIdParams, gpu_id),
            ),
            c::NV0000_CTRL_CMD_GPU_GET_UUID_INFO => self.uuid_info(&call, mem),
            c::NV0000_CTRL_CMD_GPU_ATTACH_IDS => self.attach_ids(
                &call,
                mem,
                Nv0000CtrlGpuAttachIdsParams::C_NAME,
                Nv0000CtrlGpuAttachIdsParams::SIZE,
                c::NV0000_CTRL_GPU_ATTACH_ALL_PROBED_IDS,
            ),
            c::NV0000_CTRL_CMD_GPU_DETACH_IDS => self.attach_ids(
                &call,
                mem,
                Nv0000CtrlGpuDetachIdsParams::C_NAME,
                Nv0000CtrlGpuDetachIdsParams::SIZE,
                c::NV0000_CTRL_GPU_DETACH_ALL_ATTACHED_IDS,
            ),
            c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION => self.build_version(&call, mem),
            c::NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO => self.boost_groups(&call, mem),
            c::NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS => self.active_devices(&call, mem),
            c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS => self.p2p_caps(&call, mem),
            c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX => self.p2p_matrix(&call, mem),
            c::NV2080_CTRL_CMD_GPU_EXEC_REG_OPS => self.exec_reg_ops(&call, mem),
            c::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS => self.nvlink_status(&call, mem),
            c::NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO => self.fabric_probe(&call, mem),
            c::NVC637_CTRL_CMD_GET_UUID => self.mig_get_uuid(
                &call,
                mem,
                Nvc637CtrlGetUuidParams::C_NAME,
                Nvc637CtrlGetUuidParams::SIZE,
                offset_of!(Nvc637CtrlGetUuidParams, uuid),
                offset_of!(Nvc637CtrlGetUuidParams, uuid_str),
            ),
            c::NVC638_CTRL_CMD_GET_UUID => self.mig_get_uuid(
                &call,
                mem,
                Nvc638CtrlGetUuidParams::C_NAME,
                Nvc638CtrlGetUuidParams::SIZE,
                offset_of!(Nvc638CtrlGetUuidParams, uuid),
                offset_of!(Nvc638CtrlGetUuidParams, uuid_str),
            ),
            // The subdevice's GPU id, shown virtual.
            c::NV2080_CTRL_CMD_GPU_GET_ID => {
                type P = Nv2080CtrlGpuGetIdParams;
                let id = offset_of!(P, gpu_id);
                self.control_params(&call, mem, P::C_NAME, P::SIZE)
                    .and_then(|guest| {
                        self.run_nested(&call, mem, Ok(guest), |out| {
                            let Some(g) = self.find_by_host_gpu_id(u32_at(out, id)) else {
                                return Ok(c::NV_ERR_OBJECT_NOT_FOUND);
                            };
                            put_u32(out, id, g.virtual_gpu_id);
                            Ok(0)
                        })
                    })
            }
            // `pRunlistPreemptEvent` must be null (gVisor `ctrlSubdevFIFODisableChannels`,
            // `subdeviceCtrlCmdFifoDisableChannels_IMPL`), so nothing needs staging.
            c::NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS => {
                type P = Nv2080CtrlFifoDisableChannelsParams;
                let event = offset_of!(P, p_runlist_preempt_event);
                self.control_params(&call, mem, P::C_NAME, P::SIZE)
                    .and_then(|guest| {
                        if read_u64(&guest, event) != 0 {
                            return Err(invalid(
                                "FIFO_DISABLE_CHANNELS: pRunlistPreemptEvent".into(),
                            ));
                        }
                        // Each listed channel's client must be this guest's: the driver
                        // separates clients by uid or pid, and brokers may share a uid.
                        let q = P::from_bytes(&guest).map_err(super::staged::abi_err)?;
                        let n = (q.num_channels as usize).min(q.h_client_list.len());
                        for h in &q.h_client_list[..n] {
                            self.require_client(h.0)?;
                        }
                        self.run_nested(&call, mem, Ok(guest), |_| Ok(0))
                    })
            }
            c::NV2080_CTRL_CMD_GPU_GET_GID_INFO => {
                type P = Nv2080CtrlGpuGetGidInfoParams;
                let data = offset_of!(P, data);
                self.control_params(&call, mem, P::C_NAME, P::SIZE)
                    .and_then(|guest| {
                        let gpu = self.with_object_tree(|t| {
                            match t.get(RmClientHandle(p.h_client.0), RmObjectHandle(p.h_object.0))
                            {
                                Some(n) => match n.kind {
                                    RmObjectKind::SubDevice { virtual_gpu_index } => {
                                        Some(virtual_gpu_index)
                                    }
                                    _ => None,
                                },
                                None => None,
                            }
                        });
                        let gpu = gpu.and_then(|i| self.assigned_gpus.get(i as usize));
                        self.run_nested(&call, mem, Ok(guest), |out| {
                            Ok(self.guest_uuid_in(&mut out[data..], gpu))
                        })
                    })
            }
            c::NV2080_CTRL_CMD_GR_GET_INFO => {
                type P = Nv2080CtrlGrGetInfoParams;
                let (n, list) = (
                    offset_of!(P, gr_info_list_size),
                    offset_of!(P, gr_info_list),
                );
                self.list_control(&call, mem, (P::C_NAME, P::SIZE), n, INFO, &[list])
            }
            c::NV2080_CTRL_CMD_BUS_GET_INFO => {
                type P = Nv2080CtrlBusGetInfoParams;
                let (n, list) = (
                    offset_of!(P, bus_info_list_size),
                    offset_of!(P, bus_info_list),
                );
                self.list_control(&call, mem, (P::C_NAME, P::SIZE), n, INFO, &[list])
            }
            c::NV2080_CTRL_CMD_BUS_GET_INFO_V2 => self.bus_info_v2(&call, mem),
            c::NV2080_CTRL_CMD_BIOS_GET_INFO => {
                type P = Nv2080CtrlBiosGetInfoParams;
                let (n, list) = (
                    offset_of!(P, bios_info_list_size),
                    offset_of!(P, bios_info_list),
                );
                self.list_control(&call, mem, (P::C_NAME, P::SIZE), n, INFO, &[list])
            }
            c::NV0041_CTRL_CMD_GET_SURFACE_INFO => {
                type P = Nv0041CtrlGetSurfaceInfoParams;
                let n = offset_of!(P, surface_info_list_size);
                let list = offset_of!(P, surface_info_list);
                self.list_control(&call, mem, (P::C_NAME, P::SIZE), n, INFO, &[list])
            }
            c::NV0080_CTRL_CMD_GPU_GET_CLASSLIST => {
                type P = Nv0080CtrlGpuGetClasslistParams;
                let (n, list) = (offset_of!(P, num_classes), offset_of!(P, class_list));
                self.list_control(&call, mem, (P::C_NAME, P::SIZE), n, 4, &[list])
            }
            c::NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST => {
                type P = Nv0080CtrlFifoGetChannellistParams;
                let lists = [
                    offset_of!(P, p_channel_handle_list),
                    offset_of!(P, p_channel_list),
                ];
                let n = offset_of!(P, num_channels);
                self.list_control(&call, mem, (P::C_NAME, P::SIZE), n, 4, &lists)
            }
            _ => return None,
        };
        Some(r)
    }

    /// The guest's nested parameters, once the table's layout and `paramsSize` match.
    fn control_params<M: GuestMemory>(
        &self,
        call: &Call<'_>,
        mem: &M,
        c_name: &str,
        size: usize,
    ) -> Result<Vec<u8>> {
        let spec = call.spec;
        check_layout(
            spec.name(),
            spec.struct_name(),
            spec.max_payload,
            c_name,
            size,
        )?;
        if call.p.params_size as usize != size || call.p.params.0 == 0 {
            return Err(invalid(format!(
                "{}: paramsSize {} must be {size}, with parameters",
                spec.name(),
                call.p.params_size
            )));
        }
        read_guest(mem, call.p.params.0, size)
    }

    /// Issues the control with `nested`; on `NV_OK`, `out` rewrites the driver's answer
    /// and returns the status the guest sees (non-zero: the parameters are not copied out).
    fn run_nested<M: GuestMemory>(
        &self,
        call: &Call<'_>,
        mem: &M,
        nested: Inbound,
        out: impl FnOnce(&mut [u8]) -> Result<u32>,
    ) -> Result<i32> {
        let nested = match nested {
            Ok(n) => n,
            Err(status) => return self.control_status(call.addr, mem, call.primary, status),
        };
        let mut block = StagedBlock::new(call.primary.to_vec());
        let at = block.push(PARAMS_OFF, &nested);
        let ret = self
            .passthrough
            .dispatch_block(call.fd, call.request, &mut block)?;
        if ret < 0 {
            return Ok(ret);
        }
        if u32_at(&block.bytes, STATUS_OFF) == 0 {
            let params = &mut block.bytes[at..at + nested.len()];
            let status = out(params)?;
            if status == 0 {
                mem.write_bytes(call.p.params.0, params)?;
            } else {
                put_u32(&mut block.bytes, STATUS_OFF, status);
            }
        }
        mem.write_bytes(call.addr, &block.bytes[..call.primary.len()])?;
        Ok(ret)
    }

    /// Answers a control with `status` and return 0, without calling the driver.
    pub(super) fn control_status<M: GuestMemory>(
        &self,
        addr: u64,
        mem: &M,
        primary: &[u8],
        status: u32,
    ) -> Result<i32> {
        let mut out = primary.to_vec();
        put_u32(&mut out, STATUS_OFF, status);
        mem.write_bytes(addr, &out)?;
        Ok(0)
    }

    fn by_virtual_id(&self, id: u32) -> core::result::Result<&AssignedGpu, u32> {
        self.find_by_virtual_gpu_id(id).ok_or(UNKNOWN_GPU)
    }

    /// Host GPU ids of `list` rewritten to the virtual ids of the assigned GPUs, in
    /// assignment order; every other id is dropped.
    fn virtual_ids(&self, list: &[u32]) -> Vec<u32> {
        self.assigned_gpus
            .iter()
            .filter(|g| list.contains(&g.host_gpu_id))
            .map(|g| g.virtual_gpu_id)
            .collect()
    }

    fn record_device_instance(&self, gpu: &AssignedGpu, host_instance: u32) {
        self.device_instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(gpu.virtual_index, host_instance);
    }

    /// `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`.
    fn attached_ids<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlGpuGetAttachedIdsParams;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        self.run_nested(call, mem, Ok(guest), |out| {
            let v = self.virtual_ids(&ids(out));
            put_ids(out, &v);
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS`: 32-bit device-instance mask filtered to the
    /// sandbox's assigned virtual device instances `0..N`.
    fn device_ids<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        let guest = self.control_params(call, mem, "NV0000_CTRL_GPU_GET_DEVICE_IDS_PARAMS", 4)?;
        self.run_nested(call, mem, Ok(guest), |out| {
            let host_mask = u32_at(out, 0);
            let mut guest_mask = 0u32;
            if host_mask != 0 {
                let instances = self
                    .device_instances
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for g in &self.assigned_gpus {
                    if g.virtual_index >= 32 {
                        continue;
                    }
                    let present = match instances.get(&g.virtual_index).copied() {
                        Some(host_inst) => host_inst < 32 && (host_mask & (1u32 << host_inst)) != 0,
                        None => true,
                    };
                    if present {
                        guest_mask |= 1u32 << g.virtual_index;
                    }
                }
            }
            put_u32(out, 0, guest_mask);
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_GPU_GET_PROBED_IDS`; `gpuFlags` (R580 on) follows its id.
    fn probed_ids<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type V580 = Nv0000CtrlGpuGetProbedIdsParamsV580;
        type Base = Nv0000CtrlGpuGetProbedIdsParams;
        let (c_name, size, excluded, flags) = if call.spec.max_payload as usize == V580::SIZE {
            (
                V580::C_NAME,
                V580::SIZE,
                offset_of!(V580, excluded_gpu_ids),
                Some(offset_of!(V580, gpu_flags)),
            )
        } else {
            (
                Base::C_NAME,
                Base::SIZE,
                offset_of!(Base, excluded_gpu_ids),
                None,
            )
        };
        let guest = self.control_params(call, mem, c_name, size)?;
        self.run_nested(call, mem, Ok(guest), |out| {
            let host = ids(&out[..excluded]);
            let host_flags = flags.map(|f| ids(&out[f..f + excluded]));
            let mut gpus = Vec::new();
            let mut gpu_flags = Vec::new();
            for g in &self.assigned_gpus {
                if let Some(i) = host.iter().position(|&id| id == g.host_gpu_id) {
                    gpus.push(g.virtual_gpu_id);
                    gpu_flags.push(host_flags.as_ref().map_or(0, |f| f[i]));
                }
            }
            let excl = self.virtual_ids(&ids(&out[excluded..2 * excluded]));
            put_ids(&mut out[..excluded], &gpus);
            put_ids(&mut out[excluded..2 * excluded], &excl);
            if let Some(f) = flags {
                gpu_flags.resize(excluded / 4, 0);
                for (slot, v) in out[f..f + excluded]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(gpu_flags)
                {
                    *slot = v.to_le_bytes();
                }
            }
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_GPU_GET_ID_INFO`. `szName` is unused by the driver and reaches
    /// it null (gVisor `ctrlGpuGetIDInfo`).
    fn id_info<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlGpuGetIdInfoParams;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        let name = offset_of!(P, sz_name);
        let fields = IdInfoFields {
            gpu_id: offset_of!(P, gpu_id),
            device_instance: offset_of!(P, device_instance),
            gpu_instance: offset_of!(P, gpu_instance),
        };
        let nested = self.id_info_in(&guest, &fields).map(|mut n| {
            n[name..name + 8].fill(0);
            n
        });
        self.run_nested(call, mem, nested, |out| {
            out[name..name + 8].copy_from_slice(&guest[name..name + 8]);
            self.id_info_out(&guest, out, &fields)
        })
    }

    /// `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2`.
    fn id_info_v2<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlGpuGetIdInfoV2Params;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        let fields = IdInfoFields {
            gpu_id: offset_of!(P, gpu_id),
            device_instance: offset_of!(P, device_instance),
            gpu_instance: offset_of!(P, gpu_instance),
        };
        let nested = self.id_info_in(&guest, &fields);
        self.run_nested(call, mem, nested, |out| {
            self.id_info_out(&guest, out, &fields)
        })
    }

    fn id_info_in(&self, guest: &[u8], f: &IdInfoFields) -> Inbound {
        let gpu = self.by_virtual_id(u32_at(guest, f.gpu_id))?;
        let mut n = guest.to_vec();
        put_u32(&mut n, f.gpu_id, gpu.host_gpu_id);
        Ok(n)
    }

    /// Records the host device instance and shows the guest its virtual one.
    fn id_info_out(&self, guest: &[u8], out: &mut [u8], f: &IdInfoFields) -> Result<u32> {
        let gpu = self
            .by_virtual_id(u32_at(guest, f.gpu_id))
            .map_err(|_| invalid("GPU_GET_ID_INFO: GPU vanished".into()))?;
        self.record_device_instance(gpu, u32_at(out, f.device_instance));
        put_u32(out, f.gpu_id, gpu.virtual_gpu_id);
        put_u32(out, f.device_instance, gpu.virtual_index);
        put_u32(out, f.gpu_instance, gpu.virtual_index);
        Ok(0)
    }

    /// Controls whose only id is a `gpuId` input: the driver gets the host id, the guest
    /// its own back, and the PCI location and UUID it is given (`guest_view`).
    fn gpu_id_first(
        &self,
        call: &Call<'_>,
        mem: &impl GuestMemory,
        c_name: &str,
        size: usize,
        gpu_id: usize,
    ) -> Result<i32> {
        let guest = self.control_params(call, mem, c_name, size)?;
        let gpu = self.by_virtual_id(u32_at(&guest, gpu_id));
        let nested = gpu.map(|gpu| {
            let mut n = guest.clone();
            put_u32(&mut n, gpu_id, gpu.host_gpu_id);
            n
        });
        self.run_nested(call, mem, nested, |out| {
            out[gpu_id..gpu_id + 4].copy_from_slice(&guest[gpu_id..gpu_id + 4]);
            match gpu {
                Ok(gpu) => Ok(self.guest_view(call.p.cmd, gpu, out)),
                Err(status) => Ok(status),
            }
        })
    }

    /// Shows `gpu` to the guest the way its config says: the guest PCI location in
    /// `GET_PCI_INFO`, the guest UUID wherever the driver wrote the host's. A UUID answer
    /// the proxy cannot find the host UUID in is refused rather than passed.
    fn guest_view(&self, cmd: u32, gpu: &AssignedGpu, out: &mut [u8]) -> u32 {
        type Pci = Nv0000CtrlGpuGetPciInfoParams;
        match cmd {
            c::NV0000_CTRL_CMD_GPU_GET_PCI_INFO => {
                if let Some(pci) = gpu.guest_pci {
                    put_u32(out, offset_of!(Pci, domain), pci.domain);
                    let (bus, slot) = (offset_of!(Pci, bus), offset_of!(Pci, slot));
                    out[bus..bus + 2].copy_from_slice(&u16::from(pci.bus).to_le_bytes());
                    out[slot..slot + 2].copy_from_slice(&u16::from(pci.slot).to_le_bytes());
                }
                0
            }
            c::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => {
                type U = Nv0000CtrlGpuGetUuidFromGpuIdParams;
                let at = offset_of!(U, gpu_uuid);
                self.guest_uuid_in(
                    &mut out[at..at + size_of_val(&U::default().gpu_uuid)],
                    Some(gpu),
                )
            }
            _ => 0,
        }
    }

    /// Replaces `gpu`'s host UUID (binary or `GPU-...` text) in `buf` with the one the guest
    /// sees (every assigned GPU's when the queried one is unknown); `NV_ERR_NOT_SUPPORTED`
    /// when one differs and was not found.
    pub(super) fn guest_uuid_in(&self, buf: &mut [u8], gpu: Option<&AssignedGpu>) -> u32 {
        let mut hidden = false;
        let mut found = false;
        let gpus = match gpu {
            Some(g) => core::slice::from_ref(g),
            None => &self.assigned_gpus[..],
        };
        for g in gpus {
            let (host, seen) = (g.host_uuid, g.visible_uuid());
            if host == seen {
                continue;
            }
            hidden = true;
            found |= replace_uuid(buf, host, seen);
        }
        if hidden && !found {
            c::NV_ERR_NOT_SUPPORTED
        } else {
            0
        }
    }

    /// `NV0000_CTRL_CMD_GPU_GET_UUID_INFO`: the driver resolves the UUID; an answer naming
    /// a GPU that is not assigned is replaced by `NV_ERR_OBJECT_NOT_FOUND`.
    fn uuid_info<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlGpuGetUuidInfoParams;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        // The guest names a GPU by the UUID it sees; the host UUID of a GPU shown under
        // another one names nothing.
        let uuid =
            offset_of!(P, gpu_uuid)..offset_of!(P, gpu_uuid) + size_of_val(&P::default().gpu_uuid);
        let mut nested = guest.clone();
        let mut status = 0;
        for g in &self.assigned_gpus {
            let (host, seen) = (g.host_uuid, g.visible_uuid());
            if host != seen {
                if replace_uuid(&mut nested[uuid.clone()], host, GpuUuid([0xFF; 16])) {
                    status = c::NV_ERR_OBJECT_NOT_FOUND;
                }
                replace_uuid(&mut nested[uuid.clone()], seen, host);
            }
        }
        let nested = if status == 0 { Ok(nested) } else { Err(status) };
        self.run_nested(call, mem, nested, |out| {
            out[uuid.clone()].copy_from_slice(&guest[uuid.clone()]);
            let (id, inst) = (offset_of!(P, gpu_id), offset_of!(P, device_instance));
            let Some(gpu) = self.find_by_host_gpu_id(u32_at(out, id)) else {
                return Ok(c::NV_ERR_OBJECT_NOT_FOUND);
            };
            self.record_device_instance(gpu, u32_at(out, inst));
            put_u32(out, id, gpu.virtual_gpu_id);
            put_u32(out, inst, gpu.virtual_index);
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_GPU_ATTACH_IDS` / `DETACH_IDS`: the list ends at the first invalid
    /// id; `all` as the first id means every assigned GPU.
    fn attach_ids<M: GuestMemory>(
        &self,
        call: &Call<'_>,
        mem: &M,
        c_name: &str,
        size: usize,
        all: u32,
    ) -> Result<i32> {
        // `gpuIds[]` is all of DETACH_IDS and is followed by `failedId` in ATTACH_IDS.
        const LIST: usize = offset_of!(Nv0000CtrlGpuAttachIdsParams, failed_id);
        let guest = self.control_params(call, mem, c_name, size)?;
        let requested: Vec<u32> = ids(&guest[..LIST])
            .into_iter()
            .take_while(|&id| id != INVALID_ID)
            .collect();
        let host: core::result::Result<Vec<u32>, u32> = if requested.first() == Some(&all) {
            Ok(self.assigned_gpus.iter().map(|g| g.host_gpu_id).collect())
        } else {
            requested
                .iter()
                .map(|&id| self.by_virtual_id(id).map(|g| g.host_gpu_id))
                .collect()
        };
        let nested = host.map(|host| {
            let mut n = guest.clone();
            put_ids(&mut n[..LIST], &host);
            n
        });
        self.run_nested(call, mem, nested, |out| {
            out[..LIST].copy_from_slice(&guest[..LIST]);
            if out.len() > LIST {
                let failed = u32_at(out, LIST);
                // 0 (none) stays; an assigned GPU shows its virtual id, any other the invalid id.
                let v = match self.find_by_host_gpu_id(failed) {
                    Some(g) => g.virtual_gpu_id,
                    None if failed == 0 => 0,
                    None => INVALID_ID,
                };
                put_u32(out, LIST, v);
            }
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO`: only groups made of assigned GPUs are
    /// shown, under virtual ids.
    fn boost_groups<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000SyncGpuBoostGroupInfoParams;
        type G = Nv0000SyncGpuBoostGroupConfig;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        self.run_nested(call, mem, Ok(guest), |out| {
            let base = offset_of!(P, p_boost_groups);
            let (count_off, ids_off) = (offset_of!(G, gpu_count), offset_of!(G, gpu_ids));
            let max = (P::SIZE - base) / G::SIZE;
            let count = (u32_at(out, offset_of!(P, group_count)) as usize).min(max);
            let mut kept = Vec::new();
            for i in 0..count {
                let mut g = out[base + i * G::SIZE..base + (i + 1) * G::SIZE].to_vec();
                let slots = G::default().gpu_ids.len();
                let n = (u32_at(&g, count_off) as usize).min(slots);
                let host = ids(&g[ids_off..ids_off + 4 * n]);
                let virt: Vec<u32> = host
                    .iter()
                    .filter_map(|&id| self.find_by_host_gpu_id(id).map(|g| g.virtual_gpu_id))
                    .collect();
                if virt.len() == host.len() {
                    put_ids(&mut g[ids_off..ids_off + 4 * slots], &virt);
                    kept.push(g);
                }
            }
            out[base..].fill(0);
            for (i, g) in kept.iter().enumerate() {
                out[base + i * G::SIZE..base + (i + 1) * G::SIZE].copy_from_slice(g);
            }
            put_u32(out, offset_of!(P, group_count), kept.len() as u32);
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS`: the assigned GPUs' entries only, under
    /// virtual ids; refused while a MIG slice is assigned (the entries name instances).
    fn active_devices<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlGpuGetActiveDeviceIdsParams;
        type D = Nv0000CtrlGpuActiveDevice;
        if self.has_mig_assignment() {
            return self.deny_control(call.addr, mem, call.primary, call.p.cmd);
        }
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        self.run_nested(call, mem, Ok(guest), |out| {
            let base = offset_of!(P, devices);
            let max = (P::SIZE - base) / D::SIZE;
            let count = (u32_at(out, offset_of!(P, num_devices)) as usize).min(max);
            let mut kept = Vec::new();
            for i in 0..count {
                let mut d = out[base + i * D::SIZE..base + (i + 1) * D::SIZE].to_vec();
                if let Some(g) = self.find_by_host_gpu_id(u32_at(&d, offset_of!(D, gpu_id))) {
                    put_u32(&mut d, offset_of!(D, gpu_id), g.virtual_gpu_id);
                    kept.push(d);
                }
            }
            out[base..].fill(0);
            for (i, d) in kept.iter().enumerate() {
                out[base + i * D::SIZE..base + (i + 1) * D::SIZE].copy_from_slice(d);
            }
            put_u32(out, offset_of!(P, num_devices), kept.len() as u32);
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS`: translates `gpuIds[0..gpuCount]` to host GPU
    /// IDs and stages the optional `busPeerIds` and `busEgmPeerIds` `gpuCount x gpuCount`
    /// output arrays. gVisor `frontend.go` `ctrlClientSystemGetP2PCaps`.
    fn p2p_caps<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlSystemGetP2pCapsParams;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        let q = P::from_bytes(&guest).map_err(super::staged::abi_err)?;
        let count = q.gpu_count as usize;
        if count > q.gpu_ids.len() {
            return self.control_status(call.addr, mem, call.primary, c::NV_ERR_INVALID_ARGUMENT);
        }
        let ids_off = offset_of!(P, gpu_ids);
        let mut nested = guest.clone();
        for i in 0..count {
            let off = ids_off + 4 * i;
            match self.by_virtual_id(u32_at(&guest, off)) {
                Ok(g) => put_u32(&mut nested, off, g.host_gpu_id),
                Err(status) => return self.control_status(call.addr, mem, call.primary, status),
            }
        }
        for i in count..q.gpu_ids.len() {
            put_u32(&mut nested, ids_off + 4 * i, c::NV0000_CTRL_GPU_INVALID_ID);
        }
        let peer_bytes = count * count * 4;
        let ptr_fields = [offset_of!(P, bus_peer_ids), offset_of!(P, bus_egm_peer_ids)];
        let mut block = StagedBlock::new(call.primary.to_vec());
        let at = block.push(PARAMS_OFF, &nested);
        let mut arrays = Vec::new();
        for &field in &ptr_fields {
            let ptr = read_u64(&guest, field);
            if ptr == 0 || peer_bytes == 0 {
                block.bytes[at + field..at + field + 8].fill(0);
                continue;
            }
            let buf = read_guest(mem, ptr, peer_bytes)?;
            arrays.push((ptr, block.push(at + field, &buf)));
        }
        let ret = self
            .passthrough
            .dispatch_block(call.fd, call.request, &mut block)?;
        if ret < 0 {
            return Ok(ret);
        }
        if u32_at(&block.bytes, STATUS_OFF) == 0 {
            for &(ptr, off) in &arrays {
                mem.write_bytes(ptr, &block.bytes[off..off + peer_bytes])?;
            }
            let mut out = block.bytes[at..at + P::SIZE].to_vec();
            let ids_len = 4 * q.gpu_ids.len();
            out[ids_off..ids_off + ids_len].copy_from_slice(&guest[ids_off..ids_off + ids_len]);
            for &field in &ptr_fields {
                out[field..field + 8].copy_from_slice(&guest[field..field + 8]);
            }
            mem.write_bytes(call.p.params.0, &out)?;
        }
        mem.write_bytes(call.addr, &block.bytes[..call.primary.len()])?;
        Ok(ret)
    }

    /// `NV2080_CTRL_CMD_GPU_EXEC_REG_OPS` (`PROFILING` capability): stages `regOps`
    /// (`regOpCount` entries of `NV2080_CTRL_GPU_REG_OP`) and validates that
    /// `hClientTarget`, when non-zero, belongs to this sandbox.
    fn exec_reg_ops<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv2080CtrlGpuExecRegOpsParams;
        if call.spec.struct_name() != Some(P::C_NAME) {
            return Err(invalid(format!(
                "{}: ABI table struct {:?} does not match {}",
                call.spec.name(),
                call.spec.struct_name(),
                P::C_NAME
            )));
        }
        if call.p.params_size as usize != P::SIZE || call.p.params.0 == 0 {
            return Err(invalid(format!(
                "{}: paramsSize {} must be {}, with parameters",
                call.spec.name(),
                call.p.params_size,
                P::SIZE
            )));
        }
        let guest = read_guest(mem, call.p.params.0, P::SIZE)?;
        let q = P::from_bytes(&guest).map_err(super::staged::abi_err)?;
        if q.h_client_target.0 != 0 {
            self.require_client(q.h_client_target.0)?;
        }
        let cap = (call.spec.max_payload as usize).min(crate::abi::MAX_IOCTL_PAYLOAD_SIZE as usize);
        let Some(bytes) = (q.reg_op_count as usize).checked_mul(Nv2080CtrlGpuRegOp::SIZE) else {
            self.record_denied(super::DeniedCall::Control(call.p.cmd));
            return self.control_status(call.addr, mem, call.primary, c::NV_ERR_INVALID_ARGUMENT);
        };
        if bytes > cap {
            self.record_denied(super::DeniedCall::Control(call.p.cmd));
            return self.control_status(call.addr, mem, call.primary, c::NV_ERR_INVALID_ARGUMENT);
        }
        if bytes > 0 && q.reg_ops.0 == 0 {
            return Err(invalid(
                "NV2080_CTRL_CMD_GPU_EXEC_REG_OPS: null regOps with non-zero regOpCount".into(),
            ));
        }
        let reg_ops_off = offset_of!(P, reg_ops);
        let mut block = StagedBlock::new(call.primary.to_vec());
        let at = block.push(PARAMS_OFF, &guest);
        let staged_ops = if bytes == 0 {
            block.bytes[at + reg_ops_off..at + reg_ops_off + 8].fill(0);
            None
        } else {
            let buf = read_guest(mem, q.reg_ops.0, bytes)?;
            Some(block.push(at + reg_ops_off, &buf))
        };
        let ret = self
            .passthrough
            .dispatch_block(call.fd, call.request, &mut block)?;
        if ret < 0 {
            return Ok(ret);
        }
        if u32_at(&block.bytes, STATUS_OFF) == 0 {
            if let Some(off) = staged_ops {
                mem.write_bytes(q.reg_ops.0, &block.bytes[off..off + bytes])?;
            }
            let mut out = block.bytes[at..at + P::SIZE].to_vec();
            out[reg_ops_off..reg_ops_off + 8].copy_from_slice(&guest[reg_ops_off..reg_ops_off + 8]);
            mem.write_bytes(call.p.params.0, &out)?;
        }
        mem.write_bytes(call.addr, &block.bytes[..call.primary.len()])?;
        Ok(ret)
    }

    /// `NVC637_CTRL_CMD_GET_UUID` / `NVC638_CTRL_CMD_GET_UUID` (`MIG` capability):
    /// verifies the target object is a tracked MIG GI/CI subscription on an assigned MIG
    /// slice and rewrites the returned binary and string UUIDs to the assigned `mig_uuid`.
    fn mig_get_uuid<M: GuestMemory>(
        &self,
        call: &Call<'_>,
        mem: &M,
        c_name: &str,
        size: usize,
        uuid_off: usize,
        uuid_str_off: usize,
    ) -> Result<i32> {
        let guest = self.control_params(call, mem, c_name, size)?;
        let is_ci = call.p.cmd == c::NVC638_CTRL_CMD_GET_UUID;
        let mig_uuid = self
            .with_object_tree(|t| {
                let obj = t.get(
                    RmClientHandle(call.p.h_client.0),
                    RmObjectHandle(call.p.h_object.0),
                )?;
                let RmObjectKind::MigPartitionRef { gi_id, ci_id } = obj.kind else {
                    return None;
                };
                if is_ci != (ci_id != u32::MAX) {
                    return None;
                }
                let subdev_slot = if is_ci {
                    let gi_node = t.get_by_slot(obj.parent?)?;
                    if !matches!(gi_node.kind, RmObjectKind::MigPartitionRef { .. }) {
                        return None;
                    }
                    gi_node.parent?
                } else {
                    obj.parent?
                };
                let RmObjectKind::SubDevice { virtual_gpu_index } =
                    t.get_by_slot(subdev_slot)?.kind
                else {
                    return None;
                };
                Some((virtual_gpu_index, gi_id, ci_id))
            })
            .and_then(|(gpu_idx, gi_id, ci_id)| {
                let mig = self
                    .assigned_gpus
                    .get(gpu_idx as usize)?
                    .mig_slice
                    .as_ref()?;
                if mig.gi_id != gi_id || (is_ci && mig.ci_id != ci_id) {
                    return None;
                }
                Some(mig.mig_uuid)
            });
        let Some(mig_uuid) = mig_uuid else {
            return self.control_status(call.addr, mem, call.primary, c::NV_ERR_OBJECT_NOT_FOUND);
        };
        self.run_nested(call, mem, Ok(guest), |out| {
            out[uuid_off..uuid_off + 16].copy_from_slice(&mig_uuid.0);
            let prefix = if out[uuid_str_off..].starts_with(b"GPU-") {
                "GPU-"
            } else {
                "MIG-"
            };
            let formatted = mig_uuid.to_string();
            let suffix = formatted.strip_prefix("GPU-").unwrap_or(&formatted);
            let text = format!("{prefix}{suffix}");
            let str_slice = &mut out[uuid_str_off..uuid_str_off + 41];
            str_slice.fill(0);
            let copy_len = text.len().min(40);
            str_slice[..copy_len].copy_from_slice(&text.as_bytes()[..copy_len]);
            Ok(0)
        })
    }

    /// `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX`: both GPU groups name assigned GPUs.
    fn p2p_matrix<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlSystemGetP2pCapsMatrixParams;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        let groups = [
            (offset_of!(P, grp_a_count), offset_of!(P, gpu_id_grp_a)),
            (offset_of!(P, grp_b_count), offset_of!(P, gpu_id_grp_b)),
        ];
        let max = (offset_of!(P, gpu_id_grp_b) - offset_of!(P, gpu_id_grp_a)) / 4;
        let mut nested = guest.clone();
        let mut ok = Ok(());
        for &(count, list) in &groups {
            let n = u32_at(&guest, count) as usize;
            if n > max {
                ok = Err(c::NV_ERR_INVALID_ARGUMENT);
                break;
            }
            for i in 0..n {
                let off = list + 4 * i;
                match self.by_virtual_id(u32_at(&guest, off)) {
                    Ok(g) => put_u32(&mut nested, off, g.host_gpu_id),
                    Err(status) => ok = Err(status),
                }
            }
            for i in n..max {
                put_u32(&mut nested, list + 4 * i, INVALID_ID);
            }
        }
        self.run_nested(call, mem, ok.map(|()| nested), |out| {
            for &(_, list) in &groups {
                out[list..list + 4 * max].copy_from_slice(&guest[list..list + 4 * max]);
            }
            Ok(0)
        })
    }

    /// `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS`: the per-link entries describe the
    /// remote end (another host GPU or switch), so the answer reaches the guest only when
    /// the GPU has no enabled link; otherwise `NV_ERR_NOT_SUPPORTED`, as on a GPU without
    /// NVLink. gVisor forwards it unexamined.
    fn nvlink_status<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        use crate::abi::structs::{
            Nv2080CtrlCmdNvlinkGetNvlinkStatusParams as V550,
            Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV570 as V570,
            Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV580 as V580,
            Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV595 as V595,
            Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV620 as V620, Nv2080CtrlNvlinkLinkMask,
            Nv2080CtrlNvlinkLinkMaskV620,
        };
        let wide = |links: usize, masks: usize, n: usize| (links + masks, 8 * n);
        let (c_name, size, extra) = match call.spec.max_payload as usize {
            V550::SIZE => (V550::C_NAME, V550::SIZE, None),
            V570::SIZE => (V570::C_NAME, V570::SIZE, None),
            V580::SIZE => (
                V580::C_NAME,
                V580::SIZE,
                Some(wide(
                    offset_of!(V580, enabled_links),
                    offset_of!(Nv2080CtrlNvlinkLinkMask, masks),
                    1,
                )),
            ),
            V595::SIZE => (
                V595::C_NAME,
                V595::SIZE,
                Some(wide(
                    offset_of!(V595, enabled_links),
                    offset_of!(Nv2080CtrlNvlinkLinkMask, masks),
                    1,
                )),
            ),
            _ => (
                V620::C_NAME,
                V620::SIZE,
                Some(wide(
                    offset_of!(V620, enabled_links),
                    offset_of!(Nv2080CtrlNvlinkLinkMaskV620, masks),
                    2,
                )),
            ),
        };
        let guest = self.control_params(call, mem, c_name, size)?;
        self.run_nested(call, mem, Ok(guest), |out| {
            let mut mask = out[..4].to_vec();
            if let Some((off, len)) = extra {
                mask.extend_from_slice(&out[off..off + len]);
            }
            Ok(if mask.iter().all(|&b| b == 0) {
                0
            } else {
                c::NV_ERR_NOT_SUPPORTED
            })
        })
    }

    /// The GPU of the device or subdevice a control names, if the tree knows it.
    fn queried_gpu(&self, p: &Nvos54Parameters) -> Option<&AssignedGpu> {
        let object = (RmClientHandle(p.h_client.0), RmObjectHandle(p.h_object.0));
        let index = self.with_object_tree(|t| match t.get(object.0, object.1)?.kind {
            RmObjectKind::Device { virtual_gpu_index }
            | RmObjectKind::SubDevice { virtual_gpu_index } => Some(virtual_gpu_index),
            _ => None,
        })?;
        self.assigned_gpus.get(index as usize)
    }

    /// The PCI location to show for the GPU a control names: its guest location, or all
    /// zero when the GPU is unknown and some assigned GPU's location is hidden; `None`
    /// keeps the driver's.
    fn guest_pci_of(&self, p: &Nvos54Parameters) -> Option<PciLocation> {
        match self.queried_gpu(p) {
            Some(g) => g.guest_pci,
            None if self.assigned_gpus.iter().any(|g| g.guest_pci.is_some()) => {
                Some(PciLocation::default())
            }
            None => None,
        }
    }

    /// `NV2080_CTRL_CMD_BUS_GET_INFO_V2`: the inline list gets the guest's PCI location.
    fn bus_info_v2<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv2080CtrlBusGetInfoV2Params;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        let pci = self.guest_pci_of(call.p);
        self.run_nested(call, mem, Ok(guest), |out| {
            let list = offset_of!(P, bus_info_list);
            let max = (P::SIZE - list) / INFO;
            let n = (u32_at(out, offset_of!(P, bus_info_list_size)) as usize).min(max);
            guest_bus_info(pci, &mut out[list..list + n * INFO]);
            Ok(0)
        })
    }

    /// `NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO`: the NVLink fabric's cluster UUID names
    /// the host's fabric, so the guest sees it zero (gVisor forwards it).
    fn fabric_probe<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        use crate::abi::structs::{
            Nv2080CtrlCmdGetGpuFabricProbeInfoParams as V550,
            Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV580 as V580,
            Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV615 as V615,
        };
        let (c_name, size, uuid) = match call.spec.max_payload as usize {
            V550::SIZE => (V550::C_NAME, V550::SIZE, offset_of!(V550, cluster_uuid)),
            V580::SIZE => (V580::C_NAME, V580::SIZE, offset_of!(V580, cluster_uuid)),
            _ => (V615::C_NAME, V615::SIZE, offset_of!(V615, cluster_uuid)),
        };
        let len = size_of_val(&V550::default().cluster_uuid);
        let guest = self.control_params(call, mem, c_name, size)?;
        self.run_nested(call, mem, Ok(guest), |out| {
            out[uuid..uuid + len].fill(0);
            Ok(0)
        })
    }

    /// Controls whose parameters start with an element count followed by pointers to
    /// arrays of that many `elem`-byte elements (gVisor `ctrlIoctlHasInfoList`,
    /// `ctrlGetNvU32List`, `ctrlDevFIFOGetChannelList`). Each array is staged with the
    /// guest's contents; a null pointer or a zero count reaches the driver as null.
    #[allow(clippy::too_many_arguments)]
    fn list_control<M: GuestMemory>(
        &self,
        call: &Call<'_>,
        mem: &M,
        (c_name, size): (&str, usize),
        count: usize,
        elem: usize,
        ptrs: &[usize],
    ) -> Result<i32> {
        let guest = self.control_params(call, mem, c_name, size)?;
        let count = u32_at(&guest, count) as usize;
        let bytes = count * elem;
        if bytes > crate::abi::MAX_IOCTL_PAYLOAD_SIZE as usize {
            self.record_denied(super::DeniedCall::Control(call.p.cmd));
            return self.control_status(call.addr, mem, call.primary, c::NV_ERR_INVALID_ARGUMENT);
        }
        let mut block = StagedBlock::new(call.primary.to_vec());
        let at = block.push(PARAMS_OFF, &guest);
        let mut lists = Vec::new();
        for &field in ptrs {
            let ptr = read_u64(&guest, field);
            if ptr == 0 || bytes == 0 {
                block.bytes[at + field..at + field + 8].fill(0);
                continue;
            }
            let buf = read_guest(mem, ptr, bytes)?;
            lists.push((ptr, block.push(at + field, &buf)));
        }
        let ret = self
            .passthrough
            .dispatch_block(call.fd, call.request, &mut block)?;
        if ret < 0 {
            return Ok(ret);
        }
        if u32_at(&block.bytes, STATUS_OFF) == 0 {
            let pci = self.guest_pci_of(call.p);
            for &(ptr, off) in &lists {
                let list = &mut block.bytes[off..off + bytes];
                if call.p.cmd == c::NV2080_CTRL_CMD_BUS_GET_INFO {
                    guest_bus_info(pci, list);
                }
                mem.write_bytes(ptr, list)?;
            }
            let mut out = block.bytes[at..at + size].to_vec();
            for &field in ptrs {
                out[field..field + 8].copy_from_slice(&guest[field..field + 8]);
            }
            mem.write_bytes(call.p.params.0, &out)?;
        }
        mem.write_bytes(call.addr, &block.bytes[..call.primary.len()])?;
        Ok(ret)
    }

    /// `NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION`: three string buffers staged at
    /// `sizeOfStrings` (capped as the driver caps it); all three reach the driver null if
    /// any is null. gVisor `ctrlClientSystemGetBuildVersion`.
    fn build_version<M: GuestMemory>(&self, call: &Call<'_>, mem: &M) -> Result<i32> {
        type P = Nv0000CtrlSystemGetBuildVersionParams;
        let guest = self.control_params(call, mem, P::C_NAME, P::SIZE)?;
        let q = P::from_bytes(&guest).map_err(super::staged::abi_err)?;
        let fields = [
            (
                offset_of!(P, p_driver_version_buffer),
                q.p_driver_version_buffer.0,
            ),
            (offset_of!(P, p_version_buffer), q.p_version_buffer.0),
            (offset_of!(P, p_title_buffer), q.p_title_buffer.0),
        ];
        let strings = fields.iter().all(|&(_, ptr)| ptr != 0);
        if strings && q.size_of_strings == 0 {
            return Err(invalid("GET_BUILD_VERSION: sizeOfStrings 0".into()));
        }
        let len = q
            .size_of_strings
            .min(c::NV0000_CTRL_SYSTEM_GET_BUILD_VERSION_V2_MAX_STRING_SIZE)
            as usize;
        let mut nested = guest.clone();
        put_u32(&mut nested, offset_of!(P, size_of_strings), len as u32);
        let mut block = StagedBlock::new(call.primary.to_vec());
        let at = block.push(PARAMS_OFF, &nested);
        let mut bufs = Vec::new();
        for &(field, _) in &fields {
            if strings {
                bufs.push(block.push(at + field, &vec![0u8; len]));
            } else {
                block.bytes[at + field..at + field + 8].fill(0);
            }
        }
        let ret = self
            .passthrough
            .dispatch_block(call.fd, call.request, &mut block)?;
        if ret < 0 {
            return Ok(ret);
        }
        if u32_at(&block.bytes, STATUS_OFF) == 0 {
            for (&(_, ptr), &buf) in fields.iter().zip(&bufs) {
                mem.write_bytes(ptr, &block.bytes[buf..buf + len])?;
            }
            let mut out = block.bytes[at..at + P::SIZE].to_vec();
            for &(field, _) in &fields {
                out[field..field + 8].copy_from_slice(&guest[field..field + 8]);
            }
            mem.write_bytes(call.p.params.0, &out)?;
        }
        mem.write_bytes(call.addr, &block.bytes[..call.primary.len()])?;
        Ok(ret)
    }
}

/// One `NV_ESC_RM_CONTROL` call as the handlers see it.
struct Call<'a> {
    spec: &'a RmControlSpec,
    fd: &'a PassthroughFd,
    request: u64,
    addr: u64,
    primary: &'a [u8],
    p: &'a Nvos54Parameters,
}

struct IdInfoFields {
    gpu_id: usize,
    device_instance: usize,
    gpu_instance: usize,
}

/// Replaces `from` with `to` in `buf`, as 16 raw bytes and as `GPU-...` text (any case);
/// `true` if either occurred.
fn replace_uuid(buf: &mut [u8], from: GpuUuid, to: GpuUuid) -> bool {
    let mut found = false;
    let forms = [
        (from.0.to_vec(), to.0.to_vec()),
        (from.to_string().into_bytes(), to.to_string().into_bytes()),
    ];
    for (from, to) in forms {
        let mut i = 0;
        while i + from.len() <= buf.len() {
            if buf[i..i + from.len()].eq_ignore_ascii_case(&from) {
                buf[i..i + from.len()].copy_from_slice(&to);
                found = true;
                i += from.len();
            } else {
                i += 1;
            }
        }
    }
    found
}

/// `NVXXXX_CTRL_XXX_INFO` entries of a bus-info answer: the interrupt line is never
/// shown (as in `CARD_INFO`), and the PCI location is `pci` when the config gives one.
fn guest_bus_info(pci: Option<PciLocation>, list: &mut [u8]) {
    let (index, data) = (
        offset_of!(NvxxxxCtrlXxxInfo, index),
        offset_of!(NvxxxxCtrlXxxInfo, data),
    );
    for e in list.as_chunks_mut::<INFO>().0 {
        let location: fn(PciLocation) -> u32 = match u32_at(e, index) {
            c::NV2080_CTRL_BUS_INFO_INDEX_INTLINE => {
                put_u32(e, data, 0);
                continue;
            }
            c::NV2080_CTRL_BUS_INFO_INDEX_BUS_NUMBER => |p| u32::from(p.bus),
            c::NV2080_CTRL_BUS_INFO_INDEX_DEVICE_NUMBER => |p| u32::from(p.slot),
            c::NV2080_CTRL_BUS_INFO_INDEX_DOMAIN_NUMBER => |p| p.domain,
            _ => continue,
        };
        if let Some(p) = pci {
            put_u32(e, data, location(p));
        }
    }
}
