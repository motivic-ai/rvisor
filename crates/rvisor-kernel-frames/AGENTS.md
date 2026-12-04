# `rvisor-kernel-frames`

Guest memory extents, range reference counting, extent-level copy, non-faulting guest memory primitives, and software dirty-page tracking.

## Architecture & Module Layout

- `pool.rs`: Extent allocator over `rvisor_kernel_core::host()` producing plain `rvisor_kernel_core::ExtentRun` descriptors for `Platform::map`, plus extent-level copy.
- `refcount.rs`: Range-based page reference counting within extents so partially unmapping a shared run immediately frees the unmapped subrange.
- `dirty.rs`: Software dirty-page set recording every warden write to guest memory (drainable on snapshot/pass and merged with platform dirty logs).
- `raw_mem.rs`: Non-faulting guest memory primitives (single-fetch volatile/atomic load and store, atomic CAS for futex, and out-of-line bulk copy over resident extents returning `WouldFault` when not resident).
- `error.rs`: Error types (`WouldFault`, host allocation errors, bounds errors).

`unsafe` is allowed in this crate (repo rule 4); keep it tightly contained, well-commented with `// SAFETY:`, and sound.

## Test Commands

```sh
cargo xtask test rvisor-kernel-frames
cargo xtask linux-test rvisor-kernel-frames
```

## Key Invariants & Hazards

- **Never form Rust references (`&[u8]` / `&mut [u8]`) over guest memory:** A running guest vCPU can mutate its own memory concurrently with the warden, violating Rust's aliasing and data-race rules if slices or references are formed over guest pages. Fetch typed values once via volatile/atomic loads into warden memory, and route bulk copies through one out-of-line raw-pointer routine.
- **Warden writes bypass guest page tables:** Neither host write-protection faults nor KVM's dirty log see writes made directly by the warden into backing extents. Every warden write into guest memory MUST mark the affected 4 KiB pages in the software dirty set.
- **Range counts, not whole-extent counts:** If a guest maps a 16 MiB shared run and unmaps all but one 4 KiB page, whole-extent refcounting leaks ~16 MiB. Count references by range so unmapped pages return to the allocator.
- **Dependency boundary (Rule H1):** `rvisor-kernel-frames` depends only on `rvisor-kernel-core` — never on `rvisor-kernel-platform` or `rvisor-kernel-mm`. Virtual-address translation and CoW breaking belong in `rvisor-kernel-mm`.
