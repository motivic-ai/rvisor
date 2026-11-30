# GPU Swath Status & Architecture (`gpu`)

Owns: `crates/rvisor-warden-gpu` (`#![forbid(unsafe_code)]`) and `crates/rvisor-warden-gpuio` (`unsafe` allowlisted).

- Primary-source field research: [docs/research/gpu-landscape.md](../research/gpu-landscape.md)
- Broker IPC & live `/dev/dxg` hardware benchmarks: [crates/rvisor-warden-gpuio/BENCHMARKS.md](../../crates/rvisor-warden-gpuio/BENCHMARKS.md)
- NVIDIA ABI dispatch benchmarks: [crates/rvisor-warden-gpu/ABI_BENCHMARKS.md](../../crates/rvisor-warden-gpu/ABI_BENCHMARKS.md)
- End-to-end safe proxy benchmarks: [crates/rvisor-warden-gpu/BENCHMARKS.md](../../crates/rvisor-warden-gpu/BENCHMARKS.md)
- Broker platform-support guide: [crates/rvisor-warden-gpuio/AGENTS.md](../../crates/rvisor-warden-gpuio/AGENTS.md)

---

## Current Status

What is on `main`, what is in flight and what comes next, each with the command that proves it, are in [docs/roadmap/gpu.md](../roadmap/gpu.md); that file is kept current and this one is the summary other swaths read.

