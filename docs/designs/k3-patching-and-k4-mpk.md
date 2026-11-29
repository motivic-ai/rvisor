# Non-KVM Syscall Acceleration: K3 Syscall-Site Patching (`usertrap`) and K4 (In-Process MPK/PKU)

**Status:** Working K3 syscall-site patching prototype + K4 hardware PKU/MPK probe & in-process lower-bound measurement (bare-metal PKU/OSPKE confirmation pending host with `CR4.PKE=1`).  
**Owner swath:** `platform` (`rvisor-kernel-platform`).  
**Companion benchmark:** `crates/rvisor-kernel-platform/benches/k3_patch_and_k4.rs` (`cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4`).

---

## 1. Motivation: Where the 1.51 µs Goes Without KVM

On hosts without KVM, `rvisor SeccompTrapPlatform` (unpatched `SECCOMP_RET_TRAP` + shared-memory spin loop) already beats gVisor's `runsc --platform=systrap` (`1.51 µs` vs `2.11 µs` on `SYS_getpid`, `BENCHMARKS.md`).

However, ~1.0–1.2 µs of that `1.51 µs` is pure Linux kernel signal overhead inside the stub process:
1. `syscall` hits the stub's seccomp BPF filter (`SECCOMP_RET_TRAP`) -> Linux kernel constructs an ~800-byte `rt_sigframe` on `STUB_ALTSTACK` and delivers `SIGSYS` (~450–550 ns).
2. Stub <-> warden cross-core shared-memory spin handshake (~150–300 ns).
3. Stub handler returns -> executes Linux `SYS_rt_sigreturn` to unwind the signal frame (~450–550 ns).

Two techniques in M7 eliminate `SIGSYS` + `rt_sigreturn` without requiring KVM:
- **K3 Syscall-Site Patching (`usertrap`):** Keeps the **full host OS process boundary** between guest stub and warden, but dynamically patches hot guest `syscall` sites on stub-private `MAP_PRIVATE` CoW text pages into a `jmp rel32` to a pure-userspace stub trampoline that speaks the exact same shared-memory spin protocol to the warden (**0 `SIGSYS`**, **0 `rt_sigreturn`**, **0 host kernel transitions** on hot sites).
- **K4 (In-Process Patched Trampoline + x86-64 MPK/PKU):** Collapses guest and warden into **one host OS process**, eliminating cross-process IPC entirely, and attempts to separate warden memory behind Intel/AMD hardware Memory Protection Keys (`WRPKRU`).

---

## 2. K3 Syscall-Site Binary Patching (`usertrap`) Design

### 2.1 Forward-Relocation Patching (Zero Red-Zone Clobber)

On x86-64, `syscall` (`0f 05`) is 2 bytes while a near jump (`jmp rel32`, `e9 <disp32>`) is 5 bytes. Using `call rel32` would push 8 bytes onto guest `RSP`, clobbering the 128-byte System V red zone. Instead, matching gVisor's `systrap/usertrap` design:

1. **Hot-site detection:** A guest `syscall` initially traps via `SECCOMP_RET_TRAP` (`SIGSYS`). After a hit threshold (e.g., 4 traps at the same `RIP`), the warden inspects the instruction immediately **following** `syscall` on the same 4 KiB page.
2. **Safe relocation check:** If the following instruction is >= 3 bytes, position-independent (no RIP-relative ModRM `mod=0, rm=5`, no branch/call/jump), and does not cross a page boundary (e.g., `48 83 c6 01` `add $1, %rsi` or `48 01 c2` `add %rax, %rdx` — standard GCC/Clang/musl/glibc idioms), the `[syscall_va .. syscall_va + 2 + post_len)` window is >= 5 bytes and safe to patch. Any site that fails this check (e.g., `syscall; nop` or `syscall; jmp`) is left untouched and falls back transparently to `SECCOMP_RET_TRAP` (`SIGSYS`).
3. **Per-site 32-byte micro-stub + RIP-relative `common_usertrap`:**
   - The stub maps a 32-bit-reachable RX trampoline table (within ±2 GiB of guest `.text`) adjacent to `VcpuShmPage` (64 KiB away), so `common_usertrap` reads/writes `VcpuShmPage` using **`[rip + disp32]`** operands with **zero stack pushes, zero red-zone touches, and zero clobbered argument/callee-saved registers** (strictly honoring the Linux x86-64 `syscall` ABI: only `rax`, `rcx`, `r11` are modified).
   - At the call site, `[syscall_va .. syscall_va + 2 + post_len)` is replaced with `e9 <rel32 to slot>` + `90` NOP padding.
   - `slot`: sets `rcx = next_rip` (architectural post-`syscall` RIP), loads `r11 = &slot_resume`, jumps to `common_usertrap`.
   - `common_usertrap`: writes syscall args + `rcx` + `rsp` to `VcpuShmPage`, publishes `STATE_STUB_EXIT` (`Release` store), spins (`pause`) waiting for warden's `STATE_WARDEN_CMD`, loads `rax = ret`, verifies warden did not redirect `RIP` (otherwise falls back cleanly to signal/slow path), and executes `jmp r11` -> `slot_resume` -> executes the relocated post-syscall instruction verbatim -> `jmp resume_va`.
4. **Snapshot & Rule H2 Preservation (`B:F7.2`):**
   - Guest `.text` pages in the stub are mapped **`MAP_PRIVATE`** over the shared backing `memfd` (never `MAP_SHARED`).
   - Patching a text page in the stub (`mprotect(RW)` -> write patch -> `mprotect(RX)`, preserving W^X) triggers a stub-private Linux CoW page copy; **the warden's shared backing `memfd` remains 100% byte-for-byte unpatched**.
   - Therefore, snapshots read from `ExtentPool` backing `memfd`s NEVER leak platform-specific trampoline bytes, preserving Rule H2 and cross-platform restore/move portability (`B:F7.2`).
