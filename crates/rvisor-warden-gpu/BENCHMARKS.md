# `rvisor-warden-gpu` Benchmarks

This document consolidates the reproducible benchmarks for `rvisor-warden-gpu`
(`#![forbid(unsafe_code)]`):

1. **NVIDIA ABI Dispatch (`DriverAbi`)** — full competing-design study recorded in
   [ABI_BENCHMARKS.md](ABI_BENCHMARKS.md).
2. **End-to-End Live RTX 5090 `/dev/dxg` Passthrough Proxy (`DxgProxy` + `GpuioBrokerTransport`)** —
   measured below against a real `rvisor-warden-gpuio` broker child process and
   live NVIDIA GeForce RTX 5090 hardware.

---

## 1. NVIDIA ABI Dispatch (`rvisor-warden-gpu::abi`)

- **Source & Full Tables:** [ABI_BENCHMARKS.md](ABI_BENCHMARKS.md)
- **Commit Measured:** `1eeb2a4dc3c2947d1e6e6d4bfecc172dbc2ae487`
- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch`
- **Environment:** AMD Ryzen 9 9950X3D (16C/32T, x86-64, 96 MiB L3), `Linux 6.18.58.1-microsoft-standard-WSL2`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Decision:** Selected compile-time `.rodata` open-addressed `StaticIndex` (Design D) over generated `match` (Design A), sorted-slice `binary_search` (Design B), and `HashMap` (Design C):
  - `DriverAbi::for_version(620.70.10)`: **1.40 ns**, **0 B heap**, 40 B `Copy` handle (vs. 2.36 µs single-pass / 16.83 µs 6-hop replay and ~25.5 KiB heap for `HashMap`).
  - Mixed CUDA workload lookup: **4.19 ns** (`StaticIndex`) vs. 6.50 ns (`match`), 6.92 ns (`HashMap`), 7.75 ns (`binary_search`).

---

## 2. Live RTX 5090 End-to-End `/dev/dxg` Proxy (`DxgProxy` + `GpuioBrokerTransport`)

Measures the complete `#![forbid(unsafe_code)]` passthrough pipeline end-to-end
for every single guest ioctl:

`AtomicGuestMemory::read_bytes` (single TOCTOU-immune copy-in) -> `DxgProxy`
ABI decode, tracked handle ownership check, and nested buffer bounds check ->
`GpuioBrokerTransport` `ArenaLease` allocation + nested `__u64` broker-VA
relocation -> lock-free SHM futex ring -> live `rvisor-warden-gpuio` child
process -> host `/dev/dxg` kernel driver -> broker-VA restoration ->
`AtomicGuestMemory::write_bytes` (sanitized copy-out).

### Environment & Reproduction

- **Commit Measured:** `899c68f2258f6fc47da4a708533d4dcff364d72c`
- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_dxg_proxy`
- **Comparator Command (same commit, same machine, back-to-back):**
  `cargo run --release -p rvisor-warden-gpuio --example dxg_bench`
  (full output in [../rvisor-warden-gpuio/BENCHMARKS.md](../rvisor-warden-gpuio/BENCHMARKS.md))
- **CPU / RAM:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 96 MiB L3), 78 GiB available in VM
- **GPU:** NVIDIA GeForce RTX 5090 (WDDM 3.2, 31,419 MiB local VRAM budget; 2 host adapters present, sandbox strictly isolated to the discrete RTX 5090 LUID)
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC x86_64`
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Safety:** `#![forbid(unsafe_code)]` across the entire `rvisor-warden-gpu` crate and benchmark binary
- **Workload:** 3 repeated rounds × `n = 2,000` warm calls (after `200` warmup calls) for `LX_DXQUERYADAPTERINFO` (`_KMTQAITYPE_ADAPTERTYPE`, 24 B primary struct + 4 B nested user pointer) and `LX_DXQUERYVIDEOMEMORYINFO` (flat 56 B struct).
- **Not verified on this host:** Native bare-metal Linux `/dev/nvidia*` end-to-end ioctls and CUDA checkpoint/restore execution (WSL2 exposes only `/dev/dxg` and `cuCheckpointProcessLock` returns `CUDA_ERROR_NOT_SUPPORTED`), and `aarch64` runtime latency.

### End-to-End Summary & Overhead Breakdown (Median Across 3 Rounds, `n = 2,000` Warm Calls)

