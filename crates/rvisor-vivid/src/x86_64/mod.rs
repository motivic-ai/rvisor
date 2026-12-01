//! x86-64 memory layout and Linux 64-bit direct-boot setup.

pub mod boot;
pub mod layout;

pub use boot::{BootConfig, BootEntry, MAX_VCPUS, virtio_mmio_cmdline, write_boot_data};
pub use layout::ram_regions;
