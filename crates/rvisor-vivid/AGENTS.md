# `rvisor-vivid` — Package V0

Swath: platform. The x86-64 machine is the platform-x86 lead's; the arm64 machine is the platform-arm64 lead's. Design: `docs/designs/vivid-machine.md`; where this brief and that document differ on the platform interface, the document and the code in `rvisor-kernel-platform/src/kvm/` are right.

## Goal

Vivid is a second job runtime beside the warden. The warden is a userspace Linux kernel for one process tree. Vivid is a virtual machine monitor: the guest brings its own kernel and this crate is the machine around it. V0 is the first machine, a Linux guest on x86-64 KVM that reaches an `exec` through the guest agent and survives snapshot and restore:

- **Machine loop:** one thread per vCPU on `VcpuFd::run`, exits dispatched to devices, pause and resume, power-off and reset.
- **virtio over MMIO:** the transport, split virtqueues, and three devices: the console (`hvc0`), an optional root block device (`/dev/vda`), and an optional second console that is the guest agent's byte channel (`/dev/hvc1`, `MachineConfig::agent_channel`; the embedder's end is a `UnixStream` taken once with `take_agent_channel`, lossless in both directions with backpressure).
  The device order is fixed, console, then root disk, then agent channel, because it decides which console a Linux guest calls `hvc1`.
  Further block devices (`MachineConfig::extra`, `ExtraDevices::disks`) come after those three in the order given, so with a root disk a guest names them `vdb`, `vdc` and so on; the saved configuration lists them and a restore takes the same list.
  Files mapped into the guest (`ExtraDevices::mapped`) come after the extra disks, one virtio-pmem device each: the file is mapped privately at a guest physical address above RAM and the guest sees `/dev/pmem0`, `/dev/pmem1` and so on, which a filesystem mounted with `dax` maps into processes without a copy.
  The guest's writes stay in the machine's private pages and never reach the file.
  A file's length is a non-zero multiple of 2 MiB.
  Instead of a file, a device's memory can start empty and be supplied by a resolver the embedder gives (`Mapped::Lazy`): the machine watches the memory, and each first touch of a page calls the resolver, which copies bytes in or maps a file piece (`MappedMemory::fill`, `map_piece`) and may supply more than the page asked for.
  A device has one thread for its resolver and the calls come one at a time, so a slow fetch holds up every other first touch of that device.
  The same memory can be supplied before the guest touches it, from any thread: `mapped_memory` on a prepared or a running machine gives a `MappedMemory` to clone, the resolver is not called for a page that is there, and a page that is there is never replaced.
  A lazy device can name the ranges its resolver has (`LazyMapped::missing`, as `restore_partial` takes them for RAM): the rest is never asked for, holds what `LazyMapped::prepare` placed while the machine was built and reads as zeroes elsewhere; once the machine is built the handle supplies those ranges only; and a save hands over no page of zeroes from where nothing was placed.
  On x86-64 a vCPU whose guest code runs in user mode when it touches such a page does not stop: KVM tells the guest the page is not there yet and the guest runs something else.
  KVM on arm64 has no such notice (Linux 6.1 selects `KVM_ASYNC_PF` for x86 and s390 only), so there every first touch stops the vCPU until the resolver returns; nothing was measured on arm64.
  A page the guest kernel itself reads (`read` on a `dax` file, the block layer of `/dev/pmemN`) stops the vCPU until the resolver has supplied it; `benches/mapped_cold.rs` measures both.
  A `dax` mount reads nothing ahead, so a resolver that supplies only the page asked for turns every first read into a wait; `benches/mapped_ahead.rs` measures an ext4 root and an overlayfs root with a read-only EROFS lower and a private ext4 upper, with the ext4 root or the lower fetched over mapped memory or virtio-blk in windows of one page, 64 KiB, 2 MiB and 8 MiB, with a fetch that costs a fixed delay or that and its bytes at a rate.
  `benches/restore_partial.rs` compares a local mapped Linux RAM restore with cold demand paging, first-touch replay and a fully resident pager cache, through the first console reply, a directory walk and a checksum of saved tmpfs data.
  A resolver that fails ends the machine at the vCPU that touched the page (`MachineExit::Error`) or at the device thread that did, through a queue or buffer the guest put there (`MachineExit::DeviceError`); `read_guest_memory` of such a page returns the platform error and the machine runs on.
  The saved configuration lists the mapped devices' lengths and a restore takes devices of the same lengths.
  Mapped memory is not in the RAM image: `save_mapped` hands over, per device, the pages that belong to the machine alone, which are the pages the guest wrote, the pages a resolver copied in, and, on an x86-64 host, the page of each first touch the machine had to wait for (KVM brings such a page in through its deferred fault path, which asks for it writable, so it is the machine's own even when the resolver mapped a file and the guest only read; a resolver that supplies ahead of the guest keeps more of the memory shared with the file).
  KVM on arm64 has no deferred path and asks for a page writable only for a write, so there a read that waited leaves the page the file's.
  A page that is still a file's or was never touched is not handed over.
  The embedder restores by giving devices whose memory reads as the saved machine's did: a `Mapped::Lazy` whose resolver supplies the base with the saved pages over it.
  Each architecture says where device memory starts and ends (`device_memory_start`, `DEVICE_MEMORY_END`): on x86-64 the first 1 GiB boundary at or above the end of RAM and 4 GiB, on arm64 the first 1 GiB boundary at or above the end of RAM, up to the 40-bit limit of the guest's physical addresses; a device that would end above the limit is refused by a start and by a restore.
  The x86-64 machine has six virtio interrupt lines (ISA 5, 6, 7, 9, 10, 11), so six devices; arm64 has 32.
  Queue notifications arrive by `ioeventfd` and interrupts leave by `irqfd`.
- **Linux direct boot:** an uncompressed kernel image, the boot parameters and command line, and the processor table, written into guest RAM by the monitor. On x86-64 the monitor can also load an uncompressed cpio initial RAM disk at the highest page-aligned address that fits in low RAM clear of the kernel and boot tables and below 2 GiB, the limit a 64-bit Linux image advertises (`initrd_addr_max`). That it fits is all the size check says: one that leaves the guest kernel too little free memory still fails in the guest, early in boot. The monitor binary reads `--initrd` at a start, from a regular file no larger than the guest's RAM; anything else fails the start without waiting.
- **Save and restore:** the machine configuration, the ISA state blob from the platform crate, and this crate's own device state. Bytes on the host side of a device are not saved: console and serial output, `hvc0` input not yet delivered, and whatever is still in the agent channel's socket. `save_state` refuses while a device holds a chain in flight or bytes read from the socket and not yet given to the guest, so the agent quiesces its channel before a save; a restored machine hands out a fresh socket.
  In version 3 and every later version, the first 44 bytes of the state blob hold the architecture magic at 0..8, the little-endian format version at 8..12 and the SHA-256 digest of the magic followed by the machine view's bytes at 12..44.
  A worker can read this header without a monitor, and restore verifies the digest against the saved view.
  Before loading, mapping or preparing guest RAM, an x86-64 restore checks the guest CPUID, saved MSR list and extended-state size, validates the saved ISA state, and sets the saved TSC frequency on every vCPU.
  The frequency must be between 1 and 2,147,483,647 kHz and KVM must accept it.
  On hosts without `KVM_CAP_TSC_CONTROL`, KVM accepts a frequency within its tolerance without scaling and a faster one by catch-up, and Vivid takes KVM's answer.
  `IA32_TSX_CTRL` is saved wherever the first vCPU keeps a value written to it, because KVM in Linux 6.1 lets a guest write it and leaves it out of its MSR index list; no host with that MSR was at hand, so the selection and the write test are tested on other registers.
  On arm64, the machine view records vCPU 0's init target, feature words, register list, CPU identification, cache and firmware registers, plus the host counter frequency (`CNTFRQ_EL0`) and cache zeroing register (`DCZID_EL0`).
  It also records the GICv3 distributor's `GICD_TYPER`, `GICD_IIDR` and `GICD_TYPER2` and the fixed fields of `ICC_CTLR_EL1`, in the layout defined by `crates/rvisor-kernel-platform/src/kvm/arm64/machine_view.rs`.
  That file's header says what the view cannot cover: a host whose cores are of more than one kind (two such hosts can have equal views, and one can give two views that differ), the few things a guest can read that KVM does not report to userspace, and `SMIDR_EL1` on a host with SME whose KVM does not trap it.
  The supported arm64 memory restore is therefore between hosts whose cores are all of one kind and whose machine views match. For a pool with mixed or unidentified cores, an operator or placement code must not take equal view digests alone as showing that a memory restore or a migration is safe, and that includes moving a vCPU between unlike cores of one host; cold starts are not affected (#2341).
  Restore compares this view and validates the ISA state before loading, mapping or preparing guest RAM.

Not in V0: PCI, ACPI, firmware, Windows, virtio-net (the network swath adds it on this transport), device passthrough, memory ballooning, and the `JobRuntime` byte, which is proposed only after the V0 proof is on `main`.

## The boundary

- This crate carries `#![forbid(unsafe_code)]` and is not on the allowlist. It never holds a KVM descriptor or a pointer into guest memory.
- Everything that needs `unsafe` is in `rvisor-kernel-platform/src/kvm/`, behind safe public types: `Kvm`, `Vm`, `VcpuFd`, `VmExit`, `Kicker`, `GuestRam`, and the per-ISA `MachineArch` implementation. If something here seems to need `unsafe`, the platform crate is missing a safe function; add it there.
- Everything read from the guest is hostile input: register writes, queue addresses, descriptor chains, request headers. Validate before use, bound every loop by the queue size, and return an error. A guest must not be able to make the monitor panic.
- Guest RAM is read and written only through `GuestRam`, by copy. Copy a descriptor or a header out once and use the copy; the guest can change the original between two reads.

## Needs Merged First

- The KVM machine interface in `rvisor-kernel-platform` (`MachineArch::build`, exits, `irqfd`, `ioeventfd`, `GuestRam`), then `save` and `restore`.
- For the boot tests, `cargo xtask fixtures --vivid`, which lands with the first of them.

The transport, queue, console and block behaviours need neither KVM nor a guest kernel: test them against a `GuestRam` and a driver written in the test.

## Acceptance Command

```sh
cargo xtask test rvisor-vivid acceptance_v0
```

The per-job monitor binary (`rvisor-vivid-monitor`, x86-64 Linux; `src/monitor.rs` and `src/bin/rvisor-vivid-monitor.rs`) speaks the `rvisor-warden-control` protocol for the first lifecycle slice (start, ready, terminate, lease fence, exit) and is tested black-box by `tests/monitor.rs`. Run it with `--probe` alone to print one line, `kvm=<0|1> userfaultfd=<0|1> arch=x86_64`: `kvm=1` means the monitor created and dropped a machine, and `userfaultfd=1` means it opened a kernel-mode userfaultfd. With `kvm=1` the line ends with `view=<64 lowercase hex digits>`, the machine view digest that a snapshot saved on this host carries. Further keys may follow, and readers ignore keys they do not know.

The acceptance names include what a hostile guest may try: malformed and concurrently rewritten queues, a driver that ignores the transport's state machine, unbounded output, corrupt saved state, a fatal exit. Fill in every test body in `tests/acceptance_v0.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`. Tests that need `/dev/kvm` or the guest fixture print the reason and return when it is absent; they never fail for a missing host feature and never pass silently on a host that has it.

The guest agent (`rvisor-vivid-agent`, in `rvisor-guest`) goes into the fixture with `cargo xtask fixtures --vivid --arch x86_64 --vivid-agent built`, which builds it static for the guest's architecture. The fixture's init serves it on the device the kernel command line names (`rvisor.agent=/dev/hvc1`) and starts the console shell when the word is absent, so one image serves the tests that drive a shell and `tests/guest_agent.rs`, which drives the agent through the agent channel of a booted guest (`cargo test -p rvisor-vivid --test guest_agent -- --nocapture`; at the default location it skips, saying so, on a fixture built without the agent; a fixture named with `RVISOR_VIVID_FIXTURE` must have it).

As PID 1 the same binary ignores its arguments and every word after a bare `--` on the command line, mounts `/proc`, `/sys`, `/dev` and a tmpfs on `/run`, and serves on `rvisor.agent=<device>` (default `/dev/hvc1`). Together, `rvisor.lower=<device>` and `rvisor.upper=<device>` switch the guest to an overlay of the read-only EROFS lower and the writable ext4 upper. The lower image must contain real directories at `/dev`, `/proc`, `/sys` and `/run`, and the upper disk must contain real `upper` and `work` directories. With the disk options init creates nothing in the image, and `rvisor.overlay_opts` may not name `lowerdir`, `upperdir`, `workdir` or `datadir`. Omit both disk options to keep the boot root; there init creates any of the four mountpoints that are missing, which is the fixture's one-disk boot and not a job's image. `rvisor.lower_opts` and the measurement word `rvisor.overlay_opts` take additional mount options. PID 1 waits with `__WNOTHREAD` so it never takes an exec's exit status. A child an exec creates with `CLONE_PARENT` belongs to that exec's worker thread and, if it exits first, stays a zombie until the exec ends and PID 1 reaps it.

`cargo xtask fixtures --vivid --arch x86_64 --vivid-initrd` packages the static program as `/init` in an external, uncompressed `initrd.cpio`. Add `--vivid-agent built` to the same command to also install it on the fixture disk, then run `cargo xtask test rvisor-vivid guest_agent --nocapture` on x86-64 Linux with KVM. The disk boots cover the agent channel, orphan reaping and mount failure. The cpio test boots `/init` with a BusyBox-only EROFS lower and a private ext4 upper, execs through the channel after the root switch, and checks the write on the upper and the unchanged lower bytes. It uses `debugfs` to read the fixture and upper disks, and skips with one line without KVM, the kernel, the cpio or `debugfs`; a fixture named by `RVISOR_VIVID_FIXTURE` must have the kernel and the cpio, and a `debugfs` named by `RVISOR_VIVID_DEBUGFS` must run. `cargo xtask test rvisor-guest` and `cargo xtask test xtask` cover command-line parsing and archive encoding.

The arm64 machine's tests are `tests/acceptance_v0_arm64.rs` (built only for arm64 Linux). Build the arm64 guest fixture with `cargo xtask fixtures --vivid --arch arm64` (writes `Image`, `kernel.config`, the root images, and `MANIFEST` under `target/fixtures/arm64-vivid/`). From an x86-64 Linux host, `EL2_PACKAGE=rvisor-vivid bash crates/rvisor-kernel-platform/tests/arm64_el2.sh --lib --test acceptance_v0_arm64` runs them under KVM in an emulated arm64 guest; add `EL2_FILES=target/fixtures/arm64-vivid EL2_GUEST_ENV=RVISOR_VIVID_FIXTURE=/files` for the tests that boot Linux, which look for `Image` and `rootfs.ext4` and skip without them.

Both architectures ship `rootfs.ext4` and a copy with ext4 quota and project features, `rootfs-quota.ext4`. Each contains a capability-bearing BusyBox shell at `/cap/sh`, a mode-protected `/mode-file` and an `/acl-file` with a named-user read ACL. The capability, user ID and file contents are defined in `fixtures/vivid/root_attributes.rs`. The acceptance tests boot private copies. The writable-root test requires both images once it finds the fixture.

## Measurement

The isolated comparison is Firecracker on the same host with the same kernel, root filesystem and workload, from a committed bench in this crate that takes the Firecracker binary as an argument and records its release: boot to first exec, exec latency, restore to useful work, host RAM per VM, virtio throughput. Results go in this crate's `BENCHMARKS.md` under the root rules. The end-to-end comparison through the SDK is devex's and lives in `rvisor-bench`.

## Known Hazards

- **Creation order differs by ISA.** x86-64 KVM refuses an interrupt controller once a vCPU exists; arm64 KVM refuses a vCPU once its controller is initialised. `MachineArch::build` owns the order. Do not create vCPUs or the controller from this crate.
- **`restore` runs once, on a freshly built machine** whose vCPUs have never entered the guest, built from the configuration stored beside the saved state.
- **A device thread and a vCPU thread can touch the same queue.** Pause stops device threads at a queue boundary before state is saved.
- **KVM records only guest writes as dirty.** What a device writes into guest RAM is not in KVM's dirty log; an incremental snapshot needs both.
- **A Linux guest without ACPI never powers off on x86-64**: it halts with interrupts off and stays in the guest. Boot with `reboot=k` so that a reboot is a reset the monitor sees. How the guest asks for power-off there is an open question in the design document.
- **arm64 boots a flat `Image` and a device tree (`src/arm64/`).** An arm64 `vmlinux` has virtual load addresses, so `load_elf_kernel` cannot place it; `arm64::load_image_kernel` takes the uncompressed `Image` (not `Image.gz`). Every device interrupt in the device tree is edge-triggered, because `Vm::irqfd` without a resample descriptor loses a level-triggered one (see the platform crate's `AGENTS.md`). The cpu nodes carry the MPIDR values KVM assigned (`Arm64::mpidr`), not the vCPU indices.
- **The 8250 is polled and transmit-only, and its interrupt is never raised.** The kernel's own messages and `earlycon` work on it (the driver polls for those). It is not a console for user space: nothing can be read from it, and a write the driver hands to its interrupt path may never drain. The guest's console is `hvc0`; `console=ttyS0 console=hvc0` adds the kernel log on the 8250 and leaves `/dev/console` on `hvc0`.
- **arm64 has no fatal exit a guest can reach.** There is no triple fault; a guest faulting without vectors loops inside KVM. PSCI `SYSTEM_OFF` ends the machine with `MachineExit::PowerOff` and `SYSTEM_RESET` with `MachineExit::Reset`; the mapping of every other exit to an error is unit-tested in `src/arm64/machine.rs`, not driven from a guest.
- **Port I/O exists only on x86-64.** Keep it out of anything a device or the transport depends on.
- **`restore_partial` resolver failure leaves the faulting page `PROT_NONE`.** A vCPU touching it ends the machine with `MachineExit::Error { exit: FatalExit::Platform(..) }`, a device thread touching it ends the machine with `MachineExit::DeviceError`, and `read_guest_memory` returns the platform error. Retry transient fetch errors inside the resolver.
- **Hosts are cloud VMs with nested virtualisation.** Numbers from them compare Vivid with Firecracker on that host and say nothing about bare metal.
