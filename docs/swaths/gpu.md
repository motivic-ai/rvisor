# GPU Swath Status & Architecture (`gpu`)

Owns: `crates/rvisor-warden-gpu` (`#![forbid(unsafe_code)]`) and `crates/rvisor-warden-gpuio` (`unsafe` allowlisted).

Research background and primary-source survey: [docs/research/gpu-landscape.md](../research/gpu-landscape.md).

---

## Current Status

- [x] Field research complete (`docs/research/gpu-landscape.md`): gVisor `nvproxy` & CNCF trajectory, NVIDIA `cuda-checkpoint` API through R615 / CUDA 13.4+ Custom Storage, sandbox provider comparison, and WSL2 `/dev/dxg` kernel source + RTX 5090 empirical probe.
- [ ] `rvisor-warden-gpuio`: device broker core, fixed-address shared arena, standby attach/commit/detach upgrade lifecycle, poll latching, and transport benchmark.
- [ ] `rvisor-warden-gpu::abi`: `clang`-driven ABI table generator from `NVIDIA/open-gpu-kernel-modules` tags (550..620), sparse version tree, capability allowlists, parity tests, and dispatch benchmark.
- [ ] `rvisor-warden-gpu`: passthrough framework (TOCTOU-immune private copy), RM object dependency tree, pinned-extent tracker, NVIDIA frontend/UVM/MIG handlers, GPU snapshot/restore orchestrator (mock driver), and scrub/health state machine.
- [ ] `rvisor-warden-gpu::dxg`: experimental WSL2 `/dev/dxg` passthrough driver with live RTX 5090 hardware tests (enumeration, VRAM query, TOCTOU, zero-downtime broker upgrade, broker-hop latency benchmark).

*Note on Gate G1:* Neither `rvisor-warden-gpu` nor `rvisor-warden-gpuio` is on the G1 spinloop critical path (both workspace stubs compile cleanly and pass `cargo xtask check`).

---

## Crate Architecture & Boundaries

| Crate | `unsafe` | Responsibility |
|---|---|---|
| `rvisor-warden-gpuio` | Permitted (minimal, encapsulated) | Tiny per-sandbox device broker binary & safe Rust client/server library. Holds host device FDs, shared parameter arena mapped at a protocol-fixed address, bounded blocking-ioctl worker pool, edge-triggered poll latches, and two-phase warden upgrade state (`Active` / `Standby`). **Knows zero driver ABI.** |
| `rvisor-warden-gpu` | `#![forbid(unsafe_code)]` | Passthrough character-device framework, NVIDIA ABI tables & sparse version tree, capability-segmented allowlists, RM object dependency tree, pinned-extent tracking, GPU snapshot/restore orchestrator, GPU scrub/health state machine, and experimental `/dev/dxg` driver. |

---

## Contracts Other Swaths Can Rely On

*(Updated as each module lands.)*

1. **To `kernel` (`rvisor-warden`, `rvisor-kernel-fs`, `rvisor-kernel-mm`, `rvisor-warden-control`):**
   - **Crate DAG direction:** Kernel crates (`rvisor-kernel-fs`, `rvisor-kernel-mm`) do not depend on `rvisor-warden-gpu`. `rvisor-warden` links both and wires `PassthroughDevice` / `PinnedExtentTracker` into VFS/MM hooks (if a shared trait is later needed inside kernel crates directly, it will be proposed via `[contract]` in `rvisor-kernel-core`).
   - **Passthrough device boundary:** Passthrough devices implement a safe device interface (`PassthroughDevice` / `PassthroughFd`) taking a `GuestMemory` trait and dispatching validated ioctls over a `BrokerTransport` trait (backed by `rvisor-warden-gpuio::BrokerClient` in production or a mock driver in tests). No guest-writable memory is ever passed to a host `ioctl`.
   - **Broker connection lifecycle:** For GPU sandboxes, `rvisor-worker` launches `rvisor-warden-gpuio` first, establishes the broker Unix socket (or passes a pre-connected socket FD into each cold-booting or standby `rvisor-warden` at spawn/upgrade), so `rvisor-warden` does not make arbitrary outbound host connections.
2. **To `rvisor-kernel-mm` / `rvisor-warden-snapshot`:**
   - **Pinned-extent invariants:** `PinnedExtentTracker` records guest ranges pinned by passthrough drivers where DMA writes bypass CPU page tables: guest `fork` eagerly copies pinned extents for the child (never CoW-shared with the parent), snapshots copy pinned extents during the stop-the-world pause, and all pins are released before closing the owning host device FD.
   - **Snapshot state & driver-version pinning:** `GpuSnapshotState` / `GpuSnapshotMetadata` are plain serializable structs capturing card model, PCI vendor/device ID, host NVIDIA driver version, GPU UUIDs, VRAM headroom bytes (persisted in tables so clones inherit headroom until their own unlock), parked fault tasks, and optional custom-storage extent references. GPU snapshots are tied to the exact host driver version they were captured on (guest processes already mapped matching UMD libraries). Workloads with non-checkpointable GPU state (MIG slices, UVM allocations, graphics/video contexts) refuse GPU snapshots cleanly before any checkpoint call while still supporting zero-downtime live warden upgrades via `rvisor-warden-gpuio`.
