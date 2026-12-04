#![forbid(unsafe_code)]

//! Integration tests for [`rvisor_warden_volume::VolumeFs`] inside [`rvisor_kernel_fs::Vfs`].

mod basic_lifecycle;
mod durability_and_sync;
mod exit_and_regressions;
mod harness;
mod symlinks_and_renames;
