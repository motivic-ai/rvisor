# `rvisor-vivid` Benchmarks

## Virtio console receive queue size (`console_probe`: 256 vs 16)

When Linux binds its virtio console driver (`virtio_console_init`), it fills every entry of the receive queue (`receiveq`) with a page-sized buffer and notifies the device after each one. This benchmark compares advertising 256 receive entries against 16 (with the transmit queue left at 256) in alternating pairs within one invocation.

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs (of 192), 744 GiB RAM; KVM virtual machine with nested VT-x
- **OS:** Ubuntu 24.04.5 LTS, Linux `7.0.0-1017-aws` x86_64
- **Load:** shared host with other builds running; `/proc/loadavg` was `8.58`–`9.42` (1-min), `7.67`–`7.78` (5-min), `8.01`–`8.04` (15-min) across the three back-to-back invocations
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised)
- **Commit:** the commit that added this section

### Command

```sh
RVISOR_VIVID_FIXTURE=target/fixtures/x86_64-vivid cargo bench -p rvisor-vivid --bench console_probe
```

Run three times back to back, each invocation booting the x86-64 Linux fixture (1 vCPU, 256 MiB RAM, fresh private copy of `rootfs.ext4` per boot, `init=/sbin/vivid-init initcall_debug ignore_loglevel`) for 12 pairs. Even pairs boot `input_queue_size` 256 first and odd pairs boot 16 first, so neither size always runs second.

### Three-run summary

| metric | `input_queue_size = 256` (3-run median range) | `input_queue_size = 16` (3-run median range) |
|---|---|---|
| wall time to `VIVID-FIXTURE-READY` | 161.24–171.96 ms (boot min–max 150.87–281.91 ms) | 153.79–161.22 ms (boot min–max 144.59–266.56 ms) |
| paired wall-time diff (`256 - 16`) | +5.45 to +8.62 ms (favoured 16: 10/12, 9/12, 10/12) | — |
| `virtio_console_init+0x0/0xd4` | 9523.5–10348.0 us (boot min–max 8603–15454 us) | 2053.5–2084.0 us (boot min–max 1926–4373 us) |
| sum of captured initcalls | 13209.5–13752.5 us (13.21–13.75 ms) | 4940.0–5244.5 us (4.94–5.24 ms) |
| `mmio_exits` / `queue_notify_exits` | 437.0–439.5 / 0.0 | 440.0–444.0 / 0.0 |

### Decision

The default `console::DEFAULT_INPUT_QUEUE_SIZE` is **16** (64 KiB of receive buffers in flight; transmit remains 256, which costs nothing until used). On this shared host the wall-time difference between the arms (+5.45 to +8.62 ms paired median; 4.84 to 12.34 ms between arm medians) is **not** clearly larger than the spread across the three invocations (the `input_queue_size = 16` median moved 7.43 ms, from 153.79 to 161.22 ms, and the 256-entry median 10.72 ms, from 161.24 to 171.96 ms; invocation 1 held one boot of 281.91 ms and one of 266.56 ms), so the decision does not rest on wall time. It rests on the guest's own `initcall_debug` duration: `virtio_console_init+0x0/0xd4` drops by 7.45–8.26 ms (medians 9523.5–10348.0 us against 2053.5–2084.0 us), with no overlap across all 36 boots per arm (8603–15454 us against 1926–4373 us), and total captured initcall time drops by 8.27–8.51 ms. Reducing the receive queue to 16 entries also avoids pre-touching 240 extra guest pages during console probe while remaining configurable up to 256 in `ConsoleConfig`.

### Prior diagnosis (tooling outside the repository)

Before this benchmark existed, a diagnostic trace on #1737 ran `perf record -p` on `kvm:kvm_mmio`, `kvm:kvm_page_fault`, `kvm:kvm_exit`, and `kvm:kvm_entry` around the release build of `linux_boots_to_user_space_with_its_root_on_virtio_block` at `23509df2` (one vCPU, 256 MiB, same machine class: Intel Xeon 6975P-C, nested KVM, Ubuntu 24.04.5, Linux 7.0, `rustc 1.100.0`, shared host at load average 5 to 6 of 96 CPUs, six alternating boots per arm with one constant edited in a scratch copy). Across the window from the console's first `Status` write with `DRIVER` set to the block device's (bracketing `virtio_console_init`), 256 entries took a median of 9.37 ms (range 9.27 to 9.54 ms) with 256 kicks, 295 EPT violations, and 293 console register accesses (kicks included), while 16 entries took a median of 2.09 ms (range 2.07 to 2.11 ms) with 16 kicks, 48 EPT violations, and 53 console register accesses (counts identical in every run). Inside the 256-entry burst (7.70 ms median from first kick to last), the median gap between kicks was 12 us, the 90th percentile was about 146 us (gaps holding eight page faults), L1 KVM handling took about 1.7 ms for 262 EPT violations and 1.6 ms for the kicks, and the 247 fewer faults left 0.96 MiB of guest RAM per sandbox untouched by an idle console.

### Not measured

Bare metal, Firecracker side by side, and a guest agent.

### Raw output (three back-to-back invocations)

```text
# Invocation 1 — loadavg before: 9.42 7.78 8.04 9/6765 631304 | after: 9.14 7.75 8.03 13/6790 635854
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=171.96 min=164.34 max=281.91
wall_time_ms[16]: median=159.62 min=152.38 max=266.56
wall_time_pair_diff_ms[256-16]: median=+8.62 min=-95.52 max=+122.09 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9523.5 us (8603..15454) | [16] median=2077.0 us (1955..4373) | delta=+7446.5 us (+7.45 ms)
initcall_sum_us[256]: median=13209.5 (13.21 ms, range 11841..19916)
initcall_sum_us[16]: median=4940.0 (4.94 ms, range 4623..7005)
exit_counters[256]: mmio_exits_median=439.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=444.0 queue_notify_exits_median=0.0

# Invocation 2 — loadavg before: 9.14 7.75 8.03 13/6790 635855 | after: 8.89 7.72 8.02 5/6721 640191
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=166.06 min=160.27 max=174.39
wall_time_ms[16]: median=161.22 min=151.56 max=169.96
wall_time_pair_diff_ms[256-16]: median=+5.45 min=-6.54 max=+21.78 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10308.5 us (8775..12289) | [16] median=2053.5 us (1977..2171) | delta=+8255.0 us (+8.26 ms)
initcall_sum_us[256]: median=13545.0 (13.54 ms, range 12082..16205)
initcall_sum_us[16]: median=5088.5 (5.09 ms, range 4576..6898)
exit_counters[256]: mmio_exits_median=437.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=443.5 queue_notify_exits_median=0.0

# Invocation 3 — loadavg before: 8.89 7.72 8.02 4/6721 640193 | after: 8.58 7.67 8.01 7/6719 643016
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=161.24 min=150.87 max=175.37
wall_time_ms[16]: median=153.79 min=144.59 max=166.36
wall_time_pair_diff_ms[256-16]: median=+8.11 min=-7.83 max=+23.65 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10348.0 us (8610..14273) | [16] median=2084.0 us (1926..3898) | delta=+8264.0 us (+8.26 ms)
initcall_sum_us[256]: median=13752.5 (13.75 ms, range 11593..17367)
initcall_sum_us[16]: median=5244.5 (5.24 ms, range 4449..7314)
exit_counters[256]: mmio_exits_median=439.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=440.0 queue_notify_exits_median=0.0
```

