# Vivid Machine Core: Design

**Status:** Design. Nothing here is measured yet, and no number in this document is a result. Sections marked *decided* cite where; everything else is a proposal from the platform-x86 lead.
**Owner swath:** `platform` (`rvisor-kernel-platform`, and the new `rvisor-vivid`). Joins: network (virtio-net), devex (guest agent), control (worker spawn), gpu (passthrough), storage (root disk), kernel (nothing in the first machine).
**Threads:** #1362 (scope), #7 (cross-ISA interface), #1381 (crate and `unsafe` boundary), #1365 (agent), #1388 (guest kernel and root filesystem).

---

## 1. What Vivid is, and is not

Vivid is a second job runtime beside the warden. A warden is a userspace Linux kernel: the guest is one process tree and rvisor implements its system calls. Vivid is a virtual machine monitor: the guest is a whole operating system with its own kernel, and rvisor implements a small machine around it. The product target is Linux and Windows guests reachable as an interactive desktop; the first machine is a Linux guest that reaches an `exec` through the guest agent.

`KvmPlatform` (K1) is not a starting point for the machine. It runs Ring-3 code with no guest kernel, owns the guest page tables, and has no interrupt controller or device model. What the two share is the KVM plumbing underneath, which is why that plumbing is being pulled out first (section 3).

## 2. Decided

| Decision | Where |
|---|---|
| New crate `rvisor-vivid`, carrying `#![forbid(unsafe_code)]`. All KVM and guest-memory `unsafe` stays in `rvisor-kernel-platform/src/kvm/`. | Owner, #1381 |
| Linux direct kernel boot first. Windows and UEFI stay in scope, as a later proposal. | Owner, #1381 |
| Each ISA owns the order of VM, vCPU and interrupt-controller creation, and of save and restore. | Platform leads, #7 |
| The `JobRuntime::Vivid` byte is proposed only after a standalone boot to guest exec is on `main`. | #1362 |
| The agent channel is a second virtio console device; the agent is devex's and can run as PID 1. | #1365, #1388 |
| The guest kernel and root filesystem are built by `cargo xtask fixtures --vivid`; platform-x86 writes it, devex reviews the `xtask` part. | Devex, #1388 |
| The VM and vCPU configuration is plain data kept beside the saved state; `restore` checks the machine against it. | Platform leads, #7 |

## 3. Layers

```
rvisor-vivid (new, safe Rust)          machine loop, virtio-mmio transport, console, block,
                                        guest description (boot_params / DTB), VM save and restore
rvisor-kernel-platform::kvm (unsafe)    Kvm, Vm, VcpuFd, VmExit, Kicker, GuestRam, MachineArch
  kvm/x86_64/, kvm/arm64/               one impl MachineArch each
Linux KVM
```

The platform crate offers only safe public functions. `rvisor-vivid` never sees a KVM descriptor or a pointer into guest memory.

### 3.1 The interface (#7)

```rust
pub struct Machine<A: MachineArch + ?Sized> {
    pub vm: Vm,
    pub vcpus: Vec<VcpuFd>,
    pub irqchip: A::IrqChip,
    pub config: (A::VmConfig, Vec<A::VcpuConfig>),
}

pub trait MachineArch {
    type VmConfig: Clone + PartialEq;
    type VcpuConfig: Clone + PartialEq;
    type IrqChip; type BootState;
    fn build(kvm: &Kvm, vm: &Self::VmConfig, vcpus: &[Self::VcpuConfig]) -> Result<Machine<Self>, PlatformError>;
    fn set_boot_state(vcpu: &VcpuFd, boot: &Self::BootState) -> Result<(), PlatformError>;
    fn irq_line(chip: &Self::IrqChip, device_index: u32) -> Option<u32>;
    fn flush_to_guest_ram(m: &Machine<Self>) -> Result<(), PlatformError>;
    fn save(m: &Machine<Self>, out: &mut Vec<u8>) -> Result<(), PlatformError>;
    fn restore(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError>;
}
```

Why `build` is one function: x86-64 KVM refuses `KVM_CREATE_IRQCHIP` once a vCPU exists, and arm64 KVM refuses a vCPU once the vGIC is initialised. Both were observed on 2026-12-01 and are recorded on #7. Save and restore have the same shape of problem (the x86-64 clock against the TSC registers, the arm64 vGIC CPU registers against the vCPU register list), so they are one blob per ISA as well.

`restore` cannot build the machine it restores into: the IPA size and vGIC addresses on arm64, and the CPUID on x86-64, have to be given at `build`, before the blob is read. So the two configuration types are plain data with a versioned byte encoding per ISA. The monitor stores them in its manifest beside the blob and builds the destination machine from them; placement compares the same data against a destination host. `save` records the configuration at the head of the blob, and `restore` refuses a machine built from a different one before it sets anything. `restore` is called once, on a freshly built machine whose vCPUs have never entered the guest; both ISAs refuse parts of it otherwise.