- **On `main`:** the per-sandbox device broker (`rvisor-warden-gpuio`: shared-memory ioctl ring, sealed parameter arena, descriptor passing, poll latches, two-phase warden upgrade, device-cgroup confinement); the NVIDIA ABI tables extracted from the open kernel module for six driver branches (`550` to `620`); the safe passthrough framework and `NvidiaProxy` (virtual GPU numbering, UUID translation, struct-embedded descriptor and pointer translation, the handlers ported from gVisor nvproxy so far); the host GPU inventory; the snapshot orchestrator and the scrub state machine (against a mock driver); an experimental `/dev/dxg` proxy for WSL2; the native NVIDIA confirmation probe and its first run.
- **Measured on real NVIDIA hardware (2026-11-29, a rented virtual machine with a passed-through RTX 5090, driver 580.95.05):** the broker ring adds about 0.23 us to a real RM control issued in a tight loop (and about 21 us per call under a real CUDA program, whose call gaps let the broker's worker sleep: PR #476, not merged); a descriptor the broker issued `RM_MAP_MEMORY` on maps in another process, for system and video memory; UVM maps in another process only with the multi-process sharing flag, which the proxy forces; the default `cuda-checkpoint` path works and refuses unified memory cleanly. Record: [crates/rvisor-warden-gpu/BENCHMARKS.md](../../crates/rvisor-warden-gpu/BENCHMARKS.md), "Native NVIDIA confirmation probe: first run".
- **Not there yet:** on `main`, no guest has run CUDA under the rvisor kernel yet. The device files and their ioctls are on `main` for a `Vfs` built by a test; `rvisor-warden` installs them in PR #489 (issue #478); guest `mmap` of device files is PR #477 (issue #448); warden `copy_in`/`copy_out` over device-mapped guest memory is PR #594 (closes #516); and `pin_backing` + `fork_cow` pinned-extent enforcement is in flight on `gpu-pin-backing`. The real RM/UVM handlers (PR #408) and PyTorch trace fixes (PR #499) are queued on `main`'s merge queue, with the interposer scoreboard (PR #476), PyTorch row (PR #546), and relocation-free ABI tables (PR #560) reviewed and ready behind them. On an integrated prototype combining `#489 + #408 + #477 + #594 + #503 + #598` plus four small seams (`MAP_NORESERVE`/#573, `/proc/<pid>/task/<tid>/comm`/#608, `NetSubsystem`/#265, and `pin_backing` + `--image` GPU flags), unmodified `nvidia-smi`, `cuda_plain` (`mismatches=0`) and `cuda_uvm` (`mismatches=0`, `sm_120`) all ran 5/5 exit 0 inside `rvisor-warden --platform=systrap --image` on the rented RTX 5090 VM (interim numbers in [docs/roadmap/gpu.md](../roadmap/gpu.md)). The worker does not yet start a confined broker (issue #331); GPU classes on join are queued in PR #362.

---

## Crate Architecture & Boundaries

| Crate | `unsafe` | Platform Support | Responsibility |
|---|---|---|---|
| `rvisor-warden-gpuio` | Permitted (minimal, encapsulated) | Runtime Linux-only (`#[cfg(target_os = "linux")]`); `protocol`, `error`, `BrokerConfig`, `cli` portable across Unix/macOS | Per-sandbox device broker binary & safe Rust client/server library. Holds host device FDs, fixed-address sealed `memfd` shared parameter arena, lock-free SHM futex ioctl ring, bounded blocking-ioctl worker pool, latched edge-triggered `epoll`, and two-phase warden upgrade state. **Knows zero driver ABI.** |
| `rvisor-warden-gpu` | `#![forbid(unsafe_code)]` | All modules portable except `broker_transport` (`#[cfg(target_os = "linux")]`) | Passthrough character-device framework, Clang-generated NVIDIA ABI tables & sparse version tree, capability-segmented allowlists, RM object tree, pinned-extent tracker, NVIDIA/MIG virtualization, GPU snapshot/restore orchestrator, GPU scrub/health engine, `GpuioBrokerTransport`, and experimental `/dev/dxg` driver. |

---

## Contracts Other Swaths Can Rely On

1. **To `kernel` (`rvisor-warden`, `rvisor-kernel-fs`, `rvisor-kernel-mm`, `rvisor-warden-control`):**
   - **Crate DAG direction:** Kernel crates (`rvisor-kernel-fs`, `rvisor-kernel-mm`) do not depend on `rvisor-warden-gpu`. `rvisor-warden` is to link both; on `main` it links neither (PR #489). The hook is a character-device seam in `rvisor-kernel-fs` (on `main`): `FileOps::ioctl_with_memory` with a `GuestMemoryIo` (`copy_in`, `copy_out`, `pin_fd` for descriptors embedded in ioctl parameters), `on_open` and `abort_open`; `rvisor_warden_gpu::chardev::install_nvidia_devices` / `install_dxg_device` register the device files. Blocking `poll` / `epoll` on the device files is on `main` too (the broker signals the warden through a pipe). PR #477 adds a defaulted `FileOps::mmap` for device mappings (issue #448); PR #489 makes the `rvisor-warden` binary install the files from its command line (issue #478). The kernel swath's own follow-ups to the seam are in issue #452.
   - **Passthrough device boundary:** `PassthroughDevice` / `PassthroughFd` take a `GuestMemory` trait and dispatch validated ioctls over `BrokerTransport` (implemented by `GpuioBrokerTransport` on Linux and mock brokers in tests). No guest-writable memory is ever passed directly to a host `ioctl`.
   - **Broker connection lifecycle:** For GPU sandboxes, `rvisor-worker` is to launch `rvisor-warden-gpuio` first and pass the broker's socket path and the assigned GPUs to the cold-booting `rvisor-warden` on its command line (`--gpu-broker`, `--nvidia-driver`, `--nvidia-gpu`, `--dxg-adapter`: PR #489, and issue #331 for the worker's side). Neither side is on `main` yet. A standby warden attaching for an upgrade, and restore or clone of a GPU sandbox, are not wired.
2. **To `rvisor-kernel-mm` / `rvisor-warden-snapshot`:**
   - **Pinned-extent invariants (`RegionId`-aligned):** `PinnedExtentTracker` records guest ranges pinned by passthrough drivers (`ExtentRun { region: RegionId, offset, len }`) and states the rules: guest `fork` copies pinned extents eagerly for the child (never CoW-shared), a snapshot copies them during the stop-the-world pause, and all pins are released before the owning host device descriptor closes. Today this is a data structure with tests in the gpu crate: nothing in `rvisor-kernel-mm` or `rvisor-warden-snapshot` consults it yet, and the first real pins (OS-descriptor memory, PR #408) are being wired to it.
   - **Snapshot state & driver-version pinning:** `GpuSnapshotImage` (`GpuHardwareSpec` + `GpuSnapshotState`) are plain serializable structs capturing card model, PCI vendor/device ID, host NVIDIA driver version, GPU UUIDs, VRAM headroom bytes (inherited by clones until unlock), parked fault tasks, and optional custom-storage extent references. Workloads with non-checkpointable GPU state (MIG slices, UVM allocations, graphics/video contexts) refuse GPU snapshots before any checkpoint call while still supporting zero-downtime live warden upgrades via `rvisor-warden-gpuio`.
3. **To `control` (`rvisor-worker`, `rvisor-protocol`):**
   - **Static bundle personality (live on `main`, PR #92):** `rvisor-worker --personality gpuio` (and `argv[0]` basename `rvisor-warden-gpuio` / `gpuio`) calls `rvisor_warden_gpuio::run_broker_cli(&args)` directly, preserving exit codes (`0`/`1`/`2`). `run_broker(BrokerConfig, Option<OwnedFd>)` is also available for zero-`unsafe` programmatic launch.
   - **Device cgroup confinement:** `rvisor-worker` places each per-sandbox `rvisor-warden-gpuio` child inside a host device cgroup restricted strictly to that sandbox's assigned GPU/MIG device nodes, built with `rvisor_warden_gpuio::devcgroup::DeviceCgroup` from `rvisor_warden_gpu::inventory::host_gpu_inventory` (cgroup v2 and `BPF_PROG_TYPE_CGROUP_DEVICE` only: on a v1 host `create` returns `Unsupported` and the worker refuses GPUs); `rvisor-warden` opens no host GPU device nodes. The library is on `main`; the worker does not call it yet (issue #331).
   - **Two-phase warden upgrade:** New warden calls `AttachStandby` -> inspects state -> `CommitActive` (atomic epoch swap; standby cannot mutate or issue ioctls before commit) -> old warden calls `Detach`. The broker exits cleanly when the last attached warden detaches or disconnects.
   - **Scrub & health state:** `GpuScrubManager` (aligned with `rvisor_protocol::JobId`) treats every GPU/MIG slice as `Dirty` on worker startup unless a persisted clean mark exists (`FileCleanMarkStore`), enforcing `Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(JobId) -> Dirty` (+ `Faulted` quarantine).
   - **Protocol note:** `rvisor_protocol::JoinRequest` carries `probe.gpu_count: u16` (`HostProbe::gpu_count`). PR #362 (`[contract]`, shape agreed by the control lead on issue #363) adds `HostProbe::gpu_classes`: per class the PCI vendor and device id, model, memory, driver version and MIG profile, with a slot count. A worker fills it only from what the driver reports; until the gpu swath reads MIG mode and slot memory from the driver, it stays empty.
4. **To `platform` (`rvisor-kernel-platform`):**
   - Uses `rvisor_kernel_core::{DeviceRange, ExtentRun, MapSource::Device, Prot, RegionId}`. `PtracePlatform` maps a registered host character-device descriptor for `MapSource::Device` (`register_device`, named by `DeviceRange::device_id`; on `main`); the systrap and KVM backends return `Unsupported`, and issue #365 asks the platform leads for the systrap ones.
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

### The native NVIDIA machine

Since 2026-11-29 the gpu lead drives one rented native NVIDIA machine (a KVM virtual machine with an RTX 5090 passed through, driver 580.95.05; issue #134). It has no MIG and one GPU, and it is a virtual machine: same-run differences are results, absolute times are not bare-metal numbers. What runs there and in what order is step 1 of [docs/roadmap/gpu.md](../roadmap/gpu.md).
