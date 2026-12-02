//! arm64 memory layout, flat kernel `Image` loader, FDT writer, Linux direct-boot setup,
//! and KVM machine loop.

pub mod boot;
pub mod fdt;
pub mod image;
pub mod layout;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub mod machine;

pub use boot::{BootConfig, BootEntry, write_boot_data};
pub use fdt::FdtWriter;
pub use image::load_image_kernel;
pub use layout::{MAX_VCPUS, MAX_VIRTIO_DEVICES, ram_regions};
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use machine::{
    AgentChannelConfig, Arm64Machine, ConsoleConfig, ConsoleOutput, DEFAULT_OUTPUT_CAPACITY,
    ExitCounters, ExtraDevices, FatalExit, LazyMapped, MachineConfig, MachineExit, Mapped,
    MappedMemory, MappedPrepare, MappedResolver, MappedSink, PreparedMachine,
};