| Ioctl | Layer | p50 (µs) | p50 Spread (µs) | p95 (µs) | p99 (µs) | Mean (µs) | Throughput (ops/s) |
|---|---|---:|---:|---:|---:|---:|---:|
| `LX_DXQUERYADAPTERINFO` | Direct `/dev/dxg` `ioctl` (`dxg_bench`) | 67.48 | 65.92..69.32 | 87.12 | 129.51 | 71.64 | 13,932 |
| `LX_DXQUERYADAPTERINFO` | Raw `gpuio` SHM ring (`dxg_bench`) | 120.45 | 119.07..124.50 | 155.07 | 194.73 | 120.73 | 8,276 |
| `LX_DXQUERYADAPTERINFO` | **Full `DxgProxy` + `GpuioBrokerTransport`** | **121.27** | **120.62..122.74** | **153.54** | **198.26** | **122.58** | **8,151** |
| `LX_DXQUERYVIDEOMEMORYINFO` | Direct `/dev/dxg` `ioctl` (`dxg_bench`) | 68.73 | 66.94..68.77 | 82.97 | 118.90 | 70.23 | 14,213 |
| `LX_DXQUERYVIDEOMEMORYINFO` | Raw `gpuio` SHM ring (`dxg_bench`) | 119.81 | 119.40..120.57 | 147.17 | 188.86 | 118.69 | 8,418 |
| `LX_DXQUERYVIDEOMEMORYINFO` | **Full `DxgProxy` + `GpuioBrokerTransport`** | **117.91** | **115.98..121.97** | **150.74** | **196.13** | **119.70** | **8,347** |

### Raw Output (`899c68f2258f6fc47da4a708533d4dcff364d72c`)

```text
=== rvisor-warden-gpu End-to-End DxgProxy + GpuioBrokerTransport Benchmark ===
Target adapter: LUID(0x00000000:0x2dd12e50) type=0x91 wddm=Some(3200) local_vram_budget=31419 MiB (host adapters=2)
Config: n=2000 warm calls/round, warmup=200, rounds=3, safe=#![forbid(unsafe_code)]

--- Round 1/3 (n=2000) ---
Ioctl                      |  min (us) |  p50 (us) |  p95 (us) |  p99 (us) |  max (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |     72.21 |    120.62 |    155.53 |    198.26 |    277.16 |    123.05 |       8119
LX_DXQUERYVIDEOMEMORYINFO  |     78.09 |    117.91 |    150.74 |    195.63 |   1678.27 |    119.70 |       8347

--- Round 2/3 (n=2000) ---
Ioctl                      |  min (us) |  p50 (us) |  p95 (us) |  p99 (us) |  max (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |     66.26 |    122.74 |    149.45 |    199.71 |    467.15 |    122.58 |       8151
LX_DXQUERYVIDEOMEMORYINFO  |     76.77 |    121.97 |    157.84 |    196.29 |    286.85 |    123.33 |       8101

--- Round 3/3 (n=2000) ---
Ioctl                      |  min (us) |  p50 (us) |  p95 (us) |  p99 (us) |  max (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |     73.27 |    121.27 |    153.54 |    194.84 |    334.03 |    122.50 |       8156
LX_DXQUERYVIDEOMEMORYINFO  |     60.35 |    115.98 |    145.32 |    196.13 |    635.99 |    116.31 |       8589

=== Summary (Median across 3 rounds, n=2000 warm calls each) ===
Ioctl                      |  p50 (us) | p50 spread (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |    121.27 | 120.62..122.74  |    153.54 |    198.26 |    122.58 |       8151
LX_DXQUERYVIDEOMEMORYINFO  |    117.91 | 115.98..121.97  |    150.74 |    196.13 |    119.70 |       8347
```

### Overhead Analysis & Conclusions

1. **Zero measurable overhead from the `#![forbid(unsafe_code)]` proxy layer:**
   Comparing `bench_dxg_proxy` against raw `broker_shm_ring` from `dxg_bench`
   measured back-to-back at the same commit (`899c68f`), the full `DxgProxy` +
   `GpuioBrokerTransport` stack (copy-in from `AtomicGuestMemory`, handle table
   lookup, `ArenaLease` allocation/deallocation, nested `__u64` pointer
   relocation, broker-VA restoration, and copy-out) adds **~0.8 µs** on
   `LX_DXQUERYADAPTERINFO` (`121.27 µs` vs. `120.45 µs`) and sits inside the
   WSL2 scheduling spread on `LX_DXQUERYVIDEOMEMORYINFO` (`117.91 µs` vs.
   `119.81 µs`, spread `115.98..121.97 µs`).