3. **To `control` (`rvisor-worker`, `rvisor-protocol`):**
   - **Static bundle personality:** `rvisor-warden-gpuio` exposes both a standalone binary and a library entry point (`run_broker`) so `rvisor-worker --personality gpuio` can embed it directly in the single static worker bundle.
   - **Device cgroup confinement:** `rvisor-worker` places each per-sandbox `rvisor-warden-gpuio` process inside a host device cgroup (`BPF_PROG_TYPE_CGROUP_DEVICE` on cgroup v2 or `devices` controller on cgroup v1) restricted strictly to that sandbox's assigned GPU/MIG device nodes; `rvisor-warden` itself opens no host GPU device nodes.
   - **Two-phase warden upgrade:** New warden calls `AttachStandby` -> inspects state -> `CommitActive` (atomic epoch swap; standby cannot mutate or issue ioctls prior to commit) -> old warden calls `Detach`. The broker exits automatically when the last attached warden detaches or disconnects.
   - **Scrub & health state:** `GpuScrubStateMachine` treats every GPU/MIG slice as `Dirty` on worker startup unless a persisted clean mark exists, enforcing `Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(SandboxId) -> Dirty` on exit/kill.
   - **Protocol note:** `rvisor-protocol::JoinRequest` currently carries `gpu_count: u16`; when GPU placement/scheduling arrives, a future `[contract]` PR will extend GPU inventory/shape metadata with card model, MIG slice profile, and driver version.
4. **To `platform` (`rvisor-kernel-platform`):**
   - Uses `rvisor_kernel_core::DeviceRange` / `MapSource::Device` / `CacheMode` unchanged; no `[contract]` edits required yet.
   - For NVIDIA UVM (`/dev/nvidia-uvm`), the kernel driver requires `guest_addr == file_offset` (`MAP_FIXED`) in the stub process that maps the device descriptor, and `DeviceRange.device_id` identifies the broker-exported host FD installed into the stub's shared descriptor table for the stub's injection thread (`mmap`/`munmap` only; stub seccomp filters never permit `ioctl`).

---

## Decisions & Measurements

*(Populated with exact numbers from the x86-64 Linux WSL2 test machine once benchmarks complete.)*

- **External dependencies:** Zero new workspace dependencies (`std`, internal workspace crates, and workspace `libc` strictly inside `rvisor-warden-gpuio`). Keeps compile times sub-second and avoids root `Cargo.toml` churn.
- **Direct `/dev/dxg` baseline (x86-64 WSL2 Linux 6.6.87.2, RTX 5090, `n=2000` warm calls):** `LX_DXQUERYADAPTERINFO` p50 `65.90 us` / p95 `81.51 us` / p99 `102.23 us`; `LX_DXQUERYVIDEOMEMORYINFO` p50 `66.21 us` / p95 `80.68 us` / p99 `104.52 us`.
- **Broker transport:** Pending head-to-head benchmark (UDS + fixed-address `memfd` arena vs. futex shared-memory ring + arena vs. UDS payload copy).
- **ABI dispatch:** Pending head-to-head benchmark (generated flat `match` vs. `HashMap`).

---

## Material Hardware & Kernel Constraints (This Machine)

Environment: x86-64 (AMD Ryzen 9 9950X3D, 32 threads, 80 GiB RAM), Ubuntu 24.04 under WSL2 (`Linux 6.6.87.2-microsoft-standard-WSL2`), NVIDIA GeForce RTX 5090 (32,607 MiB VRAM, KMD 610.62, CUDA UMD 13.3).

1. **No native Linux NVIDIA device nodes:** WSL2 exposes the RTX 5090 exclusively via `/dev/dxg` (WDDM paravirtualization); `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`, and `/dev/nvidia-caps/*` do not exist.
2. **CUDA checkpoint unsupported under WSL2:** Probed directly on this RTX 5090: `cuCheckpointProcessGetState` returns `CUDA_SUCCESS` (`RUNNING`), but `cuCheckpointProcessLock` returns **`801` (`CUDA_ERROR_NOT_SUPPORTED`)**.
3. **Full CUDA compute cannot proxy across processes on `/dev/dxg`:** Verified from WSL2 kernel source (`drivers/hv/dxgkrnl/{dxgmodule.c,ioctl.c,dxgvmbus.c}`): `dxgk_ioctl` enforces `process->tgid == current->tgid`, `dxgk_fops` has no `.mmap`, and `dxg_map_iospace` calls `vm_mmap` directly inside the ioctl caller's `current->mm` for monitored fences, paging queues, and `LX_DXLOCK2`. Control/query/NVML ioctls (adapter enumeration, info, VRAM budget, escapes) have no `vm_mmap` and ARE tested live against the RTX 5090.
4. **No MIG-capable datacenter GPU:** RTX 5090 does not support MIG; MIG filtering, capability minors, and pre-checkpoint refusal are unit/integration tested via mock driver + real NVIDIA ABI tables, awaiting bare-metal A100/H100/B200 Linux hardware for end-to-end MIG isolation, native NVIDIA proxy/snapshot benchmarks, and native Linux GPU platform validation.
