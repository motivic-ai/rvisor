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
    pub vcpus: Vec<VcpuFd>,
    pub irqchip: A::IrqChip,
    pub config: (A::VmConfig, Vec<A::VcpuConfig>),
    pub vm: Vm,
}

pub trait MachineArch {
    type VmConfig: Clone + PartialEq;
    type VcpuConfig: Clone + PartialEq;
    type IrqChip; type BootState;
    fn build(kvm: &Kvm, vm: &Self::VmConfig, vcpus: &[Self::VcpuConfig]) -> Result<Machine<Self>, PlatformError>;
    fn set_boot_state(m: &Machine<Self>, boot: &Self::BootState) -> Result<(), PlatformError>;
    fn irq_line(chip: &Self::IrqChip, device_index: u32) -> Option<u32>;
    fn flush_to_guest_ram(m: &Machine<Self>) -> Result<(), PlatformError>;
    fn save(m: &Machine<Self>, out: &mut Vec<u8>) -> Result<(), PlatformError>;
    fn restore(m: &Machine<Self>, state: &[u8]) -> Result<(), PlatformError>;
}
```

Why `build` is one function: x86-64 KVM refuses `KVM_CREATE_IRQCHIP` once a vCPU exists, and arm64 KVM refuses a vCPU once the vGIC is initialised. Both were observed on 2026-12-01 and are recorded on #7. Save and restore have the same shape of problem (the x86-64 clock against the TSC registers, the arm64 vGIC CPU registers against the vCPU register list), so they are one blob per ISA as well.

`restore` cannot build the machine it restores into: the IPA size and vGIC addresses on arm64, and the CPUID on x86-64, have to be given at `build`, before the blob is read. So the two configuration types are plain data with a versioned byte encoding per ISA. The monitor stores them in its manifest beside the blob and builds the destination machine from them; placement compares the same data against a destination host. `save` records the configuration at the head of the blob, and `restore` refuses a machine built from a different one before it sets anything. `restore` is called once, on a freshly built machine whose vCPUs have never entered the guest; both ISAs refuse parts of it otherwise.

**Sharing.** The monitor runs one thread per vCPU, and `save` needs every vCPU at once, so `Machine` is shared by reference and nothing is moved out of it. Each `VcpuFd` has one exclusive guard:

- `VcpuFd::run(&self)` takes it for the whole call and fails at once if it is held. The exit comes back by value; no reference into the `kvm_run` page leaves the platform crate. Completing an MMIO read or a port input writes the run page under the same guard.
- `set_boot_state`, `flush_to_guest_ram`, `save` and `restore` take the guard of every vCPU, in index order, and hold them until they return. Checking a "running" flag first would leave a window for a thread to enter the guest; holding the guard does not. They fail without waiting if a guard is held. `restore` and `set_boot_state` also fail if any vCPU has ever entered the guest.
- `Vm`'s own mutators (`set_ram`, `irqfd`, `ioeventfd`) are serialised inside `Vm`.

**A vCPU must be at a boundary before its state is read.** After an MMIO or port exit the instruction is only finished by the next entry into KVM, and finishing it can write guest RAM. So this is its own operation, `VcpuFd::settle`, done when the machine is parked and before `flush_to_guest_ram` and the last pass over dirty RAM, not inside `save`:

- A vCPU whose MMIO read or port input has not been answered by the monitor is refused; there is nothing to finish it with.
- Otherwise `settle` sets `immediate_exit` and enters KVM once. Returning interrupted with nothing pending means the vCPU is at a boundary. If finishing the instruction produced a further exit (an access that KVM splits in two), `settle` returns that exit; the monitor handles it like any other and settles again.
- `save` refuses a vCPU that has run and is not settled.

`set_boot_state` takes the machine, and the ISA decides which vCPUs it touches: on both ISAs only the boot vCPU is given an entry point, and the others wait for the guest to start them (INIT and start-up IPIs through the in-kernel APIC on x86-64, PSCI `CPU_ON` on arm64). `BootState` is per ISA because the entry conditions are: x86-64's 64-bit entry needs a page-table root, segment state and the `boot_params` address in `rsi`; arm64 needs the entry address and the device-tree address.

Confirmed by the platform-arm64 lead on #7: `BootState`, `irq_line` returning `Option`, the `config` field, `restore` once on a machine that has never run. Posted there and awaiting the same: the sharing rules above, `settle`, who keeps guest RAM mapped, and where the dirty ring is enabled (section 3.2).

Devices see three things from the platform, all ISA-neutral: MMIO exits, `ioeventfd` (a guest write that signals a descriptor without an exit), and `irqfd` on an interrupt line number. Port I/O exists only as an x86-64 `VmExit` variant, for the legacy serial port and reset.

### 3.2 Guest memory

Guest RAM is one or more shareable backing regions in `BackingRegistry`, the same kind the warden uses, mapped into the VM as memslots and into the monitor through `GuestRam`, a bounds-checked accessor. Using backing regions means region export and the pager apply to a VM without new mechanisms.

**Access.** The guest writes this memory while the monitor reads it, so every access races by design. A plain copy through raw pointers is a data race in Rust's model even when no reference is formed, and it would be reachable from safe code. `GuestRam` therefore reads and writes through atomics, as the arm64 proof in #1399 does after its security review:

- Bytes, with relaxed ordering, for buffers, descriptors and request headers. The monitor copies these out once and validates the copy.
- Aligned 16-, 32- and 64-bit loads and stores with the ordering the caller names, for virtqueue ring indices and flags. A ring index read a byte at a time can tear, and the publish of an index has to be ordered after the entries it covers on arm64. These arrive with the virtio transport, their first user.
- The bulk path for block payloads is chosen by a committed bench among wider relaxed atomics and letting the kernel copy (`pread` and `pwrite` on the backing descriptor), with the soundness argument written beside the code.

No reference to guest memory is ever handed out.

**Lifetime.** A memslot names host addresses; if the mapping went away while the kernel's VM still existed and the range were reused, the guest would reach monitor memory. The kernel's VM lives until the last descriptor that refers to it is closed, and that is not only the VM descriptor: each vCPU descriptor and an interrupt-controller device descriptor keep it alive too. So:

- `GuestRam` owns its own mapping, made from a descriptor duplicated out of `BackingRegistry`; releasing the region on the host does not unmap it.
- `Vm::set_ram` takes shared ownership of that mapping, and so does every handle that holds such a descriptor: the `Vm`, each `VcpuFd`, and an `IrqChip` that owns a device descriptor. Each closes its descriptor before it lets go of the mappings. The mappings therefore outlive the kernel's VM whatever a caller drops first, including taking `Machine` apart through its public fields.
- Replacing a slot releases the old mapping only after KVM has accepted the new one.

**Dirty tracking** needs two things the first interface pull request does not have, and is its own pull request before `save` is used for anything incremental:

- KVM wants the dirty ring enabled before the first vCPU exists, so `build` enables it; it cannot be switched on later on the `Machine`. The ring size is not visible to the guest, so it is not part of the configuration `restore` compares: `build` takes it beside the configuration, in a shape settled in that pull request.
- KVM records only what the guest writes. What a device writes through `GuestRam` (a block read, console input) is recorded by `GuestRam` itself, and the machine's dirty set is the union of the two. The host's tracking of a shared backing region reports which pages exist, not which were written since a point, so it cannot stand in.
- On arm64, `build` also enables `KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP`, and `take_dirty` drains each tracked writable slot's backup bitmap via `KVM_GET_DIRTY_LOG` after resetting the dirty rings. Kernel writes to guest RAM outside vCPU context (such as vGIC/ITS table saves) land only in that backup bitmap, so the last `take_dirty` must run after `flush_to_guest_ram` (`kvm-api.rst` §8.29).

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
| Reset | The keyboard-controller reset pulse on port I/O (`reboot=k` on the command line) becomes `SystemEvent::Reset`. | One port, no ACPI. |
| Power-off | Open. Without ACPI a Linux power-off ends in `hlt` with interrupts off, which never leaves the guest under an in-kernel interrupt controller. | Candidates in section 7. |

arm64 differs where it must and nowhere else: a vGICv3 instead of the IOAPIC (not optional there: the virtual timer interrupt arrives through it), PSCI for processors and power, a device tree instead of `boot_params` and the processor table, and no port I/O at all. Two things are written once for both: the list of devices as `{base, length, line}`, which becomes `virtio_mmio.device=` arguments on x86-64 and device-tree nodes on arm64, and the 8250 register model, which sits behind port I/O on x86-64 and MMIO on arm64. Its machine is the platform-arm64 lead's, developed for correctness under emulated EL2 until an arm64 host with KVM exists (#1373).

### 4.1 Threads

One thread per vCPU, owned by `rvisor-vivid`, each looping on `VcpuFd::run`. One thread per device queue set, woken by `ioeventfd` and raising interrupts through `irqfd`, so the common virtio path costs no exit to the vCPU thread. Pausing the machine is a `Kicker::kick` on every vCPU and a wait for each to report it has left `run`.

### 4.2 Snapshot and restore

What follows is the machine's side: what the monitor does and what it can promise at each point. The agent's messages are devex's (#1365). What an SDK call guarantees when it returns (durable stop, resume, fork, clone), how the API routes each to a runtime, and what happens when a message or a worker is lost belong to a companion design shared with devex, control and storage, as the orchestrator asked on #1406; this section is the input to it, not a substitute.

| Step | Who | What | True afterwards |
|---|---|---|---|
| 1. Prepare | monitor to agent | `quiesce`, carrying the operation's identifier and deadline. The agent runs the GPU helper, then freezes guest filesystems, then acknowledges. | With an acknowledgement: the guest's filesystems are frozen. With a refusal: the agent has undone what it did and the guest runs as before. With no answer by the deadline the monitor knows neither; it sends `resume` and the operation fails, and a guest that does not answer that either is reported as unresponsive, not as running. |
| 2. Park | monitor | Kick every vCPU; each leaves `run`. Device threads stop at a request boundary: every request taken from a queue is either completed into guest RAM with its interrupt raised, or not started. | No guest instruction runs and no device writes guest RAM or the disk. |
| 3. Settle | platform crate | `settle` every vCPU (section 3.1), then `flush_to_guest_ram`. | Guest RAM holds everything that lives in RAM, and every vCPU is at an instruction boundary. |
| 4. Capture | monitor, storage | The last dirty RAM (guest writes and device writes), `save` for the ISA blob, device state, the machine configuration. Storage pins the disk contents as they are now. | While the machine stays parked, RAM, machine state and disk agree with each other. Nothing here makes them durable. |
| 5. Continue or stop | monitor | Fork: resume only once the captured RAM and the pinned disk can no longer be changed by the running guest (copied, or protected so that a write is preserved first); then the agent's `resume`. Stop: the VM is destroyed. | The view from step 4 stays what it was. |

Publishing is not the monitor's: whoever writes the manifest publishes it only when everything it names is durable, and a stop is reported complete only then. How the disk is pinned and how RAM is kept unchanged under a running guest are storage's and the pager's mechanisms; this table only says when the monitor needs them.

Restore: `build` from the stored configuration, refusing a host the configuration does not fit; make the RAM contents readable (already, if an interrupt controller reads its tables from guest memory during `restore`, which the arm64 ITS does; with demand-paged RAM the pager is serving by then); `restore`; device state; run; then the agent's `resume`, which thaws, runs the GPU helper, and publishes `resumed` or `cloned` to applications. The monitor tells the agent which of the two happened.

Two things a restored guest gets wrong unless told: wall-clock time is stale on both ISAs, and arm64 has no paravirtual wall clock at all. The proposal on #1365 is that the agent's `hello` and lifecycle event carry host wall time. The monotonic clock continues from its saved value on both.

Memory snapshots are specific to the runtime and pinned to the Vivid build. Restore placement needs a CPU-feature superset and, at first, the same instance type; `CpuFeatures::is_superset_of` already expresses the first half. On arm64 it is narrower still: the same counter frequency, an address-space limit no smaller than configured, and a host kernel that accepts every saved register. So the host kernel release is recorded with the configuration, and `restore` fails closed. A filesystem-only snapshot is the disk as of step 2 and does not involve the ISA blob.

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
- **Power-off on x86-64.** Three candidates: the agent, which is PID 1, tells the monitor on its channel and then resets (no new device, one new message for devex to agree); a one-register paravirtual device the guest writes; minimal ACPI tables with a sleep-control register (what a general-purpose guest expects, and what Windows will need anyway). The boot proof needs none of them: it ends with a reset.
- **A guest that stops without saying so.** A guest that halts with interrupts off, or spins, never returns to the monitor on its own. The first machine has no watchdog; the worker's job deadline is the backstop.
- **Windows.** Needs firmware, ACPI, and almost certainly PCI. Whether the firmware is an existing one or written here is a question for its own proposal.
