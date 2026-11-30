# `rvisor-kernel-platform` — Package R3

## Goal

Implement the Linux `Host` implementation and the bring-up arm64 Linux `ptrace` `Platform` backend in `rvisor-kernel-platform`:

- **Linux `Host`:** Implement `rvisor_kernel_core::Host` on Linux: anonymous region allocation (`mmap`/`memfd_create`), private read-only file/source mapping (`MAP_PRIVATE`), region release (`munmap` + fd cleanup), dirty-page query via `/proc/self/pagemap` (a page in a private mapping is dirty since restore when present and not file-backed, or swapped), monotonic/realtime clocks, and console sink. Also provide a portable fallback/stub `Host` so non-Linux builds stay green.
- **arm64 `ptrace` `Platform`:** Implement `rvisor_kernel_core::Platform` on Linux arm64 using stub process(es) traced via `PTRACE_SYSEMU`:
  - Transfer general registers via `PTRACE_GETREGSET` / `PTRACE_SETREGSET` (`NT_PRSTATUS`), thread pointer `TPIDR_EL0` via `NT_ARM_TLS` (`0x401`), and NEON/FP registers via `NT_PRFPREG` (`2`).
  - Implement `map`, `protect`, and `unmap` inside the stub process, enforcing `ARM64_LAYOUT` (Rule H2) and guaranteeing no vCPU can see old mappings once `protect`/`unmap` returns.
  - Surface `Exit::Syscall`, `Exit::Fault { addr, access }`, `Exit::Signal(SignalInfo)` (carrying `signo`, `code`, `addr`), and `Exit::Kicked` (triggered from another thread via `Platform::kick`).
  - Reap stub processes reliably on drop so no zombie or orphan processes leak.

`unsafe` is allowed in this crate (repo rule 5). Keep the crate building cleanly on macOS arm64 and Linux x86-64 (guarding Linux arm64 ptrace specifics with `#[cfg(...)]`).

## Needs Merged First

- Step 0 (`A1` for full FP state signal-frame integration, though `arm64::FpState` layout already exists in step 0).

## Acceptance Command

```sh
cargo xtask linux-test rvisor-kernel-platform acceptance_r3
```

Fill in every test body in `tests/acceptance_r3.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`.

## Known Hazards

- **`ptrace` does not distinguish read faults from write faults:** On arm64 Linux, the fault syndrome is not exposed to a tracer. Report `Access::UNKNOWN` on ambiguous faults so `rvisor-kernel-mm` infers writes from its installed mapping permissions.
- **Stub placement and Rule H2:** The stub process's own code, stack, and scratch mappings MUST live strictly inside `ARM64_LAYOUT.stub_reserved` (`>= 0x0000_7f00_0000_0000`) so guest mappings never collide with the stub and the guest layout matches future KVM/seccomp-trap backends.
- **Backing descriptors must stay open while mapped:** Because stub processes map extents by file descriptor, closing a backing descriptor after mapping it into the warden prevents future stubs (e.g. after guest `fork`) from mapping that backing.
- **Device descriptors (`MapSource::Device`) are mapped, never called:** A `device_id` names a host character-device descriptor registered with `BackingRegistry::register_device` (`register_device_for_test` is for a `memfd` stand-in in tests and benches only: the guest can write to whatever is registered). A stub only `mmap`s and `munmap`s it, `MAP_SHARED` at exactly `DeviceRange::offset` (`/dev/nvidia-uvm` needs offset == address) and only inside `user_mappable`; no ioctl is ever issued from a stub. The x86-64 `ptrace` stub and both systrap stubs are handed the descriptor with each map request and close it after `mmap` (on systrap it never enters the stub's backing-descriptor cache, and x86-64 syscall-site patching never touches a device page: only `SharedMemfd` pages are patched); the arm64 `ptrace` stub shares the warden's descriptor table. Implemented by both `ptrace` and both systrap backends; KVM returns `Unsupported` (`tests/device_mmio.rs`, `BENCHMARKS.md` "Device-descriptor mappings").
- **What a device mapping does that an extent mapping does not:** (1) Its length is not checked against the device. Where the driver backs nothing the host raises `SIGBUS`. The x86-64 backends (`ptrace` and systrap) and arm64 systrap report every host `SIGBUS` as `Exit::Signal` with its `signo`, `code` (`BUS_ADRERR` here) and address, which the run loop forces on the task as Linux would; an extent raises one only if its host file shrinks under it (`map` refuses an extent past its backing, the frame pool never shrinks a `memfd` backing, and kernel-mm raises a guest's past-end-of-file `SIGBUS` itself, from the file size). The arm64 `ptrace` backend still reports it as `Exit::Fault` with unknown access at an address that is mapped with enough protection, where a fault path must deliver a bus error, not fix up and retry as for an extent. (2) A `device_id` must stay registered while any mapping uses it: `unregister_device` leaves existing mappings alive, but a stub created later (guest `fork`) cannot be given them again. (3) A `map` that fails before the driver is asked (bad id, `EACCES`) leaves what was at the address; one that fails inside the driver's own `mmap` handler may already have replaced it. (4) The driver decides whether the stub may map the descriptor at all: on NVIDIA 580.95.05 (one RTX 5090 in a KVM virtual machine) a descriptor that another process issued `NV_ESC_RM_MAP_MEMORY` on maps in further processes with writes shared, for system and video memory, and `/dev/nvidia-uvm` maps in a second process (address == offset) only when `UVM_INITIALIZE` carried `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE`, `EOPNOTSUPP` otherwise (`crates/rvisor-warden-gpu/BENCHMARKS.md`, "Native NVIDIA confirmation probe: first run"). (5) A device range has no region, so it is outside dirty tracking and snapshot capture: whoever wires guest `mmap` keeps such areas out of `dirty_pages` scans and snapshots. Nothing here refuses `Prot::EXEC` on one either (`protect` keeps no per-mapping state, so a check in `map` alone would not hold); whether a device area may ever be executable is decided where the guest's `mmap` and `mprotect` are handled.
- **Default Docker capabilities:** On Linux >= 4.8, `PTRACE_TRACEME`, `PTRACE_SYSEMU`, `PTRACE_GETREGSET` (`NT_PRSTATUS`, `NT_ARM_TLS`, `NT_PRFPREG`), `PTRACE_SEIZE`, and `process_vm_readv` all work under Docker's default seccomp profile. Do NOT require `--privileged` or `unshare`/`personality(ADDR_NO_RANDOMIZE)` for G1 tests.
- **`MADV_DONTNEED` on private file mappings reverts to file bytes:** Do not rely on `MADV_DONTNEED` to zero a private file-backed region; keep `dirty_pages` accurate using `pagemap` flags (present + not file-backed, or swapped).
- **Never kill processes by name:** Track stub PIDs in RAII guards and reap them with `kill(pid, SIGKILL)` + `waitpid`.
