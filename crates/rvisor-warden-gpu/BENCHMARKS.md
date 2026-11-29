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

## Native NVIDIA ioctl trace and offline proxy audit

Interim record (the script is still moving; this section is replaced by the final run).

Command, one from a clean checkout: `NVIDIA_USERSPACE_ROOT=<dir> crates/rvisor-warden-gpu/tools/native_gpu_trace.sh`
(`NVIDIA_USERSPACE_ROOT` only because this machine's installed userspace does not match
its loaded module). Commit `cfa586f`, release profile, rustc 1.100.0. Machine: KVM virtual
machine, 15 vCPUs, 47 GiB RAM, one GeForce RTX 5090 (32 GiB) passed through, Ubuntu 22.04.5,
kernel 6.8.0-59, NVIDIA open kernel module 580.95.05 with the matching 580.95.05 userspace,
CUDA toolkit 13.0. Exit status 0. The proxy audited is `NvidiaProxy` as of `origin/main`
at `d4f58dd`. Raw output:

```text
######## native_gpu_trace.sh ########
date_utc: 2026-11-29T20:01:09Z
commit: cfa586f9b75f78c582fc867e5f35a4c2525466f3
mode: trace
kernel: Linux 6.8.0-59-generic x86_64
PRETTY_NAME="Ubuntu 22.04.5 LTS"
rustc 1.100.0 (0ef1bc386 2026-11-09)
cc (Ubuntu 11.4.0-1ubuntu1~22.04.3) 11.4.0
strace -- version 5.16

######## driver and userspace ########
loaded module: 580.95.05
/dev/nvidia-uvm
/dev/nvidia-uvm-tools
/dev/nvidia0
/dev/nvidiactl
installed userspace: 580.178.04
userspace used: 580.95.05 (unpacked under $NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)
Cuda compilation tools, release 13.0, V13.0.88
Build cuda_13.0.r13.0/compiler.36424714_0

######## build ########
--- cargo build nv_trace_audit
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpu --example nv_trace_audit
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:50:1
   |
50 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: unused workspace dependency `rvisor-warden-guestfs`
  --> Cargo.toml:36:1
   |
36 | rvisor-warden-guestfs = { path = "crates/rvisor-warden-guestfs" }
   | ^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-guestfs`
--- cargo build nv_trace_audit: exit=0 wall_ms=1088
driver version for layouts: 580.95.05
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $BIN/nv_trace_audit 580.95.05 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=1
--- cc nvtrace.c
$ cc -O2 -Wall -Wextra -fPIC -shared -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=151
--- nvcc cuda_plain.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=415
--- nvcc cuda_uvm.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=360

######## record ########
--- record nvidia-smi
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi
--- record nvidia-smi: exit=0 wall_ms=1257
program output: 20 lines (kept in $TRACE_DIR/nvidia-smi.out)
cross-check nvidia-smi: recorder ioctls=95; strace ioctls on the recorded nodes=95 (all ioctls=95); missed by the recorder=0
raw trace: 209548 bytes, sha256 ea8a27312ee6cc5946fd12a63caaaa73a6a735b37e8b946c90e36bfe28abf0f6
--- record nvidia-smi-q
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-q.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi-q.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi-q.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi -q
--- record nvidia-smi-q: exit=0 wall_ms=1362
program output: 243 lines (kept in $TRACE_DIR/nvidia-smi-q.out)
cross-check nvidia-smi-q: recorder ioctls=178; strace ioctls on the recorded nodes=178 (all ioctls=178); missed by the recorder=0
raw trace: 1043586 bytes, sha256 4d709939e4874259e73f5f98d67c29a12621ad6ec441f59edafbbce8782327a5
--- record nvidia-smi-csv
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-csv.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi-csv.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi-csv.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi --query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu --format=csv
--- record nvidia-smi-csv: exit=0 wall_ms=1238
program output: 2 lines (kept in $TRACE_DIR/nvidia-smi-csv.out)
cross-check nvidia-smi-csv: recorder ioctls=55; strace ioctls on the recorded nodes=55 (all ioctls=55); missed by the recorder=0
raw trace: 56617 bytes, sha256 9abb290efb1cb0a04a9031bc7d142e0dd03e068e2753c75fd47e510062131777
--- record cuda_plain
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_plain.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/cuda_plain.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/cuda_plain.trace LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_plain
--- record cuda_plain: exit=0 wall_ms=1436
program output: 1 lines (kept in $TRACE_DIR/cuda_plain.out)
cuda_plain: OK n=4194304 mismatches=0
cross-check cuda_plain: recorder ioctls=414; strace ioctls on the recorded nodes=414 (all ioctls=414); missed by the recorder=0
raw trace: 1421432 bytes, sha256 c5b1a52c390fccb63260c982dd0b987e1808763567619bfc869d2c80f9f504c8
--- record cuda_uvm
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_uvm.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/cuda_uvm.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/cuda_uvm.trace LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_uvm
--- record cuda_uvm: exit=0 wall_ms=1442
program output: 1 lines (kept in $TRACE_DIR/cuda_uvm.out)
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
cross-check cuda_uvm: recorder ioctls=416; strace ioctls on the recorded nodes=416 (all ioctls=416); missed by the recorder=0
raw trace: 1384489 bytes, sha256 632662b61cc0f5c502a516b285e38755a45062cc0de5a80c8321e19b114d8210