## Guest kernel with quota, overlayfs and EROFS: boot against the kernel before (`console_probe`)

The x86-64 guest fixture's kernel gained `CONFIG_QUOTA`, `CONFIG_QFMT_V2`, `CONFIG_OVERLAY_FS`, `CONFIG_MISC_FILESYSTEMS` and `CONFIG_EROFS_FS` (`fixtures/vivid/x86_64.config`), for the root-disk comparison of issue #1971. The fixture is the control of that comparison and of every Vivid boot number, so this checks that its boot did not move. The existing `console_probe` benchmark boots the fixture to `VIVID-FIXTURE-READY`; here it ran against the fixture built from the fragment as it was before the change and against the one built from the fragment after it.

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs, 743 GiB RAM; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned
- **OS:** Ubuntu 24.04, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** the commit that added this section. Kernel "before": `cargo xtask fixtures --vivid --arch x86_64` at `main` `8443e011`. Kernel "after": the same command at this commit. Both are Linux 6.1.193; `bzImage` is 2,950,144 bytes before and 3,040,256 after, and the resolved configuration has 568 and 576 symbols set.

### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -p rvisor-vivid --bench console_probe
```

Six invocations back to back with one binary, alternating the two fixture directories, before first. Each boots 12 pairs (24 boots).

### Decision

**Nothing moved that these runs can show.** With the default receive queue (16), the median wall time to `VIVID-FIXTURE-READY` was 147.01, 148.84 and 155.53 ms before and 149.82, 152.99 and 149.10 ms after: the three invocations of one kernel differ by more (8.5 ms before) than the two kernels do, in either direction. The sum of the captured initcalls was 4.84 to 4.93 ms before and 4.85 to 5.05 ms after, again overlapping; if the three added filesystems cost anything at boot it is of the order of 0.1 ms and not resolved here. The MMIO exit counts are the same (437.5 to 442 before, 433 to 443 after).

### Not measured

A host that is not shared; the arm64 fixture, whose fragment this change does not touch; memory use of the guest kernel; anything after `VIVID-FIXTURE-READY`.

### Raw output

```text
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 14.38 11.46 10.77)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=155.87 min=149.86 max=162.43
wall_time_ms[16]: median=147.01 min=143.61 max=157.89
wall_time_pair_diff_ms[256-16]: median=+8.58 min=-5.33 max=+16.27 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9267.0 us (8977..9554) | [16] median=2116.5 us (2026..2382) | delta=+7150.5 us (+7.15 ms)
initcall_sum_us[256]: median=12334.0 (12.33 ms, range 12025..13418)
initcall_sum_us[16]: median=4894.0 (4.89 ms, range 4638..7076)
exit_counters[256]: mmio_exits_median=449.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=440.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 13.47 11.32 10.73)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=155.77 min=151.18 max=164.81
wall_time_ms[16]: median=149.82 min=142.84 max=158.14
wall_time_pair_diff_ms[256-16]: median=+7.47 min=-4.57 max=+12.99 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9753.0 us (9561..10368) | [16] median=2195.5 us (2090..2362) | delta=+7557.5 us (+7.56 ms)
initcall_sum_us[256]: median=12562.5 (12.56 ms, range 12186..13248)
initcall_sum_us[16]: median=4853.5 (4.85 ms, range 4693..5147)
exit_counters[256]: mmio_exits_median=436.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=443.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 12.71 11.20 10.70)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=154.73 min=149.15 max=165.40
wall_time_ms[16]: median=148.84 min=138.25 max=151.89
wall_time_pair_diff_ms[256-16]: median=+6.20 min=-1.19 max=+15.38 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9155.5 us (8906..9912) | [16] median=2152.0 us (1993..2388) | delta=+7003.5 us (+7.00 ms)
initcall_sum_us[256]: median=12271.5 (12.27 ms, range 11869..16057)
initcall_sum_us[16]: median=4836.5 (4.84 ms, range 4547..7110)
exit_counters[256]: mmio_exits_median=440.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=437.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 12.34 11.14 10.68)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=162.89 min=151.36 max=182.25
wall_time_ms[16]: median=152.99 min=142.27 max=164.93
wall_time_pair_diff_ms[256-16]: median=+11.46 min=+0.87 max=+17.54 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9830.0 us (9337..10613) | [16] median=2201.5 us (2132..2343) | delta=+7628.5 us (+7.63 ms)
initcall_sum_us[256]: median=13135.0 (13.13 ms, range 12148..14781)
initcall_sum_us[16]: median=5027.5 (5.03 ms, range 4814..6154)
exit_counters[256]: mmio_exits_median=438.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=433.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 11.91 11.08 10.66)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=159.85 min=152.05 max=173.00
wall_time_ms[16]: median=155.53 min=145.75 max=179.60
wall_time_pair_diff_ms[256-16]: median=+4.64 min=-17.13 max=+15.83 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9293.5 us (9086..9990) | [16] median=2115.5 us (2024..2736) | delta=+7178.0 us (+7.18 ms)
initcall_sum_us[256]: median=12456.0 (12.46 ms, range 12059..15806)
initcall_sum_us[16]: median=4935.0 (4.93 ms, range 4725..5591)
exit_counters[256]: mmio_exits_median=445.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=442.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 11.35 10.97 10.63)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.73 min=150.02 max=182.08
wall_time_ms[16]: median=149.10 min=143.45 max=187.55
wall_time_pair_diff_ms[256-16]: median=+8.69 min=-5.47 max=+13.39 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9614.0 us (9358..10106) | [16] median=2220.0 us (2109..2530) | delta=+7394.0 us (+7.39 ms)
initcall_sum_us[256]: median=12348.5 (12.35 ms, range 12052..13001)
initcall_sum_us[16]: median=5048.0 (5.05 ms, range 4710..7560)
exit_counters[256]: mmio_exits_median=437.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=438.0 queue_notify_exits_median=0.0
```

## Guest kernel with persistent memory and DAX: boot against the kernel before (`console_probe`)

The x86-64 guest fixture's kernel gained the options a mapped file needs (`ExtraDevices::mapped`, a virtio-pmem device): `CONFIG_SPARSEMEM_VMEMMAP`, `CONFIG_MEMORY_HOTPLUG`, `CONFIG_MIGRATION`, `CONFIG_MEMORY_HOTREMOVE`, `CONFIG_ZONE_DEVICE`, `CONFIG_DAX`, `CONFIG_FS_DAX`, `CONFIG_LIBNVDIMM`, `CONFIG_BLK_DEV_PMEM`, `CONFIG_NVDIMM_PFN` and `CONFIG_VIRTIO_PMEM` (`fixtures/vivid/x86_64.config`). Memory hotplug and the vmemmap change how every guest lays out its memory at boot, mapped file or not, so this checks the boot of a machine that has none. Same method as the section above: `console_probe` against the fixture built from the fragment before the change and from the one after it.

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned
- **OS:** Ubuntu 24.04, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** the commit that added this section. Kernel "before": `cargo xtask fixtures --vivid --arch x86_64` with the fragment as it is at `main` `305fee81`. Kernel "after": the same command with this commit's fragment, built before the fragment's comment on `CONFIG_NVDIMM_PFN` was written. Both are Linux 6.1.193; `bzImage` is 3,040,256 bytes before and 3,134,464 after, and the resolved configuration has 576 and 596 symbols set.

### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -p rvisor-vivid --bench console_probe
```

