//! arm64 memory layout, flat kernel `Image` loader, FDT writer, and Linux direct-boot setup.

pub mod boot;
pub mod fdt;
pub mod image;
pub mod layout;

pub use boot::{BootConfig, BootEntry, write_boot_data};
pub use fdt::FdtWriter;
pub use image::load_image_kernel;
pub use layout::{MAX_VCPUS, MAX_VIRTIO_DEVICES, ram_regions};
