# GPU Swath Status & Architecture (`gpu`)

Owns: `crates/rvisor-warden-gpu` (`#![forbid(unsafe_code)]`) and `crates/rvisor-warden-gpuio` (`unsafe` allowlisted).

- Primary-source field research: [docs/research/gpu-landscape.md](../research/gpu-landscape.md)
- Roadmap (what is on `main`, in flight and next, each with the command that proves it): [docs/roadmap/gpu.md](../roadmap/gpu.md)
- Broker IPC & live `/dev/dxg` hardware benchmarks: [crates/rvisor-warden-gpuio/BENCHMARKS.md](../../crates/rvisor-warden-gpuio/BENCHMARKS.md)
- NVIDIA ABI dispatch benchmarks: [crates/rvisor-warden-gpu/ABI_BENCHMARKS.md](../../crates/rvisor-warden-gpu/ABI_BENCHMARKS.md)
- Proxy, native NVIDIA probe, trace audit and `cuda-checkpoint` benchmarks: [crates/rvisor-warden-gpu/BENCHMARKS.md](../../crates/rvisor-warden-gpu/BENCHMARKS.md)
- Broker platform-support guide: [crates/rvisor-warden-gpuio/AGENTS.md](../../crates/rvisor-warden-gpuio/AGENTS.md)

---

## Current Status

[docs/roadmap/gpu.md](../roadmap/gpu.md) is kept current; this file is the summary other swaths read. As of 2026-11-30.