Six invocations back to back with one binary, alternating the two fixture directories, before first. Each boots 12 pairs (24 boots). No machine in this benchmark has a mapped file.

### Decision

**The wall time to `VIVID-FIXTURE-READY` did not move that these runs can show**, so the options stay in the one fixture kernel instead of a second kernel for machines with mapped files. With the default receive queue (16) the median was 149.97, 155.69 and 153.71 ms before and 154.22, 153.70 and 147.40 ms after: the invocations of one kernel differ by more (5.7 ms before, 6.8 ms after) than the two kernels do, in either direction.

Two things did differ in all three invocations, and neither is explained here. The sum of the captured initcalls was lower after (4.85 to 4.88 ms against 4.99 to 5.12 ms). The median count of MMIO exits with the 16-entry queue was higher after (445 to 457 against 433 to 438.5); with the 256-entry queue the ranges touch (445 to 449 against 434 to 445).

### Not measured

A host that is not shared; the memory the larger kernel uses, and the guest RAM that the page structures of a mapped file take (one per 4 KiB of the file, from the guest's own RAM); the boot of a machine that has a mapped file; the arm64 fixture, whose fragment this change does not touch.

### Raw output

```text
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 6.34 14.10 17.11)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=161.13 min=147.16 max=172.82
wall_time_ms[16]: median=149.97 min=140.07 max=159.85
wall_time_pair_diff_ms[256-16]: median=+11.79 min=+5.12 max=+23.79 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9650.0 us (9139..10210) | [16] median=2260.5 us (2061..2333) | delta=+7389.5 us (+7.39 ms)
initcall_sum_us[256]: median=12459.5 (12.46 ms, range 11758..13217)
initcall_sum_us[16]: median=5052.5 (5.05 ms, range 4663..5235)
exit_counters[256]: mmio_exits_median=438.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=435.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 6.55 14.02 17.07)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=161.02 min=154.77 max=165.63
wall_time_ms[16]: median=154.22 min=145.88 max=157.74
wall_time_pair_diff_ms[256-16]: median=+8.58 min=-1.26 max=+16.42 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9862.5 us (9255..10240) | [16] median=2166.5 us (2030..2424) | delta=+7696.0 us (+7.70 ms)
initcall_sum_us[256]: median=12672.5 (12.67 ms, range 11887..13072)
initcall_sum_us[16]: median=4864.0 (4.86 ms, range 4643..5337)
exit_counters[256]: mmio_exits_median=445.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=445.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 6.67 13.92 17.02)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=163.42 min=154.03 max=201.30
wall_time_ms[16]: median=155.69 min=147.45 max=182.44
wall_time_pair_diff_ms[256-16]: median=+6.77 min=-2.47 max=+53.85 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9828.0 us (9455..12405) | [16] median=2254.5 us (2176..2377) | delta=+7573.5 us (+7.57 ms)
initcall_sum_us[256]: median=12666.5 (12.67 ms, range 12177..16511)
initcall_sum_us[16]: median=5116.0 (5.12 ms, range 4811..5452)
exit_counters[256]: mmio_exits_median=445.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=433.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 7.01 13.87 16.99)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=153.90 min=147.34 max=164.32
wall_time_ms[16]: median=153.70 min=147.07 max=162.30
wall_time_pair_diff_ms[256-16]: median=+1.34 min=-7.72 max=+13.38 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9454.5 us (9135..9771) | [16] median=2138.5 us (1977..2405) | delta=+7316.0 us (+7.32 ms)
initcall_sum_us[256]: median=12074.0 (12.07 ms, range 11767..12650)
initcall_sum_us[16]: median=4879.0 (4.88 ms, range 4640..6659)
exit_counters[256]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 6.93 13.74 16.93)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=157.67 min=151.83 max=170.53
wall_time_ms[16]: median=153.71 min=144.52 max=176.64
wall_time_pair_diff_ms[256-16]: median=+3.34 min=-7.94 max=+15.31 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9546.0 us (9353..9989) | [16] median=2256.0 us (2111..2567) | delta=+7290.0 us (+7.29 ms)
initcall_sum_us[256]: median=12513.5 (12.51 ms, range 12083..12944)
initcall_sum_us[16]: median=4985.0 (4.99 ms, range 4750..6898)
exit_counters[256]: mmio_exits_median=434.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=438.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 7.53 13.65 16.86)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=158.43 min=148.20 max=184.75
wall_time_ms[16]: median=147.40 min=140.32 max=162.87
wall_time_pair_diff_ms[256-16]: median=+10.52 min=-4.27 max=+24.28 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9608.5 us (9291..10818) | [16] median=2143.5 us (2028..2200) | delta=+7465.0 us (+7.46 ms)
initcall_sum_us[256]: median=12235.5 (12.24 ms, range 11902..13997)
initcall_sum_us[16]: median=4850.5 (4.85 ms, range 4741..5134)
exit_counters[256]: mmio_exits_median=449.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
```

## Guest RAM restore: eager copy against a private file mapping (`restore_ram`)

Four ways to restore a paused x86-64 machine with one vCPU and 256 MiB of RAM from a RAM image file that `save_ram` wrote, in one invocation:

- `eager`: `Machine::restore`, which copies the image from a reader into the machine's memory.
- `mapped`: `Machine::restore_mapped` with the whole image as one `RamPiece`, mapped privately; nothing is copied.
- `mapped_pop_all`: `mapped`, then `PreparedMachine::populate_ram` over the whole image (`MADV_POPULATE_READ`).
- `mapped_pop_touch`: `mapped`, then `populate_ram` over only the ranges the guest touches before it replies (the benchmark builds the guest, so it knows them).

The guest is hand-assembled. Before the save it fills 64 MiB with non-zero bytes; after the restore it reads 32 pages, writes 32 pages and emits one byte on the serial port, which is the reply. `restore_us` is from the call of the restore function (and `populate_ram`, where an arm has it) to its return; `reply_us` is from the same start to the reply byte being seen. `rss_kib` is the process's resident set from `/proc/self/statm` right after the reply: it counts a page of a mapped image only once this process has touched it, so for the mapped arms the rest of the image is in the page cache, shared by every machine restored from the file, and is not in this figure. Each trial builds a new machine and drops the previous one; the four arms alternate within the invocation and their order is reversed on every second trial; 30 trials per arm.

- **Command:** `cargo bench -p rvisor-vivid --bench restore_ram`
- **Commit:** `3ba81538` on the pull request branch; the commit that adds this record changes no code.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Machine:** Intel Xeon 6975P-C, 96 of 192 CPUs online, 743 GiB RAM, a KVM guest with nested VT-x; Ubuntu 24.04.5, Linux `7.0.0-1017-aws`. A shared host with other builds and tests running; the load average before each invocation is in the raw output.
- **Image:** on `ext4`, in the page cache (read once before the first trial). Evicting it before each trial needs `posix_fadvise`, which `rvisor-vivid` cannot call without `unsafe`, so the cold case is not measured.

Medians of the three back-to-back invocations, lowest to highest:

| arm | `restore_us` | `reply_us` | `rss_kib` |
|---|---|---|---|
| `eager` | 60130.4 to 67371.1 | 64980.6 to 72335.4 | 68508 to 68512 |
| `mapped` | 2516.9 to 2993.5 | 7106.7 to 7457.8 | 3272 to 3276 |
| `mapped_pop_all` | 6645.6 to 7944.1 | 11449.4 to 13142.8 | 265084 to 265088 |
| `mapped_pop_touch` | 2238.8 to 2899.6 | 6996.4 to 7647.2 | 3324 to 3328 |

**Decided from it:**

- **The mapped restore is the faster one for a warm local image.** Its median time to the reply is 7.1 to 7.5 ms against 65.0 to 72.3 ms for the eager copy, and no trial of one overlaps any trial of the other (the slowest mapped reply of the 90 is 10.8 ms, the fastest eager one 63.0 ms). In every arm the median reply is 4.3 to 5.2 ms after the median return of the restore (starting the threads and the guest's own work); the restore itself is 2.5 to 3.0 ms against 60.1 to 67.4 ms.
- **Populating the whole image ahead is not worth it for this guest.** It adds 4.23 to 6.02 ms to the median reply in each invocation, against a 0.35 ms spread of the `mapped` median between invocations, and it brings the whole image into the resident set. It stays a call the embedder makes, never a default.
- **Populating only the touched ranges: nothing decided.** Its median reply differs from `mapped` by -0.12 to +0.19 ms across these three invocations, the sign changing between them, against a 0.35 ms spread of the `mapped` median between invocations. `restore_mapped` populates nothing.

**Not measured:** an image that is not in the page cache; a partly resident image (the second half of the issue, with the storage swath); RAM above 3.25 GiB (two regions); more than one vCPU; bare metal.

```text
# Invocation 1, loadavg before: 19.14 13.22 11.64 6/6738 863648
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 60130.4 min= 58700.8 max= 62840.6 | reply_us: median= 64980.6 min= 63024.5 max= 68093.0 | rss_kib: median=  68512 min=  68512 max=  68512
arm=mapped           | restore_us: median=  2811.9 min=  1654.2 max=  3736.6 | reply_us: median=  7106.7 min=  5933.1 max=  8905.2 | rss_kib: median=   3276 min=   3276 max=   3276
arm=mapped_pop_all   | restore_us: median=  6645.6 min=  6067.2 max=  7572.8 | reply_us: median= 11449.4 min= 10316.5 max= 13615.0 | rss_kib: median= 265088 min= 265088 max= 265088
arm=mapped_pop_touch | restore_us: median=  2238.8 min=  1564.6 max=  3244.0 | reply_us: median=  7175.4 min=  5901.1 max=  8954.7 | rss_kib: median=   3328 min=   3328 max=   3328

# Invocation 2, loadavg before: 18.49 13.18 11.64 10/6710 866733
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 60732.6 min= 59397.3 max= 63767.6 | reply_us: median= 65610.8 min= 63830.8 max= 68746.3 | rss_kib: median=  68508 min=  68508 max=  68508
arm=mapped           | restore_us: median=  2993.5 min=  1799.5 max=  4021.2 | reply_us: median=  7457.8 min=  5689.8 max=  8560.3 | rss_kib: median=   3272 min=   3272 max=   3272
arm=mapped_pop_all   | restore_us: median=  6972.4 min=  6104.7 max=  8500.4 | reply_us: median= 11690.3 min=  9621.4 max= 14924.6 | rss_kib: median= 265084 min= 265084 max= 265084
arm=mapped_pop_touch | restore_us: median=  2899.6 min=  1612.9 max=  3636.5 | reply_us: median=  7647.2 min=  6392.7 max=  9010.3 | rss_kib: median=   3324 min=   3324 max=   3324

# Invocation 3, loadavg before: 16.10 12.84 11.54 5/6710 871215
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 67371.1 min= 59633.4 max= 75859.2 | reply_us: median= 72335.4 min= 64402.6 max= 80829.3 | rss_kib: median=  68508 min=  68508 max=  68508
arm=mapped           | restore_us: median=  2516.9 min=  1736.2 max=  6109.8 | reply_us: median=  7118.7 min=  4894.2 max= 10844.7 | rss_kib: median=   3272 min=   3272 max=   3272
arm=mapped_pop_all   | restore_us: median=  7944.1 min=  6032.7 max= 12188.3 | reply_us: median= 13142.8 min= 10328.1 max= 18153.6 | rss_kib: median= 265084 min= 265084 max= 265084
arm=mapped_pop_touch | restore_us: median=  2483.9 min=  1682.6 max=  5174.8 | reply_us: median=  6996.4 min=  5584.5 max= 12682.4 | rss_kib: median=   3324 min=   3324 max=   3324
```

### Linux guest (`restore_ram` with `RVISOR_VIVID_FIXTURE`)

With `RVISOR_VIVID_FIXTURE` naming a fixture directory (`vmlinux` and `rootfs.ext4`, as `cargo xtask fixtures --vivid --arch x86_64` writes them under `target/fixtures/x86_64-vivid/`), the same invocation goes on to a Linux guest after the rows above. It boots the fixture (1 vCPU, 256 MiB) over a private copy of the root disk to a shell prompt on `hvc0`, pauses, saves state and RAM to a file, stops that machine and reads the image once to bring it into the page cache. Three arms alternate, order reversed every second trial, 30 trials each: `eager`, `mapped` and `mapped_pop_all` as above. There is no `mapped_pop_touch` arm, because the benchmark does not know which pages a Linux guest touches before it replies. With three arms and the order reversed, `mapped` is always the second of a trial. One unmeasured `restore_mapped` before the first trial reads the guest's kernel release. Before each trial's clock starts the root disk as it was at the save is copied to a fresh file; the clock runs from the restore call until the guest has echoed a line typed on `hvc0` whose text is unique to the trial.

- **Command:** `RVISOR_VIVID_FIXTURE=target/fixtures/x86_64-vivid cargo bench -p rvisor-vivid --bench restore_ram`
- **Commit:** the commit that added this section.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Guest kernel:** Linux `6.1.193`, as the guest's `uname -r` reports.
- **Machine:** `Intel(R) Xeon(R) 6975P-C`, 96 vCPUs, 743 GiB RAM, a shared cloud VM with nested virtualisation, Linux `7.0.0-1017-aws` `x86_64`. The load average before each invocation is in the raw output. Nothing was pinned.
- **Image:** on `ext4`, in the page cache.

Medians of the Linux rows in the three back-to-back invocations, lowest to highest:

| arm | `restore_us` | `reply_us` | `rss_kib` |
|---|---|---|---|
| `eager` | 46584.2 to 53580.1 | 85775.3 to 93271.0 | 23336 to 23372 |
| `mapped` | 2910.2 to 3740.4 | 50866.7 to 52980.6 | 11144 to 11228 |
| `mapped_pop_all` | 7313.6 to 7990.8 | 54144.4 to 57797.7 | 265472 to 265516 |

`rss_kib` is the whole process's resident set while the machine exists, and the three figures are not the same kind of memory. `restore` does not write pages of the image that are all zero, so the eager figure is mostly the image's non-zero pages, each a copy private to this machine. The mapped figures are mostly pages of the image file in the page cache, which every machine restored from that file shares, plus what the guest has written.

**Decided from it:**

- **Mapping is faster than copying for a Linux guest too.** The median reply is 50.87 to 52.98 ms mapped against 85.78 to 93.27 ms eager, 32.94 to 42.40 ms apart in the three invocations, and across all 90 trials per arm the slowest mapped trial (56.46 ms) is faster than the fastest eager one (83.50 ms). `restore_mapped` stays the way to restore an image that is on the host.
- **Populating the whole image ahead costs 4.17 to 4.72 ms of restore time** (the `restore_us` medians, against between-invocation spreads of 0.83 ms for `mapped` and 0.68 ms for `mapped_pop_all`) and brings the whole image into the resident set. `populate_ram` stays a call the embedder makes.
- **Whether it changes the time to the reply: nothing decided.** Its median reply is 3.28 to 4.82 ms later than `mapped` in each invocation, but the `mapped_pop_all` median itself moves 3.65 ms between invocations (2.11 ms for `mapped`), which is wider than the smallest of those gaps, and the trial ranges of the two arms overlap in 2 of the 3 invocations.

**Not measured:** as for the rows above (page cache cold, a partly resident image, RAM above 3.25 GiB, bare metal), and more than one vCPU, which `--vcpus` allows and no recorded run used.

```text
# Invocation 1, loadavg before: 7.49 8.93 8.11 19/6723 3401668
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 61301.4 min= 60669.3 max= 64197.5 | reply_us: median= 65843.2 min= 64910.8 max= 68867.0 | rss_kib: median=  68580 min=  68580 max=  68580
arm=mapped           | restore_us: median=  3122.7 min=  2706.6 max=  3940.2 | reply_us: median=  7483.8 min=  6007.0 max=  8397.2 | rss_kib: median=   3344 min=   3344 max=   3344
arm=mapped_pop_all   | restore_us: median=  6854.4 min=  5954.9 max=  7538.6 | reply_us: median= 11450.2 min= 10753.9 max= 12677.0 | rss_kib: median= 265156 min= 265156 max= 265156
arm=mapped_pop_touch | restore_us: median=  3036.8 min=  2400.7 max=  4061.5 | reply_us: median=  7823.1 min=  6302.1 max=  9466.3 | rss_kib: median=   3396 min=   3396 max=   3396
restore_ram: guest=linux kernel=6.1.193 trials=30 ram_mib=256 vcpus=1 fs_type=ext4 page_cache=warm (no mapped_pop_touch: pages touched by a Linux guest are not known to the benchmark)
arm=eager            | restore_us: median= 46703.7 min= 45610.0 max= 50422.8 | reply_us: median= 85932.3 min= 84508.8 max= 89278.3 | rss_kib: median=  23372 min=  23368 max=  23372
arm=mapped           | restore_us: median=  3740.4 min=  2922.0 max=  4802.0 | reply_us: median= 52980.6 min= 51812.4 max= 55197.1 | rss_kib: median=  11144 min=  11140 max=  11208
arm=mapped_pop_all   | restore_us: median=  7911.1 min=  7047.7 max=  9935.1 | reply_us: median= 57797.7 min= 56305.0 max= 59692.4 | rss_kib: median= 265516 min= 265512 max= 265516

# Invocation 2, loadavg before: 7.09 8.77 8.07 8/6703 3407130
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 61145.0 min= 60049.5 max= 67055.2 | reply_us: median= 65974.5 min= 64155.3 max= 71766.7 | rss_kib: median=  68540 min=  68540 max=  68540
arm=mapped           | restore_us: median=  3065.4 min=  2688.9 max=  4580.2 | reply_us: median=  7775.7 min=  6648.1 max=  9355.8 | rss_kib: median=   3304 min=   3304 max=   3304
arm=mapped_pop_all   | restore_us: median=  7087.7 min=  6665.9 max=  9001.8 | reply_us: median= 11691.6 min= 10847.0 max= 13629.0 | rss_kib: median= 265116 min= 265116 max= 265116
arm=mapped_pop_touch | restore_us: median=  2912.1 min=  2087.8 max=  4752.3 | reply_us: median=  7930.4 min=  6152.1 max=  9822.5 | rss_kib: median=   3356 min=   3356 max=   3356
restore_ram: guest=linux kernel=6.1.193 trials=30 ram_mib=256 vcpus=1 fs_type=ext4 page_cache=warm (no mapped_pop_touch: pages touched by a Linux guest are not known to the benchmark)
arm=eager            | restore_us: median= 53580.1 min= 45448.2 max= 56093.3 | reply_us: median= 93271.0 min= 83501.7 max= 96925.6 | rss_kib: median=  23336 min=  23332 max=  23336
arm=mapped           | restore_us: median=  3269.4 min=  1784.6 max=  5195.6 | reply_us: median= 50866.7 min= 49407.1 max= 52783.5 | rss_kib: median=  11228 min=  11160 max=  11228
arm=mapped_pop_all   | restore_us: median=  7990.8 min=  6222.9 max= 12128.3 | reply_us: median= 54144.4 min= 51167.3 max= 58691.3 | rss_kib: median= 265472 min= 265468 max= 265472

# Invocation 3, loadavg before: 6.41 8.54 8.01 6/6725 3413035
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 60106.1 min= 59113.1 max= 62336.8 | reply_us: median= 64921.5 min= 63268.3 max= 68453.8 | rss_kib: median=  68576 min=  68576 max=  68576
arm=mapped           | restore_us: median=  2196.3 min=  1615.9 max=  3420.6 | reply_us: median=  6941.0 min=  5512.8 max=  8592.3 | rss_kib: median=   3340 min=   3340 max=   3340
arm=mapped_pop_all   | restore_us: median=  6061.7 min=  5756.5 max=  8151.4 | reply_us: median= 11124.7 min=  9268.7 max= 13545.0 | rss_kib: median= 265152 min= 265152 max= 265152
arm=mapped_pop_touch | restore_us: median=  2119.4 min=  1651.8 max=  3214.0 | reply_us: median=  7505.2 min=  4307.5 max= 10167.3 | rss_kib: median=   3392 min=   3392 max=   3392
restore_ram: guest=linux kernel=6.1.193 trials=30 ram_mib=256 vcpus=1 fs_type=ext4 page_cache=warm (no mapped_pop_touch: pages touched by a Linux guest are not known to the benchmark)
arm=eager            | restore_us: median= 46584.2 min= 45007.9 max= 48355.4 | reply_us: median= 85775.3 min= 83516.4 max= 88427.4 | rss_kib: median=  23368 min=  23364 max=  23368
arm=mapped           | restore_us: median=  2910.2 min=  1779.2 max=  3786.0 | reply_us: median= 52834.7 min= 49650.4 max= 56455.3 | rss_kib: median=  11200 min=  11196 max=  11264
arm=mapped_pop_all   | restore_us: median=  7313.6 min=  5636.7 max=  9333.7 | reply_us: median= 57106.0 min= 55392.1 max= 61439.2 | rss_kib: median= 265512 min= 265508 max= 265512
```

## A task waiting for cold data: what the rest of the guest gets done (`mapped_cold`)

Issue #1971 asks what a guest does while it waits for a page of a guest-mapped lower that is not on the host yet. `Mapped::Lazy` is that case in this crate: device memory that starts empty and that a resolver supplies on first touch. This benchmark holds each cold piece back for a fixed time on the host and watches a second task in the guest, a shell loop that counts and notes the longest step between two of its own readings of the clock.

The foreground task waits in one of five ways:

| arm | what waits | who touches the cold data |
|---|---|---|
| `sleep` | `sleep 0.5`, the control | nobody |
| `blk` | one 4 KiB read of a cold block of a virtio-blk disk, held 500 ms | the device thread, on the host |
| `pmem-read` | one 4 KiB read of `/dev/pmem1` (raw, through the block layer), cold page held 500 ms | the guest kernel, copying |
| `dax-read` | `read` of four pages of a file on a `dax` mount of `/dev/pmem0`, each cold page held 50 ms | the guest kernel, copying |
| `pmem-exec` | a program run from that mount that has not run before, each cold page held 50 ms | the program itself, in user mode (and the kernel, where starting it reads a cold page) |

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned
- **OS:** Ubuntu 24.04, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** `3718a725`, the commit that added this section.
- **Guest:** Linux 6.1.193, 256 MiB, `HZ=250`. "Not preemptible" is the fixture as `cargo xtask fixtures --vivid --arch x86_64` builds it at this commit (`CONFIG_PREEMPT_NONE=y`). "Preemptible" is the same command in a second checkout whose `fixtures/vivid/x86_64.config` has one more line, `CONFIG_PREEMPT=y`. That line is not committed, so the preemptible rows cannot be had with one command from this checkout; they are here as a measurement of an alternative, and nothing below is decided from them alone.

### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> RVISOR_VIVID_VCPUS=<1 or 2> cargo bench -p rvisor-vivid --bench mapped_cold
```

Nine invocations back to back with one binary, three rounds of: not preemptible with one vCPU, preemptible with one vCPU, not preemptible with two vCPUs. Each boots one guest and runs 12 trials of each arm, interleaved.

### Result

Each cell is the range of the three invocations' medians; "longest pause, worst" is the largest value in any trial of the three. The guest's clock (`/proc/uptime`) steps in 10 ms, so a longest pause of 10 ms is a loop that was never seen to stop. "Share" is the loop's count per second of the wait, over the control's.

**One vCPU, kernel not preemptible (the fixture):**

| arm | wait (ms) | loop's longest pause (ms) | worst | loop's share of the control | lowest |
|---|---|---|---|---|---|
| `sleep` | 500 to 510 | 10 | 60 | 1.00 | 0.94 |
| `blk` | 505 to 510 | 10 | 20 | 1.01 to 1.03 | 0.95 |
| `pmem-read` | 1010 | 500 | 650 | 0.51 to 0.52 | 0.44 |
| `dax-read` | 200 | 50 | 110 | 0.53 to 0.54 | 0.46 |
| `pmem-exec` | 155 to 160 | 10 | 60 | 1.00 to 1.02 | 0.91 |

**One vCPU, kernel preemptible:**

| arm | wait (ms) | loop's longest pause (ms) | worst | loop's share of the control | lowest |
|---|---|---|---|---|---|
| `sleep` | 505 to 510 | 10 | 10 | 1.00 | 0.98 |
| `blk` | 505 to 510 | 10 | 20 | 1.01 | 0.97 |
| `pmem-read` | 1010 | 500 | 550 | 0.51 | 0.43 |
| `dax-read` | 100 to 110 | 10 | 70 | 0.55 to 0.58 | 0.41 |
| `pmem-exec` | 155 to 160 | 10 | 100 | 1.00 to 1.01 | 0.95 |

**Two vCPUs, kernel not preemptible:**

| arm | wait (ms) | loop's longest pause (ms) | worst | loop's share of the control | lowest |
|---|---|---|---|---|---|
| `sleep` | 500 | 10 | 20 | 1.00 | 0.93 |
| `blk` | 500 | 10 | 10 | 1.02 | 0.96 |
| `pmem-read` | 500 to 505 | 10 | 10 | 1.00 to 1.01 | 0.81 |
| `dax-read` | 100 | 10 | 10 | 1.04 to 1.06 | 0.90 |
| `pmem-exec` | 150 | 10 | 10 | 0.98 to 1.02 | 0.83 |

`dax-read` waited in 9 of its 12 trials in every invocation; in the other three the four pages were already there. `async_page_ready` in the raw output is the guest's count of KVM's "page ready" interrupts during a trial: 0 in every trial of every arm but `pmem-exec`, where the median was 3 in every one-vCPU invocation (both kernels) and 3, 0 and 0 in the three with two vCPUs (in the last two no trial saw one).

### Decision

- **A cold block read does not stop the guest.** Beside it the loop runs as it does beside a sleep, on every configuration. This is the baseline a guest-mapped lower is compared with.
- **A cold mapped page that a program touches in user mode does not stop the guest either, and the monitor does nothing for it.** KVM tells the guest the page is not there, the guest runs the loop, and "page ready" wakes the program: the loop's longest pause stays at the clock's step in the median trial and its rate is the control's. So `Mapped::Lazy` goes in as it is, a watch and a resolver, with no path of its own in the vCPU loop. The worst pauses under `pmem-exec` with one vCPU (50 to 100 ms, one or two page delays) would fit trials in which starting the program made the kernel read a cold page; that was not checked.
- **A cold mapped page that the guest kernel reads stops a one-vCPU guest for the whole wait.** With the fixture's kernel the loop's longest pause is the host's delay: 500 ms under `pmem-read`, 50 ms a page under `dax-read`. The wait of 1010 ms for a 500 ms delay, and the loop's share of about a half, fit a guest scheduler that charges the stalled task for the time it stood still and then runs the loop alone for as long again; that reading is mine and is not measured apart.
- **Not decided here, for #1971:** what a guest-mapped lower does about that. Measured: a second vCPU removes the stop in every arm. A preemptible guest kernel removes it for `read` on a `dax` file (longest pause 10 ms, the loop at 0.55 to 0.58 of the control during the wait) and not for the block layer of `/dev/pmemN` (still 500 ms); those rows rest on an uncommitted fixture line. Not measured: supplying ahead of the reader.
- The fixture's kernel stays as it is.

### Not measured

A host that is not shared. A real fetch: the delay is a sleep in the resolver, and the page then comes from a file in the host's page cache. Delays other than 500 ms and 50 ms. More than two vCPUs, and two vCPUs with both busy. A preemptible kernel with two vCPUs. Metadata of a filesystem on the device (the guest's ext4 reads it through the block layer; no arm isolates it). EROFS. The arm64 machine, which has no mapped devices. What the mapped file's page structures and the watch cost in memory.

### Raw output

```text
--- guest kernel preemption: none, vCPUs: 1 (`/proc/loadavg` 1, 5, 15 min before: 2.89 4.93 6.84)
mapped_cold: trials=12 vcpus=1 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 91333 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.97 max=1.04 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=510 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.98 max=1.05 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=1010 min=1000 max=1210 | loop_longest_pause_ms: median=500 min=500 max=650 | loop_share_of_control: median=0.51 min=0.44 max=0.52 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=160 min=60 max=1730 | loop_longest_pause_ms: median=10 min=10 max=60 | loop_share_of_control: median=1.00 min=0.91 max=1.05 | async_page_ready: median=3 min=1 max=34
arm=dax-read  | ran=12 waited=9 | wait_ms: median=200 min=110 max=450 | loop_longest_pause_ms: median=50 min=50 max=100 | loop_share_of_control: median=0.53 min=0.46 max=0.56 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: preempt, vCPUs: 1 (`/proc/loadavg` 1, 5, 15 min before: 3.79 4.89 6.76)
mapped_cold: trials=12 vcpus=1 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 90984 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=510 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.99 max=1.05 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=510 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=20 | loop_share_of_control: median=1.01 min=0.98 max=1.05 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=1010 min=1000 max=1210 | loop_longest_pause_ms: median=500 min=500 max=510 | loop_share_of_control: median=0.51 min=0.44 max=0.52 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=160 min=50 max=1730 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.97 max=1.27 | async_page_ready: median=3 min=1 max=34
arm=dax-read  | ran=12 waited=9 | wait_ms: median=100 min=50 max=260 | loop_longest_pause_ms: median=10 min=10 max=70 | loop_share_of_control: median=0.58 min=0.41 max=0.67 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: none, vCPUs: 2 (`/proc/loadavg` 1, 5, 15 min before: 4.29 4.89 6.70)
mapped_cold: trials=12 vcpus=2 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 88122 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.98 max=1.04 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=500 min=500 max=520 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.02 min=0.96 max=1.06 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.81 max=1.06 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=150 min=50 max=1770 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.92 max=1.05 | async_page_ready: median=3 min=1 max=34
arm=dax-read  | ran=12 waited=9 | wait_ms: median=100 min=50 max=210 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.05 min=1.01 max=1.08 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: none, vCPUs: 1 (`/proc/loadavg` 1, 5, 15 min before: 6.22 5.36 6.81)
mapped_cold: trials=12 vcpus=1 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 90658 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=510 min=500 max=520 | loop_longest_pause_ms: median=10 min=10 max=60 | loop_share_of_control: median=1.00 min=0.94 max=1.05 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=505 min=500 max=520 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.03 min=0.98 max=1.07 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=1010 min=1000 max=1210 | loop_longest_pause_ms: median=500 min=500 max=650 | loop_share_of_control: median=0.52 min=0.44 max=0.53 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=160 min=50 max=1750 | loop_longest_pause_ms: median=10 min=10 max=50 | loop_share_of_control: median=1.02 min=0.92 max=1.29 | async_page_ready: median=3 min=1 max=34
arm=dax-read  | ran=12 waited=9 | wait_ms: median=200 min=110 max=400 | loop_longest_pause_ms: median=50 min=50 max=60 | loop_share_of_control: median=0.54 min=0.53 max=0.58 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: preempt, vCPUs: 1 (`/proc/loadavg` 1, 5, 15 min before: 5.76 5.33 6.75)
mapped_cold: trials=12 vcpus=1 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 92056 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=505 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.98 max=1.04 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=505 min=500 max=520 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.97 max=1.06 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=1010 min=1000 max=1210 | loop_longest_pause_ms: median=500 min=500 max=510 | loop_share_of_control: median=0.51 min=0.43 max=0.53 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=160 min=50 max=1790 | loop_longest_pause_ms: median=10 min=10 max=100 | loop_share_of_control: median=1.00 min=0.95 max=1.27 | async_page_ready: median=3 min=1 max=34
arm=dax-read  | ran=12 waited=9 | wait_ms: median=100 min=60 max=210 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=0.56 min=0.53 max=0.59 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: none, vCPUs: 2 (`/proc/loadavg` 1, 5, 15 min before: 5.55 5.32 6.70)
mapped_cold: trials=12 vcpus=2 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 87389 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=20 | loop_share_of_control: median=1.00 min=0.94 max=1.04 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.02 min=0.99 max=1.06 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.82 max=1.07 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=150 min=50 max=1720 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.02 min=0.83 max=1.12 | async_page_ready: median=0 min=0 max=0
arm=dax-read  | ran=12 waited=9 | wait_ms: median=100 min=50 max=210 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.04 min=0.90 max=1.10 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: none, vCPUs: 1 (`/proc/loadavg` 1, 5, 15 min before: 6.61 5.59 6.76)
mapped_cold: trials=12 vcpus=1 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 90654 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=510 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.98 max=1.05 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=505 min=500 max=530 | loop_longest_pause_ms: median=10 min=10 max=20 | loop_share_of_control: median=1.03 min=0.95 max=1.06 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=1010 min=1000 max=1210 | loop_longest_pause_ms: median=500 min=500 max=650 | loop_share_of_control: median=0.52 min=0.44 max=0.53 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=155 min=60 max=1730 | loop_longest_pause_ms: median=10 min=10 max=50 | loop_share_of_control: median=1.02 min=0.91 max=1.06 | async_page_ready: median=3 min=1 max=34
arm=dax-read  | ran=12 waited=9 | wait_ms: median=200 min=100 max=440 | loop_longest_pause_ms: median=50 min=50 max=110 | loop_share_of_control: median=0.54 min=0.48 max=0.64 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: preempt, vCPUs: 1 (`/proc/loadavg` 1, 5, 15 min before: 5.99 5.51 6.69)
mapped_cold: trials=12 vcpus=1 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 90709 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=510 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.99 max=1.05 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=510 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.99 max=1.05 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=1010 min=1000 max=1210 | loop_longest_pause_ms: median=500 min=500 max=550 | loop_share_of_control: median=0.51 min=0.44 max=0.53 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=155 min=50 max=1730 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.96 max=1.26 | async_page_ready: median=3 min=1 max=34
arm=dax-read  | ran=12 waited=9 | wait_ms: median=110 min=50 max=210 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=0.55 min=0.54 max=0.67 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
--- guest kernel preemption: none, vCPUs: 2 (`/proc/loadavg` 1, 5, 15 min before: 5.78 5.50 6.65)
mapped_cold: trials=12 vcpus=2 ram_mib=256 delay_ms=500 exec_page_delay_ms=50 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_VCPUS=<n>)
control: the loop counts 88296 a second beside a sleeping task
arm=sleep     | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.00 min=0.93 max=1.03 | async_page_ready: median=0 min=0 max=0
arm=blk       | ran=12 waited=12 | wait_ms: median=500 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.02 min=0.99 max=1.06 | async_page_ready: median=0 min=0 max=0
arm=pmem-read | ran=12 waited=12 | wait_ms: median=505 min=500 max=510 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.01 min=0.81 max=1.03 | async_page_ready: median=0 min=0 max=0
arm=pmem-exec | ran=12 waited=12 | wait_ms: median=150 min=50 max=1730 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=0.98 min=0.92 max=1.03 | async_page_ready: median=0 min=0 max=0
arm=dax-read  | ran=12 waited=9 | wait_ms: median=100 min=50 max=210 | loop_longest_pause_ms: median=10 min=10 max=10 | loop_share_of_control: median=1.06 min=0.96 max=1.09 | async_page_ready: median=0 min=0 max=0
pmem0 pages held back after the warm-up: 99
cold units in the order reached: disk=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] pmem1=[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
```