2. **Latency budget is dominated by kernel driver + cross-process wakeup, not safe Rust validation:**
   On this WSL2 RTX 5090 host, total end-to-end p50 latency (~118–121 µs) splits
   into ~67–69 µs for the underlying `/dev/dxg` VMBus ioctl, ~51–53 µs for the
   two-way cross-process `FUTEX_WAIT`/`FUTEX_WAKE` broker hop under WSL2
   virtualization, and `< 2 µs` for the entire `#![forbid(unsafe_code)]` proxy,
   arena lease, and nested-pointer translation layer.
3. **Architecture validated on real GPU hardware:** Keeping `rvisor-warden-gpu`
   100% safe (`#![forbid(unsafe_code)]`) while delegating raw OS descriptors,
   fixed-address `SharedArena`, and SHM futex ring I/O to `rvisor-warden-gpuio`
   imposes negligible runtime cost while enabling live zero-downtime warden
   upgrades without dropping active GPU handles.

## Pending: native NVIDIA confirmation probe

Nothing in this section has run on an NVIDIA Linux host yet; no number below comes from one.
The probe is committed so one short rental answers the questions the GPU design rests on.

### What it answers

One command, `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh`, builds and runs every
step with a timeout and prints one raw report. Steps are independent: each prints its exit
status, `errno`, NV status or `CUresult`, and a failing or hanging step never stops the next.
The Rust probes run as separate processes (`native_gpu_probe --only env|q2|q3-sysmem|
q3-vidmem|q4-flags0|q4-mps`), each under its own timeout, so a hang or a fault in one
loses only that one.