**Sharing.** The monitor runs one thread per vCPU, and `save` needs every vCPU at once, so `Machine` is shared by reference and nothing is moved out of it. `VcpuFd::run` takes `&self`, refuses a second concurrent caller, and returns the exit by value: no reference into the `kvm_run` page leaves the platform crate. Each `VcpuFd` records whether it is inside `run` and whether it has ever entered the guest; `save` and `flush_to_guest_ram` refuse while any vCPU is inside `run`, and `restore` refuses once any has run.

`set_boot_state` taking `&Self::BootState`, `irq_line` returning `Option`, and the `config` field were posted on #7 after the platform-arm64 lead accepted the trait and are not yet confirmed there. `BootState` is per ISA because the entry conditions are: x86-64's 64-bit entry needs a page-table root, segment state and the `boot_params` address in `rsi`; arm64 needs the entry address and the device-tree address.

Devices see three things from the platform, all ISA-neutral: MMIO exits, `ioeventfd` (a guest write that signals a descriptor without an exit), and `irqfd` on an interrupt line number. Port I/O exists only as an x86-64 `VmExit` variant, for the legacy serial port and reset.

### 3.2 Guest memory

Guest RAM is one or more shareable backing regions in `BackingRegistry`, the same kind the warden uses, mapped into the VM as memslots and into the monitor through `GuestRam`, a bounds-checked accessor that copies bytes with raw pointers and never forms a Rust reference over memory the guest can write. Using backing regions means region export and the pager apply to a VM without new mechanisms.

**Lifetime.** `Vm::set_ram` takes shared ownership of the `GuestRam` and the `Vm` keeps it until the VM descriptor is closed. A memslot names host addresses; if the mapping went away first and the range were reused, the guest would reach monitor memory. No safe caller can cause that.

**Dirty tracking** needs two things the first interface pull request does not have, and is its own pull request before `save` is used for anything incremental:

- KVM wants the dirty ring enabled before the first vCPU exists, so it is a `VmConfig` field and `build` enables it. It cannot be switched on later on the `Machine`.
- KVM records only what the guest writes. What a device writes through `GuestRam` (a block read, console input) is recorded by `GuestRam` itself, and the machine's dirty set is the union of the two. Whether that record is a bitmap in `GuestRam` or the host's own tracking of the backing region is decided by measurement in that pull request.

A full snapshot needs neither.

## 4. The first x86-64 machine

All of this is proposal until the boot proof.

| Item | Choice | Reason |
|---|---|---|
| Interrupts | In-kernel LAPIC, IOAPIC, PIC and PIT (`KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`) | No interrupt-controller emulation in the monitor; `irqfd` needs it. |
| Devices | virtio over MMIO, named on the kernel command line (`virtio_mmio.device=...`) | No PCI and no ACPI needed to find them. |
| Device window | MMIO below 4 GiB, RAM split around it | Leaves the IOAPIC and LAPIC addresses where the guest expects them. |
| Boot | Uncompressed kernel image loaded by its program headers, 64-bit entry, `boot_params` and command line in low memory, an identity page table for the first 1 GiB written by the monitor | The kernel does no decompression and no mode switches before its own entry. |
| Processors | A multiprocessor table in low memory | Linux needs it, absent ACPI, to find more than one CPU and the IOAPIC. |
| Console | virtio console as `hvc0`; an optional 8250 on port I/O for early kernel messages | The 8250 is a few registers and only for debugging. |
| Agent channel | A second virtio console, `/dev/hvc1` | #1365. |
| Root disk | virtio block over a file, read-write | Storage decides how an image digest becomes that file. |
| Clock | KVM paravirtual clock and the TSC, both from KVM's supported CPUID | Nothing to emulate. |
| Reset and power-off | The keyboard-controller reset pulse on port I/O (`reboot=k` on the command line) becomes `SystemEvent::Reset`. Power-off is the agent saying so on its channel and then resetting. | One port, no ACPI. Without ACPI a Linux power-off ends in `hlt` with interrupts off, which never leaves the guest under an in-kernel interrupt controller, so the guest must not be left to do that. |

arm64 differs where it must and nowhere else: a vGICv3 instead of the IOAPIC, PSCI for processors and power, a device tree instead of `boot_params` and the processor table, and no port I/O at all. Its machine is the platform-arm64 lead's, developed for correctness under emulated EL2 until an arm64 host with KVM exists (#1373).

### 4.1 Threads

One thread per vCPU, owned by `rvisor-vivid`, each looping on `VcpuFd::run`. One thread per device queue set, woken by `ioeventfd` and raising interrupts through `irqfd`, so the common virtio path costs no exit to the vCPU thread. Pausing the machine is a `Kicker::kick` on every vCPU and a wait for each to report it has left `run`.

