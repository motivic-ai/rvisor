# `rvisor-kernel-mm` — Package R5

## Goal

Implement `rvisor-kernel-mm` v0 — guest virtual address spaces, mappings, page faults, virtual-address guest copy, `brk`/anonymous `mmap`/`munmap`/`mprotect`, and the fixed Rule H2 signal-return trampoline mapping:

- **Address-space and mapping tables:** Store address spaces and virtual memory areas (VMAs) in `rvisor-kernel-table` tables with two distinct locks ordered per `rvisor_kernel_core::LockLevel`: `AddressSpaceMapping` (protects the VMA tree) and `AddressSpaceActive` (protects active hardware/platform mappings and resident guest copies).
- **Rule H2 layout and trampoline mapping:** Enforce `ARM64_LAYOUT` on every mapping operation (rejecting `low_reserved`, `vdso_reserved`, and `stub_reserved`). Every new address space maps the fixed signal-return trampoline page read+execute (never writable) at `ARM64_LAYOUT.sigreturn_trampoline_page`, and prevents guest `munmap`/`mprotect` from altering it.
- **Page-fault path:** Handle `Exit::Fault { addr, access }` cleanly, releasing `AddressSpaceMapping` before calling `Platform::map` / `Platform::protect` (downgrading `AddressSpaceActive` where beneficial) and resolving imprecise `Access::UNKNOWN` faults from `ptrace` by inspecting the permissions already installed on the page.
- **Guest copy by virtual address:** Translate guest virtual addresses under `AddressSpaceActive` held shared, break copy-on-write sharing if the extent is shared, and delegate resident copies (and software dirty-page marking) to `rvisor-kernel-frames` (`R2`). If a page is non-resident (`WouldFault`), drop all locks, resolve the fault, and retry.
- **Anonymous mappings and `brk`:** Support `brk`, anonymous `mmap` (including `MAP_FIXED`), `munmap` (including splitting/trimming existing mappings), and `mprotect`.

Keep the crate `#![forbid(unsafe_code)]`.

## Needs Merged First

- `R1` (`rvisor-kernel-table`), `R2` (`rvisor-kernel-frames`), `R4` (`rvisor-kernel-task`); `R3` (`rvisor-kernel-platform`) for the Linux integration test.

## Acceptance Command

```sh
cargo xtask linux-test rvisor-kernel-mm acceptance_r5
```

Fill in every test body in `tests/acceptance_r5.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`.

## Known Hazards

- **`ptrace` does not distinguish read vs write faults:** A read fault and a write fault both arrive with `Access::UNKNOWN`. Because the address space knows what protection it installed for the page, a second fault on a page already mapped readable (with writable VMA permissions) must be treated as a write fault that breaks sharing and upgrades to RW. Test explicitly by reading a shared page, then writing it.
- **Every warden write to guest memory must break sharing AND mark software dirty:** Warden copies bypass guest page tables, so write-protection and KVM dirty logs never observe them. Always break CoW sharing before writing and ensure `R2` marks the written 4 KiB pages dirty.
- **Copy vs `fork` race:** Checking whether an extent is unshared, dropping locks, and then writing allows a concurrent `fork` to share the extent in between and corrupt the child's memory. Hold `AddressSpaceActive` shared across resident non-faulting copies so `fork` (which takes it exclusive) cannot interleave.
- **No guard held across a blocking fault:** Never hold `AddressSpaceMapping`, `AddressSpaceActive`, or any other lock while waiting for a non-resident page to be faulted in.
- **Trampoline address immutability (Rule H2):** Never relocate `sigreturn_trampoline_page` dynamically; its address is persisted in guest signal frames.
- **A refused `Platform::unmap` or `Platform::protect` leaves the space untrusted (#1962):** The platform may still map a span it refused to unmap, so its slices are held on the `SpaceSlot` and released only when the space is destroyed; never release them on the error path. `PlatformOps` records the refusal per space, and from then on a fault, `fork_cow` and `write_protect_address_space` on that space return the platform error. Do not record a protection for a span whose `protect` was refused: `handle_fault` answers `AlreadyMapped` from `installed_prot`, so a recorded protection the host does not have is a fault loop.
