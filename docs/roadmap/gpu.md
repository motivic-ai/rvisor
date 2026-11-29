# GPU Swath Roadmap for Handover (`gpu`)

Owns: `crates/rvisor-warden-gpu` (`#![forbid(unsafe_code)]`) and `crates/rvisor-warden-gpuio` (`unsafe` allowlisted).

## State on `main`

- **Field research & swath handbook (PRs #17, #133):** Primary-source survey (`docs/research/gpu-landscape.md`) covering gVisor `nvproxy` / CNCF trajectory, NVIDIA `cuda-checkpoint` (R550–R615 / CUDA 13.4+ Custom Storage), sandbox provider matrix, and WSL2 `/dev/dxg` kernel analysis + empirical RTX 5090 probe; current status and contracts in `docs/swaths/gpu.md`. Proved by: `test -f docs/research/gpu-landscape.md && test -f docs/swaths/gpu.md && cargo xtask check` -> exit `0` (`All checks passed.`).
- **Per-sandbox GPU device broker (`rvisor-warden-gpuio`, PRs #36, #109; worker integration PR #92):** ABI-agnostic broker binary & library with decoupled-slot Vyukov SHM submission ring + 64-bit atomic completion bitmap + cross-process `SYS_futex` (`SeqCst` Dekker wakeup), size-sealed fixed-address `memfd` shared arena (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`), framed UDS + `SCM_RIGHTS` control plane (`N` and `N - 1` negotiation), bounded blocking-ioctl worker pool, generation-tokened edge-triggered `epoll` poll latches, two-phase `AttachStandby -> CommitActive -> Detach` upgrade, process-private `local_revoked` revocation, last-detach/crash teardown, and `rvisor-worker --personality gpuio` bundle wiring. Proved by: `cargo xtask test rvisor-warden-gpuio` -> `14 passed` (unit) + `19 passed` (`broker_acceptance`), `0 failed`; `cargo run --release -p rvisor-warden-gpuio --example ipc_bench` -> prints 5-transport IPC matrix (`shm_futex_spin` ~`1.47 us` p50 at 64 B C=16 on Linux `6.18.58.1`).
- **macOS & arm64 musl build portability (PR #109, fixes #94):** Linux-only `rvisor-warden-gpuio` runtime and `rvisor-warden-gpu::broker_transport` gated behind `#[cfg(target_os = "linux")]`; portable wire `protocol`, `error`, `BrokerConfig`, and `cli` stubs keep workspace checks green on macOS (`crates/rvisor-warden-gpuio/AGENTS.md`). Proved by: `cargo clippy -p rvisor-warden-gpu -p rvisor-warden-gpuio --all-targets --target aarch64-apple-darwin -- -D warnings` -> exit `0`; `cargo check -p rvisor-warden-gpu -p rvisor-warden-gpuio --all-targets --target aarch64-unknown-linux-musl` -> exit `0` (not verified on physical macOS runtime; cross-checked only).
- **Clang-extracted NVIDIA open-kernel-module ABI tables (`rvisor-warden-gpu::abi`, PR #37):** `crates/rvisor-warden-gpu/tools/extract_nvidia_abi.py` extracts layouts/offsets/command numbers via `clang` (`x86_64` + `aarch64`) for 6 tags (`550.54.15`, `570.133.07`, `580.196.11`, `595.112.13`, `615.78.08`, `620.70.10`), fail-closed recursive pointer/FD/flexible-array AST audit, sparse version tree, qualification policy, `DriverCapabilities`, and compile-time `.rodata` `StaticIndex`. Proved by: `cargo xtask test rvisor-warden-gpu abi_parity` -> `10 passed; 0 failed`; `python3 crates/rvisor-warden-gpu/tools/extract_nvidia_abi.py --self-test` -> exit `0`; `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch` -> prints 4-design comparison (`StaticIndex` `1.40 ns` `for_version`, `4.19 ns` mixed lookup).
- **Safe passthrough framework, RM object tree, pinned extents, NVIDIA/MIG proxy, snapshot & scrub engine (`rvisor-warden-gpu`, PR #38):** Strictly `#![forbid(unsafe_code)]` with 0 external deps; TOCTOU-immune single-copy-in/sanitized-copy-out `PassthroughDevice`, `RmObjectTree`, `PinnedExtentTracker` (`RegionId`-aligned), `NvidiaProxy` (0-based virtual GPU/MIG numbering, UUID translation, sticky `SnapshotGate`), `GpuSnapshotOrchestrator` (mock driver, Custom Storage & bounded spill-window modes), and `GpuScrubManager` + `FileCleanMarkStore` (`Dirty -> Scrubbing -> HealthChecking -> Clean -> Assigned(JobId) -> Dirty` + `Faulted`). Proved by: `cargo xtask test rvisor-warden-gpu passthrough_acceptance` -> `14 passed; 0 failed` and `cargo xtask test rvisor-warden-gpu snapshot_acceptance` -> `12 passed; 0 failed`.
- **Production broker transport, ABI-wired `NvidiaProxy`, and live RTX 5090 `/dev/dxg` driver (`rvisor-warden-gpu`, PR #86):** `GpuioBrokerTransport` wrapping `BrokerClient` (`RegionId` transient maps, nested-pointer arena leases), `NvidiaProxy::with_driver_version_str` wired to `DriverAbi` (`550`..`620`, `_IOC` normalization & `_IOC_SIZE <= param_len`, fail-closed `Custom` commands / `UVM_REGISTER_GPU.rmCtrlFd >= 0` / `UVM_UNREGISTER_CHANNEL`), and experimental `DxgProxy` validated live on RTX 5090 (2-adapter LUID isolation, 400-ioctl live TOCTOU assault, live zero-downtime warden upgrade, `-EOPNOTSUPP` on `current->mm`-binding compute ioctls). Proved by: `cargo xtask test rvisor-warden-gpu` -> `13` unit + `10` `abi_parity` + `17` `dxg_hardware` (incl. 4 live `/dev/dxg` tests, auto-skipped if `/dev/dxg` absent) + `14` `passthrough_acceptance` + `12` `snapshot_acceptance` = `66 passed; 0 failed`; `cargo run --release -p rvisor-warden-gpuio --example dxg_bench` and `cargo run --release -p rvisor-warden-gpu --example bench_dxg_proxy` -> prints 3-round medians (`< 1–2 us` proxy overhead on RTX 5090).

## In flight

- **PR #240 (branch `gpu-roadmap`, worktree `lead-gpu`):** This handover roadmap (`docs/roadmap/gpu.md` only). No code changes.
- **No other open GPU pull requests, branches, or worktrees:** All prior feature worktrees (`gpu-abi`, `gpu-broker`, `gpu-framework`, `gpu-dxg`, `gpu-macos-cfg`) were merged to `main` and removed cleanly. `lead-gpu` had zero uncommitted changes before creating `gpu-roadmap`.
- **No background processes or containers left running.**

## Next steps, in order

Ordered to reach a real CUDA guest workload (`nvidia-smi` -> CUDA kernel -> PyTorch) measured against native Linux and `runsc --nvproxy` soonest.

1. **Native Linux GPU platform & checkpoint confirmation probe** *(size: small)*
   - **Goal:** Run a standalone native-Linux CUDA + UVM probe confirming `runsc --platform=systrap --nvproxy` baseline, broker-hop latency on real `/dev/nvidiactl` + `/dev/nvidia0`, cross-process device-FD re-`mmap` semantics, and `cuda-checkpoint` (R570–R615 / Custom Storage) behavior.
   - **Crates / files:** `crates/rvisor-warden-gpuio/examples/` (new standalone native probe example), `crates/rvisor-warden-gpu/BENCHMARKS.md`.
   - **Done when:** `cargo run --release -p rvisor-warden-gpuio --example native_gpu_probe` (new target) exits `0` on a native NVIDIA Linux host and prints direct vs. broker `/dev/nvidiactl` ioctl p50/p95/p99, device-FD re-`mmap` result, and `cuCheckpointProcessLock` / Custom Storage probe results, with raw output committed to `BENCHMARKS.md`.
   - **Depends on:** Rented native NVIDIA Linux machine (Issue #134 & Issue #229).

2. **Wire `rvisor-warden-gpu` + `GpuioBrokerTransport` into `rvisor-warden` via character-device VFS seam** *(size: medium; executable on current WSL2 host without bare-metal NVIDIA)*
   - **Goal:** Route guest `open`/`ioctl`/`poll`/`close` on `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`, and `/dev/dxg` from `rvisor-kernel-sys` through `rvisor-warden` into `NvidiaProxy` / `DxgProxy` + `GpuioBrokerTransport`.
   - **Crates / files:** `crates/rvisor-kernel-fs/src/ops.rs` (`FileOps::ioctl` currently takes scalar `(cmd, arg)` without guest memory and has no `mmap` hook), `crates/rvisor-kernel-sys/src/sys/ioctl.rs`, `crates/rvisor-warden/Cargo.toml` (add `rvisor-warden-gpu` dependency), `crates/rvisor-warden/src/runtime.rs`, `crates/rvisor-warden/tests/` (new mock-NVIDIA + live `/dev/dxg` control-path integration test).
   - **Done when:** `cargo xtask check` exits `0` and `cargo xtask test rvisor-warden gpu_chardev` passes a guest binary issuing `NV_ESC_CARD_INFO` (mock broker) and `LX_DXQUERYADAPTERINFO` (live `/dev/dxg` when present) end-to-end through `rvisor-warden`.
   - **Depends on:** Kernel swath guest-memory-aware `FileKind::CHAR_DEV` ioctl/mmap seam (`rvisor-kernel-fs` PR #215 / follow-up `[to:kernel]` issue) and x86-64 Gate G1 warden execution (PR #217).

3. **Implement `MapSource::Device` device-FD `mmap` in platform backends and `PinnedExtentTracker` MM hooks** *(size: large)*
   - **Goal:** Support guest `mmap(2)` of broker-exported NVIDIA device and UVM descriptors (`guest_addr == file_offset` `MAP_FIXED` for `/dev/nvidia-uvm`) in stub processes (`systrap` / `ptrace`), and enforce `PinnedExtentTracker` eager-copy on guest `fork`, STW copy, and close cleanup in `rvisor-kernel-mm`.
   - **Crates / files:** `crates/rvisor-kernel-platform/src/{systrap,ptrace}/` (currently return `PlatformError::Unsupported` for `MapSource::Device(_)`; see `ptrace/mod.rs:111`, `kvm/x86_64.rs:3585`), `crates/rvisor-kernel-mm/src/space.rs`, `crates/rvisor-warden/src/runtime.rs`, `crates/rvisor-warden-gpu/src/{broker_transport.rs,pinned.rs}`.
   - **Done when:** `cargo xtask test rvisor-kernel-platform device_mmio` and `cargo xtask test rvisor-warden gpu_mmap_and_pin` exit `0` on Linux, proving stub injection maps a broker-exported FD at an exact offset and guest `fork` eagerly copies pinned extents without CoW aliasing.
   - **Depends on:** Step 2; `platform` swath cooperation on `MapSource::Device` in `rvisor-kernel-platform` (PR #77 for arm64 `systrap`, x86-64 `systrap` already on `main`).

4. **Implement remaining `Custom` NVIDIA frontend / RM / UVM handlers and broker-side struct-embedded FD translation** *(size: large)*
   - **Goal:** Translate the pointer- and FD-bearing NVIDIA ioctls currently rejected fail-closed so real `nvidia-smi` and CUDA runtime initialization succeed against `nvidia.ko` and `nvidia-uvm.ko`.
   - **Crates / files:** `crates/rvisor-warden-gpuio/src/{protocol.rs,server.rs,client.rs}` (struct-embedded FD translation slots for `rmCtrlFd` / `NV_ESC_REGISTER_FD` / `NV_ESC_ALLOC_OS_EVENT` / `NV_ESC_EXPORT_TO_DMABUF_FD`), `crates/rvisor-warden-gpu/src/{broker_transport.rs,nvidia.rs}` (handlers for `NV_ESC_IOCTL_XFER_CMD`, `NV_ESC_RM_VID_HEAP_CONTROL`, `NV_ESC_RM_ALLOC_MEMORY`, `NV_ESC_RM_MAP_MEMORY`, `NV_ESC_RM_DUP_OBJECT`, `NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD`, `UVM_REGISTER_GPU.rmCtrlFd`, `UVM_MAP_EXTERNAL_ALLOCATION`, `UVM_MM_INITIALIZE`, `UVM_REGISTER_CHANNEL`, `UVM_REGISTER_GPU_VASPACE`), `crates/rvisor-warden-gpu/tests/`.
   - **Done when:** `cargo xtask test rvisor-warden-gpu` exits `0` with unit/mock tests for every newly enabled handler (preserving zero host-ID/FD leakage and TOCTOU immunity), and `cargo xtask check` + `aarch64-apple-darwin` clippy `-D warnings` stay exit `0`.
   - **Depends on:** Step 1 (confirming live driver ioctl trace on target driver version) and Step 2.

5. **Mount host-matching NVIDIA userspace driver layer and run live `nvidia-smi` + CUDA / PyTorch 3-column benchmark against `runsc`** *(size: medium)*
   - **Goal:** Mount host-matching `libcuda.so` / `libnvidia-ml.so` / `nvidia-smi` as a read-only image layer at spawn, run real `nvidia-smi` + CUDA compute + PyTorch inference inside `rvisor-warden`, and publish a 3-column scoreboard (native Linux, `runsc --nvproxy`, rvisor).
   - **Crates / files:** `crates/rvisor-warden/src/image.rs`, `crates/rvisor-bench/`, `crates/rvisor-warden-gpu/BENCHMARKS.md`, `e2e/`.
   - **Done when:** Single committed command `cargo xtask bench gpu` (new scoreboard) exits `0` on a native NVIDIA Linux host and prints same-run native / `runsc --nvproxy` / rvisor numbers for `nvidia-smi` latency, CUDA kernel launch / ioctl overhead, and PyTorch inference throughput, plus `nvidia-smi` inside the sandbox lists only the assigned GPU(s).
   - **Depends on:** Steps 1–4, M2 dynamic ELF + extent-FS mount on `main` (PR #215), and native NVIDIA Linux host (Issue #134 / #229).

6. **Wire persisted `GpuScrubManager`, host device cgroup confinement, and worker GPU inventory** *(size: medium; parallelizable with Steps 3–5)*
   - **Goal:** Replace the in-memory `DefaultGpuCleanupAdapter` with crash-safe `GpuScrubManager` + `FileCleanMarkStore` in `rvisor-worker`, confine each spawned `rvisor-warden-gpuio` process inside a host device cgroup (`BPF_PROG_TYPE_CGROUP_DEVICE` / cgroup v1 `devices`), and enumerate host GPU model, driver version, and MIG slices.
   - **Crates / files:** `crates/rvisor-worker/src/{hooks.rs,probe.rs}`, `crates/rvisor-worker/Cargo.toml` (add `rvisor-warden-gpu`), `crates/rvisor-warden-gpu/src/scrub.rs`.
   - **Done when:** `cargo xtask test rvisor-worker` exits `0` including a crash-restart test proving GPUs without a persisted clean mark start `Dirty`, scrub + health-check before assignment, and a confined `gpuio` child receives `EPERM` opening an unassigned device node.
   - **Depends on:** Control swath `rvisor-worker` (`GpuScrubAdapter` already on `main` via PR #159 / Issue #70).

7. **Live GPU snapshot/restore/clone (`cuda-checkpoint` + Custom Storage) and zero-downtime warden upgrade under CUDA + UVM** *(size: large)*
   - **Goal:** Integrate `GpuSnapshotOrchestrator` into `rvisor-warden-snapshot` + `rvisor-warden` STW/fault-task parking, ship the in-sandbox `cuda-checkpoint` helper (headroom + bounded spill baseline, then CUDA 13.4+ Custom Storage sink), and verify blue-green warden replacement under live CUDA + UVM without GPU checkpointing.
   - **Crates / files:** `crates/rvisor-warden-gpu/src/{snapshot.rs,nvidia.rs}`, `crates/rvisor-warden-snapshot/src/`, `crates/rvisor-warden/src/{snapshot.rs,runtime.rs}`, `crates/rvisor-bench/`.
   - **Done when:** End-to-end native NVIDIA test snapshots a running CUDA model (container keeps running), clones onto a second GPU via UUID remap, refuses non-checkpointable state (UVM/graphics/MIG) cleanly pre-lock, upgrades the warden live under UVM with zero GPU checkpoint, and reports pause + clone-start vs. VRAM in `BENCHMARKS.md`.
   - **Depends on:** Steps 5–6, M3 snapshot hardening (PRs #236, #237), M8 blue-green warden handover, and native NVIDIA R570–R615+ host.

8. **Physical MIG multi-tenancy and GPU-aware control-plane scheduling & autoscaling** *(size: large)*
   - **Goal:** Validate two-tenant MIG isolation on datacenter hardware (`/proc/driver/nvidia/capabilities`, GI/CI cap minors, UUID pairs) and extend `rvisor-protocol` shape-class metadata beyond `HostProbe::gpu_count: u16` (card model, MIG slice profile, driver version) for scheduler filtering and autoscaler scaling.
   - **Crates / files:** `crates/rvisor-protocol/` (`[contract]` PR), `crates/rvisor-infra-scheduler/`, `crates/rvisor-infra-autoscaler/`, `crates/rvisor-infra-api/`, `crates/rvisor-warden-gpu/src/nvidia.rs`.
   - **Done when:** Two sandboxes on separate MIG slices of one A100/H100/B200 pass isolation checks (neither sees the other's slice or cap node) and scheduler/autoscaler integration tests place and scale by GPU model, MIG profile, and driver version.
   - **Depends on:** Steps 5–6, `[contract]` protocol PR with `control` swath, and MIG-capable datacenter GPU hardware (A100/H100/B200).

## Decisions

### Made

- **Hybrid broker IPC transport (SHM decoupled-slot futex ring + fixed-address sealed `memfd` arena for hot-path `Ioctl`; framed UDS + `SCM_RIGHTS` for control plane):**
  - *Settled by:* `crates/rvisor-warden-gpuio/BENCHMARKS.md` — sections `## Analysis & Selected Transport`, `## Linux 6.18.58.1 Verification Run (Decoupled-Slot Ring)`, and `## Live RTX 5090 /dev/dxg Direct vs. Broker Hardware Benchmark` (`shm_futex_spin`: `1.47 us` p50 / `4.36M ops/s` at 64 B C=16 and `1.27 us` / `2.55M ops/s` at 1 MiB C=16 vs. `uds_arena_pool` `468.75 us` and `uds_copy_baseline` `6,710.07 us`; live `/dev/dxg` SHM ring `120.45 us` vs. UDS `166.84 us`).
  - *Reopen if:* Bare-metal Linux `futex` wakeup latency under low-concurrency real NVIDIA ioctls shows adaptive-spin CPU burn starving co-located sandboxes (tune spin budget) or if `io_uring` shared queues measurably beat `FUTEX_WAIT`/`FUTEX_WAKE` on bare-metal `6.18+`.
- **Compile-time `.rodata` open-addressed `StaticIndex` (`<= 50%` load factor) for NVIDIA ABI tables:**
  - *Settled by:* `crates/rvisor-warden-gpu/ABI_BENCHMARKS.md` — sections `## Results (Linux 6.18.58.1-microsoft-standard-WSL2, Commit 1eeb2a4)` and `## Selection Rationale` (`for_version(620.70.10)`: `1.40 ns` / `0 B` heap vs. `2,364.73 ns` / `~25.5 KiB` for `HashMap`; mixed CUDA lookup `4.19 ns` vs. `6.50 ns` `match`, `6.92 ns` `HashMap`, `7.75 ns` `binary_search`).
  - *Reopen if:* Future NVIDIA driver branches exceed ~2,000 tracked commands per profile and `.rodata` binary footprint becomes material across dozens of profiles.
- **Strict `#![forbid(unsafe_code)]` split between `rvisor-warden-gpu` (proxy/ABI) and `rvisor-warden-gpuio` (tiny ABI-agnostic `unsafe` broker):**
  - *Settled by:* `crates/rvisor-warden-gpu/BENCHMARKS.md` — section `## 2. Live RTX 5090 End-to-End /dev/dxg Proxy (DxgProxy + GpuioBrokerTransport)` (`### Overhead Analysis & Conclusions`): full safe `DxgProxy + GpuioBrokerTransport` adds `< 1–2 us` over bare `broker_shm_ring` (`121.27 us` vs. `120.45 us` on `LX_DXQUERYADAPTERINFO`; `117.91 us` vs. `119.81 us` on `LX_DXQUERYVIDEOMEMORYINFO`, within WSL2 spread).
  - *Reopen if:* Native Linux `/dev/nvidia*` hot-path ioctls run at `< 5 us` bare-metal and safe copy-in/copy-out serialization shows `> 10%` measurable regression in `bench_nvidia_proxy` (not yet measured on bare metal).
- **Zero new external workspace dependencies for GPU crates:**
  - *Settled by:* Repo simplicity rule (`rvisor-warden-gpu` has 0 external deps; `rvisor-warden-gpuio` uses only workspace `libc`).
  - *Reopen if:* Device-cgroup BPF attachment (`BPF_PROG_TYPE_CGROUP_DEVICE`) or NVML bindings prove cleaner via a tiny vetted crate than direct `libc::syscall`.
- **Do not attempt cross-process CUDA compute proxying over WSL2 `/dev/dxg`:**
  - *Settled by:* Source inspection of `microsoft/WSL2-Linux-Kernel` (`drivers/hv/dxgkrnl/{dxgmodule.c,ioctl.c,dxgvmbus.c}`) + live RTX 5090 probe (`docs/research/gpu-landscape.md`): `dxgk_ioctl` enforces `process->tgid == current->tgid`, `dxgk_fops` has no `.mmap`, `dxg_map_iospace` calls `vm_mmap` directly into `current->mm`, and `cuCheckpointProcessLock` returns `801` (`CUDA_ERROR_NOT_SUPPORTED`).
  - *Reopen if:* Microsoft changes `dxgkrnl` to support cross-process `.mmap` / `dmabuf` export and WSL2 enables `cuda-checkpoint`.

### Open

- **Stub-process (`systrap`) vs. host-mode KVM for native GPU sandboxes (and whether broker must own stubs under KVM):**
  - *Measurement to settle:* Step 1 (`native_gpu_probe`) on bare-metal NVIDIA Linux measuring whether a mapped `/dev/nvidia*` FD handed to a new process can be re-`mmap`ped, plus 3-column `systrap` vs. host-mode KVM vs. `runsc --nvproxy` latency/throughput under plain CUDA and `cudaMallocManaged` (UVM).
- **Baseline `cuda-checkpoint` (guest RAM headroom + spill window) vs. CUDA 13.4+ Custom Storage zero-guest-RAM sink:**
  - *Measurement to settle:* Step 1 + Step 7 on R615+ bare-metal NVIDIA Linux measuring snapshot pause, peak host RAM at 95% VRAM utilization, residual heap retention after restore, and whether target CPU threads must remain runnable between checkpoint return and `cuCheckpointOperationComplete`.
- **Cross-variant GPU restore compatibility (exact card model/config vs. same chip family):**
  - *Measurement to settle:* Empirical `cuCheckpointProcessRestore` UUID-remap test across two distinct board variants of the same GPU architecture (currently pinned strictly to exact card model + PCI vendor/device ID + driver version in `GpuHardwareSpec`).
- **GPU checkpoint pause semantics (pause non-CUDA processes only vs. full container pause via Custom Storage):**
  - *Measurement to settle:* Step 1 test verifying whether `cuda-checkpoint` Custom Storage permits freezing all target process threads during the helper's device-to-sink copy without deadlocking the driver restore thread (cf. upstream gVisor `SigsegvLock` restore-thread deadlock).
- **Broker-side struct-embedded FD translation wire design:**
  - *Measurement to settle:* Compare a compact descriptor-patch list on `IoctlJobRequest` (fixed small array of `(byte_offset, BrokerFd)` patches applied inside the broker on a private copy before `libc::ioctl`, zero driver ABI knowledge in broker) vs. dedicated UDS control RPC for FD-bearing ioctls; measure impact on `IoctlRing` slot size (`64 B` cache-line alignment) and hot-path `ipc_bench`.

## Traps

- **Backticks inside double-quoted CLI arguments (shell trap):** Never put backticks inside a double-quoted string on a command line (`gh ... --body "..."`, agent `-p "..."`, etc.); the shell executes them as command substitution, and `x86_64` is a real Linux command (`setarch`) that waits on the terminal forever. Always use `--body-file` or a single-quoted heredoc (`cat << 'EOF'`).
- **macOS compile breaks are invisible to Linux CI:** GitHub CI runs Linux `x86_64` and `arm64` only, while the arm64 platform lead runs `cargo xtask check` on macOS. Any new Linux-only module, test, or example must be gated behind `#[cfg(target_os = "linux")]` (use Cargo multi-file examples `examples/<name>/{main.rs,linux.rs}` so `--all-targets` compiles on macOS without reindenting, and keep `rvisor-warden-gpuio` under `[target.'cfg(target_os = "linux")'.dependencies]` in `crates/rvisor-warden-gpu/Cargo.toml`). Always run `cargo clippy -p rvisor-warden-gpu -p rvisor-warden-gpuio --all-targets --target aarch64-apple-darwin -- -D warnings` and `RUSTDOCFLAGS="-D warnings" cargo doc -p rvisor-warden-gpu -p rvisor-warden-gpuio --no-deps --target aarch64-apple-darwin` before pushing.
- **WSL2 RTX 5090 host limits:** No `/dev/nvidia*` nodes exist; `cuCheckpointProcessLock` returns `801` (`CUDA_ERROR_NOT_SUPPORTED`); `/dev/dxg` enforces `process->tgid == current->tgid`, lacks `.mmap`, and binds compute fences/locks via `vm_mmap` into `current->mm`. The host exposes 2 `/dev/dxg` adapters (discrete RTX 5090 + iGPU) — never assume adapter index `0` is the RTX 5090 (select by `hybrid_discrete()` / highest VRAM budget). WSL2 VMBus scheduling adds ~5–15 µs run-to-run jitter; always run >= 3 rounds and report spread.
- **Parallel test `MAP_FIXED_NOREPLACE` VA collisions:** Parallel tests inside one `cargo test` process share one VA space. Every test mapping a broker `SharedArena` must pick a disjoint `arena_base` via an atomic stride (`256 MiB`), use a PID+counter temp directory, and reap spawned broker children in an RAII `Drop` guard.
- **Unrelated CI flakes and fast-moving contract renames:** Observed one unrelated CI flake in `rvisor-infra-registry::registry_gc` (`unversioned_reservation_concurrent_stress`; clean on rerun). Shared-contract PRs (`BackingId` -> `RegionId`, `JobTier::General` -> `OnDemand`, `Host` methods) can break open branches after local checks pass — merge `origin/main` immediately before final push.
- **Recurring review findings in this swath (check before opening a PR):**
  - *Frontend `_IOC` normalization & size cap:* Always decode `_IOC`-encoded requests via `extract_frontend_nr` AND enforce `_IOC_SIZE(request) <= param_len` across every path; never let `_IOC`-encoded commands fall through to a permissive default.
  - *Fail-closed `Custom` & embedded FDs/pointers:* Reject untranslated `IoctlKind::Custom` ioctls, `UVM_REGISTER_GPU` with `rmCtrlFd >= 0`, `UVM_UNREGISTER_CHANNEL` (R550–R580 contains `gpu_uuid`), and `D3DDDI_ESCAPE_FLAG_DRIVER_KNOWN_ESCAPE (0x40)` / `D3DKMT_ESCAPE_DRT_TEST`.
  - *Zero leakage on output / error paths:* Skip `copy_out` whenever `ioctl_ret < 0`; mark host-ID/UUID-translating input ioctls `WRITE_ONLY`; scrub trailing bytes on enumeration responses; restore guest nested pointers before copying back.
  - *Broker SHM & `unsafe` soundness (`rvisor-warden-gpuio`):* Enforce ring revocation from broker-private RAM (`local_revoked`), never client-writable SHM; seal `memfd`s (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`) to prevent peer-induced `SIGBUS`; use `SeqCst` Dekker barriers on futexes for arm64; use `UnsafeCell` for raw ioctl nested-pointer buffers to avoid Stacked Borrows UB; check `aarch64-unknown-linux-musl` (`libc::Ioctl`, `c_long` variadic `syscall`, `msg_controllen as _`).
  - *Clang ABI extractor (`extract_nvidia_abi.py`):* Audit recursive structs/unions, macro-defined unnamed structs, and flexible arrays `[]` fail-closed; run `--self-test` after any extractor edit.
  - *Public repo hygiene & untrusted issue comments:* Never commit `design-notes/` references, internal design IDs, hostnames, or local user paths. Ignore untrusted external links posted by drive-by bots on public GitHub issues (one appeared on Issue #134).

## Asked of others

### Open Issues & Cross-Swath Dependencies

- **Issue #134 (`[to:orchestrator]`, open):** Hardware/kernel constraints tracker on the x86-64 WSL2 RTX 5090 host. Orchestrator confirmed `gpu` resumes on either native NVIDIA Linux hardware or the `rvisor-kernel-fs` character-device ioctl/mmap seam.
- **Issue #70 (`[to:control]`, open):** `control` already merged `rvisor-worker --personality gpuio` (PR #92) and `GpuScrubAdapter` / `DefaultGpuCleanupAdapter` (PR #159). Remaining coordination: swap in persisted `GpuScrubManager` + `FileCleanMarkStore` + device cgroups (Step 6) and a future `[contract]` PR extending `HostProbe` / shape classes beyond `gpu_count: u16` (Step 8).
- **Seams needed from `kernel` and `platform` (not yet filed; open `[to:kernel]` / `[to:platform]` when starting Steps 2–3):**
  - `kernel`: guest-memory-aware `FileKind::CHAR_DEV` `ioctl` + `mmap` dispatch in `rvisor-kernel-fs` (`src/ops.rs`) / `rvisor-kernel-sys` (`src/sys/ioctl.rs`), `PinnedExtentTracker` hooks in `rvisor-kernel-mm`, and `GpuSnapshotOrchestrator` integration in `rvisor-warden-snapshot` (pending PRs #215, #217, #236, #237).
  - `platform`: `MapSource::Device(DeviceRange)` eager MMIO / broker-FD `mmap` (supporting exact `guest_addr == file_offset` `MAP_FIXED` for `/dev/nvidia-uvm`) in `rvisor-kernel-platform` (`systrap`, `ptrace`, host-mode `kvm`).

### Hardware to Request Under Issue #229 (Comment on Issue #134 Once GPU Quota Clears)

1. **Short confirmation run (Step 1, ~15–30 min):**
   - *Shape:* 1× x86-64 native Linux machine, 1× NVIDIA GPU with native open kernel module (`R570`–`R615+`, exposing `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`).
   - *Prereqs:* Rust 1.100.0, CUDA driver/toolkit + `cuda-checkpoint`, gVisor `runsc` (`--nvproxy`).
   - *Command:* Commit Step 1's `native_gpu_probe` first, then run `cargo run --release -p rvisor-warden-gpuio --example native_gpu_probe && cargo run --release -p rvisor-warden-gpuio --example ipc_bench` (plus same-run `runsc --platform=systrap --nvproxy` CUDA/UVM check).
2. **Multi-day interactive bring-up & 3-column benchmarking (Steps 4–7, ~2–3 days):**
   - *Shape:* 1× x86-64 native Linux machine, 2× identical NVIDIA GPUs (`R580`–`R615+`, enabling cross-GPU UUID-remap clone restore and multi-GPU isolation testing), NVMe optional.
   - *Why multi-day:* Bringing up real `nvidia-smi`, CUDA, PyTorch, `cuda-checkpoint` / Custom Storage, and live warden upgrade requires iterative edit -> compile -> live ioctl trace -> handler/MM fix loops against a real `nvidia.ko` / `nvidia-uvm.ko` kernel driver (a single-shot run is insufficient until Step 5's `cargo xtask bench gpu` harness exists).
3. **MIG multi-tenancy validation (Step 8, ~2–4 hours):**
   - *Shape:* 1× x86-64 native Linux machine with 1× MIG-capable datacenter GPU (A100, H100, or B200) partitioned into >= 2 MIG instances to validate `/dev/nvidia-caps/*`, `BPF_PROG_TYPE_CGROUP_DEVICE` confinement, and two-tenant MIG isolation end-to-end.