### 4.2 Snapshot and restore

1. Ask the agent to quiesce and wait for its acknowledgement (#1365).
2. Kick every vCPU out of the guest and stop the device threads at a queue boundary.
3. `flush_to_guest_ram`, then the last pass over dirty RAM.
4. `save` for the ISA blob; the monitor serialises the machine configuration and its own device state (virtio feature bits, queue addresses and indices) beside it.

Restore is the reverse: `build` from the stored configuration, register the RAM, `restore`, then the device state, then run, then tell the agent to resume so it thaws what it froze in step 1 (#1365). If the agent refuses to quiesce, or does not answer in time, the snapshot fails and the guest keeps running.

Memory snapshots are specific to the runtime and pinned to the Vivid build. Restore placement needs a CPU-feature superset and, at first, the same instance type; `CpuFeatures::is_superset_of` already expresses the first half. A filesystem-only snapshot is a copy of the disk taken at step 2 and does not involve the ISA blob.

### 4.3 What the first machine leaves out

PCI, ACPI, firmware, Windows, vCPU hot-add, memory ballooning, huge-page backing, device passthrough, and live migration. Each returns as its own proposal with a measurement that justifies it. GPU passthrough additionally needs a host with both KVM and a GPU, which the fleet does not have yet.

## 5. Proof and measurement

The proof that gates the runtime byte: a stock Linux kernel boots under `rvisor-vivid` on an x86-64 KVM host and runs a command through the agent; a process holding a value in RAM and an open file offset survives snapshot and restore.

The guest is the fixture `cargo xtask fixtures --vivid` builds (#1388): a pinned kernel with one minimal configuration per architecture, and an ext4 root filesystem written without root privileges from the pinned static busybox plus the agent, which runs as PID 1. The kernel is the 6.1 series, the one the Firecracker reference in #1353 was measured on, unless something in Vivid needs newer. The kernel build stays out of the default CI test step; tests that need the fixture skip with a printed reason when it is absent.

The isolated comparison is against Firecracker on the same host, with the same kernel, root filesystem and workload, from a committed bench in the Vivid crate that takes the Firecracker binary as an argument and records its release:

- boot to first successful exec
- exec latency
- warm and cold restore to useful work, pause duration, bytes transferred
- idle and active host RAM per VM
- virtio throughput, latency and host CPU against the stock implementation

The end-to-end comparison through the SDK, including the Modal column, is devex's and lives in `rvisor-bench`. The two sets of timings are reported separately.

Hosts today are cloud VMs with nested virtualisation. Numbers from them compare Vivid with Firecracker on that host and say nothing about bare metal; the bare-metal request is #261.

## 6. Sequence

1. Split `kvm/x86_64.rs` into ISA-neutral and x86-64 files (#1393, merged).
2. Owned handles `Kvm`, `Vm`, `RunPage`; `KvmPlatform` moved onto them (#1428).
3. The public interface of section 3.1 with the x86-64 implementation of `build`, exits, `irqfd` and `ioeventfd`, tested with hand-written guest code; then, as a second pull request, `flush_to_guest_ram`, `save`, `restore` and the configuration encoding with a round-trip test; then dirty tracking for a machine (section 3.2). The platform-arm64 lead reviews all three.
4. `rvisor-vivid`: the machine of section 4, up to a shell on `hvc0`. The guest kernel and root filesystem fixture (#1388) lands with it.
5. Agent channel, block device and the boot-to-exec proof; the Firecracker bench.
6. The `JobRuntime::Vivid` `[contract]` pull request.

Network's virtio-net joins after step 4's transport passes a frame loopback test. Control's worker spawn follows step 6.

## 7. Open questions

- **Injected files.** The brief asks for runtime-injected files in an ephemeral layer at boot. A second read-only block device assembled by the worker is the simplest carrier; a shared filesystem device is the alternative. Not needed for the boot proof.
- **Idle memory per VM.** Free-page reporting or a balloon is the usual answer and is left out of the first machine; the idle-RAM measurement in section 5 decides how soon it returns.
- **CPU model for restore.** Passing KVM's supported CPUID through gives the fastest guest and the narrowest restore placement. Masking to a baseline widens placement at some cost, and needs a CPU profile for a whole guest: `CpuFeatures::guest_view()` is the warden's projection for Ring-3 code and is not that. Decide with the restore measurements.
- **A guest that stops without saying so.** A guest that halts with interrupts off, or spins, never returns to the monitor on its own. The first machine has no watchdog; the worker's job deadline is the backstop.
- **Windows.** Needs firmware, ACPI, and almost certainly PCI. Whether the firmware is an existing one or written here is a question for its own proposal.
