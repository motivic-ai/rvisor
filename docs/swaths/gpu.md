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

1. **To `rvisor-warden` / `rvisor-kernel-fs`:**
   - Passthrough devices implement a safe, self-contained device interface (`PassthroughDevice` / `PassthroughFd`) taking a `GuestMemory` trait and dispatching validated ioctls over a `BrokerTransport` trait (backed by `rvisor-warden-gpuio::BrokerClient` in production or a mock driver in tests).
   - No guest-writable memory is ever passed to a host `ioctl`.
2. **To `rvisor-kernel-mm` / `rvisor-warden-snapshot`:**
   - `PinnedExtentTracker` records guest ranges pinned by passthrough drivers (`contracts.md` section 3 rule: fork copies pinned extents for the child; snapshot copies them during stop-the-world pause; unpin completes before FD close).
   - `GpuSnapshotState` / `GpuSnapshotMetadata` are plain serializable structs capturing card model, PCI vendor/device ID, driver version, GPU UUIDs, VRAM headroom bytes (inherited by clones until unlock), parked fault tasks, and optional custom-storage extent references.
3. **To `rvisor-worker` / `rvisor-warden-control`:**
   - `rvisor-warden-gpuio` exposes a versioned Unix socket protocol supporting two-phase warden upgrades: new warden calls `AttachStandby` -> inspects state -> `CommitActive` (atomic epoch swap; standby cannot mutate or issue ioctls prior to commit) -> old warden calls `Detach`. The broker exits automatically when the last attached warden detaches or disconnects.
   - `GpuScrubStateMachine` treats every GPU/MIG slice as `Dirty` on startup unless a persisted clean mark exists, enforcing `Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(SandboxId) -> Dirty` on exit/kill.
4. **To `rvisor-kernel-platform`:**
   - Uses `rvisor_kernel_core::DeviceRange` / `MapSource::Device` / `CacheMode` unchanged; no `[contract]` edits required yet.

---

## Decisions & Measurements

*(Populated with exact numbers from `wolfram-rtx` once benchmarks complete.)*

- **External dependencies:** Zero new workspace dependencies (`std` + internal workspace crates only; direct Linux syscall FFI strictly confined inside `rvisor-warden-gpuio::sys`). Keeps compile times sub-second and avoids root `Cargo.toml` churn.
- **Broker transport:** Pending head-to-head benchmark (UDS + fixed-address `memfd` arena vs. futex shared-memory ring + arena vs. UDS payload copy).
- **ABI dispatch:** Pending head-to-head benchmark (generated flat `match` vs. `HashMap`).

---

## Material Hardware & Kernel Constraints (This Machine)

Machine: `wolfram-rtx` — x86-64 (AMD Ryzen 9 9950X3D, 32 threads, 80 GiB RAM), Ubuntu 24.04 under WSL2 (`Linux 6.6.87.2-microsoft-standard-WSL2`), NVIDIA GeForce RTX 5090 (32,607 MiB VRAM, KMD 610.62, CUDA UMD 13.3).

1. **No native Linux NVIDIA device nodes:** WSL2 exposes the RTX 5090 exclusively via `/dev/dxg` (WDDM paravirtualization); `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`, and `/dev/nvidia-caps/*` do not exist.
2. **CUDA checkpoint unsupported under WSL2:** Probed directly on this RTX 5090: `cuCheckpointProcessGetState` returns `CUDA_SUCCESS` (`RUNNING`), but `cuCheckpointProcessLock` returns **`801` (`CUDA_ERROR_NOT_SUPPORTED`)**.
3. **Full CUDA compute cannot proxy across processes on `/dev/dxg`:** Verified from WSL2 kernel source (`drivers/hv/dxgkrnl/{dxgmodule.c,ioctl.c,dxgvmbus.c}`): `dxgk_ioctl` enforces `process->tgid == current->tgid`, `dxgk_fops` has no `.mmap`, and `dxg_map_iospace` calls `vm_mmap` directly inside the ioctl caller's `current->mm` for monitored fences, paging queues, and `LX_DXLOCK2`. Control/query/NVML ioctls (adapter enumeration, info, VRAM budget, escapes) have no `vm_mmap` and ARE tested live against the RTX 5090.
4. **No MIG-capable datacenter GPU:** RTX 5090 does not support MIG; MIG filtering, capability minors, and pre-checkpoint refusal are unit/integration tested via mock driver + real NVIDIA ABI tables, awaiting bare-metal A100/H100/B200 Linux hardware for end-to-end verification (D7, D10, D11).