######## audit ########
--- nv_trace_audit
$ $BIN/nv_trace_audit --driver 580.95.05 --label nvidia-smi $TRACE_DIR/nvidia-smi.trace --label nvidia-smi-q $TRACE_DIR/nvidia-smi-q.trace --label nvidia-smi-csv $TRACE_DIR/nvidia-smi-csv.trace --label cuda_plain $TRACE_DIR/cuda_plain.trace --label cuda_uvm $TRACE_DIR/cuda_uvm.trace
==== nv_trace_audit: nvidia-smi ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=116 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 9 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED before the driver: DeviceNotAssigned (a native trace carries host ids) x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 95 (nvidia-uvm=3 nvidia0=4 nvidiactl=88)
ioctl size source: _IOC_SIZE=92 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=55 handled=40
worklist (59 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   25. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=5 size=32 params=564 => handled x5
   26. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   27. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   28. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=16 => DENIED (no handler, id 0x20801802) x1
   29. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   30. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   31. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   32. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   33. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   34. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   35. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x73) x1
   36. RM_CONTROL 0x00730102 [not in ABI table] n=2 size=32 params=12 => DENIED (no handler, id 0x730102) x2
   37. RM_CONTROL 0x0073010c [not in ABI table] n=8 size=32 params=16 => DENIED (no handler, id 0x73010c) x8
   38. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   39. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   40. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   42. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   43. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   44. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   45. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   46. RM_CONTROL 0x00de0001 [not in ABI table] n=3 size=32 params=8 => DENIED (no handler, id 0xde0001) x3
   47. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   48. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   49. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=1 size=32 params=1028 => handled x1
   50. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   51. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   52. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   53. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   54. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
   55. RM_ALLOC class 0x208f [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x208f) x1
   56. RM_CONTROL 0x208f1105 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x208f1105) x1
   57. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   58. NV_ESC_RM_FREE (0x29) [custom RmFree] n=5 size=16 => handled x5
   59. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [9..10)[14..17)[18..19)[20..21)[27..28)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-q ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=199 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 9 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED before the driver: DeviceNotAssigned (a native trace carries host ids) x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 178 (nvidia-uvm=4 nvidia0=4 nvidiactl=170)
