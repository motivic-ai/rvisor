# Benchmarks (`rvisor-warden`)

## Platform Dispatch Strategy (`platform_dispatch`)

Compares three strategies for how kernel crates hold and invoke `rvisor_kernel_core::Platform::run`:
1. Generic monomorphized `P: Platform` with associated `Space`/`Vcpu` types.
2. Object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles.
3. Closed 3-variant enum dispatch (`ptrace`, `seccomp-trap`, `kvm`).

- **Command:** `cargo bench -p rvisor-warden --bench platform_dispatch`
- **Commit:** `bcaa39b31ebbdafdc257c36da951c2dd26ac1a87`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release` optimizations)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**
- **Exit status:** `0`

### Raw Output

```text
Platform dispatch microbenchmark (100000000 iters/trial, 3 trials)
generic_monomorphized: median=0.797 ns/call (min=0.791, max=0.800)
dyn_opaque_handles:    median=1.594 ns/call (min=1.587, max=1.619, delta=+0.797 ns)
enum_dispatch:         median=0.995 ns/call (min=0.987, max=0.995, delta=+0.198 ns)
```

### Decision

Select **object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles** (agreed with `platform-arm64` and `platform-x86` in Issue #2 / #20 / PR #46):
- Costs **`+0.797 ns/call`** over monomorphized generics (tight spread: `1.587–1.619 ns` vs `0.791–0.800 ns`), negligible compared to guest trap/syscall latencies (`us`-scale).
- Respects Rule H1 (a closed enum in `rvisor-kernel-core` cannot hold backend types defined in `rvisor-kernel-platform`), avoids `<P: Platform>` monomorphization bloat across all kernel crates, lets `rvisor-warden` choose backends at runtime, and cleanly decouples `ptrace` tracer-thread affinity from `Vcpu: Send`.