| Report section | Question | Code |
|---|---|---|
| `q1` | `cudaMallocManaged` + kernel launch natively and under `runsc --nvproxy` on `systrap`, `ptrace`, `kvm` (if `/dev/kvm`): exit status and wall time, 3 runs each (timed without runsc debug logging; after a failure the platform's remaining runs are skipped and one `--debug` rerun prints a log excerpt) | `tools/native_gpu_probe/cuda_uvm.cu`; `runsc` gets an OCI bundle over the read-only host root with the `/dev/nvidia*` nodes listed as devices |
| `q2` | p50/p95/p99 of a real RM control (`NV0000_CTRL_CMD_SYSTEM_GET_FEATURES`, 4 B, and `..._GET_BUILD_VERSION_V2`) issued directly vs. through the `rvisor-warden-gpuio` broker (SHM ring and UDS), same run, 3 rounds x 2,000 calls, plus `FIONREAD` on a pipe as the transport-only baseline | `rvisor-warden-gpuio` example `native_gpu_probe` |
| `q3` | `NV_ESC_RM_MAP_MEMORY` on a 2 MiB `NV01_MEMORY_SYSTEM` (mapping fd `/dev/nvidiactl`) and `NV01_MEMORY_LOCAL_USER` (mapping fd `/dev/nvidia#`) object, then `mmap` in the issuing process and in a second process that got the fd over `SCM_RIGHTS`; bytes written on each side checked on the other. Run with the ioctls issued in-process and through the broker (`map_transient` in the broker, `export_fd` to the mapper; as the broker's own mapping is not readable from the probe, a third process maps the same fd and checks the second's bytes). A failed mmap or bytes that do not cross make the `RESULT` line an error | same example |
| `q4` | `UVM_INITIALIZE` (flags `0` and `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE`) and `UVM_MM_INITIALIZE` in the issuer, `mmap(addr == offset)` of the UVM fd in a second process, `UVM_VALIDATE_VA_RANGE` from both sides; in-process and through the broker | same example |
| `q5` | `cuda-checkpoint --toggle` and `--action lock/checkpoint/restore/unlock` timings on a child holding 1 GiB; driver API (`cuCheckpointProcessLock/Checkpoint/Restore/Unlock`, `GetRestoreThreadId`) result codes and timings at 256 MiB and 2 GiB; refusal with managed memory present; `cuCheckpointOperationComplete` presence (dlsym); Custom Storage checkpoint+restore with and without the target frozen (`SIGSTOP`) during the copies, each copy under a 30 s watchdog | `tools/native_gpu_probe/ckpt.c` |
| `q6` | kernel, CPU, driver (`/proc/driver/nvidia/version`), GPU model, MIG mode, `nvidia-smi -q` head (serial, UUID, PDI, board id and PCI bus/device/domain lines redacted; the probe prints PCI vendor/device ids, never the bus address), toolkit, `runsc` and its supported drivers, the ABI profile selected | script + example |

The example selects struct layouts from `rvisor-warden-gpu::abi` by the running driver
version: an exact version-tree match; else the newest profile of the same driver branch
("same-branch fallback"); else, for R570 and newer, the nearest older profile
("unqualified, nearest-lower fallback": every layout and control size the probe uses is
identical from 570.133.07 through 620.70.10); else it fails closed with the reason and
skips the RM/UVM probes. `--abi-profile <tree version>` overrides the choice.
The RM sequences follow what gVisor's nvproxy forwards and tinygrad's NV backend issues.
The Custom Storage test is compiled only against CUDA 13.4+ headers; with older headers the
script rebuilds without it and the report says so.

### Rental request

- **Shape:** 1x x86-64 Linux host with 1x NVIDIA GPU (Turing or newer) on the native
  driver: bare metal, or a VM with full GPU passthrough (not vGPU, not WSL). MIG off. Bare
  metal preferred so `/dev/kvm` exists for the `runsc --platform=kvm` row. 8+ GiB host RAM
  above the GPU's VRAM size is plenty.
- **Driver:** NVIDIA open kernel module (`/proc/driver/nvidia/version` says "Open Kernel
  Module"), `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm` present. Preferred
  `615.78.08` (an exact qualified profile here, on `runsc`'s supported list, and R615 has
  Custom Storage); acceptable: any R570-or-newer driver on `runsc nvproxy
  list-supported-drivers` (for example `580.105.08` or `590.48.01`; below R615 the Custom
  Storage rows report "absent").
- **Install:** CUDA toolkit matching the driver (`nvcc`, `cuda.h`; 13.4+ for Custom
  Storage), `cuda-checkpoint` on `PATH` (NVIDIA/cuda-checkpoint `bin/x86_64_Linux`), a
  recent gVisor `runsc` release on `PATH`, `rustup` (the repo pins the toolchain), `gcc`,
  `git`; root or passwordless `sudo` (only `runsc` needs it). Docker and
  nvidia-container-toolkit are not needed.
- **Command, from a clean checkout:**
  `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh 2>&1 | tee native_gpu_probe.txt`
- **Duration:** expected about 10 minutes for the script (release build of the gpuio
  examples, the probes, 9 `runsc` runs, the checkpoint steps, `ipc_bench`); this is an
  estimate, not measured on such a host. Worst case is bounded: `PROBE_BUDGET_S` (default
  1800 s) caps the whole run, each step's timeout is cut to what is left, and steps past it
  are reported as skipped, so the script ends within about 30 minutes plus a 10 s kill grace.
  The steps run most-important first (environment, Rust probes q2-q4, q1, q5, `ipc_bench`).
  With installs, ask for a 45-minute rental.

Commit `native_gpu_probe.txt` here as raw output with the commit it ran at, after checking
it for anything host-identifying.

### Verified without a GPU

Here (x86-64, WSL2 Linux 6.18, no `/dev/nvidia*`):
`crates/rvisor-warden-gpu/tools/native_gpu_probe.sh --self-test` exits `0`. It runs the
example's `--self-test` (argument parsing, ABI version policy, ioctl encodings, latency
statistics, the broker hop against a pipe, the issuer ioctl path with a nested pointer via
`SIOCGIFCONF`, `SCM_RIGHTS` + `mmap` of a `memfd` in-process and through the broker), the
no-GPU path ("no NVIDIA device nodes", exit `0`), `cuda_uvm` natively over `/dev/dxg`,
`ckpt` (where `cuCheckpointProcessLock` returns `801`), and a `runsc` bundle smoke run of
a copy of `true` placed in the script's work directory on `systrap`, `ptrace` and `kvm`
without `--nvproxy` (this fails with `permission denied` if the work directory is not
world-readable, which is how the q1 runs would fail). None of that exercises
`/dev/nvidia*`, so the RM, UVM, `runsc --nvproxy` and checkpoint rows remain unverified.