ioctl size source: _IOC_SIZE=174 guessed=1 layout_table=3; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=121 handled=57
worklist (105 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=5 size=32 params=40 => DENIED (no handler, id 0x202) x5
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   25. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   26. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=9 size=32 params=564 => handled x9
   27. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   28. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   29. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   30. RM_CONTROL 0x20810108 [not in ABI table] n=2 size=32 params=992 => DENIED (no handler, id 0x20810108) x2
   31. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   32. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=3 size=32 params=16 => DENIED (no handler, id 0x20801802) x3
   33. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   34. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x73) x1
   35. RM_CONTROL 0x00730107 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x730107) x1
   36. RM_CONTROL 0x00730108 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x730108) x1
   37. RM_CONTROL 0x00730102 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x730102) x1
   38. RM_CONTROL 0x0073010c [not in ABI table] n=4 size=32 params=16 => DENIED (no handler, id 0x73010c) x4
   39. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   41. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   42. RM_CONTROL 0x00000b02 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0xb02) x1
   43. RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] n=3 size=32 params=136 => handled x3
   44. RM_CONTROL 0x20800802 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x20800802) x1
   45. RM_CONTROL 0x208001a4 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x208001a4) x1
   46. RM_CONTROL 0x20803083 [not in ABI table] n=1 size=32 params=39 => DENIED (no handler, id 0x20803083) x1
   47. RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] n=1 size=32 params=16 => handled x1
   48. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   49. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   50. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   51. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   52. RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] n=1 size=48 params=0 => DENIED (no handler, id 0x90e7) x1
   53. RM_CONTROL 0x90e70113 [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x90e70113) x1
   54. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   55. RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] n=1 size=32 params=4 => handled x1
   56. RM_CONTROL 0x20803601 [not in ABI table] n=1 size=32 params=72 => DENIED (no handler, id 0x20803601) x1
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   59. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   60. RM_CONTROL 0x00de0001 [not in ABI table] n=6 size=32 params=8 => DENIED (no handler, id 0xde0001) x6
   61. RM_CONTROL 0x20801813 [not in ABI table] n=2 size=32 params=76 => DENIED (no handler, id 0x20801813) x2
   62. RM_CONTROL 0x20801819 [not in ABI table] n=4 size=32 params=32 => DENIED (no handler, id 0x20801819) x4
   63. RM_CONTROL 0x20801829 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x20801829) x1
   64. RM_CONTROL 0x20801830 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x20801830) x1
   65. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   66. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   67. RM_CONTROL 0x2080a080 [not in ABI table] n=2 size=32 params=52 => DENIED (no handler, id 0x2080a080) x2
   68. RM_CONTROL 0x20808546 [not in ABI table] n=17 size=32 params=24 native_errno=0 native_status_nonzero=15 => DENIED (no handler, id 0x20808546) x17
   69. RM_CONTROL 0x20808542 [not in ABI table] n=1 size=32 params=504 => DENIED (no handler, id 0x20808542) x1
   70. RM_CONTROL 0x20809038 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20809038) x1
   71. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=3 size=32 params=1028 => handled x3
   72. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   73. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   74. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   75. RM_CONTROL 0x2080016d [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x2080016d) x1
   76. RM_CONTROL 0x2080017b [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x2080017b) x1
   77. RM_CONTROL 0x20801355 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x20801355) x1
   78. RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] n=1 size=32 params=4 => handled x1
   79. RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] n=1 size=32 params=40 => handled x1
   80. RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => handled x1
   81. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   82. RM_CONTROL 0x20803404 [not in ABI table] n=1 size=32 params=2 => DENIED (no handler, id 0x20803404) x1
   83. RM_CONTROL 0x20801322 [not in ABI table] n=1 size=32 params=2056 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801322) x1
   84. RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] n=1 size=32 params=6152 native_errno=0 native_status_nonzero=1 => handled x1
   85. RM_CONTROL 0x2080852a [not in ABI table] n=3 size=32 params=1784 => DENIED (no handler, id 0x2080852a) x3
   86. RM_CONTROL 0x2080852b [not in ABI table] n=1 size=32 params=2836 => DENIED (no handler, id 0x2080852b) x1
   87. RM_CONTROL 0x2080852c [not in ABI table] n=2 size=32 params=1440 => DENIED (no handler, id 0x2080852c) x2
   88. RM_CONTROL 0x20808536 [not in ABI table] n=1 size=32 params=1812 => DENIED (no handler, id 0x20808536) x1
   89. RM_CONTROL 0x2080853a [not in ABI table] n=1 size=32 params=1456 => DENIED (no handler, id 0x2080853a) x1
   90. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   91. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   92. RM_CONTROL 0x2080a63c [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a63c) x1
   93. RM_CONTROL 0x2080a0f2 [not in ABI table] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a0f2) x1
   94. RM_CONTROL 0x2080a084 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x2080a084) x1
   95. RM_CONTROL 0x2080a06e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x2080a06e) x1
   96. RM_CONTROL 0x2080a0a7 [not in ABI table] n=1 size=32 params=14988 => DENIED (no handler, id 0x2080a0a7) x1
   97. RM_CONTROL 0x2080a060 [not in ABI table] n=1 size=32 params=28 => DENIED (no handler, id 0x2080a060) x1
   98. RM_CONTROL 0x20809019 [not in ABI table] n=1 size=32 params=10800 => DENIED (no handler, id 0x20809019) x1
   99. RM_CONTROL 0x2080a0a8 [not in ABI table] n=4 size=32 params=19724 => DENIED (no handler, id 0x2080a0a8) x4
  100. RM_CONTROL 0x2080a0a4 [not in ABI table] n=1 size=32 params=67396 => DENIED (no handler, id 0x2080a0a4) x1
  101. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
  102. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
  103. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
  104. NV_ESC_RM_FREE (0x29) [custom RmFree] n=4 size=16 => handled x4
  105. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [9..10)[14..17)[18..19)[20..21)[27..28)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-csv ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=76 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 7 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED before the driver: DeviceNotAssigned (a native trace carries host ids) x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 55 (nvidia-uvm=3 nvidia0=4 nvidiactl=48)
ioctl size source: _IOC_SIZE=52 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=32 handled=23
worklist (42 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   25. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   26. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=2 size=32 params=1028 => handled x2
   28. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   29. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   30. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   31. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   32. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   33. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   35. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   36. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   37. RM_CONTROL 0x00de0001 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0xde0001) x1
   38. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   39. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   40. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   41. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => handled x3
   42. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [9..10)[14..17)[18..19)[20..21)[27..28)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: cuda_plain ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=526 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 97 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 414 (nvidia-uvm=90 nvidia0=30 nvidiactl=294)
ioctl size source: _IOC_SIZE=324 layout_table=90; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=249 REJECTED=1 handled=164
worklist (102 distinct requests, first-seen order):
    1. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=2 size=8 => handled x2
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    4. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    5. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] x1; handled x2
    6. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    7. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    8. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   12. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   13. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   16. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   17. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   18. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   19. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   20. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   21. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   22. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   23. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   24. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   25. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   26. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   30. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   33. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   35. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   36. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   37. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   38. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   39. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   40. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   42. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   43. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   44. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   45. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   46. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   47. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   48. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   49. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   50. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   51. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   52. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   53. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   56. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   59. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   60. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   61. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   62. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   63. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   64. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   65. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   66. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   67. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   68. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   69. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   70. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   71. UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] n=1 size=24 => DENIED (capability 0x8 not granted) x1
   72. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   73. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   74. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   75. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   76. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   77. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=18 size=48 params=0 => DENIED (no handler, id 0x40) x18
   78. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=28 size=24 => DENIED (no handler, id 0x49) x28
   79. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=28 size=9264 => DENIED (no handler, id 0x21) x28
   80. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   81. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   82. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   83. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   84. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   85. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   86. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   87. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   88. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   89. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   90. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   91. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   92. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   93. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   94. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=1 size=24 => handled x1
   95. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   96. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   97. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   98. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   99. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  100. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  101. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  102. UVM 0x22 UVM_FREE [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [9..10)[14..17)[18..19)[20..21)[27..28)[35..36)[45..46)[52..53) of 2304 B x2
  RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent]: nested [16..20) of 24 B x7
