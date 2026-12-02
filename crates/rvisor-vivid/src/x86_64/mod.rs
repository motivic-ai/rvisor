//! x86-64 memory layout, Linux 64-bit direct-boot setup, and KVM machine loop.

pub mod boot;
pub mod layout;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod machine;

pub use boot::{BootConfig, BootEntry, MAX_VCPUS, virtio_mmio_cmdline, write_boot_data};
pub use layout::ram_regions;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use machine::{
    AgentChannelConfig, ConsoleConfig, ConsoleOutput, DEFAULT_OUTPUT_CAPACITY, ExitCounters,
    ExtraDevices, FatalExit, LazyMapped, MachineConfig, MachineExit, Mapped, MappedMemory,
    MappedPrepare, MappedResolver, MappedSink, PreparedMachine, X86_64Machine,
};