5. **Security Boundary Preserved:**
   - The guest still executes in a separate jailed OS process under `SECCOMP_RET_TRAP` / `SECCOMP_RET_KILL_PROCESS` (with `mprotect` allowed only from the stub's sealed trusted code window or MM thread, never from guest `.text`).
   - Even a fully compromised guest thread can never read or write warden memory.

---

## 3. K4 (In-Process Patched Trampoline + x86-64 MPK/PKU) & Security Trade-Off

### 3.1 Hardware Availability Probe

K4 relies on x86-64 **Memory Protection Keys for User Pages (PKU/MPK)**:
- `CPUID(leaf=7, subleaf=0).ECX` bit 3 (`PKU`) advertises silicon support.
- `CPUID(leaf=7, subleaf=0).ECX` bit 4 (`OSPKE`) indicates the host kernel enabled `CR4.PKE` so `RDPKRU`/`WRPKRU` execute without `#UD` (`SIGILL`).
- Linux `SYS_pkey_alloc(0, 0)` (syscall `330`) allocates a hardware protection key (`1..15`).

On the x86-64 WSL2/Hyper-V development machine (`AMD Ryzen 9 9950X3D`, `Linux 6.18.58.1-microsoft-standard-WSL2`), **Hyper-V masks `PKU` and `OSPKE` off** (`CPUID(7,0).ECX: PKU=0, OSPKE=0`, `SYS_pkey_alloc(0, 0) -> -1 (ENOSPC, errno 28)`). Therefore:
- Real hardware `WRPKRU` domain switching **cannot be measured on this VM** and its cell is left explicitly empty with the exact reason.
- `benches/k3_patch_and_k4.rs` automatically executes real `WRPKRU` when run on a bare-metal Linux host with `OSPKE=1`, and on hosts without `OSPKE` measures the **K4 in-process patched-trampoline lower bound (explicitly labeled WITHOUT `WRPKRU`)** to bound the maximum possible gain over K3 patching.

### 3.2 Plain Security Trade-Off of K4 (Must Be Read Beside Any K4 Number)

Moving syscall handling into the guest's own process behind x86-64 MPK/PKU gives up the OS process boundary between guest and warden:

1. **`WRPKRU` is an unprivileged Ring-3 instruction (`B:F7.1`):** Any guest code that contains or dynamically emits the 3-byte opcode `0f 01 ef` (`wrpkru`) — JIT compilers (V8, PyPy, JVM, Cranelift/Wasm), Python `ctypes`/native extensions, or ROP/JOP gadgets in existing libraries — can execute `wrpkru` with `EAX = 0` and immediately unlock **full read/write access to all warden memory**. Defending against `wrpkru` requires scanning and binary-rewriting every executable page (breaking JITs and self-modifying code and creating a brittle x86-64 variable-length-decoding attack surface).
2. **One compromised guest thread owns the entire sandbox kernel (`B:F7.3`):** Because guest and warden share one virtual address space and one host process, a guest escape into warden memory corrupts all `rvisor-kernel-table` state, open host fds, network/volume capabilities, and control-socket credentials for the entire sandbox. Only the outer host jail (seccomp, user/mount/net namespaces, worker/pager protocol checks) remains between the guest and the host.
3. **M8 live upgrade hazard (`B:F7.3`):** Upgrading the warden under a running sandbox can no longer swap an independent warden process over `SCM_RIGHTS` `memfd`s; every running guest process has warden code mapped inside its own address space and must be paused and patched/re-execed in place.
4. **Architectural conclusion:** K4 is **NOT suitable for multi-tenant hosts** where sandboxes share a kernel without an outer VM boundary (`milestones.md` M7 Decision 2). K4 can only be considered if an outer VM/hardware boundary is the tenant boundary and the owner explicitly accepts guest-and-warden as a single trust domain.

---

## 4. Measurement Summary (`931ae5a`, 5 Quiet Runs, `--release`)

| Runtime / Mechanism | `getpid` median (min–max) | Trust Boundary |
|---|---:|---|
| native Linux | **78.8 ns** (78.2–79.8) | host kernel |
| `runsc --platform=systrap` (`release-20261123.2; spec: 1.2.1`) | **2,246.7 ns** (2,140.3–2,285.6) | separate stub process |
| `rvisor K3 unpatched` (`SeccompTrapPlatform`) | **1,513.8 ns** (1,456.0–1,539.7) | separate stub process |
| `rvisor K3 + syscall-site patching` (`usertrap`) | **78.6 ns** (48.6–89.5) | **separate stub process (preserved)** |
| `rvisor K4` (in-process + hardware `WRPKRU`) | *(empty — unavailable: `PKU=0 OSPKE=0`, `pkey_alloc=-ENOSPC`)* | **SINGLE process (guest+warden shared)** |
| `rvisor K4` lower bound (in-process + 16-XMM save, NO `WRPKRU`) | **3.6 ns** (3.6–3.6) | **SINGLE process (NO memory isolation)** |

**Decision:** **Adopt K3 syscall-site patching (`usertrap`) for non-KVM `SeccompTrapPlatform`, and reject K4 for multi-tenant sandboxes.** K3 patching delivers a **`19.3×` speedup** over unpatched `SeccompTrapPlatform` (`78.6 ns` vs `1,513.8 ns`) and **`28.6×`** over `runsc --platform=systrap` (`2,246.7 ns`) on the trap + IPC floor while preserving the separate jailed seccomp stub process and leaving `MAP_PRIVATE` backing `memfd`s unmutated (`B:F7.2`). K4 saves at most ~45–75 ns even at its zero-isolation lower bound while exposing warden memory to unprivileged `WRPKRU` (`B:F7.1`) and collapsing the sandbox trust boundary (`B:F7.3`).

*(See `crates/rvisor-kernel-platform/BENCHMARKS.md` "Without KVM: K3 Syscall-Site Patching (`usertrap`) & K4 (In-Process MPK/PKU)" for full 5-run details, caveats, hardware probe output, and representative raw logs.)*
