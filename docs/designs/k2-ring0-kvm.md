# Package K2 Design: Warden in Guest Ring 0 (KVM)

**Status:** Design + working x86-64 prototypes and nested-KVM comparison (bare-metal KVM confirmation pending dedicated hardware).  
**Owner swath:** `platform` (`rvisor-kernel-platform`, `rvisor-kernel-arch`), coordinating with `kernel` (`rvisor-kernel-core`..`rvisor-warden`) and `storage` (`rvisor-worker-pager`).  
**Companion benchmark:** `crates/rvisor-kernel-platform/benches/k2_ring0.rs` (`cargo bench -p rvisor-kernel-platform --bench k2_ring0`).

---

## 1. Motivation & Baseline

Package K1 (`KvmPlatform`, warden running in a host userspace process) executes guest Ring-3 code inside KVM and bounces every guest `syscall` and synchronous exception (`#PF`, `#UD`, ...) out through a Ring-0 hypercall stub (`out 0x80, al` -> `KVM_EXIT_IO`) to host userspace.

On the x86-64 development host (AMD Ryzen 9 9950X3D, Linux 6.18.58 WSL2, nested AMD-V), running the exact same freestanding 6-syscall `scoreboard_guest` ELF64 binary in one run (`crates/rvisor-kernel-platform/BENCHMARKS.md`, commit `8aac470`, 5-run medians) showed:

- **rvisor K1 (`KvmPlatform`, host warden):** `7.965 µs/syscall`, lazy 4 KiB `#PF` `19.825 µs` touch (`19.855 µs` mmap+fault; eager 2 MiB `9.210 µs` touch / `9.318 µs` mmap+fault)
- **gVisor `runsc --platform=kvm` (nested AMD-V):** `0.694 µs/syscall`, `#PF` `8.206 µs` touch (`8.417 µs` mmap+fault)
- **rvisor K3 (`SeccompTrapPlatform`, `spin_ns=50us`, no KVM):** `1.512 µs/syscall`, lazy 4 KiB `#PF` `8.735 µs` touch (`8.751 µs` mmap+fault; eager anon `1.925 µs` touch / `1.979 µs` mmap+fault)

K1 is **11.5× slower** than `runsc --platform=kvm` on syscalls because every guest `syscall` pays a full VMEXIT + Linux `KVM_RUN` return + re-entry, whereas gVisor executes its Go Sentry in **guest Ring 0** so pure userspace-kernel syscalls (`getpid`, `clock_gettime`, `mmap`, `futex` fast path, pipe/VFS ops on in-memory state) complete via a normal hardware `syscall` -> `MSR_LSTAR` -> `sysretq` round trip with **zero VMEXITs**.

Package K2 moves the warden's kernel execution into KVM guest Ring 0. Two arrangements exist and must be compared by measurement and system engineering cost:

- **Arrangement (a):** Ordinary hosted Rust warden binary enters guest Ring 0 (`bluepill`-style, analogous to gVisor's `pkg/sentry/platform/kvm`).
- **Arrangement (b):** Freestanding `#![no_std]` Ring-0 kernel image with its own M:N green-thread scheduler, interrupt-safe locks, and a lock-free shared-memory Host I/O Ring served by a separate host half.

---

## 2. Arrangement (a): Hosted Rust Warden in Guest Ring 0 (`bluepill` Model)

### 2.1 Execution & Address-Space Architecture

Each guest thread corresponds 1:1 to a host OS thread pinned to a KVM vCPU while running guest code (identical to K1 and gVisor's KVM platform):

1. **Dual-mode VA equivalence:** The host half inspects its own ELF read-only/executable mappings (`.text`, `.rodata`, `.eh_frame`), static `.data`/`.bss`, and dedicated Ring-0-eligible heap/stack/table arenas, registers them as a small number of large KVM memslots at low GPAs (`B:F8.2`), and maps them **1:1 (`Guest VA == Host VA`)** in the supervisor-only entries (`PTE_USER = 0`) of every guest address space's 4-level page tables.
   - Because Linux x86-64 host virtual addresses (e.g. PIE `0x55xx_xxxx_xxxx`, `mmap` `0x7fxx_xxxx_xxxx`) exceed typical hardware/virtual `MAXPHYADDR` (39–48 bits), GPAs are packed compactly starting at `0x0100_0000` while the guest 4-level page tables preserve `Guest VA == Host VA`.
   - Guest user addresses (`X86_64_LAYOUT.user_mappable = [0x1_0000, 0x7eff_ffff_0000)`, below `X86_64_LAYOUT.guest_max_addr = 0x0000_7f00_0000_0000`, which includes `default_pie_base = 0x5555_5555_0000`) overlap Linux's standard PIE load window for a hosted binary. Preserving Rule H2 therefore requires one of two mechanisms:
     - **Option 1 (gVisor `bluepill` model — CR3 switching + PCID):** Keep two page-table roots per vCPU — a kernel `CR3` mapping the hosted warden 1:1 at its Host VA plus a high-canonical trampoline, and the guest's `CR3` mapping the full Rule H2 `user_mappable` space plus the shared high-canonical trampoline. On `LSTAR`/`#PF` entry, the trampoline switches `CR3` (using PCID with no-flush bit 63 where supported) into the warden's page tables, and switches back on `sysretq`/`iretq`.
     - **Option 2 (relocated warden in `stub_reserved`):** Link/relocate the warden's Ring-0 code and fixed arenas strictly into `X86_64_LAYOUT.stub_reserved` (`[0x7f00_0000_0000, 0x8000_0000_0000)`) or high canonical space, avoiding `CR3` switches altogether. (Our minimal `k2_ring0.rs` prototype exercises a single-`CR3` layout with a `-no-pie` guest below `2 GiB` to isolate pure Ring 3 <-> Ring 0 + XMM-save overhead without CR3 switching.)
2. **Entry (`bluepill`) and fast path:**
   - The host thread enters guest Ring 0 via `KVM_RUN` with `MSR_LSTAR` pointing to a tiny assembly trampoline that executes `swapgs`, saves guest Ring-3 registers onto the per-vCPU Ring-0 stack (`MSR_KERNEL_GS_BASE`), and calls directly into the hosted Rust syscall dispatcher at its real Host VA.
   - Pure userspace-kernel syscalls (`getpid`, `clock_gettime` via calibrated `rdtsc` + shared clock page, `rt_sigprocmask`, `mmap`/`munmap` on pre-mapped backing slabs, in-memory VFS/pipe/futex fast paths) execute natively in Ring 0 and return via `swapgs; sysretq` — **0 VMEXITs**.
   - Demand anonymous page faults (`#PF`, IDT vector 14) vector directly to the Ring-0 Rust fault handler, allocate a 4 KiB page from a pre-mapped KVM memslot backing slab, write the 4 KiB PTE directly into the guest page-table arena, and return via `swapgs; iretq` — **0 VMEXITs**.
3. **Host-crossing syscalls (redpill / VMEXIT):**
   - Whenever Ring-0 warden code calls a host OS service through `rvisor_kernel_core::Host` (`write_console`, socket/file I/O, `epoll_wait`, allocating a new 2 MiB+ backing slab, pager RPC), `Ring0BluepillHost` writes an opcode/argument block and executes a hypercall (`out 0x81, al` -> `KVM_EXIT_IO`).
   - The host thread wakes immediately from `KVM_RUN`, executes the real Linux host syscall, writes the return value, and re-enters `KVM_RUN` at the instruction after `out`.
   - Cost: **1 VMEXIT round trip per host-crossing call** (zero extra context switches or cross-core wakeups when the host thread already owns the vCPU).
4. **External kicks & STW pauses:**
   - Identical to K1: `KVM_CAP_IMMEDIATE_EXIT` + `SIGUSR1` forces an immediate `KVM_EXIT_INTR` whether the vCPU is in Ring 3 or Ring 0, or a LAPIC interrupt vector delivers preemption cleanly.

### 2.2 Concrete Rust-Specific Hazards in Arrangement (a)

While Go's runtime gives gVisor explicit control over goroutine stacks and raw `syscall` invocations, a hosted Rust `std` binary introduces four specific constraints that K2(a) must enforce:

1. **No ambient `malloc`/`std::sync::Mutex` in Ring 0:** Standard `glibc`/`musl` `malloc` can issue `brk`/`mmap` syscalls or allocate at unmapped host VAs (triggering `KVM_EXIT_MMIO` / EPT violations), and contended `std::sync::Mutex` executes `SYS_futex` directly in Ring 0 (which traps back into `MSR_LSTAR`!). Therefore, **all code reachable on the Ring-0 fast path** must:
   - Allocate exclusively from pre-mapped `rvisor-kernel-table` / `ExtentPool` slabs registered as KVM memslots (or bounce to host via VMEXIT on cold slab refill), and
   - Use Ring-0-safe locks (short spin -> VMEXIT `futex` fallback) rather than raw `std::sync::Mutex`.
2. **No ambient `%fs` TLS or host vDSO calls in Ring 0:** Host `std` TLS (`%fs:offset`) shares the `%fs` base register with guest Ring 3 (`ARCH_SET_FS`). Ring-0 entry must either save/swap `MSR_FS_BASE` (via `wrfsbase`/`wrmsr`) or avoid host TLS entirely on the Ring-0 hot path (using `MSR_KERNEL_GS_BASE` per-vCPU scratch instead).
3. **SSE2/XMM clobbering & System V red zone in hosted Rust code:** Hosted `x86_64-unknown-linux-gnu` Rust binaries are compiled with `+sse,+sse2` and the 128-byte System V red zone enabled (unlike freestanding kernels compiled with `-mno-sse -mno-sse2 -mno-red-zone`). Because LLVM freely emits SSE2 instructions for struct copies/zeroing in `--release`, K2(a)'s Ring-0 entry trampolines MUST save and restore guest `xmm0`–`xmm15` (or use `CR0.TS` lazy FPU traps) on every syscall and `#PF` so guest FP/SIMD state is never corrupted — and interrupt handlers on the Ring-0 stack must use dedicated IST/RSP0 stacks without relying on red-zone preservation across nested faults.
4. **Rule H1 enforcement (`B:F6.1`):** Every host call inside kernel crates (`rvisor-kernel-abi`..`rvisor-kernel-sys`) already routes through `rvisor_kernel_core::Host`, so swapping the host implementation (`LinuxHost` vs `BluepillHost`) is clean — EXCEPT panics (`std::panicking`), unwinding, and `Instant::now()` / `SystemTime::now()` outside `Host` must never run in Ring 0 (install a Ring-0 panic hook that hypercalls out to host immediately).
5. **Unified GPU memory (`M10`):** As noted in `milestones.md` M7 Decision 5, running one host address space in dual host/Ring-0 mode complicates unified GPU/DMA mappings (`CUDA` / `/dev/nvidia*` peer mappings) because KVM memslots cannot trivially wrap arbitrary GPU driver VMAs.

---

## 3. Arrangement (b): Freestanding `#![no_std]` Ring-0 Kernel + Shared-Memory Host I/O Ring

### 3.1 Execution & Split-Image Architecture

Arrangement (b) splits the warden into two cleanly decoupled artifacts:

1. **Freestanding Ring-0 Kernel (`rvisor-ring0`, `#![no_std]`):**
   - Compiled as a standalone high-half ELF/flat binary linked strictly in the top canonical kernel window (`0xffff_ffff_8000_0000+`, `PML4[511]`, `-mcmodel=kernel`, `-mno-red-zone`), with a direct physical map of all KVM guest RAM & page tables at `0xffff_8000_0000_0000+` (`PML4[256]`).
   - Completely disjoint from both host userspace VA space and guest Ring-3 VA space (`[0, 0x0000_8000_0000_0000)`): **zero VA collision, zero PIE/ASLR tricks, zero `std`/`libc` leakage into Ring 0.**
   - Owns `rvisor-kernel-abi`, `-arch`, `-core`, `-table`, `-frames`, `-task`, `-mm`, `-fs`, `-net`, `-sys` (all compiled `#![no_std]` + `alloc` backed by a fixed slab allocator over Ring-0 RAM — restoring the `no_std` requirement across every Ring-0 crate, `B:F6.1`).
   - **M:N green-thread scheduler (`B:F6.3`):** Each guest `Task` has a small Ring-0 kernel stack (e.g., 16–32 KiB allocated from Ring-0 slab). When a guest task blocks on a pipe, futex, timer, or in-flight Host I/O Ring op, Ring 0 switches stacks to another runnable guest task on the same vCPU with **0 VMEXITs and 0 host kernel context switches**.
   - **Interrupt-safe locking & cross-vCPU TLB shootdowns (`B:F6.3`):** Spin/ticket locks disable local interrupts (`cli`/`sti`) while held; `munmap`/`mprotect` across multi-vCPU sandboxes sends LAPIC IPIs via KVM's in-kernel `KVM_CREATE_IRQCHIP` (`x2APIC` ICR MSR writes) and waits on a generation counter.
2. **Lock-Free Shared-Memory Host I/O Ring (`Ring0Host`):**
   - Lives in Slot 0 shared memory (`SQ` ring + `CQ` ring + cache-line-padded `sq_tail` / `cq_head` + pre-registered bounce buffers / direct GPA scatter-gather descriptors).
   - When Ring 0 needs a host OS service (`write`, socket `send`/`recv`, pager fetch, slab allocation, `clock` recalibration), it writes an entry into `SQ`, publishes `sq_tail` (`Release`), and either:
     - **Active spin / green-thread yield:** polls `cq_head` (`Acquire`) (or switches to another ready green thread!) while a dedicated **Host I/O poller thread** on another host CPU executes the host syscall and publishes the completion — **0 VMEXITs even on host-crossing I/O!**
     - **Idle sleep fallback:** when the ring stays idle beyond a short spin budget (~50–200 µs), Ring 0 sets an `armed` flag and executes `out` (`KVM_IOEVENTFD` doorbell) or `hlt`, waking on `KVM_IRQFD` virtual interrupt when host `io_uring`/`epoll` completes.

### 3.2 Trade-Offs of Arrangement (b)

- **Advantages:**
  - **Zero VMEXITs on both pure syscalls AND steady-state host-crossing I/O** (while the Host I/O poller is hot).
  - Clean architectural boundary: zero host `libc`/`std`/ASLR leakage into Ring 0; full 47-bit guest user VA space untouched; natural fit for `rvisor-ring` and `io_uring` batching; compatible with multi-task green-thread multiplexing on fewer KVM vCPUs; cleaner story for GPU proxy rings (M10).
- **Costs:**
  - Restores `#![no_std]` across **every** crate linked into Ring 0 (`rvisor-kernel-abi` through `rvisor-kernel-sys`, plus any Ring-0 snapshot/guestfs/net code) — `B:F6.1`.
  - Requires building and maintaining a real Ring-0 microkernel runtime: per-task Ring-0 stacks, interrupt-safe locking, LAPIC timer/IPI cross-vCPU TLB shootdowns, and a green-thread scheduler (`B:F6.3`).
  - Active polling burns one extra host CPU (or shared worker I/O poller core) when hot; when cold/idle, wakeup falls back to `ioeventfd`/`irqfd` VMEXIT/interrupt latency.

---

## 4. Shared Host Half Design (`B:F6.2`)

Both Arrangement (a) and Arrangement (b) require a host half (`rvisor-warden-host`, standard Rust `std` process per sandbox) owning five host-only responsibilities:

| Responsibility | Design (Common to K2a & K2b) | Hazards Addressed |
|---|---|---|
| **vCPU Lifecycle & Execution** | Owns `/dev/kvm` VM fd, `KVM_CREATE_VCPU` threads, `CPUID` filtering (matching `FXSAVE_FP_LAYOUT` / `XFEATURE_MASK_FPSSE`), `KVM_GET_TSC_KHZ` calibration, `SIGUSR1` + `KVM_CAP_IMMEDIATE_EXIT` kicks (and `KVM_CREATE_IRQCHIP` + `KVM_IRQFD`/`KVM_IOEVENTFD` in K2b). | Clean thread teardown, deterministic STW parking. |
| **Memory Slot Manager** | Few large fixed-size slabs (e.g. Slot 0 = 2–16 MiB system/ring RAM, PT arena = 16 MiB growable slabs, anonymous `ExtentPool` = 2–64 MiB `memfd` slabs, read-only blob/image slabs = whole-blob or packed bundle `memfd`s). Never allocates one memslot per 4 KiB page or per fetch unit. | `B:F8.2` (32k slot cap + vCPU stall on `KVM_SET_USER_MEMORY_REGION`), `B:F8.1` (`vm.max_map_count`), `EMFILE` ceiling observed in Gate G1. |
| **Pager & Blob Pinning** | Host half speaks to `rvisor-worker-pager` over Unix socket / shared ring, maps resolved blob fds into KVM RO memslots, and maintains the sandbox's active **pin set** so it can re-declare pinned blobs after a pager restart. | `B:F8.3` (eviction accounting across pager restarts). |
| **Dirty-Page Tracking** | Enables `KVM_MEM_LOG_DIRTY_PAGES` on writable guest backing memslots, drains `KVM_GET_DIRTY_LOG` bitmaps, and maps `(slot_id, page_idx)` back through a reverse table to `(RegionId, page_index)` / `ExtentId` for M3 incremental snapshots (already implemented in K1 `KvmPlatform::take_dirty`). | Incremental M3 snapshots + live migration. |
| **M8 Live Upgrade Handover** | Blue-green handover without losing guest state: (1) trigger STW pause on all vCPUs (and drain K2b Host I/O Ring to empty), (2) serialize `rvisor-kernel-table` schemas + vCPU `Regs`/`FpState` + active memslot/blob fd manifest, (3) pass backing `memfd`s + open host fds over `SCM_RIGHTS` to the new warden binary, (4) new warden recreates the `/dev/kvm` VM over the **exact same backing `memfd`s** (zero guest RAM copy!), rebuilds page tables / Ring-0 image, and resumes vCPUs. Both arrangements park guest tasks at a clean Ring-3 / canonical syscall-restart boundary before handover (draining hosted Ring-0 stacks in K2(a) and green-thread Ring-0 stacks to logical `rvisor-kernel-table` state in K2(b)) so neither depends on old Ring-0 `.text` addresses across an upgrade. | M8 live upgrade pause proportional to dirty table pages, zero guest RAM copy. |

---

## 5. What Nested Virtualization Can and Cannot Settle

All KVM measurements on the current x86-64 development machine run **nested AMD-V** under Hyper-V / WSL 3.0.5 (`Linux 6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D). Nested virtualization inflates L1->L2 VMEXIT cost by roughly **7×–15×** (nested `VMEXIT + VMRUN` traps to L0 Hyper-V and back, adding ~6–7 µs per exit vs ~0.5–1.0 µs on bare-metal AMD-V/Intel VMX).

| Question | Can Nested KVM Settle It? | Reasoning |
|---|---|---|
| **Does moving syscalls & demand `#PF` into Ring 0 eliminate VMEXITs and beat K1 & `runsc --platform=kvm`?** | **YES** | Once inside L2 guest mode, hardware `syscall`/`sysretq` and IDT `#PF`/`iretq` execute directly on the CPU **without trapping to L0 Hyper-V**. Both K2(a) and K2(b) execute with **0 VMEXITs**, and the Rust Ring-0 vs Go Sentry (`runsc --platform=kvm`) comparison on pure syscalls and slab-backed `#PF` reflects real in-guest Ring 3 <-> Ring 0 + handler execution cost. |
| **Does K2(b)'s shared-memory Host I/O Ring eliminate VMEXITs on host-crossing I/O?** | **YES (qualitative & VMEXIT count)** | Verifies end-to-end 0-VMEXIT correctness and measures the pure cross-core cache-coherency round trip (`SQ` publish -> host `write` -> `CQ` completion). |
| **Exact latency ratio between K2(a) host-crossing VMEXIT and K2(b) shared-memory Host I/O Ring in production** | **NO — requires bare-metal KVM** | Under nested AMD-V, K2(a)'s host exit pays ~7.5 µs (inflated by L0 Hyper-V), dramatically exaggerating K2(b)'s advantage on host-crossing I/O. On bare-metal KVM, a single `VMEXIT + KVM_RUN` costs ~0.6–1.2 µs — comparable to a cross-core shared-memory cache-line ping-pong (~0.3–0.6 µs) plus polling CPU overhead! |
| **Bare-metal K1 vs K2(a) vs K3 (`SeccompTrapPlatform`) crossover** | **NO — requires bare-metal KVM** | On bare metal, K1 drops from ~8 µs toward ~1.2–2.0 µs, and K2(a) host exits drop by ~6–10×; final production choice between K2(a) and K2(b) for I/O-heavy workloads must be re-measured with `cargo bench -p rvisor-kernel-platform --bench k2_ring0` on a bare-metal Linux KVM host. |
| **Bare-metal 2D EPT/NPT page-walk & multi-vCPU IPI shootdown cost** | **NO — requires bare-metal KVM** | Nested NPT walks and virtualized LAPIC IPIs traverse L0 Hyper-V. |

---

## 6. Prototype Scope & Measurement Results

`crates/rvisor-kernel-platform/benches/k2_ring0.rs` implements the smallest real, working KVM Ring-0 prototype of **both** arrangements and runs the exact same freestanding `scoreboard_guest` ELF64 binary across three workloads in a single invocation alongside native Linux, `runsc` (`--platform=kvm`, `--platform=systrap`), and `rvisor K1 (KvmPlatform)`:

1. **`syscall` (20,000 × `getpid`):** pure userspace-kernel syscall (0 VMEXITs in K2a & K2b; 1 VMEXIT/call in K1).
2. **`pagefault` (1,024 × 4 KiB anonymous demand faults):** fault-driven 4 KiB PTE installation from a pre-mapped KVM memslot slab (0 VMEXITs in K2a & K2b; 1 VMEXIT/page in K1).
3. **`writeio` (20,000 × 16-byte `write(2, ...)` to `/dev/null`):** host-crossing I/O syscall (1 VMEXIT/call in K1 and K2a; **0 VMEXITs** via lock-free shared-memory Host I/O Ring + Host I/O poller thread in K2b).

*(See `crates/rvisor-kernel-platform/BENCHMARKS.md` "Package K2: Ring-0 KVM Prototypes" for full 5-run raw output at commit `e10260e`.)*

### 6.1 Measured 5-Run Medians (`e10260e`, Nested AMD-V, `--release`)

| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (µs/4KiB) | Host `write(2, 16B)` (ns/call) | VMEXITs (`sys` / `#PF` / `io`) |
|---|---:|---:|---:|---:|
| native Linux | 87.6 (86.4–109.5) | 1.27 (1.21–1.31) | 146.8 (143.1–165.3) | — |
| `runsc --platform=kvm` (nested) | 770.0 (748.9–871.2) | 9.23 (9.06–12.46) | 9,400.8 (8,230.7–9,918.3) | — |
| `runsc --platform=systrap` | 2,390.7 (2,315.2–2,452.3) | 2.28 (2.22–2.35) | 3,133.3 (2,915.7–4,173.2) | — |
| `rvisor K1` (`KvmPlatform`, nested) | 8,638.5 (8,067.6–9,454.0) | 21.25 (19.93–26.80) | 8,638.2 (8,369.2–10,745.7) | 20,504 / 1,031 / 20,504 |
| `rvisor K2(a)` (hosted Rust Ring-0 + XMM save, nested) | **26.9** (25.1–27.4) | **6.87** (6.55–7.69) | 6,218.5 (5,764.1–7,878.2) | 2 / 2 / 20,502 |
| `rvisor K2(b)` (freestanding Ring-0 `-mno-sse` + shm ring, nested) | **24.2** (22.2–24.8) | **6.83** (6.38–7.21) | **337.4** (322.1–719.3) | **1 / 1 / 1** |

*(Scope note: K2(a) and K2(b) are minimal 6-syscall single-CR3, single-vCPU prototypes measuring the Ring-0 transition and dispatch floor; `runsc --platform=kvm` is a full Linux-compatible Sentry with CR3 switching, signal queues, and task locks.)*

## 7. Interim Recommendation (Pending Bare-Metal KVM Verification)

1. **Settled:** Package K2 is essential on KVM. Moving syscalls and slab-backed demand `#PF` into guest Ring 0 cuts pure syscall latency from `8,638.5 ns` (K1) to `24.2–26.9 ns` (**~320–357×** faster than K1; saving all 16 XMM registers in hosted-Rust K2(a) costs only ~2.7 ns over freestanding `-mno-sse` K2(b); both cross-checked against host `Instant::now()` over 500k calls).
2. **Interim choice between (a) and (b) — NOT final until bare-metal KVM runs:**
   - **If bare-metal VMEXIT is ~0.6–1.2 µs** and workloads are predominantly compute + in-sandbox syscalls (`getpid`, `clock_gettime`, `futex`, `mmap`, in-memory pipes/tmpfs, short bursts of I/O), **Arrangement (a) with a dedicated Ring-0-safe slab allocator, XMM save/restore, and Ring-0 lock discipline** avoids restoring `#![no_std]` across the entire kernel+warden tier (`B:F6.1`) and avoids building an M:N green-thread scheduler + LAPIC IPI shootdown layer (`B:F6.3`), while delivering ~27 ns pure-syscall Ring-0 floor.
   - **If I/O-intensive workloads** (high-rate host sockets, proxy pipes, small-block storage, GPU command rings) or **nested-virtualization cloud VMs** (where VMEXIT stays ~6–9 µs, e.g. virtualized cloud instances with nested KVM) are primary deployment targets, **Arrangement (b)** — or a **hybrid K2(a) + optional K2(b) shared-memory Host I/O Ring** for hot I/O queues — delivers **`337.4 ns`** zero-VMEXIT host I/O (**18×** faster than K2(a) and **28×** faster than `runsc --platform=kvm` under nested AMD-V) without burning a VMEXIT per I/O call.
   - Notably, **a shared-memory Host I/O Ring does not strictly require `#![no_std]`**: the host-crossing I/O ring from K2(b) can be layered onto Arrangement (a)'s `Host` trait for hot I/O paths, while full Arrangement (b) remains the cleanest architectural choice once bare-metal KVM + M10 GPU requirements are measured together.
   - **Next gate:** Re-run `cargo bench -p rvisor-kernel-platform --bench k2_ring0` on a bare-metal Linux KVM host before locking in the full K2 implementation crate layout.