- **On `main` (all 14 Steps 1–9 backlog PRs + all 11 GPU-owned Phase 2 software PRs merged; zero open GPU PRs):**
  - Per-sandbox device broker (`rvisor-warden-gpuio`: shared-memory ioctl ring, sealed parameter arena, descriptor passing, poll latches, two-phase warden upgrade, broker wire `N = 5` with `MapTransientScatter` in PR #693, device-cgroup confinement, `cuda-checkpoint` FFI, zero-dependency `nv_query`, `DeviceMemoryView` in PR #594).
  - Relocation-free NVIDIA ABI tables for six driver branches (`550` to `620`, PR #560) and 6-branch regression matrix + MIG isolation suite + `tools/native_mig_isolation.sh` + Step 5 denial hardening (PR #1108).
  - Safe passthrough framework and `NvidiaProxy` with real-layout handlers for `nvidia-smi`, CUDA, PyTorch, Step 5 controls & MIG partition refs (PRs #408, #714), multi-extent OS-descriptor memory (PR #693), blue-green proxy upgrade state export/import & live broker handover (PR #675), driver userspace layer discovery & staging (PR #724), extended sandbox flags / `install_mappable` / `tracked_gpu_bytes` / `is_checkpointable` (PR #1109), and `NvidiaDeviceFile` live blue-green handover (`RVGH` v1) + handover-safe `FdLease::drop` (PR #1126).
  - Guest character-device seam, `rvisor-warden` GPU device installation & `--image` / `--nvidia-driver-layer` / `RegionFdResolver` wiring (PRs #489, #1154), guest `mmap` of GPU device files (`MapSource::Device`, PR #477 + platform follow-ups PR #435), warden `copy_in`/`copy_out` over device memory (`DeviceIo`, PR #594), and `pin_backing` + `fork_cow` pin safety (PR #627).
  - Live GPU blue-green handover & snapshot/restore wiring in `rvisor-warden`: `gpu_handover.rs` (`RVGW` v1 + `RVGH` v1 + `BackingRegistry` FD transfer, PR #1163), `gpu_snapshot.rs` (`SnapshotManifest` bridge, `RVGE` v1 extent tree, `BlobStoreCustomStorageSink`, pre-lock refusal, anti-tamper validation, PR #1169), `BackingRegistry::dup_backing_fd` (platform PR #1168) + `handover_live_sandbox_{blue,green}_with_gpu` in `handover_transport.rs` (PR #1190), and `FsSnapshotGuard::check_for_parts` + control-socket GPU snapshot/restore/`Resume`/`Clone` validation (PR #1222).
  - Benchmarks and E2E CI: interposed 3-column GPU scoreboard including PyTorch (`torch_work`, PRs #476, #546); committed `rvisor-bench gpu` 3-column scoreboard (`cargo xtask bench gpu`, PR #1135); `rvisor-bench gpu-snapshot` (4 Step 13 scenarios) + `rvisor-bench drain --sim --with-gpu` simulation (PR #1191); `e2e/run_gpu_e2e.py` (5 black-box cases including live scripted `RVGI` v5 broker + synthesized x86-64/arm64 ELF64 guest inside `rvisor-warden`) wired into `.github/scripts/ci-plan.py` and `.github/workflows/ci.yml` (`Run GPU E2E`, PR #1202).
  - Host GPU inventory with MIG slots, PCI subsystem ids, and VRAM read from the driver (PR #655); GPU slot-class join contract (`HostProbe::gpu_classes`, PR #362); snapshot orchestrator + `LibcudaCheckpointDriver` (PR #654); confined unprivileged broker manager & persisted `GpuScrubManager` in `rvisor-worker` (control PR #983) + Step 11 control-plane `GpuClass` wiring (control PR #1198); RVIM GPU userspace layer ingest (`ingest_gpu_userspace_layer`, storage PR #871); experimental `/dev/dxg` proxy for WSL2.
- **Measured on real NVIDIA hardware (a rented virtual machine with a passed-through RTX 5090, driver 580.95.05):** the broker ring adds about 0.23 us to a real RM control in a tight loop and about 21 us per call under a real CUDA program (PR #476); descriptors the broker mapped (`RM_MAP_MEMORY`) map in another process; UVM maps in another process only with the multi-process sharing flag, which the proxy forces; `cuda-checkpoint` works on R580, refuses unified memory, costs `238 ms` per cycle at 64 MiB through the FFI driver against `271 ms` through the CLI, and works on a process whose device ioctls all go through the broker; live blue-green proxy handover paused `268 us` (`471 B` state, PR #675).
- **First live CUDA inside `rvisor-warden`:** unmodified `nvidia-smi`, `cuda_plain`, and `cuda_uvm` ran 5/5 inside `rvisor-warden --platform=systrap --image` on the RTX 5090 host (interim prototype numbers in the roadmap; committed `rvisor-bench gpu` and `rvisor-warden` `--image` + `--nvidia-driver-layer` wiring are now on `main` in PRs #1135 and #1154).
- **Remaining Phase 2 gates (external to GPU swath):** control-swath worker wiring for Step 11 (PR #1251 open, Closes #1149; control-plane half merged in #1198) and Step 13 (`NotCheckpointable` spot-reclaim policy + worker live self-upgrade broker re-attachment, issue #1178); native hardware runs (committed `cargo xtask bench gpu`, second driver branch R615+ / CUDA 13.4 Custom Storage, 2 identical GPUs for UUID-remap clone, and A100/H100/B200 MIG isolation; issue #134).

---

## Crate Architecture & Boundaries

| Crate | `unsafe` | Platform Support | Responsibility |
|---|---|---|---|
| `rvisor-warden-gpuio` | Permitted (minimal, encapsulated) | Runtime Linux-only (`#[cfg(target_os = "linux")]`); `protocol`, `error`, `BrokerConfig`, `cli` portable across Unix/macOS | Per-sandbox device broker binary & safe Rust client/server library. Holds host device FDs, the fixed-address sealed `memfd` parameter arena, the lock-free SHM futex ioctl ring, a bounded blocking-ioctl worker pool, latched edge-triggered `epoll` and the two-phase warden upgrade state. Also: `devcgroup` (cgroup v2 device confinement), `cuda_checkpoint` (`dlopen` of `libcuda.so.1` and the `cuCheckpointProcess*` calls), `nv_query` (card table and VRAM through a temporary RM client), and `DeviceMemoryView` (PR #594). **The broker core knows no driver ABI;** only the `cuda_checkpoint` and `nv_query` helpers carry the few CUDA and RM structs they use. |
| `rvisor-warden-gpu` | `#![forbid(unsafe_code)]` | All modules portable except `broker_transport` (`#[cfg(target_os = "linux")]`) | `abi` (relocation-free generated NVIDIA tables), `passthrough` (character-device framework, `GuestMemory`, `BrokerTransport`), `nvidia` (`NvidiaProxy`, handlers under `nvidia/`, and `nvidia/upgrade`), `chardev` (device files for the kernel's `Vfs`), `sandbox` (warden GPU flags, `install_mappable`, driver-layer wrappers), `driver_layer`, `object_tree`, `pinned`, `inventory`, `snapshot` + `cuda_checkpoint` (orchestrator and drivers), `scrub`, `broker_transport` (`GpuioBrokerTransport`), `dxg` (experimental). |

`rvisor-warden-gpu` depends on `rvisor-protocol`, `rvisor-kernel-abi`, `rvisor-kernel-core`, `rvisor-kernel-fs` (the seam) and `rvisor-kernel-table`, and on `rvisor-warden-gpuio` on Linux; `rvisor-warden-gpuio` depends only on `libc` and `rvisor-protocol`. No kernel crate depends on either; `rvisor-warden` links them (PR #489).

---

## Interfaces and Protocols

- **Broker wire protocol (`rvisor_warden_gpuio::protocol`):** framed UDS with `SCM_RIGHTS` for control (`Attach`, `CommitActive`, `Detach`, `Ping`, `GetState`, `OpenDevice`, `CloseFd`, `ImportFd`, `ExportFd`, `MapTransient`, `MapTransientScatter`, `UnmapTransient`, `ArmPoll`, `TakePollLatch`, `PollNotifier`) and the shared-memory ring for `Ioctl` (up to two `IoctlPatch`es per request: `Fd { offset, broker_fd }`, `Ptr { offset }`). `main` speaks `N` = 5 (`MapTransientScatter` up to 256 runs, PR #693) and accepts `N - 1` = 4.
- **Warden command line (PRs #489, #1109):** `--gpu-broker <socket>`, `--nvidia-driver <version>`, `--nvidia-gpu <spec>` (repeatable, in guest order; supports `guest-uuid=`, `guest-pci=`, `mig=<gi>:<ci>[:<uuid>]`), `--nvidia-dev-dir <dir>` (default `/dev`), `--nvidia-driver-layer <dir>`, `--dxg-adapter <high:low>` (repeatable, hex LUID). Without them the warden installs no GPU device file and runs untouched; `SandboxGpus::install_mappable` returns `InstalledSandboxGpus` with `tracked_gpu_bytes()` and `is_checkpointable()`.
- **Host inventory (`rvisor_warden_gpu::inventory`, on `main`):** `host_gpu_inventory(root)` -> `HostGpuInventory` (driver version, `NvidiaHost` with `NvidiaGpu` per card: minor, UUID, PCI ids and subsystem ids, `mig_slots: Vec<MigSlot>`, and after `populate_driver_details()` `vram_bytes` and `rm_gpu_id`; MIG capability nodes; WSL2 `/dev/dxg`). `NvidiaHost::assignable_slots()` lists the slots a worker can offer (MIG slices where present, else whole cards), `broker_nodes(&slots)` lists the device nodes a broker for those slots may open, and `HostGpuInventory::slot_classes(&[GpuSlotDetail]) -> Vec<GpuSlotClass>` builds the join probe list (PR #362).
- **GPU classes on join (`rvisor-protocol`, on `main`, PR #362, `[contract]`):** `GpuClass { pci_vendor_id, pci_device_id, memory_mib, driver_version, mig_profile }` is the exact-match key (a new job matches all but `driver_version`; a restore matches all); `GpuSlotClass { class, model, count }`; `HostProbe::gpu_classes`. Carried only in a `JoinRequest` framed at `JOIN_GPU_CLASSES_VERSION` = 4, accepted by `FrameHeader::decode_worker` and wired into `rvisor-infra-{membership,scheduler,autoscaler,ami}` (control PR #1198; worker probe/join wiring open in control PR #1251, issue #1149).
- **`cuda-checkpoint` (on `main`):** `snapshot::CudaCheckpointDriver` implemented by `LibcudaCheckpointDriver` (default) and `CudaCheckpointCliDriver` (comparator); UUID remap pairs from `DeviceRemapping`; `CustomStorage` refused until an R615+ driver with a 13.4 toolkit is wired.
- **Proxy state for warden upgrades (on `main`, PR #675):** `NvidiaProxy::quiesce_and_export_upgrade_state` -> `NvidiaUpgradeState` (versioned binary codec, magic `RVNVUPG\0`, v1, strict bounds and exact EOF) -> `NvidiaProxy::from_upgrade_state_with_pins` on the standby warden, which validates every table against every other before `commit_active`. Export is refused while a snapshot gate is armed or an `RM_MAP_MEMORY` is in flight.
- **Driver userspace layer (on `main`, PR #724):** `DriverLayerManifest::discover` finds `<stem>.<driver_version>` files matching the loaded module exactly (`VersionMismatch` otherwise), checks each ELF header and that every path stays under the host root, filters by capability (`COMPUTE`, `UTILITY`, `VIDEO`, `GRAPHICS`), and `materialize` stages a read-only layer with relative SONAME links.

---

## Contracts Other Swaths Can Rely On

1. **To `kernel` (`rvisor-warden`, `rvisor-kernel-fs`, `rvisor-kernel-mm`, `rvisor-kernel-sys`, `rvisor-warden-snapshot`):**
   - **On `main`:** `FileOps::ioctl_with_memory` with `GuestMemoryIo` (`copy_in`, `copy_out`, `pin_fd`, `pin_backing`), `on_open`, `abort_open`, offline device ioctls (PR #593); blocking `poll` / `epoll` with broker pipe wakeups (PR #335); `FileOps::mmap` -> `DeviceMapping`, `MappingKind::Device`, refusal of snapshot and in-memory fork over a device mapping (PR #477); `DeviceIo` on `DeviceMapping` so warden copies work over device memory (PR #594); `GuestMemoryIo::pin_backing` and `MmManager::pin_backing` with pinned-extent CoW/fork/`madvise` rules (PR #627); `rvisor-warden` GPU flags, `install_mappable` + `RegionFdResolver`, `--image` + GPU flags, and `--nvidia-driver-layer` read-only overlay (PRs #489, #1109, #1154); live blue-green GPU handover (`gpu_handover.rs`, `handover_live_sandbox_{blue,green}_with_gpu`, PRs #1126, #1163, #1190); GPU snapshot manifest bridge (`gpu_snapshot.rs`, PR #1169) and `FsSnapshotGuard::check_for_parts` + control-socket GPU snapshot/restore/`Resume`/`Clone` validation (PR #1222).
   - **Never:** a guest-writable byte as a host ioctl argument; a host GPU descriptor in the process that holds the guest address space (the stub maps only).
   - **Future hardware-dependent follow-up:** parking of guest threads that fault on mappings released during a live `cuda-checkpoint` cycle once native R615+ testing exercises fault-parking under load.
2. **To `rvisor-kernel-mm` / `rvisor-warden-snapshot`:**
   - **Pinned extents (`RegionId`-aligned):** a range the driver pins (OS-descriptor memory) is held by the warden until `RM_FREE` or close of the issuing descriptor (PR #408), and is never moved by guest `fork` (copied eagerly for the child), copy-on-write or `madvise` (PR #627); a snapshot copies it during the stop-the-world pause.
   - **Snapshot state & driver-version pinning:** `GpuSnapshotImage` (`GpuHardwareSpec` + `GpuSnapshotState`) records card model, PCI vendor/device id, driver version, GPU UUIDs, checkpoint headroom (inherited by clones until their unlock), parked fault tasks and optional custom-storage extents. A GPU part of a snapshot always comes with the memory part. Non-checkpointable state (MIG slices, UVM allocations, graphics/video contexts) is refused before any checkpoint call; it can still take a warden upgrade through the broker.
3. **To `control` (`rvisor-worker`, `rvisor-protocol`, scheduler, autoscaler, `rvisor-infra-ami`):**
   - **Bundle personality (on `main`, PR #92):** `rvisor-worker --personality gpuio` (or `argv[0]` `rvisor-warden-gpuio` / `gpuio`) calls `rvisor_warden_gpuio::run_broker_cli(&args)`; `run_broker(BrokerConfig, Option<OwnedFd>)` launches it programmatically.
   - **Broker lifecycle and scrub (on `main`, control PR #983, issues #331, #70):** `rvisor-worker` spawns each broker unprivileged inside a `DeviceCgroup` built from `broker_nodes` (cgroup v2 only; on a v1 host `create` returns `Unsupported`), passes the warden GPU flags, waits for broker exit before reusing its GPU, and persists slot clean marks through `GpuScrubManager` + `FileCleanMarkStore` (`Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(JobId) -> Dirty` + `Faulted`).
   - **Join and placement (Step 11):** the worker fills `HostProbe::gpu_classes` only from the inventory (`assignable_slots` + `populate_driver_details` + `slot_classes`), never from guesses; `gpu_count` keeps its meaning (worker wiring open in control PR #1251, Closes #1149). The scheduler interns `GpuClass` and filters by it, and the autoscaler's `GpuClassSpec` and `rvisor-infra-ami` Machine Registry GPU verification use the same key (merged on `main` in control PR #1198).
   - **Spot:** GPU memory in use is exposure (`exposure.gpu_bytes` in `rvisor-worker`; `InstalledSandboxGpus::tracked_gpu_bytes()` / `NvidiaProxy::tracked_gpu_bytes()` exposes it on `main`, PR #1109); a sandbox whose GPU state cannot be checkpointed can only take the `terminate` outcome on a reclaimable worker.
   - **Upgrades:** a warden upgrade under a GPU sandbox is `AttachStandby` -> state import -> `CommitActive` (the standby cannot issue anything before) -> old warden `Detach`; the broker itself is replaced only by a GPU checkpoint and pause, or at a maintenance deadline. A worker live upgrade must re-attach to brokers as it does to wardens.
4. **To `platform` (`rvisor-kernel-platform`):**
   - Uses `rvisor_kernel_core::{DeviceRange, ExtentRun, MapSource::Device, Prot, RegionId}`. `MapSource::Device` is implemented on `PtracePlatform` (PRs #364, #435) and both systrap backends (x86-64 PR #503 with PR #598 for Linux < 6.13; arm64 PR #532), with the descriptor passed per map and never cached; the KVM backends return `Unsupported`.
   - A host `SIGBUS` past the end of a device mapping reaches the kernel as `Exit::Signal` across all four non-KVM backends (x86-64 `ptrace` and `systrap`, arm64 `systrap`, and arm64 `ptrace` as of platform PR #937 / issue #975).
   - For NVIDIA UVM (`/dev/nvidia-uvm`) the driver requires `guest_addr == file_offset` (`MAP_FIXED`) in the stub mapping the broker-exported descriptor; a second `mmap` of a mapped UVM range fails with `EADDRINUSE`, and the driver sets `VM_DONTCOPY` (PR #435's test and its reading of the driver source), so guest `fork` never maps UVM areas again. Stubs only `mmap` and `munmap`, never `ioctl`.
5. **To `devex` (`rvisor-bench`, `e2e/`, CI):** `rvisor-bench gpu` (3-column native / `runsc --nvproxy` / `rvisor-warden` scoreboard, PR #1135), `rvisor-bench gpu-snapshot` + `rvisor-bench drain --sim --with-gpu` (PR #1191), and `e2e/run_gpu_e2e.py` wired into `.github/scripts/ci-plan.py` and `.github/workflows/ci.yml` (`Run GPU E2E`, PR #1202) are all on `main`. GPU tests that need hardware skip without the device nodes unless `RVISOR_REQUIRE_NVIDIA=1` (or `RVISOR_REQUIRE_DXG=1`, `RVISOR_REQUIRE_CUDA_CHECKPOINT=1`) is set, so CI runs them against scripted/mock drivers on both `x86_64` and `arm64`.

---

## Settled Decisions & Measured Benchmarks

All deciding benchmarks are committed code runnable in `--release` mode from a clean checkout; the roadmap's "Decisions" section has each one's reopen condition.

- **External dependencies:** Zero new workspace dependencies (`std`, internal workspace crates, and workspace `libc` strictly inside `rvisor-warden-gpuio`).
- **Broker IPC transport (`rvisor-warden-gpuio/BENCHMARKS.md`, `cargo run --release -p rvisor-warden-gpuio --example ipc_bench`; WSL2 host below):**
  - Selected **hybrid transport**: per-epoch lock-free decoupled-slot SHM Vyukov ring + 64-bit completion bitmap + cross-process `SYS_futex` + fixed-address sealed `memfd` arena for hot-path `Ioctl`, paired with framed UDS + `SCM_RIGHTS` for control ops.
  - On `Linux 6.18.58.1-microsoft-standard-WSL2`: `shm_futex_spin` **1.47 µs p50 / 4.36M ops/s** (64 B, C=16) and **1.27 µs p50 / 2.55M ops/s** (1 MiB, C=16) vs. `uds_arena_pool` **468.75 µs p50** and `uds_copy_baseline` **6,710.07 µs p50**.
  - On the native NVIDIA machine: ring `+0.23 µs` and UDS `+9.8 µs` on a `1.09 µs` RM control (probe); about 21 µs per call under a real CUDA program (PR #476).
- **NVIDIA ABI dispatch (`rvisor-warden-gpu/ABI_BENCHMARKS.md`, commit `1eeb2a4`, `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch`):** compile-time `.rodata` open-addressed `StaticIndex` (`<= 50%` load factor): `DriverAbi::for_version(620.70.10)` **1.40 ns / 0 B heap** vs. `HashMap` **2,364.73 ns / ~25.5 KiB**; mixed lookup **4.19 ns** vs. `6.50 ns` (`match`), `6.92 ns` (`HashMap`), `7.75 ns` (`binary_search`).
- **Safe proxy over the `unsafe` broker:** on live `/dev/dxg` (commit `899c68f`) the full `DxgProxy` + `GpuioBrokerTransport` adds `< 1–2 µs` over the raw ring (`121.27` vs. `120.45 µs` p50 on `LX_DXQUERYADAPTERINFO`); under real CUDA the proxy's own work is about 4 µs per call, about 1.5 % of device-ioctl time (PR #476).
- **The broker issues every device ioctl; the stub only maps:** native probe on the RTX 5090 machine (cross-process `RM_MAP_MEMORY` and UVM mappings with the sharing flag), kept after the real-CUDA hop cost for the isolation and upgrade reasons stated in the roadmap.
- **`cuda-checkpoint` through `libcuda.so.1` FFI (`crates/rvisor-warden-gpu/BENCHMARKS.md`, PR #654, `cargo run --release -p rvisor-warden-gpu --example bench_cuda_checkpoint -- --pid <pid> --cycles 5`):** `238.32` vs. `270.77 ms` per lock/checkpoint/restore/unlock cycle at 64 MiB and `328.22` vs. `361.36 ms` at 512 MiB against the CLI, steady rounds disjoint, on the RTX 5090 machine.
- **Inventory without NVML or `nvidia-smi` (PR #655):** two driver ioctls through a temporary RM client; settled by simplicity, not a benchmark.

---

## Hardware & Kernel Constraints

### The WSL2 development host

x86-64 (AMD Ryzen 9 9950X3D, 16C/32T, 80 GiB RAM), Ubuntu 24.04 under WSL2 (`Linux 6.6.87.2-microsoft-standard-WSL2`, later `Linux 6.18.58.1-microsoft-standard-WSL2`), NVIDIA GeForce RTX 5090 (32,607 MiB VRAM, KMD 610.62, CUDA UMD 13.3), `rustc 1.100.0`.

1. **No native Linux NVIDIA device nodes:** WSL2 exposes the GPU only as `/dev/dxg`; `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm` and `/dev/nvidia-caps/*` do not exist.
2. **CUDA checkpoint unsupported under WSL2:** `cuCheckpointProcessGetState` returns `CUDA_SUCCESS` (`RUNNING`), `cuCheckpointProcessLock` returns **`801` (`CUDA_ERROR_NOT_SUPPORTED`)**.
3. **No cross-process CUDA compute over `/dev/dxg`:** `dxgk_ioctl` enforces `process->tgid == current->tgid`, `dxgk_fops` has no `.mmap`, and `dxg_map_iospace` maps into the caller's own `current->mm` (WSL2 kernel source); compute ioctls that bind `current->mm` are refused with `-EOPNOTSUPP`.

### The native NVIDIA machine

Since 2026-11-29 the gpu lead drives one rented native NVIDIA machine: an x86-64 KVM virtual machine (15 vCPUs, 47 GiB RAM, Ubuntu 22.04.5, Linux 6.8.0-59) with one RTX 5090 passed through, NVIDIA open kernel module 580.95.05, CUDA 13.0 (issue #134). Its installed userspace drifted to 580.178.04 after an unattended upgrade; runs use the extracted userspace that matches the loaded module. It has no MIG and one GPU, and it is a virtual machine: same-run differences are results, absolute times are not bare-metal numbers. How to reach it is never written in the repo.

### Not available to the swath yet

- **MIG:** no MIG-capable card (A100/H100/B200). MIG parsing, capability minors, the partition-ref handlers of PR #714 and pre-checkpoint refusal are verified against synthetic trees, mock brokers and the generated ABI tables only.
- **Other driver branches:** only R580 has run live; R615+ with a 13.4 toolkit is also what Custom Storage needs.
- **Two identical GPUs:** needed for clone restore by UUID remap.
- **arm64 and macOS at runtime:** cross-checked with `cargo check` / `cargo clippy` / `cargo doc` for `aarch64-apple-darwin` and `aarch64-unknown-linux-musl`; Linux `arm64` tests run in CI; no arm64 NVIDIA host.
