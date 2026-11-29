# GPU Swath Status & Architecture (`gpu`)

Owns: `crates/rvisor-warden-gpu` (`#![forbid(unsafe_code)]`) and `crates/rvisor-warden-gpuio` (`unsafe` allowlisted).

- Primary-source field research: [docs/research/gpu-landscape.md](../research/gpu-landscape.md)
- Broker IPC & live `/dev/dxg` hardware benchmarks: [crates/rvisor-warden-gpuio/BENCHMARKS.md](../../crates/rvisor-warden-gpuio/BENCHMARKS.md)
- NVIDIA ABI dispatch benchmarks: [crates/rvisor-warden-gpu/ABI_BENCHMARKS.md](../../crates/rvisor-warden-gpu/ABI_BENCHMARKS.md)
- End-to-end safe proxy benchmarks: [crates/rvisor-warden-gpu/BENCHMARKS.md](../../crates/rvisor-warden-gpu/BENCHMARKS.md)
- Broker platform-support guide: [crates/rvisor-warden-gpuio/AGENTS.md](../../crates/rvisor-warden-gpuio/AGENTS.md)

---

## Current Status (All Core Components Merged on `main`)

- [x] **Field research & swath architecture (PR #17):** Primary-source survey of gVisor `nvproxy` (CNCF trajectory, CDI, `HostMMIO`, MIG, AMD KFD, microVM+VFIO shift, `virtio-nvgpu`), NVIDIA `cuda-checkpoint` API through R615 / CUDA 13.4+ Custom Storage, sandbox provider matrix, and WSL2 `/dev/dxg` kernel source + empirical RTX 5090 probe (`docs/research/gpu-landscape.md`).
- [x] **Per-sandbox device broker (`rvisor-warden-gpuio`, PR #36 & PR #109):**
  - Lock-free decoupled-slot Vyukov SHM submission ring + 64-bit atomic completion bitmap + cross-process Linux `SYS_futex` (`SeqCst` Dekker wakeup) + fixed-address size-sealed `memfd` shared parameter arena (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`).
  - Versioned binary UDS control plane (`N` and `N - 1` negotiation) with `SCM_RIGHTS` FD import/export, bounded blocking-ioctl worker pool (saturated pool never stalls control ops or `AttachStandby`), generation-tokened edge-triggered `epoll` poll latches, two-phase `AttachStandby` -> `CommitActive` -> `Detach` live warden upgrade, process-private `local_revoked` ring revocation, and automatic last-detach / crash teardown.
  - Integrated into the static worker bundle via `rvisor-worker --personality gpuio` -> `rvisor_warden_gpuio::run_broker_cli(&args)` (PR #92).
  - Linux-only runtime modules gated behind `#[cfg(target_os = "linux")]` with portable `protocol`, `error`, `BrokerConfig`, and `cli` stubs so `cargo xtask check` stays green on macOS hosts (PR #109, fixes #94).
  - **Tests:** 33/33 passed on Linux (`14` unit + `19` multi-process acceptance).
- [x] **Clang-generated NVIDIA open-kernel-module ABI tables (`rvisor-warden-gpu::abi`, PR #37):**
  - `crates/rvisor-warden-gpu/tools/extract_nvidia_abi.py` extracts exact struct sizes, field offsets, and command numbers via `clang` (`x86_64` and `aarch64`) across 6 upstream `NVIDIA/open-gpu-kernel-modules` tags (`550.54.15`, `570.133.07`, `580.196.11`, `595.112.13`, `615.78.08`, `620.70.10`), enforcing fail-closed recursive AST audits of `IoctlKind::Simple` structs (zero pointers/FDs/flexible arrays).
  - Sparse version inheritance tree with strict qualification policy (`allow_unqualified` opt-in), capability-segmented allowlists (`DriverCapabilities`: `COMPUTE`, `UTILITY`, `GRAPHICS`, `VIDEO`, `PROFILING`, `FABRIC_IMEX`, `MIG`, `RDMA`), safe little-endian codecs, and compile-time `.rodata` open-addressed `StaticIndex` dispatch.
- [x] **Passthrough framework, NVIDIA/MIG proxy, GPU snapshot & scrub engine (`rvisor-warden-gpu`, PR #38):**
  - `#![forbid(unsafe_code)]`, zero external crate dependencies.
  - TOCTOU-immune single-copy-in / sanitized-copy-out `PassthroughDevice` + `AtomicGuestMemory`, `RmObjectTree` (generational handles, diamond dependency cascade teardown, pre-checkpoint blocker audit), `PinnedExtentTracker` (eager `fork` copy, STW pause capture, close-cleanup enforcement, `RegionId`-aligned).
  - `NvidiaProxy`: 0-based virtual GPU/MIG numbering, UUID translation, capability segmentation, sticky `SnapshotGate` with helper-only bypass scope, and zero host-ID/UUID leakage.
  - `GpuSnapshotOrchestrator`: lock -> drain -> STW -> checkpoint -> unlock/restore/clone with UUID remap, VRAM headroom inheritance, CUDA 13.4+ Custom Storage zero-guest-RAM sink and bounded spill-window modes, and fail-safe rollback.
  - `GpuScrubManager` + `FileCleanMarkStore`: `Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(JobId) -> Dirty` (+ `Faulted` quarantine), defaulting to `Dirty` across worker restarts unless a verified persisted clean mark exists.
- [x] **Real broker transport, ABI-wired `NvidiaProxy`, and experimental `/dev/dxg` RTX 5090 driver (PR #86):**
  - `GpuioBrokerTransport` (`#[cfg(target_os = "linux")]`, `#![forbid(unsafe_code)]`): production `BrokerTransport` wrapping `rvisor_warden_gpuio::BrokerClient` with `RegionId`-keyed transient mappings, nested-pointer arena leases, and live standby/commit upgrade support.
  - `NvidiaProxy::with_driver_version_str`: wired directly to generated `DriverAbi` tables (`550`..`620`), normalizing `_IOC`-encoded frontend escapes (`extract_frontend_nr` + `_IOC_SIZE <= param_len`), failing closed on untranslated `Custom` commands, topology/PID-leaking controls, `UVM_UNREGISTER_CHANNEL`, and non-negative `UVM_REGISTER_GPU` `rmCtrlFd`, and classifying Hopper/Blackwell compute classes as checkpointable `ComputeContext`.
  - `DxgProxy`: experimental WSL2 `/dev/dxg` driver validated live on an NVIDIA GeForce RTX 5090 (2-adapter LUID isolation, handle forgery rejection, `LX_DXENUMADAPTERS3` `-EOVERFLOW`, `LX_DXESCAPE` flag hardening, concurrent close/create race safety, 400-ioctl live TOCTOU mutator assault, live zero-downtime `AttachStandby -> CommitActive -> Detach` broker upgrade preserving open adapter handles, and explicit `-EOPNOTSUPP` for `current->mm`-binding compute ioctls).
  - **Tests:** 66/66 passed on Linux (`13` unit + `10` `abi_parity` + `17` `dxg_hardware` incl. 4 live RTX 5090 hardware tests + `14` `passthrough_acceptance` + `12` `snapshot_acceptance`). Total GPU swath: **99/99 passed**.

---

## Crate Architecture & Boundaries

| Crate | `unsafe` | Platform Support | Responsibility |
|---|---|---|---|
| `rvisor-warden-gpuio` | Permitted (minimal, encapsulated) | Runtime Linux-only (`#[cfg(target_os = "linux")]`); `protocol`, `error`, `BrokerConfig`, `cli` portable across Unix/macOS | Per-sandbox device broker binary & safe Rust client/server library. Holds host device FDs, fixed-address sealed `memfd` shared parameter arena, lock-free SHM futex ioctl ring, bounded blocking-ioctl worker pool, latched edge-triggered `epoll`, and two-phase warden upgrade state. **Knows zero driver ABI.** |
| `rvisor-warden-gpu` | `#![forbid(unsafe_code)]` | All modules portable except `broker_transport` (`#[cfg(target_os = "linux")]`) | Passthrough character-device framework, Clang-generated NVIDIA ABI tables & sparse version tree, capability-segmented allowlists, RM object tree, pinned-extent tracker, NVIDIA/MIG virtualization, GPU snapshot/restore orchestrator, GPU scrub/health engine, `GpuioBrokerTransport`, and experimental `/dev/dxg` driver. |

---

## Contracts Other Swaths Can Rely On

1. **To `kernel` (`rvisor-warden`, `rvisor-kernel-fs`, `rvisor-kernel-mm`, `rvisor-warden-control`):**
   - **Crate DAG direction:** Kernel crates (`rvisor-kernel-fs`, `rvisor-kernel-mm`) do not depend on `rvisor-warden-gpu`. `rvisor-warden` links both and wires `PassthroughDevice` / `PinnedExtentTracker` into VFS/MM hooks (if a shared trait is later needed inside kernel crates directly, it will be proposed via `[contract]` in `rvisor-kernel-core`).
   - **Passthrough device boundary:** `PassthroughDevice` / `PassthroughFd` take a `GuestMemory` trait and dispatch validated ioctls over `BrokerTransport` (implemented by `GpuioBrokerTransport` on Linux and mock brokers in tests). No guest-writable memory is ever passed directly to a host `ioctl`.
   - **Broker connection lifecycle:** For GPU sandboxes, `rvisor-worker` launches `rvisor-warden-gpuio` first and passes the broker socket path / pre-connected FD to each cold-booting or standby `rvisor-warden` at spawn/upgrade.
2. **To `rvisor-kernel-mm` / `rvisor-warden-snapshot`:**
   - **Pinned-extent invariants (`RegionId`-aligned):** `PinnedExtentTracker` tracks guest ranges pinned by passthrough drivers (`ExtentRun { region: RegionId, offset, len }`): guest `fork` eagerly copies pinned extents for the child (never CoW-shared), snapshots copy pinned extents during the stop-the-world pause, and all pins are released before closing the owning host device FD.
   - **Snapshot state & driver-version pinning:** `GpuSnapshotImage` (`GpuHardwareSpec` + `GpuSnapshotState`) are plain serializable structs capturing card model, PCI vendor/device ID, host NVIDIA driver version, GPU UUIDs, VRAM headroom bytes (inherited by clones until unlock), parked fault tasks, and optional custom-storage extent references. Workloads with non-checkpointable GPU state (MIG slices, UVM allocations, graphics/video contexts) refuse GPU snapshots before any checkpoint call while still supporting zero-downtime live warden upgrades via `rvisor-warden-gpuio`.
3. **To `control` (`rvisor-worker`, `rvisor-protocol`):**
   - **Static bundle personality (live on `main`, PR #92):** `rvisor-worker --personality gpuio` (and `argv[0]` basename `rvisor-warden-gpuio` / `gpuio`) calls `rvisor_warden_gpuio::run_broker_cli(&args)` directly, preserving exit codes (`0`/`1`/`2`). `run_broker(BrokerConfig, Option<OwnedFd>)` is also available for zero-`unsafe` programmatic launch.
   - **Device cgroup confinement:** `rvisor-worker` places each per-sandbox `rvisor-warden-gpuio` child inside a host device cgroup (`BPF_PROG_TYPE_CGROUP_DEVICE` on cgroup v2 or `devices` controller on cgroup v1) restricted strictly to that sandbox's assigned GPU/MIG device nodes; `rvisor-warden` opens no host GPU device nodes.
   - **Two-phase warden upgrade:** New warden calls `AttachStandby` -> inspects state -> `CommitActive` (atomic epoch swap; standby cannot mutate or issue ioctls before commit) -> old warden calls `Detach`. The broker exits cleanly when the last attached warden detaches or disconnects.
   - **Scrub & health state:** `GpuScrubManager` (aligned with `rvisor_protocol::JobId`) treats every GPU/MIG slice as `Dirty` on worker startup unless a persisted clean mark exists (`FileCleanMarkStore`), enforcing `Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(JobId) -> Dirty` (+ `Faulted` quarantine).
   - **GPU slot classes on join:** `HostProbe::gpu_classes` lists the host's assignable slots as `GpuSlotClass { class: GpuClass, count }`, where `GpuClass` is what a placement or a GPU restore must match exactly (PCI vendor and device id, model, slot memory, driver version, MIG profile). It is on the wire only in a `JoinRequest` that the sender frames at v3 (`JOIN_GPU_CLASSES_VERSION`) by naming that version, and the join is the only message with a v3 form; `PROTOCOL_VERSION` stays 2, so every frame built by default and every negotiated session is unchanged, and a v1 or v2 join carries `gpu_count` alone. `HostGpuInventory::slot_classes(&[GpuSlotDetail])` in `rvisor-warden-gpu` turns the slots the caller names into that list and fails on a slot the host cannot back. It infers no slot: procfs has neither slot memory nor MIG profiles and cannot tell a MIG-mode card with no GPU instance from a whole card, so the caller states each slot as a `GpuSlotDetail`. Nothing reads those facts from the driver yet, the worker does not fill the field, and the scheduler does not read it.
4. **To `platform` (`rvisor-kernel-platform`):**
   - Uses `rvisor_kernel_core::{DeviceRange, ExtentRun, MapSource::Device, Prot, RegionId}` unchanged; no `[contract]` edits required.
   - For NVIDIA UVM (`/dev/nvidia-uvm`), the kernel driver requires `guest_addr == file_offset` (`MAP_FIXED`) in the stub process mapping the broker-exported host FD (`mmap`/`munmap` only; stub seccomp filters never permit `ioctl`).

---

## Settled Decisions & Measured Benchmarks

All deciding benchmarks are committed code runnable in `--release` mode from a clean checkout. Hardware: AMD Ryzen 9 9950X3D (16C/32T, x86-64, 96 MiB L3), 80 GiB RAM (78 GiB VM), NVIDIA GeForce RTX 5090 (32,607 MiB VRAM, WDDM 3.2 / 31,419 MiB local budget, 2 host adapters), Ubuntu 24.04 on WSL2, `rustc 1.100.0 (0ef1bc386 2026-11-09)`.

- **External dependencies:** Zero new workspace dependencies (`std`, internal workspace crates, and workspace `libc` strictly inside `rvisor-warden-gpuio`).
- **Broker IPC transport (`rvisor-warden-gpuio/BENCHMARKS.md`, `cargo run --release -p rvisor-warden-gpuio --example ipc_bench`):**
  - Selected **hybrid transport**: per-epoch lock-free decoupled-slot SHM Vyukov ring + 64-bit completion bitmap + cross-process `SYS_futex` + fixed-address sealed `memfd` arena for hot-path `Ioctl`, paired with framed UDS + `SCM_RIGHTS` for control ops.
  - Measured on `Linux 6.6.87.2-microsoft-standard-WSL2` and re-verified on `Linux 6.18.58.1-microsoft-standard-WSL2`: on `6.18.58.1`, `shm_futex_spin` achieves **1.47 µs p50 / 4.36M ops/s** (64 B, C=16) and **1.27 µs p50 / 2.55M ops/s** (1 MiB, C=16) vs. `uds_arena_pool` **468.75 µs p50 / 23.7k ops/s** and `uds_copy_baseline` **6,710.07 µs p50 / 2.36k ops/s**.
- **NVIDIA ABI dispatch (`rvisor-warden-gpu/ABI_BENCHMARKS.md`, commit `1eeb2a4`, `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch` on `Linux 6.18.58.1`):**
  - Selected **compile-time `.rodata` open-addressed `StaticIndex`** (`<= 50%` load factor) over generated `match`, sorted-slice `binary_search`, and `HashMap`.
  - `DriverAbi::for_version(620.70.10)`: **1.40 ns / 0 B heap** (40 B `Copy` handle) vs. single-pass `HashMap` **2,364.73 ns / ~25.5 KiB heap**.
  - Mixed CUDA workload lookup: **4.19 ns** (`StaticIndex`) vs. `6.50 ns` (`match`), `6.92 ns` (`HashMap`), `7.75 ns` (`binary_search`).
- **Live RTX 5090 `/dev/dxg` direct vs. broker vs. full safe proxy (`rvisor-warden-gpuio/BENCHMARKS.md` & `rvisor-warden-gpu/BENCHMARKS.md`, commit `899c68f`, `cargo run --release -p rvisor-warden-gpuio --example dxg_bench` & `cargo run --release -p rvisor-warden-gpu --example bench_dxg_proxy` on `Linux 6.18.58.1`, 3 rounds × `n = 2,000` warm calls):**
  - `LX_DXQUERYADAPTERINFO` (nested `__u64` pointer): Direct **67.48 µs** p50 | Raw `gpuio` SHM ring **120.45 µs** p50 | `gpuio` UDS+arena **166.84 µs** p50 | Full `#![forbid(unsafe_code)]` `DxgProxy` + `GpuioBrokerTransport` **121.27 µs** p50.
  - `LX_DXQUERYVIDEOMEMORYINFO` (flat 56 B): Direct **68.73 µs** p50 | Raw `gpuio` SHM ring **119.81 µs** p50 | `gpuio` UDS+arena **166.68 µs** p50 | Full `DxgProxy` + `GpuioBrokerTransport` **117.91 µs** p50.
  - **Decision confirmed:** The `#![forbid(unsafe_code)]` proxy, handle-validation, arena-lease, and nested-pointer translation layer adds `< 1–2 µs` overhead (within WSL2 scheduling noise), validating strict separation between the safe proxy crate and the tiny `unsafe` broker.

---

## Material Hardware & Kernel Constraints (This Machine)

Environment: x86-64 (AMD Ryzen 9 9950X3D, 16C/32T, 80 GiB RAM), Ubuntu 24.04 under WSL2 (originally `Linux 6.6.87.2-microsoft-standard-WSL2`, upgraded mid-work to `Linux 6.18.58.1-microsoft-standard-WSL2`), NVIDIA GeForce RTX 5090 (32,607 MiB VRAM, KMD 610.62, CUDA UMD 13.3).

1. **No native Linux NVIDIA device nodes:** WSL2 exposes the RTX 5090 exclusively via `/dev/dxg` (WDDM paravirtualization); `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`, and `/dev/nvidia-caps/*` do not exist.
2. **CUDA checkpoint unsupported under WSL2:** Probed directly on this RTX 5090: `cuCheckpointProcessGetState` returns `CUDA_SUCCESS` (`RUNNING`), while `cuCheckpointProcessLock` returns **`801` (`CUDA_ERROR_NOT_SUPPORTED`)**.
3. **Full CUDA compute cannot proxy across processes on `/dev/dxg`:** Verified from WSL2 kernel source (`drivers/hv/dxgkrnl/{dxgmodule.c,ioctl.c,dxgvmbus.c}`): `dxgk_ioctl` enforces `process->tgid == current->tgid`, `dxgk_fops` has no `.mmap`, and `dxg_map_iospace` calls `vm_mmap` directly inside the ioctl caller's `current->mm` for monitored fences, paging queues, and `LX_DXLOCK2`. Control/query/escape ioctls have no `vm_mmap` and are verified live on the RTX 5090; `current->mm`-binding compute ioctls are rejected fail-closed with `-EOPNOTSUPP`.
4. **No MIG-capable datacenter GPU & no physical arm64/macOS runtime verification:** RTX 5090 does not support MIG. MIG filtering, capability minors, and pre-checkpoint refusal are verified against mock brokers + Clang-extracted NVIDIA ABI tables; `aarch64-apple-darwin` and `aarch64-unknown-linux-musl` were cross-checked via `cargo check` / `cargo clippy` / `cargo doc` (Linux `arm64` tests also run in GitHub CI).

### Next Steps Once Bare-Metal NVIDIA Linux Hardware Is Available

1. Wire `NvidiaProxy` + `GpuioBrokerTransport` into `rvisor-warden` VFS/MM hooks (and broker-side struct-embedded FD translation for `UVM_REGISTER_GPU.rmCtrlFd` / `NV_ESC_REGISTER_FD` / `NV_ESC_EXPORT_TO_DMABUF_FD` / `NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD`).
2. Run live `cuda-checkpoint` (R570–R615 / CUDA 13.4+ Custom Storage) snapshot, restore, and clone benchmarks comparing direct native Linux, gVisor `runsc --nvproxy`, and rvisor.
3. Validate physical multi-GPU and MIG (`A100`/`H100`/`B200`) device-cgroup confinement (`BPF_PROG_TYPE_CGROUP_DEVICE`) and live warden upgrade under active CUDA compute kernels.
