# GPU Virtualization and Sandboxing Landscape for rvisor

*Research baseline for the `gpu` swath (`rvisor-warden-gpu` and `rvisor-warden-gpuio`), compiled November 2026.*

---

## 1. Executive Summary

Exposing GPUs to untrusted multi-tenant sandboxes sits at an uncomfortable junction between two constraints:

1. **Driver attack surface & ABI churn:** The Linux NVIDIA kernel-mode driver (`nvidia.ko`, `nvidia-uvm.ko`) exposes hundreds of complex `ioctl(2)` commands whose struct layouts change across driver releases with no kernel ABI stability guarantee.
2. **Fast snapshots, clones, and upgrades:** Modern serverless AI sandboxes require fast snapshot/restore (including VRAM state), live runtime upgrades without dropping active workloads, and strict tenant isolation on whole cards or MIG slices.

Two architectures dominate production today:
- **Userspace ioctl/mmap proxying** (pioneered by gVisor's `nvproxy`, deployed at scale by Google GKE Sandbox and Modal): intercepts device opens, `ioctl`, and `mmap` in the userspace kernel, validates/translates parameters from private copies, and forwards to the host driver. Preserves container density, fast startup, and nested-cloud portability (no KVM/IOMMU requirement), at the cost of tracking NVIDIA's per-version ABI and sharing the host KMD trust boundary for allowed ioctls.
- **Hardware PCI passthrough via VFIO/IOMMU into microVMs** (Kata Containers, Cloud Hypervisor, QEMU, Daytona, Northflank on bare metal): binds a physical GPU or SR-IOV VF to `vfio-pci` and runs an unmodified NVIDIA driver inside the guest kernel. Eliminates host KMD ABI tracking and provides hardware DMA isolation, at the cost of requiring bare-metal/nested-KVM + IOMMU, slower cold boot, and harder transparent GPU snapshot/migration.

Because rvisor is a userspace Linux kernel (the **warden**) rather than a full guest-Linux VM, rvisor follows the **userspace passthrough proxy** paradigm—upgraded with two architectural improvements over gVisor:
1. **A tiny, ABI-free per-sandbox device broker (`rvisor-warden-gpuio`)** that holds host device descriptors, stub descriptor tables, latched poll readiness, and in-flight ioctls across zero-downtime warden upgrades (including for UVM and MIG workloads that cannot be GPU-checkpointed).
2. **Header-generated NVIDIA ABI tables + parity tests** derived directly from `NVIDIA/open-gpu-kernel-modules` via `clang`, keeping all ABI tables and handlers inside the freely upgradable, `#![forbid(unsafe_code)]` `rvisor-warden-gpu` crate.

---

## 2. How gVisor's `nvproxy` Works and Where gVisor Is Heading

### 2.1 Architecture of `nvproxy`

Reference: `gvisor/gvisor` (`pkg/sentry/devices/nvproxy`, ~8,100 LOC Go; `pkg/abi/nvgpu`, ~4,300 LOC Go; `pkg/sentry/control/state_cuda.go`; `tools/nvidia_driver_differ`; `tools/ioctl_sniffer`), inspected at commit `bed29d1f` (Nov 2026).

1. **Virtual Character Devices (`nvproxy.go`):**
   - Registers virtual character devices in Sentry VFS for `/dev/nvidiactl` (major 195, minor 255), `/dev/nvidia#` (major 195, minors `0..247`, where `NV_MINOR_DEVICE_NUMBER_REGULAR_MAX = 247` and 248..254 are reserved), `/dev/nvidia-uvm` (dynamic major, minor 0), optional `/dev/nvidia-uvm-tools` (profiling cap), and `openOnlyDevice` nodes for `/dev/nvidia-caps/*` and `/dev/nvidia-caps-imex-channels/*` (fabric IMEX / MNCC).
   - Rewrites `ModifyDeviceFiles: 1` to `0` in `/proc/driver/nvidia/params` so guest libraries do not attempt `mknod` for missing nodes.
2. **Three-Tier Ioctl Dispatch & Private-Copy Validation (`frontend.go`, `frontend_unsafe.go`, `uvm.go`, `uvm_unsafe.go`):**
   - Every guest `ioctl` is copied from guest memory into private Sentry memory before validation and issued from the Sentry process—never from guest-writable stub memory—preventing TOCTOU parameter rewriting by concurrent guest threads.
   - Frontend dispatch splits into:
     - Top-level escapes (`NV_ESC_CARD_INFO`, `NV_ESC_CHECK_VERSION_STR`, `NV_ESC_REGISTER_FD`, `NV_ESC_ALLOC_OS_EVENT`, `NV_ESC_RM_ALLOC`, `NV_ESC_RM_CONTROL`, `NV_ESC_RM_FREE`, `NV_ESC_RM_DUP_OBJECT`, `NV_ESC_RM_MAP_MEMORY`, `NV_ESC_RM_UNMAP_MEMORY`, `NV_ESC_RM_ALLOC_MEMORY`, etc.).
     - Secondary dispatch on `NV_ESC_RM_ALLOC` by allocation class (`ClassID`: root client `NV01_ROOT_CLIENT`, device `NV01_DEVICE_0`, subdevice `NV20_SUBDEVICE_0`, memory/OS descriptors, channels, etc.).
     - Secondary dispatch on `NV_ESC_RM_CONTROL` by RM control command ID (`NVOS54_PARAMETERS.ParamsSize` is capped at 1 MiB in `pkg/abi/nvgpu/ctrl.go`, while two debug controls—`NV83DE_CTRL_CMD_DEBUG_READ_MEMORY` and `NV83DE_CTRL_CMD_DEBUG_WRITE_MEMORY` in `frontend_unsafe.go`—allow an embedded `Buffer` payload length up to 1 GiB via `debugMemoryMaxLength`).
   - **Capability segmentation:** Capabilities (`compute`, `utility`, `graphics`, `video`, `profiling`, `ngx`, `rdma`, `fabric-imex-mgmt` in `nvconf/caps.go`) gate which ioctls, RM controls, and allocation classes are enabled (`compute` + `utility` on by default).
   - **Simple vs. translated ioctls:** Most allowlisted ioctls carry no user pointers (`NvP64`) or file descriptors and pass through a generic simple-ioctl path after size/capability validation. Complex ioctls translate guest FDs to host FDs, deep-copy nested `NvP64` parameter blocks, and update the object tree.
3. **Object Dependency Tree (`object.go`):**
   - Tracks RM `rootClient` handles and all allocated child objects with parent and arbitrary dependency edges (`deps`/`rdeps`), mirroring NVIDIA RM's cascade-free semantics so Sentry releases pinned OS memory descriptors and checks restorability before snapshot.
4. **Memory Mapping & Pinning (`frontend_mmap.go`, `uvm.go`, `uvm_mmap.go`):**
   - For OS-descriptor pinning (`pinOSDescriptor`, `frontend.go:746-898`, `object.go:402-424`), Sentry pins application pages and creates a Sentry `mremap` mirror mapping (`appMirror`) that is stored on the tracked `osDescMem` RM object until `osDescMem.Release()` frees both the mirror and the pin on `NV_ESC_RM_FREE` or client FD close (in rvisor's broker split, only the extent `memfd` pin persists across warden upgrades; the broker's mirror mapping can be transient for the pinning ioctl).
   - For device BAR/VRAM mappings, Sentry maps the descriptor into the stub address space via the stub injection path (`DataFD`) and can also map the descriptor in Sentry itself.
   - For `/dev/nvidia-uvm`, gVisor forces `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` during `UVM_INITIALIZE` so the driver decouples the UVM VA space from a single Linux `mm_struct` and allows stubs to `mmap` the descriptor at precise offsets (`uvm_mmap.go`); Sentry reads/writes UVM buffers via `MapInternal` first and falls back to `UVM_TOOLS_{READ,WRITE}_PROCESS_MEMORY` ioctls (`uvm_unsafe.go`) when `MapInternal` fails.
5. **Sparse Version Tree & Parity Tooling (`version.go`, `nvproxy_driver_parity_test.go`, `tools/nvidia_driver_differ`):**
   - Models NVIDIA's driver release DAG (from 535.x through 620.x as of Nov 2026) as a sparse inheritance tree mirroring `NVIDIA/open-gpu-kernel-modules` branch ancestry.
   - Uses a Clang AST parser (`tools/nvidia_driver_differ`) to detect struct layout drift between driver releases and verify in `nvproxy_driver_parity_test` that (a) every ioctl constant matches the driver headers, (b) every translated struct matches field-for-field/offset-for-offset, and (c) no "simple" ioctl silently gained an `NvP64` pointer or `*fd` field.

### 2.2 Where gVisor and the Ecosystem Are Heading (and the "Moving Off `nvproxy`" Question)

A primary-source audit of `gvisor/gvisor` commits, open PRs, issues, CNCF donation records, and public platform engineering posts through **November 2026** yields a nuanced picture:

1. **Upstream gVisor is NOT deprecating `nvproxy` — it is actively expanding and generalizing it:**
   - Google donated gVisor to the CNCF Sandbox in October 2026 (`gvisor.dev/blog/2026/10/02/gvisor-cncf/`, `cncf/sandbox#521`), with **Modal**, **Ant Group**, and **Tines** joining as maintainers and **NVIDIA**, **OpenAI**, and **Tencent** contributing.
   - Through late November 2026, `nvproxy` remains under heavy active development:
     - Driver support updated to R595, R615, and R620 (`gvisor/gvisor#17018`, `#17979`).
     - Vulkan and display/DRM ioctls expanded (`#15736`, `#17257`, `#17260`, `#17261`, `#17262`).
     - Assigned **MIG compute instance** support in review (`#17314`, Nov 2026: capability minor resolution via `mig-minors`, GI/CI RM alloc classes, synthesized scoped `/proc/driver/nvidia/capabilities`, cross-GI isolation tested on A100/H100/RTX PRO 6000; MIG checkpointing explicitly rejected).
     - Sandbox **device cgroup confinement** merged (`#16485`, Nov 14, 2026: BPF `BPF_PROG_TYPE_CGROUP_DEVICE` / cgroup v1 whitelist confining Sentry and gofer so even a compromised Sentry cannot open unassigned host devices).
     - Adjacent proxies following the same pattern: `rdmaproxy` (InfiniBand / ConnectX / AWS EFA + GPUDirect RDMA via `dma-buf`) and an experimental **AMDGPU/KFD compute proxy** (`#15744`, validated on MI300X and MI355X VFs).
2. **What IS changing / moving off legacy `nvproxy` mechanisms:**
   - **Legacy `--nvproxy-docker` & `nvidia-container-runtime` shim -> OCI CDI:** gVisor marks `--nvproxy-docker` as legacy (`runsc/config/flags.go:205`) and the `nvidia-container-runtime` shim as legacy (`g3doc/user_guide/gpu.md`) in favor of native **Container Device Interface (CDI)** specs and `createContainer` hooks.
   - **NVIDIA-specific platform hooks -> generic `platform.HostMMIO` for coherent `current->mm`-bound drivers:** On coherent ARM64 systems (NVIDIA GH200/GB200/GB300 with ATS), forcing `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` disables `uvm_va_space_mm_enabled()` and fails `cuInit` with `CUDA_ERROR_SYSTEM_NOT_READY` (802) (`gvisor/gvisor#18027`). gVisor PR `#16643` (Nov 2026, superseding `#15903`) introduces a generic `platform.HostMMIO` interface allowing systrap stubs to execute bounded, flat, allowlisted ioctls in the application `mm` while retiring device-bound `mm`s instead of pooling them. Similarly, AMD's `/dev/kfd` (`#15744`) binds state to the opener's `mm`.
   - **Broader industry migration off userspace ioctl-proxying toward MicroVMs + VFIO or paravirtualized KVM:**
     - **Why:** (a) Continuous ABI maintenance tax—every NVIDIA driver branch requires qualification (`gvisor/gvisor#14617`, `#10628`); (b) Shared host KMD trust boundary—gVisor's own docs warn that `nvproxy` cannot defend against bugs inside the allowed subset of NVIDIA's proprietary KMD (`g3doc/user_guide/gpu.md`); (c) Non-CUDA workloads, MIG, DRA scoping (`#13621`), and coherent memory architectures constantly stress Sentry-side translation.
     - **To what:**
       - **MicroVMs + VFIO PCI passthrough** (Cloud Hypervisor, QEMU, Kata Containers, Daytona, Northflank on bare metal): guest kernel runs native NVIDIA driver with IOMMU DMA isolation.
       - **Dual-runtime platforms:** Even Modal—one of gVisor's heaviest GPU users and maintainers—launched general-purpose VM Sandboxes (`runtime="vm"`, Oct 2026) for agent workloads needing full Linux kernels, while keeping `runtime="gvisor"` + `nvproxy` + `cuda-checkpoint` for serverless GPU workloads and fast VRAM snapshots.
       - **Paravirtualized KVM GPU proxying (`virtio-nvgpu`):** Reuses gVisor `nvproxy`'s ABI translation tables over a `virtio` transport for KVM guests so multiple VMs can share an NVIDIA GPU without exclusive VFIO lock-in.
       - **Longer-term Linux kernel direction:** Upstream Rust `nova` driver for NVIDIA GSP GPUs, `iommufd`, `dma-buf`, and NVIDIA Confidential Computing (H100/B200 CC-mode) aim to standardize hardware-isolated multi-tenant GPU access at the kernel/hardware layer.

**Takeaway for rvisor:** For a userspace kernel (warden) targeting sub-second serverless scale, cloud portability without nested KVM/IOMMU, and live warden upgrades, an `nvproxy`-style passthrough proxy remains the right architecture—**provided** we eliminate its worst pain points:
- Generate ABI struct layouts and parity checks directly from `NVIDIA/open-gpu-kernel-modules` headers instead of hand-maintaining thousands of lines of struct boilerplate.
- Isolate host device FDs in an ABI-free broker (`rvisor-warden-gpuio`) confined by a host device cgroup so ABI churn stays in the freely upgradable warden.
- Design the passthrough framework generically enough to support multiple driver families (NVIDIA native, experimental WSL2 `/dev/dxg`, and future accelerators).

---

## 3. NVIDIA CUDA Checkpoint/Restore API (State of the Field, Nov 2026)

Sources: `NVIDIA/cuda-checkpoint` README, demos (`src/r570-features.c`, `src/r580-migration-api.c`, `src/r610-get-mem-handle-ipc.c`, `src/r615-custom-storage.c`), issue tracker (`#38`, `#42`, `#61`–`#65`), NVIDIA CUDA Driver API reference (`group__CUDA__CHECKPOINT`), and `gvisor/gvisor` (`#16723`, `#16724`, `#17899`, `website/blog/2026-11-12-checkpoint-restore.md`).

### 3.1 Driver Branch Feature Matrix

| Driver Branch | CUDA Toolkit | Capabilities Added |
|---|---|---|
| **R550+** | — | `cuda-checkpoint` CLI (`--toggle`; `--get-state` added in R555); single-process suspend/resume staging VRAM into target's host anonymous memory. |
| **R570+** | CUDA 12.8+ | CLI `--action lock\|checkpoint\|restore\|unlock` and `--get-restore-tid`, plus Driver API parity (`cuCheckpointProcessLock(pid, args)` with timeout, `cuCheckpointProcessCheckpoint`, `cuCheckpointProcessRestore`, `cuCheckpointProcessUnlock`, `cuCheckpointProcessGetState`, `cuCheckpointProcessGetRestoreThreadId`); NVML support; CRIU 4.0 process-tree integration. |
| **R580+** | CUDA 13.0+ | **GPU migration / UUID remapping** via `CUcheckpointGpuPair` (`oldUuid` -> `newUuid` for every visible GPU, requiring persistence mode & same chip/sufficient VRAM); container partial passthrough. |
| **R595+** | CUDA 13.x | **ARM64 (`aarch64`)** support (`bin/aarch64_Linux`). |
| **R610+** | CUDA 13.x | **`cuIpcGetMemHandle`-based CUDA IPC** via `--launch-job` / `CUDA_CHECKPOINT_JOB_FILE` (environment-bound tmpfs file; job members must be acted on sequentially). |
| **R615+** | **CUDA 13.4+** | **Custom Storage API** (`CUcheckpointCustomStorageInfo`, `CUcheckpointCustomStoragePerDeviceData`, `cuCheckpointOperationComplete`): driver maps target's VRAM directly as `CUdeviceptr` + `CUstream` into the manager/helper process's primary CUDA context so VRAM streams directly to external storage/sinks without doubling host RAM (`src/r615-custom-storage.c`). |

### 3.2 Critical Constraints & Production Hazards

1. **MIG is NOT supported today (`NVIDIA/cuda-checkpoint#42`):** Confirmed by an NVIDIA collaborator on Nov 20, 2026: checkpoint fails on MIG-enabled GPUs ("can't allocate resource", reported as OOM); no workaround exists (including with Custom Storage); support is planned for a future release. **rvisor must detect MIG attachments and refuse GPU snapshots cleanly before calling checkpoint.**
2. **UVM (`cudaMallocManaged`) is NOT supported:** Documented in `NVIDIA/cuda-checkpoint` README. Must be tracked in the proxy object tree and refused pre-checkpoint.
3. **Shareable handles & Multicast (`cuMemExportToShareableHandle`, `cuMulticast*`) are NOT supported:** Workloads like vLLM tensor-parallel custom all-reduce require either disabling multicast or a userspace teardown/rebuild shim (`gvisor/gvisor#16724`).
4. **Failed checkpoints corrupt target process state:** Per NVIDIA's README, `cuda-checkpoint` does not keep the target process healthy if an error occurs during `checkpoint` or `restore`. Therefore, **all unsupported-state checks MUST run after `Lock` (with the proxy gate active) and strictly BEFORE `Checkpoint`**, unlocking cleanly on refusal.
5. **Process threads must stay runnable during Lock/Checkpoint:** NVIDIA's checkpoint drains submitted GPU work including host stream callbacks that execute on target CPU threads. Pausing CUDA process threads before checkpoint causes deadlocks. Correct order:
   - Lock all CUDA processes (two-phase sandbox-wide lock-all before checkpoint-any, avoiding IPC windows per `gvisor/gvisor#16723`).
   - Enable proxy gate holding new context/UVM/graphics creation ioctls while permitting checkpoint helper ioctls.
   - Check tracked state; on any non-checkpointable resource, unlock all, open gate, and refuse.
   - Pause all *non-CUDA* processes; run `Checkpoint` on CUDA processes while parking any guest thread faulting on released device mappings (`SigsegvLock`).
   - **Restore-thread fault watchdog (`gvisor/gvisor#17899`):** If `SigsegvLock` ever stops the CUDA restore thread reported by `cuCheckpointProcessGetRestoreThreadId`, checkpoint/restore will hang forever; abort immediately instead of deadlocking.
   - Full stop-the-world -> copy driver-pinned guest extents -> ordinary warden memory/table snapshot -> Restore -> Unlock -> drop headroom -> unpark -> resume.
6. **Memory headroom & small-RAM GPU hosts:** Under default checkpoint (R550–R610), VRAM copies into guest anonymous RAM. Hosts like AWS `g5.xlarge` / `g6.xlarge` carry 24 GiB VRAM on 16 GiB host RAM. Raising sandbox memory headroom by tracked VRAM in snapshot-persisted tables (so clones inherit headroom until their own unlock) plus backing-extent spill-to-disk covers baseline drivers, while R615+/CUDA 13.4+ Custom Storage eliminates the RAM double-buffering entirely by streaming directly from mapped `CUdeviceptr` into rvisor extent blobs.
7. **FD-table discovery completeness (`gvisor/gvisor#16723`):** Scanning only thread-group leaders misses CUDA processes initialized by a worker thread created via `CLONE_THREAD` without `CLONE_FILES`. Per `#16723` follow-up testing, NVIDIA's driver itself returns `CUresult=304` (`CUDA_ERROR_OPERATING_SYSTEM`) when a CUDA process's device FDs live outside the thread-group leader's FD table; scanning **all tasks' FD tables** lets rvisor detect and cleanly refuse such layouts pre-checkpoint rather than silently missing them.
8. **WSL2 empirical verification (this machine):** Tested on RTX 5090 under WSL2 (Linux 6.6.87.2-microsoft-standard-WSL2, KMD 610.62, CUDA UMD 13.3): `libcuda.so.1` exports all 6 `cuCheckpointProcess*` symbols; `cuCheckpointProcessGetState` returns `CUDA_SUCCESS` (`0`, state `RUNNING`), while `cuCheckpointProcessLock` returns **`801` (`CUDA_ERROR_NOT_SUPPORTED`)**. Real CUDA checkpointing requires native Linux with the NVIDIA Linux kernel driver.

---

## 4. How Other Sandbox Providers Expose GPUs

| Provider / Stack | Isolation Layer | GPU Mechanism | Snapshot / Live Upgrade Notes | Primary References |
|---|---|---|---|---|
| **Modal** | gVisor (`runtime="gvisor"` for GPUs; separate `runtime="vm"` GA Oct 2026 for non-GPU agent VMs) | `nvproxy` + `rdmaproxy` + host NVIDIA driver | Production GPU memory snapshots via `cuda-checkpoint` + gVisor C/R; restores weights, `torch.compile`, and CUDA graphs | Modal engineering blog (2025–2026); gVisor CNCF announcement (Oct 2026) |
| **Google GKE Sandbox / Cloud Run** | gVisor (`runsc` on `systrap`) | `nvproxy` (GPUs) + `tpuproxy` (VFIO for TPUs) + CDI | Open-source gVisor C/R (`runsc checkpoint --cuda-checkpoint-path`, GCS gofer, background page loading) | `gvisor.dev/docs/user_guide/gpu/`, `2026-11-12-checkpoint-restore.md` |
| **Kata Containers / Cloud Hypervisor** | KVM MicroVM | Hardware PCI passthrough via `vfio-pci` + IOMMU; MIG/SR-IOV | Strongest hardware isolation; guest runs native NVIDIA driver; slower cold start, no transparent container-level VRAM fork | Kata Containers docs; Cloud Hypervisor VFIO docs |
| **Northflank** | Hybrid: KVM/Kata where nested virt exists; gVisor fallback | VFIO passthrough (microVM) or `nvproxy` (gVisor) | Adapts to whether underlying cloud VM exposes nested virtualization | Northflank isolation architecture docs |
| **Daytona** | Dedicated microVMs / bare-metal VMs | VFIO PCI passthrough (up to 8 GPUs) | Targets RL/training needing raw multi-GPU bandwidth without driver proxy overhead | Daytona GPU sandbox docs |
| **E2B / Fly.io (Sprites)** | Firecracker MicroVMs | Primarily CPU-focused (Firecracker intentionally omits PCI/VFIO device models) | Fast microVM snapshots for CPU state; GPU requires separate hypervisor or host-side offloads | Fly.io / E2B architecture docs |
| **RunPod / Baseten / Replicate / Beam** | Containers (OCI + CDI / `nvidia-container-toolkit`) or dedicated bare-metal/VM GPU nodes | Direct driver / CDI or whole-node/MIG isolation | Baseten/RunPod optimize for raw inference throughput (HGX/bare-metal); container tiers rely on host KMD + cgroups/MIG | Provider engineering docs |
| **`virtio-nvgpu`** (OSS research/project) | KVM guest VM | Paravirtualized `virtio` transport reusing `nvproxy`-style ABI translation | Shares one host NVIDIA GPU across multiple KVM guests without exclusive VFIO bind | GitHub `virtio-nvgpu` |

---

## 5. Feasibility of Proxying `/dev/dxg` on WSL2 (Empirical Investigation)

This machine (`x86_64`, AMD Ryzen 9 9950X3D, 32 threads, 80 GiB RAM, Ubuntu 24.04 on WSL2 kernel `6.6.87.2-microsoft-standard-WSL2`) has an **NVIDIA GeForce RTX 5090 (32,607 MiB VRAM, SM 12.0)** exposed exclusively via Microsoft's paravirtualized WDDM device **`/dev/dxg`** (major 10, minor 125; KMD 610.62, CUDA UMD 13.3). No native Linux `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`, or `/dev/nvidia-caps/*` nodes exist.

### 5.1 Direct Kernel Source Inspection (`microsoft/WSL2-Linux-Kernel`, `linux-msft-wsl-6.6.y`)

Inspecting `drivers/hv/dxgkrnl/{dxgmodule.c,ioctl.c,dxgvmbus.c}` and `include/uapi/misc/d3dkmthk.h` reveals three exact architectural facts:

1. **Per-TGID Process Ownership (`dxgmodule.c:387-405`, `ioctl.c:5594-5620`, TGID check at `:5614-5619`):**
   - `dxgk_open()` associates `file->private_data` with a `struct dxgprocess` keyed by `current->tgid`.
   - `dxgk_ioctl()` rejects any ioctl issued from a different TGID (`if (process->tgid != current->tgid) return -ENOTTY`).
   - **Consequence:** A `/dev/dxg` FD cannot be passed across processes to issue ioctls; **the device broker (`rvisor-warden-gpuio`) must both open `/dev/dxg` and issue all ioctls on it**—which matches rvisor's broker model directly!
2. **No `.mmap` File Operation (`dxgmodule.c:424-430`):**
   - `dxgk_fops` implements only `.open`, `.release`, `.compat_ioctl`, and `.unlocked_ioctl`.
   - Instead of `mmap(2)`, `dxgkrnl` maps host GPU I/O space directly into `current->mm` inside ioctl handlers via `dxg_map_iospace()` -> `vm_mmap()` + `io_remap_pfn_range()` (`dxgvmbus.c:583-620`), returning raw CPU virtual addresses in output structs (`LX_DXCREATESYNCHRONIZATIONOBJECT` -> `fence_value_cpu_va`, `LX_DXCREATEPAGINGQUEUE` -> `fence_cpu_virtual_address`, `LX_DXLOCK2` -> `data`).
3. **Empirical Workload Traces on RTX 5090:**
   - `/usr/lib/wsl/lib/nvidia-smi`: **81 total ioctls** on `/dev/dxg`, using `LX_DXENUMADAPTERS3` (`0x3e`), `LX_DXCREATEDEVICE` (`0x02`), `LX_DXQUERYADAPTERINFO` (`0x09`), and `LX_DXESCAPE` (`0x0d`) (and adapter lookup via `LX_DXOPENADAPTERFROMLUID` = `0x01`). Zero `mmap` or `dxg_map_iospace` VMAs.
   - CUDA `vecadd` + `cudaMallocManaged` (`nvcc` 12.0, SM 12.0): **400 ioctls** across 18 distinct `0x47` (`'G'`) ioctl numbers (`LX_DXSUBMITCOMMANDTOHWQUEUE` `0x34` 198x, `LX_DXCREATEALLOCATION` `0x06` 44x, `LX_DXMAPGPUVIRTUALADDRESS` `0x0c` 44x, `LX_DXMAKERESIDENT` `0x0b` 44x, `LX_DXCREATESYNCHRONIZATIONOBJECT` `0x10` 10x, `LX_DXCREATEPAGINGQUEUE` `0x07` 10x, etc.).
   - Direct `/dev/dxg` baseline on RTX 5090 (`n=2000` warm calls): `LX_DXQUERYADAPTERINFO` **p50 65.90 us / p95 81.51 us / p99 102.23 us**; `LX_DXQUERYVIDEOMEMORYINFO` **p50 66.21 us / p95 80.68 us / p99 104.52 us**. Two host adapters are visible via `LX_DXENUMADAPTERS3` (allowing live multi-adapter LUID filtering tests).

### 5.2 What Can vs. Cannot Be Proxied on `/dev/dxg`

- **CAN be proxied for real on this RTX 5090 (experimental driver in `rvisor-warden-gpu::dxg`):**
  - All control, adapter enumeration, telemetry, VRAM query, device lifecycle, and NVML escape ioctls (`LX_DXENUMADAPTERS3`, `LX_DXOPENADAPTERFROMLUID`, `LX_DXQUERYADAPTERINFO`, `LX_DXQUERYVIDEOMEMORYINFO`, `LX_DXESCAPE`, `LX_ISFEATUREENABLED`, `LX_DXCREATEDEVICE`, `LX_DXDESTROYDEVICE`, `LX_DXCLOSEADAPTER`).
  - These exercise the **entire** rvisor GPU passthrough pipeline on real RTX 5090 hardware: broker opening `/dev/dxg`, fixed-address shared `memfd` parameter arena, nested `__u64` user-pointer relocation, allowlist & LUID filtering, TOCTOU immunity under concurrent guest writes, real broker-hop latency measurements, and live zero-downtime warden upgrade (`AttachStandby` -> `CommitActive` -> `Detach`) preserving live RTX 5090 adapter handles.
- **CANNOT be proxied across a separate broker process on `/dev/dxg`:**
  - Full CUDA compute execution (`LX_DXCREATESYNCHRONIZATIONOBJECT`, `LX_DXCREATEPAGINGQUEUE`, `LX_DXLOCK2`, `existing_sysmem` allocations) because `dxgkrnl` injects anonymous `vm_mmap` VMAs directly into the ioctl caller's `current->mm` rather than supporting `mmap(fd)` in a guest stub process.
  - Native Linux `/dev/nvidiactl`, `/dev/nvidia#`, `/dev/nvidia-uvm`, `/dev/nvidia-caps/*`, and real `cuda-checkpoint` execution require bare-metal Linux with the native NVIDIA Linux kernel driver.

---

## 6. Architectural Decisions for rvisor

1. **Clean crate split (zero ABI in `rvisor-warden-gpuio`, zero `unsafe` in `rvisor-warden-gpu`):**
   - `rvisor-warden-gpuio` (allowed `unsafe`): tiny, long-lived per-sandbox device broker binary + safe Rust client/server library. Encapsulates all raw Linux syscalls (`ioctl`, `mmap`, `memfd_create`, `SCM_RIGHTS`, `poll`). Carries **zero** NVIDIA/DXG ABI structs or allowlists so it rarely needs replacement.
   - `rvisor-warden-gpu` (`#![forbid(unsafe_code)]`): passthrough character-device framework, header-generated NVIDIA ABI tables + sparse version tree + parity tests, RM object dependency tree, pinned-extent tracker, snapshot/restore & scrub state machine, and experimental `/dev/dxg` driver.
2. **Benchmark-settled transport and dispatch:**
   - Broker IPC transport (UDS + fixed-address `memfd` arena vs. futex shared-memory ring + arena vs. UDS copy) and ABI dispatch (generated `match` vs. `HashMap`) are settled empirically on this machine; exact measurements are recorded in `docs/swaths/gpu.md`.
3. **Header-driven ABI generation + offline/online parity:**
   - Struct sizes, alignments, field offsets, ioctl numbers, and simple-ioctl pointer/FD audits are extracted via `clang` from tagged releases of `NVIDIA/open-gpu-kernel-modules` (550.54.15 through 620.70.10), generating Rust tables and deterministic parity tests.
4. **Defensive snapshot ordering (closing known gVisor & CUDA checkpoint pitfalls):**
   - Scan all tasks' FD tables (not just leaders).
   - Two-phase lock-all before checkpoint-any.
   - Gate new context/UVM/graphics ioctls only *after* locks succeed, and refuse non-checkpointable state (UVM, MIG, graphics/video, non-restorable RM objects) strictly *before* calling checkpoint.
   - Record VRAM headroom in snapshot-serializable tables so clones inherit it; support pluggable `CustomStorageSink` for R615+/CUDA 13.4+.
   - Monitor `SigsegvLock` against the CUDA restore thread TID to prevent hangs.
