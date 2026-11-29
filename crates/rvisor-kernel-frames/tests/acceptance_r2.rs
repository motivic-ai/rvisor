//! Acceptance tests for Package R2 (`rvisor-kernel-frames` v0).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R2"]
fn r2_extent_allocation_via_host_and_extent_run_conversion() {
    // Required behaviour:
    // Allocate extents strictly through rvisor_kernel_core::Host, produce plain
    // rvisor_kernel_core::ExtentRun descriptors for Platform::map, and verify
    // releasing the last reference returns the backing region via Host::release_region.
    unimplemented!("R2: implement Host-backed extent allocation and ExtentRun conversion");
}

#[test]
#[ignore = "acceptance: G1 R2"]
fn r2_range_refcount_frees_unmapped_subrange() {
    // Required behaviour:
    // Allocate a multi-page extent run (e.g. 16 pages), share it between two
    // holders, then release 15 of the 16 pages across both holders so only 1 page
    // remains referenced. Verify the 15 unreferenced pages are reclaimed/accounted
    // as free while the surviving page retains its exact bytes.
    unimplemented!("R2: implement range-based extent reference counting and partial release");
}

#[test]
#[ignore = "acceptance: G1 R2"]
fn r2_extent_copy_and_software_dirty_set() {
    // Required behaviour:
    // Copy data between extents and write into guest extents through the warden
    // write path. Verify bytes match, the software dirty set records every
    // written 4 KiB page (and no untouched pages), and draining the dirty set
    // clears it cleanly for the next pass.
    unimplemented!("R2: implement extent-level copy and software dirty-page tracking");
}

#[test]
#[ignore = "acceptance: G1 R2"]
fn r2_nonfaulting_load_store_cas_and_bulk_copy() {
    // Required behaviour:
    // Exercise non-faulting volatile/atomic load, store, compare-and-swap (both
    // matching and mismatching expected values), and out-of-line bulk copy on
    // resident extents without forming Rust &[u8]/&mut [u8] references over
    // guest memory. Verify accessing a non-resident offset returns WouldFault.
    unimplemented!("R2: implement non-faulting guest memory load, store, CAS, and bulk copy");
}

#[test]
#[ignore = "acceptance: G1 R2"]
fn r2_no_leaked_extents_after_teardown() {
    // Required behaviour:
    // Allocate, split, copy, and release a mix of single-page and multi-page
    // extents, then assert allocated frame count and Host region count return to 0.
    unimplemented!("R2: verify zero leaked extents or Host regions after teardown");
}
