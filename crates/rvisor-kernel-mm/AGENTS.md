# `rvisor-kernel-mm`

Guest virtual address spaces, VMA mappings, extent-backed `FileContent` page cache and reverse maps, copy-on-write, page-fault resolution (`SIGSEGV` / `SIGBUS`), virtual-address guest copy, device/pinned mappings, and the fixed Rule H2 signal-return trampoline mapping.

The crate is `#![forbid(unsafe_code)]`.

## Architecture Invariants

- **Columnar tables and lock ordering:** `AddressSpace`, `Mapping`, and `FileContent` rows live in `rvisor-kernel-table` tables with per-row locks strictly ordered by `rvisor_kernel_core::LockLevel`:
  `AddressSpaceMapping (40) < FileContent (50) < AddressSpaceActive (100) < ExtentMap (110)`.
- **Derived VMA index:** Mirrors canonical `Table<Mapping>` rows in a sorted vector for O(log N) fault lookup and top-down gap allocation (see `BENCHMARKS.md`).
- **Rule H2 layout and immutable trampoline:** Every mapping operation enforces `platform.layout()` (rejecting `low_reserved`, `vdso_reserved`, and `stub_reserved`). Every new address space maps the fixed signal-return trampoline page read+execute (never writable) at `layout.sigreturn_trampoline_page`, and prevents guest `munmap`/`mprotect` from altering it.
- **Page-fault path:** Handles `Exit::Fault { addr, access }` for anonymous, file-backed (`MAP_SHARED` / `MAP_PRIVATE`), and device mappings, releasing `AddressSpaceMapping` before calling `Platform::map` / `Platform::protect`, resolving imprecise `Access::UNKNOWN` faults from `ptrace` via installed page protections, and invoking lazy `FileBacking::page_in` with zero kernel locks held.
- **Guest copy by virtual address:** Translates and copies resident ranges under `AddressSpaceActive` held shared, breaks copy-on-write sharing before warden writes, and delegates resident copies (and software dirty-page marking) to `rvisor-kernel-frames`. If a page is non-resident (`WouldFault`), drops all locks, resolves the fault, and retries.
- **Reverse map (`FileContent`):** Tracks all `AddressSpace` mappings of a `FileContent` so `truncate_file`, `MAP_SHARED` extent copy-up, and snapshot write-protection invalidate or downgrade active mappings synchronously without acquiring `AddressSpaceMapping`.

## Module Layout

- `src/space.rs` — `MmManager`, address-space lifecycle, `brk`, anonymous `mmap`/`munmap`/`mprotect`/`mremap`/`madvise`, `fork_cow`, anonymous fault handling, and virtual-address guest copy.
- `src/file_mm/` — `FileContent`-backed memory management on `MmManager`:
  - `mod.rs` — submodule declarations.
  - `lifecycle.rs` — `FileContent` creation, cloning, destruction, queries, resident-extent inspection, and slot/metadata helpers.
  - `io.rs` — `read_file`, `write_file`, `truncate_file`, and partial-page tail-zeroing helpers.
  - `mmap.rs` — file-backed `mmap` (`MAP_SHARED` / `MAP_PRIVATE`) and `prefault_file_range`.
  - `fault.rs` — file-backed page-fault resolution (`SIGBUS`, `MAP_SHARED`, `MAP_PRIVATE` CoW, fault-around, `ptrace` imprecise access).
  - `page_in.rs` — lazy `FileBacking` page-in, sparse zero-run population, and `MAP_SHARED` copy-up.
  - `rmap.rs` — reverse-map maintenance, synchronous invalidation, and snapshot write-protection (`write_protect_file_content`, `write_protect_address_space`).
- `src/file_content.rs` — `FileContentSlot`, `FileExtentMap`, `ReverseMap`, and `FileBacking` trait.
- `src/active.rs` — per-address-space active resident runs (`ActiveState`, `ActiveRun`).
- `src/vma.rs` — derived sorted VMA index and range validation helpers.
- `src/types.rs` — mapping flags, VMA metadata, alignment, and ABI protection conversion.
- `src/error.rs` — `MmError`, `FaultError`, and `FaultResolution`.
- `src/trampoline.rs` — Rule H2 signal-return trampoline definitions (arm64 / x86-64).
- `src/device.rs` — device-backed mappings (`DeviceIo`, `DeviceMapping`).
- `src/guest_word.rs` — atomic guest-word and shared-futex backing resolution.
- `src/pinned.rs` — pinned guest-memory backing for DMA / host I/O.
- `src/platform_ops.rs` — `PlatformOps` wrapper tracking per-space unmap/protect refusals.

## Testing

```sh
cargo xtask linux-test rvisor-kernel-mm
cargo xtask check
```

## Known Hazards

- **`ptrace` does not distinguish read vs write faults:** A read fault and a write fault both arrive with `Access::UNKNOWN`. Because the address space knows what protection it installed for the page, a second fault on a page already mapped readable (with writable VMA permissions) must be treated as a write fault that breaks sharing and upgrades to RW. Test explicitly by reading a shared page, then writing it.
- **Every warden write to guest memory must break sharing AND mark software dirty:** Warden copies bypass guest page tables, so write-protection and KVM dirty logs never observe them. Always break CoW sharing before writing and ensure `rvisor-kernel-frames` marks the written 4 KiB pages dirty.
- **Copy vs `fork` race:** Checking whether an extent is unshared, dropping locks, and then writing allows a concurrent `fork` to share the extent in between and corrupt the child's memory. Hold `AddressSpaceActive` shared across resident non-faulting copies so `fork` (which takes it exclusive) cannot interleave.
- **No guard held across a blocking fault:** Never hold `AddressSpaceMapping`, `AddressSpaceActive`, or any other lock while waiting for a non-resident page to be faulted in.
- **Trampoline address immutability (Rule H2):** Never relocate `sigreturn_trampoline_page` dynamically; its address is persisted in guest signal frames.
- **A refused `Platform::unmap` or `Platform::protect` leaves the space untrusted (#1962):** The platform may still map a span it refused to unmap, so its slices are held on the `SpaceSlot` and released only when the space is destroyed; never release them on the error path. `PlatformOps` records the refusal per space, and from then on a fault, `fork_cow` and `write_protect_address_space` on that space return the platform error. Do not record a protection for a span whose `protect` was refused: `handle_fault` answers `AlreadyMapped` from `installed_prot`, so a recorded protection the host does not have is a fault loop.
