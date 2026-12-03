//! `/dev/nvidia-uvm` ioctls without descriptors whose parameters name GPUs by UUID.
//!
//! gVisor forwards them unexamined (`uvm.go` `uvmIoctlSimple`). Here every UUID must be
//! an assigned GPU's guest-visible one (or the CPU's, `NV_PROCESSOR_UUID_CPU_DEFAULT`)
//! and reaches the driver as the host UUID; copy-out restores the guest's. Addresses are the guest's, as in gVisor:
//! the driver interprets them in the UVM VA space, not as pointers to dereference.

use core::mem::{offset_of, size_of};

use crate::abi::constants as c;
use crate::abi::structs::{
    UvmAllocSemaphorePoolParams, UvmDisablePeerAccessParams, UvmEnablePeerAccessParams,
    UvmGpuMappingAttributes, UvmMapDynamicParallelismRegionParams, UvmMapExternalSparseParams,
    UvmMigrateParams, UvmMigrateRangeGroupParams, UvmPageableMemAccessOnGpuParams,
    UvmSetAccessedByParams, UvmSetPreferredLocationParams, UvmUnmapExternalParams,
    UvmUnregisterChannelParams, UvmUnregisterGpuParams, UvmUnregisterGpuVaspaceParams,
    UvmUnsetAccessedByParams,
};
use crate::abi::{NvUuid, UvmIoctlSpec};
use crate::passthrough::{BrokerTransport, GuestMemory, PassthroughFd, StagedIoctl};

use super::NvidiaProxy;
use super::staged::{Result, check_layout, invalid, read_guest, read_u64};

/// Where the UUIDs of a UVM parameter struct are.
enum Uuids {
    At(&'static [usize]),
    /// `perGpuAttributes[gpuAttributesCount]`, as in `UVM_ALLOC_SEMAPHORE_POOL`.
    PerGpu {
        base: usize,
        count: usize,
        max: usize,
    },
}

/// `(C name, size, UUID fields)` of the UUID-bearing simple UVM ioctls.
fn uuid_layout(cmd: u32) -> Option<(&'static str, usize, Uuids)> {
    macro_rules! at {
        ($t:ty $(, $f:ident)+) => {{
            const AT: &[usize] = &[$(offset_of!($t, $f)),+];
            Some((<$t>::C_NAME, <$t>::SIZE, Uuids::At(AT)))
        }};
    }
    match cmd {
        c::UVM_UNREGISTER_GPU => at!(UvmUnregisterGpuParams, gpu_uuid),
        c::UVM_UNREGISTER_GPU_VASPACE => at!(UvmUnregisterGpuVaspaceParams, gpu_uuid),
        c::UVM_UNREGISTER_CHANNEL => at!(UvmUnregisterChannelParams, gpu_uuid),
        c::UVM_ENABLE_PEER_ACCESS => at!(UvmEnablePeerAccessParams, gpu_uuid_a, gpu_uuid_b),
        c::UVM_DISABLE_PEER_ACCESS => at!(UvmDisablePeerAccessParams, gpu_uuid_a, gpu_uuid_b),
        c::UVM_SET_PREFERRED_LOCATION => at!(UvmSetPreferredLocationParams, preferred_location),
        c::UVM_SET_ACCESSED_BY => at!(UvmSetAccessedByParams, accessed_by_uuid),
        c::UVM_UNSET_ACCESSED_BY => at!(UvmUnsetAccessedByParams, accessed_by_uuid),
        c::UVM_MIGRATE => at!(UvmMigrateParams, destination_uuid),
        c::UVM_MIGRATE_RANGE_GROUP => at!(UvmMigrateRangeGroupParams, destination_uuid),
        c::UVM_PAGEABLE_MEM_ACCESS_ON_GPU => at!(UvmPageableMemAccessOnGpuParams, gpu_uuid),
        c::UVM_MAP_DYNAMIC_PARALLELISM_REGION => {
            at!(UvmMapDynamicParallelismRegionParams, gpu_uuid)
        }
        c::UVM_UNMAP_EXTERNAL => at!(UvmUnmapExternalParams, gpu_uuid),
        c::UVM_MAP_EXTERNAL_SPARSE => at!(UvmMapExternalSparseParams, gpu_uuid),
        c::UVM_ALLOC_SEMAPHORE_POOL => {
            type P = UvmAllocSemaphorePoolParams;
            Some((
                P::C_NAME,
                P::SIZE,
                Uuids::PerGpu {
                    base: offset_of!(P, per_gpu_attributes)
                        + offset_of!(UvmGpuMappingAttributes, gpu_uuid),
                    count: offset_of!(P, gpu_attributes_count),
                    max: (offset_of!(P, gpu_attributes_count) - offset_of!(P, per_gpu_attributes))
                        / size_of::<UvmGpuMappingAttributes>(),
                },
            ))
        }
        _ => None,
    }
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    /// The UVM ioctls the tables mark `UvmHasUuid`; one this module has no layout for is
    /// refused.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn uvm_uuid_ioctl<M: GuestMemory>(
        &self,
        spec: &UvmIoctlSpec,
        fd: &PassthroughFd,
        cmd: u32,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
    ) -> Result<i32> {
        let Some((c_name, size, uuids)) = uuid_layout(cmd) else {
            return Err(crate::passthrough::PassthroughError::IoctlDenied {
                request,
                required: crate::passthrough::CapabilityMask::NONE,
            });
        };
        {
            check_layout(
                spec.name(),
                spec.struct_name(),
                spec.max_payload,
                c_name,
                size,
            )?;
            if len != size {
                return Err(invalid(format!(
                    "{}: parameter size {len} must be {size}",
                    spec.name()
                )));
            }
            let guest = read_guest(mem, addr, len)?;
            let offsets: Vec<usize> = match uuids {
                Uuids::At(at) => at.to_vec(),
                Uuids::PerGpu { base, count, max } => {
                    let n = read_u64(&guest, count);
                    if n > max as u64 {
                        return Err(invalid(format!("{}: {n} GPUs > {max}", spec.name())));
                    }
                    let stride = size_of::<UvmGpuMappingAttributes>();
                    (0..n as usize).map(|i| base + i * stride).collect()
                }
            };
            let mut primary = guest.clone();
            for &off in &offsets {
                let uuid = NvUuid::from_bytes(&guest[off..]).map_err(super::staged::abi_err)?;
                // On R550..R580 `uvm_api_unregister_channel` ignores `params->gpuUuid` (removed
                // in R595) and looks up the channel solely by `(hClient, hChannel)`. `libcuda`
                // leaves `gpuUuid` zeroed during `cuCheckpointProcessCheckpoint`; pass it through
                // unchanged while still rejecting any non-zero unassigned UUID.
                let allow_zero = cmd == c::UVM_UNREGISTER_CHANNEL && uuid.uuid == [0u8; 16];
                if uuid.uuid != c::NV_PROCESSOR_UUID_CPU_DEFAULT && !allow_zero {
                    let host = self.host_uuid(&uuid)?;
                    primary[off..off + NvUuid::SIZE].copy_from_slice(&host.uuid);
                }
            }
            let mut staged = StagedIoctl {
                primary,
                nested: None,
                fd_patch: None,
            };
            let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
            if ret < 0 {
                return Ok(ret);
            }
            for &off in &offsets {
                staged.primary[off..off + NvUuid::SIZE]
                    .copy_from_slice(&guest[off..off + NvUuid::SIZE]);
            }
            mem.write_bytes(addr, &staged.primary)?;
            Ok(ret)
        }
    }
}
