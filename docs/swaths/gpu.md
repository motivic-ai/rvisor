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

- **On `main`:** the per-sandbox device broker (`rvisor-warden-gpuio`: shared-memory ioctl ring, sealed parameter arena, descriptor passing, poll latches, two-phase warden upgrade, device-cgroup confinement, the `cuda-checkpoint` FFI, a zero-dependency NVIDIA query for the inventory); the NVIDIA ABI tables for six driver branches (`550` to `620`); the safe passthrough framework and `NvidiaProxy` with the real-layout handlers the real `nvidia-smi`, CUDA and PyTorch userspace needs (RM allocation classes, enumeration and identity filtered to the assigned GPUs, UVM, OS-descriptor memory; PR #408); the guest character-device seam and GPU device files for a `Vfs`; the host GPU inventory with MIG slots, PCI subsystem ids and VRAM read from the driver (PR #655); the GPU slot-class join contract in `rvisor-protocol` (`HostProbe::gpu_classes`, PR #362); the snapshot orchestrator with a real `cuda-checkpoint` driver (PR #654) and the scrub state machine; the recorder and offline audit of what the NVIDIA userspace asks, PyTorch included (PRs #472, #499); an experimental `/dev/dxg` proxy for WSL2.
- **Measured on real NVIDIA hardware (a rented virtual machine with a passed-through RTX 5090, driver 580.95.05):** the broker ring adds about 0.23 us to a real RM control in a tight loop and about 21 us per call under a real CUDA program (PR #476, not merged); descriptors the broker mapped (`RM_MAP_MEMORY`) map in another process; UVM maps in another process only with the multi-process sharing flag, which the proxy forces; `cuda-checkpoint` works on R580, refuses unified memory, costs `238 ms` per cycle at 64 MiB through the FFI driver against `271 ms` through the CLI, and works on a process whose device ioctls all go through the broker.
- **First CUDA inside `rvisor-warden`, not yet on `main`:** an integration of `#489 + #408 + #477 + #594 + #503 + #598` with small seams (most since landed) ran unmodified `nvidia-smi`, a CUDA kernel and the unified-memory program 5/5 inside `rvisor-warden --platform=systrap --image` on that machine (interim numbers in the roadmap).
- **In flight (12 pull requests):** the warden wiring (#489), guest `mmap` (#477), warden copies over device memory (#594), `pin_backing` (#627), the interposer scoreboard (#476, #546), relocation-free ABI tables (#560), platform follow-ups (#435), the remaining step-5 handlers and MIG partition refs (#714), multi-extent OS-descriptor memory (#693, broker wire `N` = 5), the proxy state handover for warden upgrades (#675), and the driver userspace layer (#724). Their review and queue state is in the roadmap's "In flight".
- **Not there yet:** the worker does not start a confined broker or report GPU classes (issues #331, #363); GPU snapshot, restore and clone are refused by the warden; no MIG card and no second driver branch have been available.
- **Next phase, after the backlog drains (roadmap steps 10–13):** CUDA and PyTorch in a live warden with a committed native / `runsc --nvproxy` / rvisor scoreboard; worker and control-plane wiring of GPU slots and placement by class; the driver-branch matrix and MIG isolation end to end; live GPU checkpoint and restore wired into snapshots, spot reclaim and warden and worker upgrades.

---

## Crate Architecture & Boundaries

| Crate | `unsafe` | Platform Support | Responsibility |
|---|---|---|---|
| `rvisor-warden-gpuio` | Permitted (minimal, encapsulated) | Runtime Linux-only (`#[cfg(target_os = "linux")]`); `protocol`, `error`, `BrokerConfig`, `cli` portable across Unix/macOS | Per-sandbox device broker binary & safe Rust client/server library. Holds host device FDs, the fixed-address sealed `memfd` parameter arena, the lock-free SHM futex ioctl ring, a bounded blocking-ioctl worker pool, latched edge-triggered `epoll` and the two-phase warden upgrade state. Also: `devcgroup` (cgroup v2 device confinement), `cuda_checkpoint` (`dlopen` of `libcuda.so.1` and the `cuCheckpointProcess*` calls), `nv_query` (card table and VRAM through a temporary RM client), and, in PR #594, `DeviceMemoryView`. **The broker core knows no driver ABI;** only the `cuda_checkpoint` and `nv_query` helpers carry the few CUDA and RM structs they use. |
| `rvisor-warden-gpu` | `#![forbid(unsafe_code)]` | All modules portable except `broker_transport` (`#[cfg(target_os = "linux")]`) | `abi` (generated NVIDIA tables), `passthrough` (character-device framework, `GuestMemory`, `BrokerTransport`), `nvidia` (`NvidiaProxy` and the handlers under `nvidia/`), `chardev` (device files for the kernel's `Vfs`), `object_tree`, `pinned`, `inventory`, `snapshot` + `cuda_checkpoint` (orchestrator and drivers), `scrub`, `broker_transport` (`GpuioBrokerTransport`), `dxg` (experimental). In flight: `sandbox` (warden flags, #489), `nvidia/upgrade` (#675), `driver_layer` (#724). |

`rvisor-warden-gpu` depends on `rvisor-protocol`, `rvisor-kernel-abi`, `rvisor-kernel-core`, `rvisor-kernel-fs` (the seam) and `rvisor-kernel-table`, and on `rvisor-warden-gpuio` on Linux; `rvisor-warden-gpuio` depends only on `libc` and `rvisor-protocol`. No kernel crate depends on either; `rvisor-warden` links them (PR #489).

---

## Interfaces and Protocols

- **Broker wire protocol (`rvisor_warden_gpuio::protocol`):** framed UDS with `SCM_RIGHTS` for control (`Attach`, `CommitActive`, `Detach`, `Ping`, `GetState`, `OpenDevice`, `CloseFd`, `ImportFd`, `ExportFd`, `MapTransient`, `UnmapTransient`, `ArmPoll`, `TakePollLatch`, `PollNotifier`) and the shared-memory ring for `Ioctl` (up to two `IoctlPatch`es per request: `Fd { offset, broker_fd }`, `Ptr { offset }`). `main` speaks `N` = 4 and accepts `N - 1` = 3. PR #693 moves to `N` = 5 with `MapTransientScatter` (up to 256 runs mapped contiguously); a client at 4 keeps working and cannot use it.
- **Warden command line (PR #489):** `--gpu-broker <socket>`, `--nvidia-driver <version>`, `--nvidia-gpu <spec>` (repeatable, in guest order), `--nvidia-dev-dir <dir>` (default `/dev`), `--dxg-adapter <high:low>` (repeatable, hex LUID). Without them the warden installs no GPU device file and runs exactly the code it runs today; with them it refuses `--image` (until roadmap step 10), snapshot, restore and clone.
- **Host inventory (`rvisor_warden_gpu::inventory`, on `main`):** `host_gpu_inventory(root)` -> `HostGpuInventory` (driver version, `NvidiaHost` with `NvidiaGpu` per card: minor, UUID, PCI ids and subsystem ids, `mig_slots: Vec<MigSlot>`, and after `populate_driver_details()` `vram_bytes` and `rm_gpu_id`; MIG capability nodes; WSL2 `/dev/dxg`). `NvidiaHost::assignable_slots()` lists the slots a worker can offer (MIG slices where present, else whole cards), `broker_nodes(&slots)` lists the device nodes a broker for those slots may open, and `HostGpuInventory::slot_classes(&[GpuSlotDetail]) -> Vec<GpuSlotClass>` builds the join probe list (PR #362).
- **GPU classes on join (`rvisor-protocol`, on `main`, PR #362, `[contract]`):** `GpuClass { pci_vendor_id, pci_device_id, memory_mib, driver_version, mig_profile }` is the exact-match key (a new job matches all but `driver_version`; a restore matches all); `GpuSlotClass { class, model, count }`; `HostProbe::gpu_classes`. Carried only in a `JoinRequest` framed at `JOIN_GPU_CLASSES_VERSION` = 4, which only `FrameHeader::decode_worker` passes; every reader on `main` still refuses it until control's follow-up.
- **`cuda-checkpoint` (on `main`):** `snapshot::CudaCheckpointDriver` implemented by `LibcudaCheckpointDriver` (default) and `CudaCheckpointCliDriver` (comparator); UUID remap pairs from `DeviceRemapping`; `CustomStorage` refused until an R615+ driver with a 13.4 toolkit is wired.
- **Proxy state for warden upgrades (PR #675):** `NvidiaProxy::quiesce_and_export_upgrade_state` -> `NvidiaUpgradeState` (versioned binary codec, magic `RVNVUPG\0`, v1, strict bounds and exact EOF) -> `NvidiaProxy::from_upgrade_state_with_pins` on the standby warden, which validates every table against every other before `commit_active`. Export is refused while a snapshot gate is armed or an `RM_MAP_MEMORY` is in flight.
- **Driver userspace layer (PR #724):** `DriverLayerManifest::discover` finds `<stem>.<driver_version>` files matching the loaded module exactly (`VersionMismatch` otherwise), checks each ELF header and that every path stays under the host root, filters by capability (`COMPUTE`, `UTILITY`, `VIDEO`, `GRAPHICS`), and `materialize` stages a read-only layer with relative SONAME links.

---

## Contracts Other Swaths Can Rely On

1. **To `kernel` (`rvisor-warden`, `rvisor-kernel-fs`, `rvisor-kernel-mm`, `rvisor-kernel-sys`, `rvisor-warden-snapshot`):**
   - **The seam (on `main`):** `FileOps::ioctl_with_memory` with a `GuestMemoryIo` (`copy_in`, `copy_out`, `pin_fd`), `on_open`, `abort_open`, offline device ioctls (PR #593); blocking `poll` / `epoll` with the broker signalling the warden through a pipe. `rvisor_warden_gpu::chardev::install_nvidia_devices` / `install_dxg_device` register the files.
   - **Coming, each with kernel sign-off:** `FileOps::mmap` -> `DeviceMapping`, `MappingKind::Device`, refusal of snapshot and in-memory fork over a device mapping (PR #477, issue #448); `DeviceIo` on `DeviceMapping` so warden copies work over device memory (PR #594); `GuestMemoryIo::pin_backing` and `MmManager::pin_backing` with the pinned-extent rules (PR #627, both on issue #636); the warden's GPU flags (PR #489, issue #478).
   - **Never:** a guest-writable byte as a host ioctl argument; a host GPU descriptor in the process that holds the guest address space (the stub maps only).
   - **Next phase asks** (the roadmap's "Asked of others"): GPU sandboxes with `--image` and the driver layer mounted at spawn; a snapshot rule for open device files; the blue-green handover (PR #671) carrying `NvidiaUpgradeState` and attaching the new warden to the broker as standby; parking of threads that fault during a GPU checkpoint.
2. **To `rvisor-kernel-mm` / `rvisor-warden-snapshot`:**
   - **Pinned extents (`RegionId`-aligned):** a range the driver pins (OS-descriptor memory) is held by the warden until `RM_FREE` or close of the issuing descriptor (PR #408), and is never moved by guest `fork` (copied eagerly for the child), copy-on-write or `madvise` (PR #627); a snapshot copies it during the stop-the-world pause.
   - **Snapshot state & driver-version pinning:** `GpuSnapshotImage` (`GpuHardwareSpec` + `GpuSnapshotState`) records card model, PCI vendor/device id, driver version, GPU UUIDs, checkpoint headroom (inherited by clones until their unlock), parked fault tasks and optional custom-storage extents. A GPU part of a snapshot always comes with the memory part. Non-checkpointable state (MIG slices, UVM allocations, graphics/video contexts) is refused before any checkpoint call; it can still take a warden upgrade through the broker.
3. **To `control` (`rvisor-worker`, `rvisor-protocol`, scheduler, autoscaler, `rvisor-infra-ami`):**
   - **Bundle personality (on `main`, PR #92):** `rvisor-worker --personality gpuio` (or `argv[0]` `rvisor-warden-gpuio` / `gpuio`) calls `rvisor_warden_gpuio::run_broker_cli(&args)`; `run_broker(BrokerConfig, Option<OwnedFd>)` launches it programmatically.
   - **Broker lifecycle the worker owns (issue #331):** start the broker first, unprivileged, inside a `DeviceCgroup` built from `broker_nodes` for the sandbox's slots (cgroup v2 only; on a v1 host `create` returns `Unsupported` and the worker refuses GPUs); pass the warden the flags above; restart the broker before retrying a failed start; wait for the broker to exit before reusing its GPU (driver teardown takes about 200 ms). The broker exits when its last warden detaches.
   - **Slots and scrub:** `GpuScrubManager` + `FileCleanMarkStore` treat every slot as `Dirty` at worker start unless a persisted mark says clean, and enforce `Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(JobId) -> Dirty` (+ `Faulted`); one slot, one `JobId`. The worker still uses the in-memory `DefaultGpuCleanupAdapter`.
   - **Join and placement:** the worker fills `HostProbe::gpu_classes` only from the inventory (`assignable_slots` + `populate_driver_details` + `slot_classes`), never from guesses; `gpu_count` keeps its meaning. The scheduler interns `GpuClass` and filters by it; the autoscaler's `GpuClassSpec` and the Machine Registry's GPU fields (a model string and a count today) should move to the same key.
   - **Spot:** GPU memory in use is exposure (`exposure.gpu_bytes` in `rvisor-worker`; the proxy's object tree knows it); a sandbox whose GPU state cannot be checkpointed can only take the `terminate` outcome on a reclaimable worker.
   - **Upgrades:** a warden upgrade under a GPU sandbox is `AttachStandby` -> state import -> `CommitActive` (the standby cannot issue anything before) -> old warden `Detach`; the broker itself is replaced only by a GPU checkpoint and pause, or at a maintenance deadline. A worker live upgrade must re-attach to brokers as it does to wardens.
4. **To `platform` (`rvisor-kernel-platform`):**
   - Uses `rvisor_kernel_core::{DeviceRange, ExtentRun, MapSource::Device, Prot, RegionId}`. `MapSource::Device` is implemented on `PtracePlatform` (PR #364) and both systrap backends (x86-64 PR #503 with PR #598 for Linux < 6.13; arm64 PR #532), with the descriptor passed per map and never cached; the KVM backends return `Unsupported`.
   - A host `SIGBUS` past the end of a device mapping reaches the kernel as `Exit::Signal` on the x86-64 backends and arm64 systrap, and as `Exit::Fault` on arm64 `ptrace`.
   - For NVIDIA UVM (`/dev/nvidia-uvm`) the driver requires `guest_addr == file_offset` (`MAP_FIXED`) in the stub mapping the broker-exported descriptor; a second `mmap` of a mapped UVM range fails with `EADDRINUSE`, and the driver sets `VM_DONTCOPY` (PR #435's test and its reading of the driver source), so guest `fork` never maps UVM areas again. Stubs only `mmap` and `munmap`, never `ioctl`.
5. **To `devex` (`rvisor-bench`, `e2e/`, CI):** the GPU scoreboard of roadmap step 10 becomes a `gpu` subcommand of `rvisor-bench` with native / `runsc --nvproxy` / rvisor columns from one run; GPU tests that need hardware skip without the device nodes unless `RVISOR_REQUIRE_NVIDIA=1` (or `RVISOR_REQUIRE_DXG=1`, `RVISOR_REQUIRE_CUDA_CHECKPOINT=1`) is set, so CI runs them as mocks.

---

## Settled Decisions & Measured Benchmarks

All deciding benchmarks are committed code runnable in `--release` mode from a clean checkout; the roadmap's "Decisions" section has each one's reopen condition.

- **External dependencies:** Zero new workspace dependencies (`std`, internal workspace crates, and workspace `libc` strictly inside `rvisor-warden-gpuio`).
- **Broker IPC transport (`rvisor-warden-gpuio/BENCHMARKS.md`, `cargo run --release -p rvisor-warden-gpuio --example ipc_bench`; WSL2 host below):**
  - Selected **hybrid transport**: per-epoch lock-free decoupled-slot SHM Vyukov ring + 64-bit completion bitmap + cross-process `SYS_futex` + fixed-address sealed `memfd` arena for hot-path `Ioctl`, paired with framed UDS + `SCM_RIGHTS` for control ops.
  - On `Linux 6.18.58.1-microsoft-standard-WSL2`: `shm_futex_spin` **1.47 µs p50 / 4.36M ops/s** (64 B, C=16) and **1.27 µs p50 / 2.55M ops/s** (1 MiB, C=16) vs. `uds_arena_pool` **468.75 µs p50** and `uds_copy_baseline` **6,710.07 µs p50**.
  - On the native NVIDIA machine: ring `+0.23 µs` and UDS `+9.8 µs` on a `1.09 µs` RM control (probe); about 21 µs per call under a real CUDA program (PR #476, not merged).
- **NVIDIA ABI dispatch (`rvisor-warden-gpu/ABI_BENCHMARKS.md`, commit `1eeb2a4`, `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch`):** compile-time `.rodata` open-addressed `StaticIndex` (`<= 50%` load factor): `DriverAbi::for_version(620.70.10)` **1.40 ns / 0 B heap** vs. `HashMap` **2,364.73 ns / ~25.5 KiB**; mixed lookup **4.19 ns** vs. `6.50 ns` (`match`), `6.92 ns` (`HashMap`), `7.75 ns` (`binary_search`).
- **Safe proxy over the `unsafe` broker:** on live `/dev/dxg` (commit `899c68f`) the full `DxgProxy` + `GpuioBrokerTransport` adds `< 1–2 µs` over the raw ring (`121.27` vs. `120.45 µs` p50 on `LX_DXQUERYADAPTERINFO`); under real CUDA the proxy's own work is about 4 µs per call, about 1.5 % of device-ioctl time (PR #476, not merged).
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