mmap on device nodes:
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): other descriptor ready x3
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): timed out x1
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x5
==== nv_trace_audit: cuda_uvm ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=530 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 96 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 416 (nvidia-uvm=94 nvidia0=30 nvidiactl=292)
ioctl size source: _IOC_SIZE=322 layout_table=94; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=249 REJECTED=1 handled=166
worklist (105 distinct requests, first-seen order):
    1. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=2 size=8 => handled x2
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    4. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    5. NV_ESC_RM_FREE (0x29) [custom RmFree] n=2 size=16 => REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] x1; handled x1
    6. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    7. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    8. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   12. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   13. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   16. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   17. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   18. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   19. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   20. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   21. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   22. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   23. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   24. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   25. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   26. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   30. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   33. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   35. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   36. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   37. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   38. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   39. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   40. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   42. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   43. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   44. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   45. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   46. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   47. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   48. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   49. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   50. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   51. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   52. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   53. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   56. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   59. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   60. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   61. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   62. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   63. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   64. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   65. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   66. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   67. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   68. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   69. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   70. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   71. UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] n=1 size=24 => DENIED (capability 0x8 not granted) x1
   72. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   73. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   74. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   75. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   76. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   77. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=17 size=48 params=0 => DENIED (no handler, id 0x40) x17
   78. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=27 size=24 => DENIED (no handler, id 0x49) x27
   79. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=27 size=9264 => DENIED (no handler, id 0x21) x27
   80. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   81. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   82. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   83. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   84. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   85. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   86. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   87. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   88. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   89. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   90. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   91. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   92. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   93. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   94. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=2 size=24 => handled x2
   95. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   96. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   97. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   98. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   99. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  100. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  101. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  102. UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] n=2 size=24 => handled x2
  103. UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] n=1 size=32 => DENIED (no handler, id 0x1f) x1
  104. UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] n=2 size=40 => DENIED (no handler, id 0x2f) x2
  105. UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [9..10)[14..17)[18..19)[20..21)[27..28)[35..36)[45..46)[52..53) of 2304 B x2
  RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent]: nested [16..20) of 24 B x7
