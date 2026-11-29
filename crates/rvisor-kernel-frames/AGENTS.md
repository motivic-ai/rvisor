# `rvisor-kernel-frames` — Package R2

## Goal

Implement `rvisor-kernel-frames` v0 — guest memory extents, range reference counting, extent-level copy, non-faulting guest memory primitives, and software dirty tracking:

- **Extent allocator over `Host`:** Allocate and release guest memory backing regions exclusively via `rvisor_kernel_core::host()` (Rule H1) and produce plain `rvisor_kernel_core::ExtentRun` descriptors for `Platform::map`.
- **Range-based reference counts:** Track reference counts by page range within an extent (measure and pick between a range map vs sparse per-frame counts) so partially unmapping a shared run immediately frees the unmapped subrange.
- **Extent-level copy and software dirty set:** Copy bytes at the extent level and maintain a software dirty-page set recording every warden write to guest memory (drainable on snapshot/pass and merged with platform dirty logs).
- **Non-faulting guest memory primitives:** Provide single-fetch volatile/atomic load and store, atomic compare-and-swap (for futex), and an out-of-line bulk copy routine over resident extents that returns `WouldFault` instead of blocking when a range is not resident.

`unsafe` is allowed in this crate (repo rule 5); keep it tightly contained and sound.

## Needs Merged First

- `R1` (`rvisor-kernel-table`) — you can begin implementation against the step-0 stub and integrate once `R1` lands.

## Acceptance Command

```sh
cargo xtask test rvisor-kernel-frames acceptance_r2
```

Fill in every test body in `tests/acceptance_r2.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`.

## Known Hazards

- **Never form Rust references (`&[u8]` / `&mut [u8]`) over guest memory:** A running guest vCPU can mutate its own memory concurrently with the warden, which violates Rust's aliasing and data-race rules if slices or references are formed over guest pages. Fetch typed values once via volatile/atomic loads into warden memory, and route bulk copies through one out-of-line raw-pointer routine.
- **Warden writes bypass guest page tables:** Neither host write-protection faults nor KVM's dirty log see writes made directly by the warden into backing extents. Every warden write into guest memory MUST mark the affected 4 KiB pages in the software dirty set.
- **Range counts, not whole-extent counts:** If a guest maps a 16 MiB shared run and unmaps all but one 4 KiB page, whole-extent refcounting leaks ~16 MiB. Count references by range so unmapped pages return to the allocator.
- **No crate cycles (Rule H1):** `rvisor-kernel-frames` depends on `core` and `table`, never on `rvisor-kernel-platform` or `rvisor-kernel-mm`. Virtual-address translation and CoW breaking belong in `rvisor-kernel-mm` (R5), which calls down into `rvisor-kernel-frames`.
