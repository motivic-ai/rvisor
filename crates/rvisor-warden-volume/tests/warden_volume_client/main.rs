#![forbid(unsafe_code)]

//! Integration tests for [`rvisor_warden_volume::SharedVolumeMount`] and protocol/session layers.

mod dir_leases;
mod file_io_and_leases;
mod harness;
mod locks_and_mmap;
mod recalls_and_sync;
mod snapshot_resume_clone;