mmap on device nodes:
  nvidia-uvm len=16777216 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): other descriptor ready x3
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): timed out x1
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x5
==== worklist over 5 trace(s): 178 distinct calls, first-seen order ====
| # | call | n: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm | block B | params B | proxy |
|---|---|---|---|---|---|
| 1 | NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] | 1 / 1 / 1 / - / - | 72 |  | handled |
| 2 | NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] | 1 / 1 / 1 / 2 / 2 | 8 |  | handled |
| 3 | NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] | 1 / 1 / 1 / 2 / 2 | 2304 |  | handled |
| 4 | RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] | 1 / 1 / 1 / 2 / 2 | 48 | 0 | DENIED (no handler, id 0x0) |
| 5 | RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] | 2 / 2 / 2 / 1 / 1 | 32 | 384 | DENIED (no handler, id 0x214) |
| 6 | RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] | 1 / 1 / 1 / - / - | 32 | 12 | DENIED (no handler, id 0x21b) |
| 7 | RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] | 1 / 1 / 1 / - / - | 32 | 12 | DENIED (no handler, id 0x279) |
| 8 | RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] | 1 / 1 / 1 / - / - | 32 | 4 | DENIED (no handler, id 0x289) |
| 9 | NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] | 1 / 1 / 1 / - / - | 8 |  | handled |
| 10 | RM_ALLOC class 0xc639 [not in ABI table] | 1 / 1 / 1 / - / - | 48 | 0 | DENIED (no handler, id 0xc639) |
| 11 | RM_ALLOC class 0xc640 [not in ABI table] | 1 / 1 / 1 / - / - | 48 | 0 | DENIED (no handler, id 0xc640) |
| 12 | UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] | 1 / 1 / 1 / 1 / 1 | 16 |  | handled |
| 13 | UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] | 1 / 1 / 1 / 1 / 1 | 8 |  | handled |
| 14 | RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] | 1 / 1 / 1 / 1 / 1 | 32 | 132 | DENIED (no handler, id 0x215) |
| 15 | RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] | 4 / 5 / 4 / 3 / 3 | 32 | 40 | DENIED (no handler, id 0x202) |
| 16 | RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] | 2 / 2 / 2 / 2 / 2 | 32 | 128 | DENIED (no handler, id 0x201) |
| 17 | NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] | 2 / 2 / 2 / 10 / 10 | 4 |  | handled |
| 18 | NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] | 1 / 1 / 1 / 1 / 1 | 560 |  | DENIED (no handler, id 0xc23046d7) |
| 19 | RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] | 1 / 1 / 1 / 1 / 1 | 48 | 0 | DENIED (no handler, id 0x80) |
| 20 | RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] | 1 / 1 / 1 / 1 / 1 | 32 | 8 | handled |
| 21 | RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] | 1 / 1 / 1 / 1 / 1 | 48 | 0 | DENIED (no handler, id 0x2080) |
| 22 | RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] | 2 / 2 / 2 / - / - | 32 | 264 | handled |
| 23 | RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 | 32 | 16 | handled |
| 24 | RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] | 1 / 2 / 1 / 2 / 2 | 32 | 268 | DENIED (no handler, id 0x2080014a) |
| 25 | RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] | 5 / 9 / 1 / 1 / 1 | 32 | 564 | handled |
| 26 | RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] | 1 / 1 / 1 / 1 / 1 | 32 | 40 | DENIED (no handler, id 0x101) |
| 27 | RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] | 1 / 1 / 1 / 2 / 2 | 32 | 132 | handled |
| 28 | RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] | 1 / 3 / - / - / - | 32 | 16 | DENIED (no handler, id 0x20801802) |
| 29 | RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 | 32 | 16 | handled |
| 30 | RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] | 1 / 1 / - / - / - | 32 | 4 | handled |
| 31 | RM_CONTROL 0x0080028e [not in ABI table] | 1 / 1 / 1 / - / - | 32 | 1 | DENIED (no handler, id 0x80028e) |
| 32 | RM_CONTROL 0x00800294 [not in ABI table] | 1 / 1 / 1 / - / - | 32 | 4 | DENIED (no handler, id 0x800294) |
| 33 | RM_ALLOC class 0x2081 [not in ABI table] | 1 / 1 / 1 / 1 / 1 | 48 | 0 | DENIED (no handler, id 0x2081) |
| 34 | RM_CONTROL 0x20810108 [not in ABI table] | 1 / 2 / 1 / 1 / 1 | 32 | 992 | DENIED (no handler, id 0x20810108) |
| 35 | RM_ALLOC class 0x0073 [not in ABI table] | 1 / 1 / - / - / - | 48 | 0 | DENIED (no handler, id 0x73) |
| 36 | RM_CONTROL 0x00730102 [not in ABI table] | 2 / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x730102) |
| 37 | RM_CONTROL 0x0073010c [not in ABI table] | 8 / 4 / - / - / - | 32 | 16 | DENIED (no handler, id 0x73010c) |
| 38 | RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] | 6 / 6 / - / - / - | 32 | 5 | handled |
| 39 | RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] | 1 / 1 / - / - / - | 32 | 0 | handled |
| 40 | RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] | 1 / 1 / - / - / - | 32 | 4 | handled |
| 41 | RM_CONTROL 0x2080852e [not in ABI table] | 1 / 1 / - / - / - | 32 | 528 | DENIED (no handler, id 0x2080852e) |
| 42 | RM_CONTROL 0x2080852f [not in ABI table] | 1 / 1 / - / - / - | 32 | 776 | DENIED (no handler, id 0x2080852f) |
| 43 | RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] | 1 / 1 / 1 / 1 / 1 | 48 | 0 | DENIED (no handler, id 0xde) |
| 44 | RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] | 1 / 1 / 1 / 26 / 26 | 32 | 12 | handled |
| 45 | NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] | 1 / 1 / 1 / 26 / 26 | 56 |  | handled |
| 46 | RM_CONTROL 0x00de0001 [not in ABI table] | 3 / 6 / 1 / - / - | 32 | 8 | DENIED (no handler, id 0xde0001) |
| 47 | RM_CONTROL 0x2080a618 [not in ABI table] | 1 / 1 / - / - / - | 32 | 8620 | DENIED (no handler, id 0x2080a618) |
| 48 | RM_CONTROL 0x2080a612 [not in ABI table] | 1 / 1 / - / - / - | 32 | 11680 | DENIED (no handler, id 0x2080a612) |
| 49 | RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] | 1 / 3 / 2 / 5 / 5 | 32 | 1028 | handled |
| 50 | RM_CONTROL 0x20809009 [not in ABI table] | 1 / 1 / 1 / - / - | 32 | 8 | DENIED (no handler, id 0x20809009) |
| 51 | RM_CONTROL 0x20809064 [not in ABI table] | 4 / 4 / 4 / - / - | 32 | 520 | DENIED (no handler, id 0x20809064) |
| 52 | RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] | 1 / 1 / - / 1 / 1 | 32 | 4 | handled |
| 53 | RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] | 2 / 2 / - / 1 / 1 | 32 | 804 | handled |
| 54 | RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] | 3 / 3 / - / - / - | 32 | 3812 | DENIED (no handler, id 0x2080018d) |
| 55 | RM_ALLOC class 0x208f [not in ABI table] | 1 / - / - / - / - | 48 | 0 | DENIED (no handler, id 0x208f) |
| 56 | RM_CONTROL 0x208f1105 [not in ABI table] | 1 / - / - / - / - | 32 | 8 | DENIED (no handler, id 0x208f1105) |
| 57 | UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] | 1 / 1 / 1 / - / - | 1024 |  | handled |
| 58 | NV_ESC_RM_FREE (0x29) [custom RmFree] | 5 / 4 / 3 / 3 / 2 | 16 |  | handled; REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] |
| 59 | RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] | 1 / 1 / 1 / - / - | 32 | 128 | DENIED (no handler, id 0x216) |
| 60 | RM_CONTROL 0x00730107 [not in ABI table] | - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x730107) |
| 61 | RM_CONTROL 0x00730108 [not in ABI table] | - / 1 / - / - / - | 32 | 16 | DENIED (no handler, id 0x730108) |
| 62 | RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] | - / 1 / - / 1 / 1 | 32 | 32 | DENIED (no handler, id 0x205) |
| 63 | UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] | - / 1 / - / 1 / 1 | 8 |  | handled |
| 64 | RM_CONTROL 0x00000b02 [not in ABI table] | - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0xb02) |
| 65 | RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] | - / 3 / - / - / - | 32 | 136 | handled |
| 66 | RM_CONTROL 0x20800802 [not in ABI table] | - / 1 / - / - / - | 32 | 16 | DENIED (no handler, id 0x20800802) |
| 67 | RM_CONTROL 0x208001a4 [not in ABI table] | - / 1 / - / - / - | 32 | 16 | DENIED (no handler, id 0x208001a4) |
| 68 | RM_CONTROL 0x20803083 [not in ABI table] | - / 1 / - / - / - | 32 | 39 | DENIED (no handler, id 0x20803083) |
| 69 | RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] | - / 1 / - / - / - | 32 | 16 | handled |
| 70 | RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] | - / 1 / - / - / - | 48 | 0 | DENIED (no handler, id 0x90e7) |
| 71 | RM_CONTROL 0x90e70113 [not in ABI table] | - / 1 / - / - / - | 32 | 16 | DENIED (no handler, id 0x90e70113) |
| 72 | RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] | - / 1 / - / 1 / 1 | 32 | 28 | handled |
| 73 | RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] | - / 1 / - / - / - | 32 | 4 | handled |
| 74 | RM_CONTROL 0x20803601 [not in ABI table] | - / 1 / - / 2 / 2 | 32 | 72 | DENIED (no handler, id 0x20803601) |
| 75 | RM_CONTROL 0x20801813 [not in ABI table] | - / 2 / - / - / - | 32 | 76 | DENIED (no handler, id 0x20801813) |
| 76 | RM_CONTROL 0x20801819 [not in ABI table] | - / 4 / - / - / - | 32 | 32 | DENIED (no handler, id 0x20801819) |
| 77 | RM_CONTROL 0x20801829 [not in ABI table] | - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x20801829) |
| 78 | RM_CONTROL 0x20801830 [not in ABI table] | - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x20801830) |
| 79 | RM_CONTROL 0x2080a080 [not in ABI table] | - / 2 / - / - / - | 32 | 52 | DENIED (no handler, id 0x2080a080) |
| 80 | RM_CONTROL 0x20808546 [not in ABI table] | - / 17 / - / - / - | 32 | 24 | DENIED (no handler, id 0x20808546) |
| 81 | RM_CONTROL 0x20808542 [not in ABI table] | - / 1 / - / - / - | 32 | 504 | DENIED (no handler, id 0x20808542) |
| 82 | RM_CONTROL 0x20809038 [not in ABI table] | - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x20809038) |
| 83 | RM_CONTROL 0x2080016d [not in ABI table] | - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x2080016d) |
| 84 | RM_CONTROL 0x2080017b [not in ABI table] | - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x2080017b) |
| 85 | RM_CONTROL 0x20801355 [not in ABI table] | - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x20801355) |
| 86 | RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] | - / 1 / - / - / - | 32 | 4 | handled |
| 87 | RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] | - / 1 / - / - / - | 32 | 40 | handled |
| 88 | RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] | - / 1 / - / - / - | 32 | 96 | handled |
| 89 | RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] | - / 1 / - / 1 / 1 | 32 | 1464 | handled |
| 90 | RM_CONTROL 0x20803404 [not in ABI table] | - / 1 / - / - / - | 32 | 2 | DENIED (no handler, id 0x20803404) |
| 91 | RM_CONTROL 0x20801322 [not in ABI table] | - / 1 / - / - / - | 32 | 2056 | DENIED (no handler, id 0x20801322) |
| 92 | RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] | - / 1 / - / - / - | 32 | 6152 | handled |
| 93 | RM_CONTROL 0x2080852a [not in ABI table] | - / 3 / - / - / - | 32 | 1784 | DENIED (no handler, id 0x2080852a) |
| 94 | RM_CONTROL 0x2080852b [not in ABI table] | - / 1 / - / - / - | 32 | 2836 | DENIED (no handler, id 0x2080852b) |
| 95 | RM_CONTROL 0x2080852c [not in ABI table] | - / 2 / - / - / - | 32 | 1440 | DENIED (no handler, id 0x2080852c) |
| 96 | RM_CONTROL 0x20808536 [not in ABI table] | - / 1 / - / - / - | 32 | 1812 | DENIED (no handler, id 0x20808536) |
| 97 | RM_CONTROL 0x2080853a [not in ABI table] | - / 1 / - / - / - | 32 | 1456 | DENIED (no handler, id 0x2080853a) |
| 98 | RM_CONTROL 0x2080a63c [not in ABI table] | - / 1 / - / - / - | 32 | 16 | DENIED (no handler, id 0x2080a63c) |
| 99 | RM_CONTROL 0x2080a0f2 [not in ABI table] | - / 1 / - / - / - | 32 | 96 | DENIED (no handler, id 0x2080a0f2) |
| 100 | RM_CONTROL 0x2080a084 [not in ABI table] | - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x2080a084) |
| 101 | RM_CONTROL 0x2080a06e [not in ABI table] | - / 1 / - / - / - | 32 | 1 | DENIED (no handler, id 0x2080a06e) |
| 102 | RM_CONTROL 0x2080a0a7 [not in ABI table] | - / 1 / - / - / - | 32 | 14988 | DENIED (no handler, id 0x2080a0a7) |
| 103 | RM_CONTROL 0x2080a060 [not in ABI table] | - / 1 / - / - / - | 32 | 28 | DENIED (no handler, id 0x2080a060) |
| 104 | RM_CONTROL 0x20809019 [not in ABI table] | - / 1 / - / - / - | 32 | 10800 | DENIED (no handler, id 0x20809019) |
| 105 | RM_CONTROL 0x2080a0a8 [not in ABI table] | - / 4 / - / - / - | 32 | 19724 | DENIED (no handler, id 0x2080a0a8) |
| 106 | RM_CONTROL 0x2080a0a4 [not in ABI table] | - / 1 / - / - / - | 32 | 67396 | DENIED (no handler, id 0x2080a0a4) |
| 107 | RM_CONTROL 0x208001a3 [not in ABI table] | - / 1 / - / 1 / 1 | 32 | 56 | DENIED (no handler, id 0x208001a3) |
| 108 | RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] | - / - / - / 2 / 2 | 32 | 12 | DENIED (no handler, id 0xd04) |
| 109 | RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] | - / - / - / 1 / 1 | 48 | 0 | DENIED (no handler, id 0xcb33) |
| 110 | RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] | - / - / - / 1 / 1 | 32 | 4 | handled |
| 111 | RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] | - / - / - / 1 / 1 | 32 | 2244 | DENIED (no handler, id 0xa04) |
| 112 | RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] | - / - / - / 1 / 1 | 32 | 6 | handled |
| 113 | RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] | - / - / - / 1 / 1 | 32 | 3076 | DENIED (no handler, id 0x288) |
| 114 | RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 | 32 | 3 | handled |
| 115 | RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] | - / - / - / 1 / 1 | 32 | 4 | handled |
| 116 | RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] | - / - / - / 2 / 2 | 32 | 420 | handled |
| 117 | RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] | - / - / - / 1 / 1 | 32 | 200 | handled |
| 118 | RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] | - / - / - / 1 / 1 | 32 | 112 | handled |
| 119 | RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] | - / - / - / 1 / 1 | 32 | 340 | handled |
| 120 | RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] | - / - / - / 1 / 1 | 32 | 4 | handled |
| 121 | RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] | - / - / - / 1 / 1 | 32 | 4 | handled |
| 122 | NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] | - / - / - / 8 / 8 | 16 |  | handled |
| 123 | RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] | - / - / - / 1 / 1 | 32 | 32 | DENIED (no handler, id 0x20801201) |
| 124 | RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] | - / - / - / 1 / 1 | 32 | 24 | handled |
| 125 | RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] | - / - / - / 11 / 11 | 32 | 24 | handled |
| 126 | RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] | - / - / - / 1 / 1 | 32 | 48 | handled |
| 127 | RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] | - / - / - / 1 / 1 | 32 | 136 | handled |
| 128 | RM_CONTROL 0x20801230 [not in ABI table] | - / - / - / 1 / 1 | 32 | 32 | DENIED (no handler, id 0x20801230) |
| 129 | RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] | - / - / - / 1 / 1 | 32 | 9240 | handled |
| 130 | RM_CONTROL 0x20803801 [not in ABI table] | - / - / - / 1 / 1 | 32 | 1928 | DENIED (no handler, id 0x20803801) |
| 131 | RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 | 32 | 3 | handled |
| 132 | RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] | - / - / - / 2 / 2 | 48 | 0 | DENIED (no handler, id 0xc661) |
| 133 | NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] | - / - / - / 2 / 2 | 40 |  | DENIED (no handler, id 0xc028465e) |
| 134 | RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] | - / - / - / 2 / 2 | 48 | 0 | DENIED (no handler, id 0x90f1) |
| 135 | RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] | - / - / - / 1 / 1 | 32 | 64 | handled |
| 136 | RM_CONTROL 0x20808159 [not in ABI table] | - / - / - / 1 / 1 | 32 | 332 | DENIED (no handler, id 0x20808159) |
| 137 | RM_CONTROL 0x2080220c [not in ABI table] | - / - / - / 1 / 1 | 32 | 0 | DENIED (no handler, id 0x2080220c) |
| 138 | RM_CONTROL 0x20802210 [not in ABI table] | - / - / - / 1 / 1 | 32 | 0 | DENIED (no handler, id 0x20802210) |
| 139 | RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] | - / - / - / 1 / 1 | 32 | 1352 | DENIED (no handler, id 0x13a) |
| 140 | RM_CONTROL 0x20808162 [not in ABI table] | - / - / - / 1 / 1 | 32 | 1 | DENIED (no handler, id 0x20808162) |
| 141 | RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] | - / - / - / 1 / 1 | 32 | 13344 | DENIED (no handler, id 0x20803002) |
| 142 | UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] | - / - / - / 1 / 1 | 40 |  | handled |
| 143 | UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] | - / - / - / 1 / 1 | 24 |  | DENIED (capability 0x8 not granted) |
| 144 | UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] | - / - / - / 8 / 8 | 16 |  | DENIED (no handler, id 0x17) |
| 145 | RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] | - / - / - / 1 / 1 | 48 | 0 | DENIED (no handler, id 0x50a0) |
| 146 | RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] | - / - / - / 1 / 1 | 32 | 8 | handled |
| 147 | RM_CONTROL 0x20800145 [not in ABI table] | - / - / - / 1 / 1 | 32 | 0 | DENIED (no handler, id 0x20800145) |
| 148 | UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] | - / - / - / 1 / 1 | 32 |  | handled |
| 149 | RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] | - / - / - / 18 / 17 | 48 | 0 | DENIED (no handler, id 0x40) |
| 150 | UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] | - / - / - / 28 / 27 | 24 |  | DENIED (no handler, id 0x49) |
| 151 | UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] | - / - / - / 28 / 27 | 9264 |  | DENIED (no handler, id 0x21) |
| 152 | RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] | - / - / - / 3 / 3 | 48 | 0 | DENIED (no handler, id 0xa06c) |
| 153 | RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] | - / - / - / 1 / 1 | 48 | 0 | DENIED (no handler, id 0x9067) |
| 154 | RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] | - / - / - / 22 / 22 | 48 | 0 | DENIED (no handler, id 0x3e) |
| 155 | RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] | - / - / - / 16 / 16 | 48 | 0 | DENIED (no handler, id 0xc96f) |
| 156 | RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] | - / - / - / 16 / 16 | 32 | 24 | DENIED (no handler, id 0x80170d) |
| 157 | RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] | - / - / - / 8 / 8 | 48 | 0 | DENIED (no handler, id 0xcec0) |
| 158 | RM_CONTROL 0x906f0101 [not in ABI table] | - / - / - / 20 / 20 | 32 | 16 | DENIED (no handler, id 0x906f0101) |
| 159 | RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] | - / - / - / 12 / 12 | 48 | 0 | DENIED (no handler, id 0xcab5) |
| 160 | RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] | - / - / - / 16 / 16 | 32 | 4 | handled |
| 161 | RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] | - / - / - / 8 / 8 | 32 | 16 | handled |
| 162 | UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] | - / - / - / 16 / 16 | 56 |  | DENIED (no handler, id 0x1b) |
| 163 | RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] | - / - / - / 3 / 3 | 32 | 3 | handled |
| 164 | RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] | - / - / - / 7 / 7 | 48 | 0 | handled |
| 165 | UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] | - / - / - / 1 / 1 | 9248 |  | DENIED (no handler, id 0x44) |
| 166 | UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] | - / - / - / 1 / 2 | 24 |  | handled |
| 167 | RM_ALLOC_MEMORY class 0x0071 | - / - / - / 4 / 4 | 56 |  | DENIED (no handler, id 0x71) |
| 168 | UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] | - / - / - / 1 / 1 | 40 |  | DENIED (no handler, id 0x41) |
| 169 | RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] | - / - / - / 1 / 1 | 48 | 0 | DENIED (no handler, id 0x83de) |
| 170 | RM_CONTROL 0x83de0309 [not in ABI table] | - / - / - / 1 / 1 | 32 | 4 | DENIED (no handler, id 0x83de0309) |
| 171 | RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] | - / - / - / 1 / 1 | 32 | 32 | handled |
| 172 | RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] | - / - / - / 1 / 1 | 32 | 8 | handled |
| 173 | RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] | - / - / - / 1 / 1 | 32 | 1 | handled |
| 174 | UVM 0x22 UVM_FREE [simple, 24 B] | - / - / - / 1 / - | 24 |  | handled |
| 175 | UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] | - / - / - / - / 2 | 24 |  | handled |
| 176 | UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] | - / - / - / - / 1 | 32 |  | DENIED (no handler, id 0x1f) |
| 177 | UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] | - / - / - / - / 2 | 40 |  | DENIED (no handler, id 0x2f) |
| 178 | UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] | - / - / - / - / 1 | 24 |  | handled |
denied: 113 of 178 distinct calls
--- nv_trace_audit: exit=0 wall_ms=10

######## summary ########
raw traces are not posted: they stay in $TRACE_DIR on the host that recorded them
cargo build nv_trace_audit: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
record nvidia-smi: exit=0
record nvidia-smi-q: exit=0
record nvidia-smi-csv: exit=0
record cuda_plain: exit=0
record cuda_uvm: exit=0
denied: 113 of 178 distinct calls
```
