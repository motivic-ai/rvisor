//! Integration tests for `Machine::restore_partial` (x86-64) and `RamImage`.
//!
//! Compiled only on `x86_64-unknown-linux-*`. Tests requiring `/dev/kvm`, kernel-mode
//! `userfaultfd`, or the Vivid Linux guest fixture print their skip reason and pass when the
//! host feature or fixture is absent.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![forbid(unsafe_code)]

mod faults;
mod helpers;
mod linux_boot;
mod unit;
