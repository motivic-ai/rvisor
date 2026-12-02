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

## Guest kernel with ext4 security and ACL attributes and EROFS attributes: boot against the kernel before (`console_probe`)

The x86-64 guest fixture's kernel gained `CONFIG_EXT4_FS_POSIX_ACL`, `CONFIG_EXT4_FS_SECURITY`, `CONFIG_EROFS_FS_XATTR`, `CONFIG_EROFS_FS_POSIX_ACL` and `CONFIG_EROFS_FS_SECURITY` (`fixtures/vivid/x86_64.config`, issue #2127). Without the first two a guest ignores a file capability and an ACL on its ext4 root; without the third an EROFS mount shows no attribute. With them, every `exec` looks for a capability on the file and permission checks can consult an ACL, on the root every guest boots from, so this checks the boot. Same method as the two sections above: `console_probe` against the fixture built from the fragment before the change and from the one after it.

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs, 743 GiB RAM; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned
- **OS:** Ubuntu 24.04.5, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** the commit that added this section. Kernel "before": `cargo xtask fixtures --vivid --arch x86_64` with the fragment as it is at `main` `14af301a`. Kernel "after": the same command with this commit's fragment. Both are Linux 6.1.193; `bzImage` is 3,134,464 bytes before and 3,142,656 after, and the resolved configuration has 596 and 602 symbols set: the five options and `CONFIG_FS_POSIX_ACL`, which they select. The two fixtures' `rootfs.ext4` are the same bytes. In the first run the kernel "before" came from an older build directory of the same fragment; its `vmlinux` and `rootfs.ext4` are the same bytes as the later build's.

### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -p rvisor-vivid --bench console_probe
```

Three runs, each of invocations back to back with one binary, alternating the two fixture directories. Each invocation boots 12 pairs (24 boots). The first two runs took "before" first in every pair of invocations; the third took "after" first, to tell the kernel from the order.

### Decision

**The wall time to `VIVID-FIXTURE-READY` did not move that these runs can show**, so the options stay in the one fixture kernel. With the default receive queue (16), the medians of the invocations:

| run | pairs of invocations | first of each pair | before: medians, ms | after: medians, ms | before: their median | after: their median | pairs where after is higher | pairs where the second is higher |
|---|---|---|---|---|---|---|---|---|
| 1 | 3 | before | 147.29 to 149.11 | 150.47 to 163.10 | 148.23 | 153.15 | 3 of 3 | 3 of 3 |
| 2 | 6 | before | 150.81 to 156.56 | 152.31 to 158.71 | 152.94 | 154.72 | 6 of 6 | 6 of 6 |
| 3 | 6 | after | 151.98 to 156.17 | 152.21 to 157.52 | 154.98 | 153.47 | 2 of 6 | 4 of 6 |

In the first two runs "after" was the higher of every pair, by 0.07 to 3.91 ms in the second run. With the order turned round it was the lower of four pairs in six. What the three runs have in common is the order: the second invocation of a pair was the higher in 13 of 15. That is not explained here; the invocations of one kernel differ by more (5.75 ms before and 6.40 ms after in the second run) than the two kernels do in either order.

Nothing else separated the kernels. With the 256-entry queue "after" was the higher in 2 of 3, 4 of 6 and 3 of 6 pairs. The sum of the captured initcalls with the 16-entry queue was higher after in 2 of 3, 2 of 6 and 2 of 6. The median count of MMIO exits with the 16-entry queue was higher after in 3 of 3, 4 of 6 and 4 of 6, and the ranges overlap in the second and third runs (448 to 457 against 449 to 457; 445 to 463 against 448 to 456).

### Not measured

A host that is not shared; a workload that runs many programs or walks many files, where a lookup per `exec` and per permission check would add up if it costs anything; a root whose files carry capabilities or ACLs; an EROFS mount; the memory the larger kernel uses; the arm64 fixture, whose fragment this change does not touch.

### Raw output

Run 1:

```text
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 9.01 8.48 8.05)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=156.04 min=148.16 max=174.67
wall_time_ms[16]: median=147.29 min=138.25 max=154.47
wall_time_pair_diff_ms[256-16]: median=+10.12 min=+2.79 max=+21.02 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9582.5 us (9264..10207) | [16] median=2064.5 us (2012..2276) | delta=+7518.0 us (+7.52 ms)
initcall_sum_us[256]: median=12305.0 (12.30 ms, range 11886..13135)
initcall_sum_us[16]: median=4882.0 (4.88 ms, range 4567..4958)
exit_counters[256]: mmio_exits_median=452.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=449.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 8.53 8.39 8.02)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=163.72 min=155.13 max=185.48
wall_time_ms[16]: median=163.10 min=147.51 max=181.72
wall_time_pair_diff_ms[256-16]: median=+4.13 min=-17.57 max=+21.24 favoured_16=8/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9853.5 us (9376..10738) | [16] median=2219.0 us (2073..2586) | delta=+7634.5 us (+7.63 ms)
initcall_sum_us[256]: median=12651.5 (12.65 ms, range 12142..14045)
initcall_sum_us[16]: median=5045.0 (5.04 ms, range 4792..5988)
exit_counters[256]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 8.16 8.32 8.00)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=155.77 min=150.68 max=163.41
wall_time_ms[16]: median=148.23 min=145.28 max=158.02
wall_time_pair_diff_ms[256-16]: median=+7.02 min=-0.58 max=+12.50 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9503.0 us (9232..9762) | [16] median=2117.0 us (2012..2252) | delta=+7386.0 us (+7.39 ms)
initcall_sum_us[256]: median=12372.0 (12.37 ms, range 11867..15136)
initcall_sum_us[16]: median=4759.0 (4.76 ms, range 4675..5744)
exit_counters[256]: mmio_exits_median=453.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 7.75 8.23 7.97)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=157.54 min=151.06 max=164.99
wall_time_ms[16]: median=150.47 min=144.72 max=164.28
wall_time_pair_diff_ms[256-16]: median=+6.66 min=-7.99 max=+15.13 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9454.0 us (9282..9761) | [16] median=2087.5 us (2012..2180) | delta=+7366.5 us (+7.37 ms)
initcall_sum_us[256]: median=12232.0 (12.23 ms, range 11972..13373)
initcall_sum_us[16]: median=4994.0 (4.99 ms, range 4628..8558)
exit_counters[256]: mmio_exits_median=452.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=453.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 7.53 8.18 7.96)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.91 min=153.07 max=164.59
wall_time_ms[16]: median=149.11 min=142.96 max=157.59
wall_time_pair_diff_ms[256-16]: median=+11.85 min=-4.52 max=+17.84 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9557.0 us (9398..9803) | [16] median=2127.0 us (1973..2388) | delta=+7430.0 us (+7.43 ms)
initcall_sum_us[256]: median=12549.0 (12.55 ms, range 12035..14236)
initcall_sum_us[16]: median=5224.5 (5.22 ms, range 4713..5914)
exit_counters[256]: mmio_exits_median=453.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=450.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 7.25 8.11 7.94)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.35 min=152.54 max=202.30
wall_time_ms[16]: median=153.15 min=148.55 max=296.64
wall_time_pair_diff_ms[256-16]: median=+3.93 min=-94.34 max=+13.76 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9557.5 us (9444..9961) | [16] median=2066.0 us (1976..2193) | delta=+7491.5 us (+7.49 ms)
initcall_sum_us[256]: median=12346.0 (12.35 ms, range 12145..14233)
initcall_sum_us[16]: median=4957.5 (4.96 ms, range 4656..5214)
exit_counters[256]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=455.0 queue_notify_exits_median=0.0
```

Run 2:

```text
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 12.67 9.69 8.51)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=159.52 min=155.17 max=171.12
wall_time_ms[16]: median=153.12 min=148.28 max=156.45
wall_time_pair_diff_ms[256-16]: median=+8.45 min=+2.53 max=+17.10 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9671.5 us (9455..9973) | [16] median=2184.5 us (2056..2317) | delta=+7487.0 us (+7.49 ms)
initcall_sum_us[256]: median=12430.0 (12.43 ms, range 12159..12746)
initcall_sum_us[16]: median=4940.5 (4.94 ms, range 4764..5166)
exit_counters[256]: mmio_exits_median=455.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 12.13 9.63 8.50)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=164.41 min=156.47 max=235.22
wall_time_ms[16]: median=157.03 min=150.49 max=170.52
wall_time_pair_diff_ms[256-16]: median=+7.80 min=-0.69 max=+75.14 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9967.0 us (9662..10525) | [16] median=2173.5 us (2088..2467) | delta=+7793.5 us (+7.79 ms)
initcall_sum_us[256]: median=12690.5 (12.69 ms, range 12311..13289)
initcall_sum_us[16]: median=4953.5 (4.95 ms, range 4789..5324)
exit_counters[256]: mmio_exits_median=450.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=449.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 12.12 9.67 8.52)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=162.88 min=151.72 max=172.91
wall_time_ms[16]: median=155.10 min=147.36 max=163.84
wall_time_pair_diff_ms[256-16]: median=+5.60 min=-2.40 max=+16.29 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9695.5 us (9319..10355) | [16] median=2125.0 us (2099..2392) | delta=+7570.5 us (+7.57 ms)
initcall_sum_us[256]: median=12387.0 (12.39 ms, range 11830..13396)
initcall_sum_us[16]: median=4933.0 (4.93 ms, range 4793..5263)
exit_counters[256]: mmio_exits_median=437.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 12.19 9.72 8.54)
    Blocking waiting for file lock on package cache
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=165.84 min=154.80 max=182.12
wall_time_ms[16]: median=155.19 min=149.74 max=170.37
wall_time_pair_diff_ms[256-16]: median=+8.78 min=-0.23 max=+16.76 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9887.5 us (9673..10322) | [16] median=2139.0 us (2019..2372) | delta=+7748.5 us (+7.75 ms)
initcall_sum_us[256]: median=12717.0 (12.72 ms, range 12303..14501)
initcall_sum_us[16]: median=4926.5 (4.93 ms, range 4766..5136)
exit_counters[256]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 11.70 9.66 8.53)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=164.03 min=160.59 max=185.81
wall_time_ms[16]: median=156.56 min=149.47 max=169.25
wall_time_pair_diff_ms[256-16]: median=+7.95 min=+2.06 max=+26.26 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9812.0 us (9462..10435) | [16] median=2198.5 us (2057..2463) | delta=+7613.5 us (+7.61 ms)
initcall_sum_us[256]: median=12511.0 (12.51 ms, range 12118..13327)
initcall_sum_us[16]: median=4907.5 (4.91 ms, range 4691..5325)
exit_counters[256]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 12.12 9.78 8.57)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=166.46 min=159.29 max=172.77
wall_time_ms[16]: median=158.71 min=153.65 max=165.31
wall_time_pair_diff_ms[256-16]: median=+9.94 min=-3.25 max=+15.50 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10120.0 us (9812..10434) | [16] median=2169.5 us (2089..2300) | delta=+7950.5 us (+7.95 ms)
initcall_sum_us[256]: median=12850.5 (12.85 ms, range 12542..13269)
initcall_sum_us[16]: median=5106.5 (5.11 ms, range 4853..5702)
exit_counters[256]: mmio_exits_median=460.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 11.47 9.69 8.55)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.23 min=152.61 max=170.36
wall_time_ms[16]: median=152.76 min=147.73 max=160.61
wall_time_pair_diff_ms[256-16]: median=+6.33 min=+0.91 max=+18.71 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9621.5 us (9319..9941) | [16] median=2182.5 us (1997..2404) | delta=+7439.0 us (+7.44 ms)
initcall_sum_us[256]: median=12416.5 (12.42 ms, range 11997..14461)
initcall_sum_us[16]: median=5085.5 (5.09 ms, range 4861..6905)
exit_counters[256]: mmio_exits_median=452.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 11.11 9.64 8.54)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=164.24 min=153.95 max=176.76
wall_time_ms[16]: median=154.26 min=147.36 max=164.05
wall_time_pair_diff_ms[256-16]: median=+5.80 min=+1.43 max=+26.28 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9804.5 us (9286..10134) | [16] median=2184.5 us (2052..2409) | delta=+7620.0 us (+7.62 ms)
initcall_sum_us[256]: median=12692.0 (12.69 ms, range 12218..13291)
initcall_sum_us[16]: median=5003.0 (5.00 ms, range 4771..7218)
exit_counters[256]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=450.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 10.70 9.58 8.52)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=162.72 min=151.69 max=172.35
wall_time_ms[16]: median=152.24 min=145.79 max=166.66
wall_time_pair_diff_ms[256-16]: median=+7.59 min=-5.17 max=+23.06 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9629.0 us (9215..10266) | [16] median=2132.0 us (2041..2492) | delta=+7497.0 us (+7.50 ms)
initcall_sum_us[256]: median=12368.0 (12.37 ms, range 11748..13785)
initcall_sum_us[16]: median=5135.0 (5.13 ms, range 4660..6038)
exit_counters[256]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=448.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 10.41 9.54 8.52)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=157.50 min=154.43 max=167.56
wall_time_ms[16]: median=152.31 min=145.82 max=158.36
wall_time_pair_diff_ms[256-16]: median=+8.26 min=-3.54 max=+13.82 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9577.5 us (9357..10311) | [16] median=2094.5 us (1955..2451) | delta=+7483.0 us (+7.48 ms)
initcall_sum_us[256]: median=12340.5 (12.34 ms, range 12172..13139)
initcall_sum_us[16]: median=4938.0 (4.94 ms, range 4628..5326)
exit_counters[256]: mmio_exits_median=451.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=452.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 9.89 9.45 8.49)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=163.42 min=155.76 max=170.09
wall_time_ms[16]: median=150.81 min=145.49 max=163.64
wall_time_pair_diff_ms[256-16]: median=+12.09 min=-3.80 max=+24.60 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9788.0 us (9341..9996) | [16] median=2200.0 us (2044..2457) | delta=+7588.0 us (+7.59 ms)
initcall_sum_us[256]: median=12524.0 (12.52 ms, range 12042..13031)
initcall_sum_us[16]: median=4923.0 (4.92 ms, range 4641..5300)
exit_counters[256]: mmio_exits_median=461.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 9.58 9.39 8.48)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=162.00 min=151.48 max=171.72
wall_time_ms[16]: median=152.50 min=141.75 max=166.80
wall_time_pair_diff_ms[256-16]: median=+9.28 min=-1.17 max=+17.19 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9764.0 us (9317..10101) | [16] median=2123.5 us (2029..2481) | delta=+7640.5 us (+7.64 ms)
initcall_sum_us[256]: median=12564.5 (12.56 ms, range 11883..13092)
initcall_sum_us[16]: median=4901.5 (4.90 ms, range 4637..6740)
exit_counters[256]: mmio_exits_median=463.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
```

Run 3:

```text
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 8.52 9.16 8.43)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=164.21 min=155.99 max=178.85
wall_time_ms[16]: median=157.52 min=148.15 max=164.63
wall_time_pair_diff_ms[256-16]: median=+11.14 min=-4.90 max=+23.33 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9713.5 us (9364..10060) | [16] median=2111.0 us (1973..2354) | delta=+7602.5 us (+7.60 ms)
initcall_sum_us[256]: median=12468.0 (12.47 ms, range 11961..13980)
initcall_sum_us[16]: median=4737.0 (4.74 ms, range 4577..9511)
exit_counters[256]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=449.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 8.64 9.18 8.44)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=162.97 min=157.25 max=166.63
wall_time_ms[16]: median=154.83 min=146.52 max=167.20
wall_time_pair_diff_ms[256-16]: median=+6.02 min=-4.18 max=+19.80 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9650.5 us (9460..10170) | [16] median=2128.5 us (1993..2472) | delta=+7522.0 us (+7.52 ms)
initcall_sum_us[256]: median=12485.0 (12.48 ms, range 12041..14933)
initcall_sum_us[16]: median=4914.0 (4.91 ms, range 4497..5384)
exit_counters[256]: mmio_exits_median=447.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=445.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 8.31 9.09 8.41)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=161.76 min=157.41 max=174.62
wall_time_ms[16]: median=152.64 min=147.84 max=166.28
wall_time_pair_diff_ms[256-16]: median=+8.19 min=-4.09 max=+18.98 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9664.5 us (9409..9874) | [16] median=2123.0 us (1998..2258) | delta=+7541.5 us (+7.54 ms)
initcall_sum_us[256]: median=12466.5 (12.47 ms, range 11995..12766)
initcall_sum_us[16]: median=5066.5 (5.07 ms, range 4761..7810)
exit_counters[256]: mmio_exits_median=464.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 8.29 9.07 8.41)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=164.66 min=153.39 max=175.38
wall_time_ms[16]: median=154.94 min=151.10 max=160.69
wall_time_pair_diff_ms[256-16]: median=+8.84 min=-0.27 max=+19.03 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9841.0 us (9443..10355) | [16] median=2202.5 us (2079..2398) | delta=+7638.5 us (+7.64 ms)
initcall_sum_us[256]: median=12598.5 (12.60 ms, range 12139..13250)
initcall_sum_us[16]: median=5103.0 (5.10 ms, range 4651..5400)
exit_counters[256]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=463.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 8.18 9.04 8.40)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=159.06 min=154.08 max=172.42
wall_time_ms[16]: median=152.75 min=145.81 max=163.21
wall_time_pair_diff_ms[256-16]: median=+8.85 min=-4.67 max=+17.43 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9623.5 us (9246..9904) | [16] median=2090.0 us (2001..2403) | delta=+7533.5 us (+7.53 ms)
initcall_sum_us[256]: median=12406.5 (12.41 ms, range 12022..13951)
initcall_sum_us[16]: median=4950.5 (4.95 ms, range 4592..7002)
exit_counters[256]: mmio_exits_median=447.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 8.01 8.98 8.39)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=162.11 min=154.63 max=170.20
wall_time_ms[16]: median=151.98 min=147.88 max=171.09
wall_time_pair_diff_ms[256-16]: median=+9.54 min=-6.19 max=+19.81 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9587.5 us (9377..9977) | [16] median=2204.5 us (2001..2340) | delta=+7383.0 us (+7.38 ms)
initcall_sum_us[256]: median=12362.0 (12.36 ms, range 11963..15028)
initcall_sum_us[16]: median=5102.0 (5.10 ms, range 4737..6919)
exit_counters[256]: mmio_exits_median=437.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=445.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 7.69 8.90 8.37)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.14 min=156.13 max=167.11
wall_time_ms[16]: median=154.46 min=149.08 max=210.94
wall_time_pair_diff_ms[256-16]: median=+6.59 min=-49.54 max=+16.80 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9587.0 us (9261..9877) | [16] median=2143.5 us (1983..2470) | delta=+7443.5 us (+7.44 ms)
initcall_sum_us[256]: median=12414.0 (12.41 ms, range 11933..13421)
initcall_sum_us[16]: median=5019.0 (5.02 ms, range 4558..5290)
exit_counters[256]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=451.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 7.55 8.85 8.35)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=158.24 min=157.46 max=166.25
wall_time_ms[16]: median=155.02 min=148.54 max=168.75
wall_time_pair_diff_ms[256-16]: median=+3.89 min=-11.19 max=+12.05 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9555.0 us (9261..10699) | [16] median=2145.5 us (1977..2674) | delta=+7409.5 us (+7.41 ms)
initcall_sum_us[256]: median=12382.0 (12.38 ms, range 11922..16737)
initcall_sum_us[16]: median=4947.0 (4.95 ms, range 4682..7161)
exit_counters[256]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=449.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 7.59 8.84 8.35)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=161.66 min=155.10 max=177.66
wall_time_ms[16]: median=152.21 min=146.02 max=159.77
wall_time_pair_diff_ms[256-16]: median=+10.00 min=+0.92 max=+17.89 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9638.5 us (9389..9986) | [16] median=2148.0 us (1995..2224) | delta=+7490.5 us (+7.49 ms)
initcall_sum_us[256]: median=12503.0 (12.50 ms, range 12042..14354)
initcall_sum_us[16]: median=4957.0 (4.96 ms, range 4630..5977)
exit_counters[256]: mmio_exits_median=453.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 7.70 8.84 8.36)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.11 min=153.49 max=170.01
wall_time_ms[16]: median=155.22 min=146.95 max=203.34
wall_time_pair_diff_ms[256-16]: median=+4.46 min=-36.24 max=+22.23 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9757.5 us (9252..10108) | [16] median=2097.0 us (1975..2716) | delta=+7660.5 us (+7.66 ms)
initcall_sum_us[256]: median=12577.0 (12.58 ms, range 12002..13708)
initcall_sum_us[16]: median=4908.0 (4.91 ms, range 4750..5382)
exit_counters[256]: mmio_exits_median=454.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=450.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 7.56 8.79 8.34)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.66 min=154.56 max=165.73
wall_time_ms[16]: median=154.18 min=146.19 max=172.45
wall_time_pair_diff_ms[256-16]: median=+6.77 min=-6.75 max=+19.52 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9426.5 us (9210..9751) | [16] median=2103.0 us (2006..2288) | delta=+7323.5 us (+7.32 ms)
initcall_sum_us[256]: median=12438.0 (12.44 ms, range 11879..14507)
initcall_sum_us[16]: median=4994.5 (4.99 ms, range 4601..6842)
exit_counters[256]: mmio_exits_median=440.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=450.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 8.32 8.93 8.39)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=164.17 min=153.56 max=170.24
wall_time_ms[16]: median=156.17 min=149.80 max=167.03
wall_time_pair_diff_ms[256-16]: median=+5.90 min=-2.58 max=+18.24 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9767.5 us (9559..10004) | [16] median=2139.5 us (2008..2440) | delta=+7628.0 us (+7.63 ms)
initcall_sum_us[256]: median=12471.5 (12.47 ms, range 12090..12709)
initcall_sum_us[16]: median=5020.0 (5.02 ms, range 4696..5702)
exit_counters[256]: mmio_exits_median=442.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=451.0 queue_notify_exits_median=0.0
```

## Guest kernel with initial RAM disk support: boot against the kernel before (`console_probe`)

The x86-64 guest fixture's kernel gained `CONFIG_BLK_DEV_INITRD`, with every `CONFIG_RD_*` decompressor off (`fixtures/vivid/x86_64.config`, issue #2149): a machine can now be given an uncompressed cpio archive whose `/init` the kernel runs before any root disk is mounted (`MachineConfig::initrd`). This checks the boot of a guest that is passed none. Same method as the three sections above: `console_probe` against the fixture built from the fragment before the change and from the one after it.

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs, 743 GiB RAM; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned
- **OS:** Ubuntu 24.04.5, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** `25d68229`, the parent of the commit that added this section. Kernel "before": `cargo xtask fixtures --vivid --arch x86_64` with the fragment as it is at `main` `1f145dee`. Kernel "after": the same command with this commit's fragment. Both are Linux 6.1.193; `bzImage` is 3,142,656 bytes before and 3,146,752 after, `vmlinux` 18,918,552 and 18,934,352, and the resolved configurations differ in `CONFIG_BLK_DEV_INITRD=y` and the symbols it brings into view, all of them off or empty. The two fixtures' `rootfs.ext4` are the same bytes.

### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -p rvisor-vivid --bench console_probe
```

Four runs, each of six pairs of invocations back to back with one binary, alternating the two fixture directories. Each invocation boots 12 pairs (24 boots). The first and third runs took "before" first in every pair of invocations; the second and fourth took "after" first, to tell the kernel from the order. `/proc/loadavg` before an invocation was between 20.7 and 29.1 in the first run, 13.7 and 30.3 in the second, 14.3 and 23.1 in the third and 10.0 and 13.8 in the fourth (in the raw output).

### Decision

**These runs do not settle what the option costs a boot that is passed no initial RAM disk: "after" was higher by 1 to 4 ms in a run's median pair, less than that kernel's own invocations differ among themselves in the same run.** The option stays in the one fixture kernel because the initial RAM disk of #2149 needs it, not because of a number here. With the default receive queue (16), the medians of the invocations' wall time to `VIVID-FIXTURE-READY`:

| run | pairs of invocations | first of each pair | before: medians, ms | after: medians, ms | before: their median | after: their median | pairs where after is higher | pairs where the second is higher |
|---|---|---|---|---|---|---|---|---|
| 1 | 6 | before | 154.78 to 338.12 | 157.24 to 270.01 | 170.32 | 168.09 | 4 of 6 | 4 of 6 |
| 2 | 6 | after | 155.62 to 159.10 | 156.19 to 165.14 | 157.63 | 160.44 | 5 of 6 | 1 of 6 |
| 3 | 6 | before | 154.20 to 163.87 | 158.63 to 167.21 | 161.58 | 161.44 | 4 of 6 | 4 of 6 |
| 4 | 6 | after | 158.18 to 178.55 | 160.64 to 170.94 | 161.70 | 163.31 | 4 of 6 | 2 of 6 |

"After" was the higher in 17 of the 24 pairs, and the median of a run's six pair differences was +2.28, +4.00, +0.98 and +2.18 ms. Within a run the invocations of one kernel differ by 183.3, 3.5, 9.7 and 20.4 ms before, and by 112.8, 9.0, 8.6 and 10.3 ms after. The second invocation of a pair was the higher in 11 of 24, and the median pair difference was positive with either kernel first. A difference of a few milliseconds may be there; these runs do not size it.

With the 256-entry queue "after" was the higher in 3, 5, 3 and 2 of 6 pairs. The sum of the captured initcalls with the 16-entry queue was higher after in 2, 1, 1 and 2 of 6. The median count of MMIO exits with the 16-entry queue was higher after in 6, 5, 4 and 4 of 6, by between -5.5 and +17.5 a pair; this record does not say where they come from.

### Not measured

A host that is not shared. A boot that is passed an initial RAM disk, against the same guest started from its root disk: that is the comparison #2149's init brings, and it belongs with that init. The memory the larger kernel uses. The arm64 fixture, whose fragment this change does not touch.

### Raw output

Run 1:

```text
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 28.83 19.35 17.97)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=177.63 min=160.48 max=417.90
wall_time_ms[16]: median=172.49 min=159.16 max=318.61
wall_time_pair_diff_ms[256-16]: median=+4.77 min=-12.00 max=+99.29 favoured_16=8/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10436.0 us (9777..11033) | [16] median=2242.5 us (2193..2359) | delta=+8193.5 us (+8.19 ms)
initcall_sum_us[256]: median=13334.0 (13.33 ms, range 12665..26574)
initcall_sum_us[16]: median=5184.0 (5.18 ms, range 4945..7072)
exit_counters[256]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 28.36 19.41 17.99)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=185.75 min=176.91 max=343.45
wall_time_ms[16]: median=177.95 min=168.21 max=333.76
wall_time_pair_diff_ms[256-16]: median=+10.45 min=-138.96 max=+114.30 favoured_16=8/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10625.0 us (10416..10903) | [16] median=2271.5 us (2186..2376) | delta=+8353.5 us (+8.35 ms)
initcall_sum_us[256]: median=13416.0 (13.42 ms, range 13094..24742)
initcall_sum_us[16]: median=5147.0 (5.15 ms, range 5039..29211)
exit_counters[256]: mmio_exits_median=461.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=464.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 28.90 19.83 18.15)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=182.52 min=175.87 max=494.39
wall_time_ms[16]: median=215.50 min=159.66 max=385.40
wall_time_pair_diff_ms[256-16]: median=+15.41 min=-129.28 max=+218.55 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10432.5 us (10000..11169) | [16] median=2309.0 us (2148..2573) | delta=+8123.5 us (+8.12 ms)
initcall_sum_us[256]: median=13435.0 (13.44 ms, range 12824..29340)
initcall_sum_us[16]: median=5373.5 (5.37 ms, range 5072..29261)
exit_counters[256]: mmio_exits_median=453.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=449.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 29.07 20.02 18.22)
    Blocking waiting for file lock on package cache
    Blocking waiting for file lock on package cache
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=175.42 min=166.45 max=186.67
wall_time_ms[16]: median=166.63 min=160.39 max=188.29
wall_time_pair_diff_ms[256-16]: median=+7.02 min=-4.97 max=+14.66 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10409.5 us (9870..10973) | [16] median=2264.0 us (2086..2414) | delta=+8145.5 us (+8.15 ms)
initcall_sum_us[256]: median=13368.0 (13.37 ms, range 12564..14222)
initcall_sum_us[16]: median=5054.0 (5.05 ms, range 4741..7219)
exit_counters[256]: mmio_exits_median=459.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=467.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 26.81 19.84 18.18)
    Blocking waiting for file lock on package cache
    Blocking waiting for file lock on package cache
    Blocking waiting for file lock on package cache
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=179.74 min=169.27 max=193.68
wall_time_ms[16]: median=168.16 min=160.83 max=201.82
wall_time_pair_diff_ms[256-16]: median=+9.55 min=-21.14 max=+27.47 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10514.0 us (10117..10857) | [16] median=2234.0 us (2122..2390) | delta=+8280.0 us (+8.28 ms)
initcall_sum_us[256]: median=13619.5 (13.62 ms, range 12771..18310)
initcall_sum_us[16]: median=5106.0 (5.11 ms, range 4814..6319)
exit_counters[256]: mmio_exits_median=453.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=446.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 25.62 19.71 18.14)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=177.31 min=155.91 max=204.71
wall_time_ms[16]: median=169.56 min=151.19 max=204.10
wall_time_pair_diff_ms[256-16]: median=+5.20 min=-15.19 max=+23.09 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10469.5 us (9539..11401) | [16] median=2258.0 us (2088..2477) | delta=+8211.5 us (+8.21 ms)
initcall_sum_us[256]: median=13388.5 (13.39 ms, range 12027..17380)
initcall_sum_us[16]: median=5116.5 (5.12 ms, range 4793..6330)
exit_counters[256]: mmio_exits_median=452.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=458.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 27.25 20.14 18.29)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=172.10 min=162.00 max=197.64
wall_time_ms[16]: median=166.97 min=153.77 max=188.34
wall_time_pair_diff_ms[256-16]: median=+6.31 min=-9.53 max=+18.75 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10236.0 us (9849..11097) | [16] median=2204.0 us (2053..2442) | delta=+8032.0 us (+8.03 ms)
initcall_sum_us[256]: median=13062.0 (13.06 ms, range 12525..18013)
initcall_sum_us[16]: median=5077.0 (5.08 ms, range 4682..8492)
exit_counters[256]: mmio_exits_median=451.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=446.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 26.19 20.04 18.27)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=211.09 min=169.71 max=544.92
wall_time_ms[16]: median=270.01 min=162.49 max=543.58
wall_time_pair_diff_ms[256-16]: median=+7.91 min=-257.22 max=+139.48 favoured_16=8/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10690.0 us (10235..12344) | [16] median=2223.0 us (2144..2454) | delta=+8467.0 us (+8.47 ms)
initcall_sum_us[256]: median=14487.5 (14.49 ms, range 12881..30105)
initcall_sum_us[16]: median=5607.5 (5.61 ms, range 4897..37928)
exit_counters[256]: mmio_exits_median=450.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 25.81 20.16 18.33)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=367.03 min=267.37 max=486.64
wall_time_ms[16]: median=338.12 min=267.83 max=421.16
wall_time_pair_diff_ms[256-16]: median=+6.24 min=-75.39 max=+167.91 favoured_16=7/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10241.0 us (10024..10588) | [16] median=2208.5 us (2106..2439) | delta=+8032.5 us (+8.03 ms)
initcall_sum_us[256]: median=16579.0 (16.58 ms, range 12947..49313)
initcall_sum_us[16]: median=5115.0 (5.12 ms, range 4827..27500)
exit_counters[256]: mmio_exits_median=463.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=446.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 23.10 19.82 18.25)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=166.76 min=156.74 max=495.73
wall_time_ms[16]: median=157.24 min=152.46 max=362.42
wall_time_pair_diff_ms[256-16]: median=+3.61 min=-49.27 max=+133.31 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9892.0 us (9708..10105) | [16] median=2154.5 us (2072..2353) | delta=+7737.5 us (+7.74 ms)
initcall_sum_us[256]: median=12615.0 (12.62 ms, range 12321..14638)
initcall_sum_us[16]: median=4891.5 (4.89 ms, range 4613..27082)
exit_counters[256]: mmio_exits_median=455.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=459.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 21.89 19.63 18.19)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=158.93 min=151.96 max=165.50
wall_time_ms[16]: median=154.78 min=150.40 max=160.91
wall_time_pair_diff_ms[256-16]: median=+4.18 min=-3.84 max=+11.15 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9778.0 us (9390..10761) | [16] median=2165.5 us (2067..2431) | delta=+7612.5 us (+7.61 ms)
initcall_sum_us[256]: median=12720.0 (12.72 ms, range 12079..13546)
initcall_sum_us[16]: median=5002.5 (5.00 ms, range 4764..7080)
exit_counters[256]: mmio_exits_median=453.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=452.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 20.70 19.42 18.13)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=165.91 min=156.94 max=169.14
wall_time_ms[16]: median=157.95 min=151.62 max=162.76
wall_time_pair_diff_ms[256-16]: median=+8.60 min=-5.27 max=+14.05 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9902.0 us (9706..10107) | [16] median=2171.5 us (2019..2437) | delta=+7730.5 us (+7.73 ms)
initcall_sum_us[256]: median=12625.0 (12.62 ms, range 12441..14733)
initcall_sum_us[16]: median=4946.0 (4.95 ms, range 4661..6150)
exit_counters[256]: mmio_exits_median=457.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=461.5 queue_notify_exits_median=0.0
```

Run 2:

```text
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 18.86 19.06 18.03)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=170.95 min=161.34 max=184.70
wall_time_ms[16]: median=159.45 min=151.16 max=178.59
wall_time_pair_diff_ms[256-16]: median=+9.70 min=-3.44 max=+23.53 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10222.5 us (9751..10764) | [16] median=2243.5 us (2072..2474) | delta=+7979.0 us (+7.98 ms)
initcall_sum_us[256]: median=12930.5 (12.93 ms, range 12425..13568)
initcall_sum_us[16]: median=5059.5 (5.06 ms, range 4761..5574)
exit_counters[256]: mmio_exits_median=468.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=459.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 19.11 19.11 18.05)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=160.55 min=157.84 max=173.93
wall_time_ms[16]: median=155.62 min=151.42 max=165.06
wall_time_pair_diff_ms[256-16]: median=+6.40 min=-0.44 max=+13.14 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9731.0 us (9586..10331) | [16] median=2165.5 us (2057..3186) | delta=+7565.5 us (+7.57 ms)
initcall_sum_us[256]: median=12721.0 (12.72 ms, range 12319..13398)
initcall_sum_us[16]: median=5048.5 (5.05 ms, range 4849..6806)
exit_counters[256]: mmio_exits_median=452.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 18.06 18.89 17.98)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=163.47 min=160.32 max=176.96
wall_time_ms[16]: median=157.79 min=152.69 max=164.84
wall_time_pair_diff_ms[256-16]: median=+7.40 min=-2.02 max=+13.42 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9768.5 us (9524..11141) | [16] median=2161.0 us (2023..3754) | delta=+7607.5 us (+7.61 ms)
initcall_sum_us[256]: median=12602.5 (12.60 ms, range 12013..13757)
initcall_sum_us[16]: median=4940.0 (4.94 ms, range 4660..6580)
exit_counters[256]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=464.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 16.85 18.63 17.90)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=163.93 min=160.47 max=171.43
wall_time_ms[16]: median=156.67 min=150.99 max=163.78
wall_time_pair_diff_ms[256-16]: median=+7.84 min=-0.32 max=+16.53 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9785.5 us (9492..10174) | [16] median=2086.5 us (2029..2439) | delta=+7699.0 us (+7.70 ms)
initcall_sum_us[256]: median=12621.5 (12.62 ms, range 12285..13173)
initcall_sum_us[16]: median=5096.5 (5.10 ms, range 4755..6261)
exit_counters[256]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 15.66 18.35 17.82)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=165.97 min=157.10 max=182.38
wall_time_ms[16]: median=156.19 min=154.03 max=164.34
wall_time_pair_diff_ms[256-16]: median=+8.73 min=+1.36 max=+21.13 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9867.5 us (9572..10322) | [16] median=2149.0 us (1961..2454) | delta=+7718.5 us (+7.72 ms)
initcall_sum_us[256]: median=12601.5 (12.60 ms, range 12181..14756)
initcall_sum_us[16]: median=4831.5 (4.83 ms, range 4595..5287)
exit_counters[256]: mmio_exits_median=464.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=462.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 14.49 18.06 17.73)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=163.35 min=157.20 max=182.45
wall_time_ms[16]: median=157.99 min=147.54 max=170.81
wall_time_pair_diff_ms[256-16]: median=+6.06 min=+1.03 max=+15.62 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9821.0 us (9518..10994) | [16] median=2181.0 us (2071..2406) | delta=+7640.0 us (+7.64 ms)
initcall_sum_us[256]: median=12900.0 (12.90 ms, range 12456..13857)
initcall_sum_us[16]: median=5030.5 (5.03 ms, range 4917..5895)
exit_counters[256]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 13.65 17.83 17.65)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=174.11 min=160.16 max=249.99
wall_time_ms[16]: median=165.14 min=158.80 max=209.68
wall_time_pair_diff_ms[256-16]: median=+5.83 min=-35.40 max=+55.37 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10039.5 us (9698..12360) | [16] median=2184.0 us (2048..2434) | delta=+7855.5 us (+7.86 ms)
initcall_sum_us[256]: median=12777.5 (12.78 ms, range 12240..18822)
initcall_sum_us[16]: median=5028.5 (5.03 ms, range 4823..6617)
exit_counters[256]: mmio_exits_median=461.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=464.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 30.25 21.20 18.75)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=167.20 min=158.66 max=174.73
wall_time_ms[16]: median=159.10 min=151.75 max=169.40
wall_time_pair_diff_ms[256-16]: median=+4.90 min=+0.53 max=+21.86 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9920.0 us (9625..11354) | [16] median=2206.5 us (2074..2300) | delta=+7713.5 us (+7.71 ms)
initcall_sum_us[256]: median=12788.5 (12.79 ms, range 12352..14724)
initcall_sum_us[16]: median=5037.5 (5.04 ms, range 4759..5335)
exit_counters[256]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=449.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 28.07 20.90 18.66)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=167.20 min=158.29 max=178.01
wall_time_ms[16]: median=161.44 min=150.55 max=171.18
wall_time_pair_diff_ms[256-16]: median=+7.45 min=-7.19 max=+17.99 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10065.5 us (9777..10614) | [16] median=2173.5 us (2112..2280) | delta=+7892.0 us (+7.89 ms)
initcall_sum_us[256]: median=12756.5 (12.76 ms, range 12273..13254)
initcall_sum_us[16]: median=5005.0 (5.00 ms, range 4655..5095)
exit_counters[256]: mmio_exits_median=460.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 26.70 20.73 18.62)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=166.69 min=155.79 max=178.44
wall_time_ms[16]: median=157.27 min=151.26 max=168.69
wall_time_pair_diff_ms[256-16]: median=+8.79 min=+0.06 max=+22.46 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10164.5 us (9541..10429) | [16] median=2138.0 us (2027..2351) | delta=+8026.5 us (+8.03 ms)
initcall_sum_us[256]: median=13024.5 (13.02 ms, range 12349..14134)
initcall_sum_us[16]: median=5006.5 (5.01 ms, range 4634..5912)
exit_counters[256]: mmio_exits_median=442.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=452.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 24.80 20.44 18.54)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=170.04 min=163.21 max=190.78
wall_time_ms[16]: median=163.74 min=152.15 max=181.70
wall_time_pair_diff_ms[256-16]: median=+7.94 min=-4.49 max=+26.91 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10049.0 us (9574..10530) | [16] median=2237.5 us (2056..2413) | delta=+7811.5 us (+7.81 ms)
initcall_sum_us[256]: median=12978.0 (12.98 ms, range 12067..15101)
initcall_sum_us[16]: median=5042.5 (5.04 ms, range 4619..7271)
exit_counters[256]: mmio_exits_median=462.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 23.30 20.20 18.47)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=166.85 min=162.07 max=174.13
wall_time_ms[16]: median=158.03 min=154.00 max=164.14
wall_time_pair_diff_ms[256-16]: median=+8.94 min=-1.58 max=+14.92 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10137.0 us (9758..10413) | [16] median=2176.5 us (2078..2724) | delta=+7960.5 us (+7.96 ms)
initcall_sum_us[256]: median=13099.5 (13.10 ms, range 12409..14087)
initcall_sum_us[16]: median=5101.0 (5.10 ms, range 4852..8718)
exit_counters[256]: mmio_exits_median=453.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
```

Run 3:

```text
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 23.06 20.39 18.72)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=163.34 min=158.89 max=206.37
wall_time_ms[16]: median=154.20 min=149.57 max=162.26
wall_time_pair_diff_ms[256-16]: median=+10.62 min=-0.12 max=+46.77 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9824.0 us (9757..10527) | [16] median=2150.5 us (1990..2397) | delta=+7673.5 us (+7.67 ms)
initcall_sum_us[256]: median=12736.5 (12.74 ms, range 12428..13370)
initcall_sum_us[16]: median=4975.0 (4.97 ms, range 4667..5335)
exit_counters[256]: mmio_exits_median=450.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 22.34 20.28 18.70)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=167.34 min=160.41 max=172.50
wall_time_ms[16]: median=159.68 min=155.42 max=167.98
wall_time_pair_diff_ms[256-16]: median=+7.03 min=-0.27 max=+17.08 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10021.5 us (9501..10354) | [16] median=2240.0 us (2113..2349) | delta=+7781.5 us (+7.78 ms)
initcall_sum_us[256]: median=12716.0 (12.72 ms, range 12144..13196)
initcall_sum_us[16]: median=4959.5 (4.96 ms, range 4762..7637)
exit_counters[256]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=455.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 20.87 20.01 18.62)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=166.58 min=154.47 max=182.51
wall_time_ms[16]: median=160.57 min=151.38 max=173.40
wall_time_pair_diff_ms[256-16]: median=+5.65 min=-11.90 max=+16.37 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10005.5 us (9703..10233) | [16] median=2147.5 us (2065..2324) | delta=+7858.0 us (+7.86 ms)
initcall_sum_us[256]: median=12763.0 (12.76 ms, range 12357..13135)
initcall_sum_us[16]: median=4922.0 (4.92 ms, range 4826..5233)
exit_counters[256]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=453.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 19.44 19.73 18.53)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=172.85 min=163.05 max=337.12
wall_time_ms[16]: median=167.21 min=152.60 max=307.04
wall_time_pair_diff_ms[256-16]: median=+9.39 min=-112.44 max=+135.72 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10164.0 us (9830..10749) | [16] median=2236.5 us (2024..2455) | delta=+7927.5 us (+7.93 ms)
initcall_sum_us[256]: median=12837.0 (12.84 ms, range 12527..14010)
initcall_sum_us[16]: median=4932.5 (4.93 ms, range 4671..17624)
exit_counters[256]: mmio_exits_median=455.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=447.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 19.72 19.78 18.56)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=171.79 min=161.02 max=190.50
wall_time_ms[16]: median=163.87 min=149.72 max=182.05
wall_time_pair_diff_ms[256-16]: median=+5.20 min=-1.60 max=+22.14 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9968.5 us (9540..11185) | [16] median=2240.0 us (2085..2405) | delta=+7728.5 us (+7.73 ms)
initcall_sum_us[256]: median=12834.5 (12.83 ms, range 12308..14098)
initcall_sum_us[16]: median=5045.5 (5.05 ms, range 4890..5590)
exit_counters[256]: mmio_exits_median=451.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=452.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 19.18 19.67 18.53)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=168.42 min=162.71 max=194.29
wall_time_ms[16]: median=161.23 min=152.61 max=185.67
wall_time_pair_diff_ms[256-16]: median=+7.55 min=+0.75 max=+11.24 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10024.5 us (9709..11187) | [16] median=2295.0 us (2176..2551) | delta=+7729.5 us (+7.73 ms)
initcall_sum_us[256]: median=12864.5 (12.86 ms, range 12393..14195)
initcall_sum_us[16]: median=5040.5 (5.04 ms, range 4784..5357)
exit_counters[256]: mmio_exits_median=466.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=465.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 17.97 19.41 18.45)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=172.08 min=162.26 max=186.14
wall_time_ms[16]: median=162.60 min=151.20 max=166.02
wall_time_pair_diff_ms[256-16]: median=+9.25 min=-0.78 max=+22.64 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10210.5 us (9871..11248) | [16] median=2262.5 us (2077..2468) | delta=+7948.0 us (+7.95 ms)
initcall_sum_us[256]: median=13250.5 (13.25 ms, range 12733..14038)
initcall_sum_us[16]: median=5092.0 (5.09 ms, range 4768..5388)
exit_counters[256]: mmio_exits_median=448.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 17.01 19.19 18.38)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=170.47 min=167.01 max=181.19
wall_time_ms[16]: median=161.64 min=155.00 max=168.74
wall_time_pair_diff_ms[256-16]: median=+9.75 min=-0.31 max=+20.79 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10208.5 us (9764..10826) | [16] median=2213.5 us (2072..2324) | delta=+7995.0 us (+8.00 ms)
initcall_sum_us[256]: median=13071.5 (13.07 ms, range 12473..15253)
initcall_sum_us[16]: median=5003.0 (5.00 ms, range 4775..5546)
exit_counters[256]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=459.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 16.37 19.02 18.33)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=178.02 min=166.76 max=186.80
wall_time_ms[16]: median=163.34 min=156.69 max=176.71
wall_time_pair_diff_ms[256-16]: median=+11.30 min=+1.19 max=+20.36 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10140.5 us (9892..10729) | [16] median=2149.0 us (2098..2261) | delta=+7991.5 us (+7.99 ms)
initcall_sum_us[256]: median=13162.5 (13.16 ms, range 12634..17560)
initcall_sum_us[16]: median=5103.0 (5.10 ms, range 4897..6454)
exit_counters[256]: mmio_exits_median=451.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=459.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 16.18 18.93 18.31)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=173.77 min=166.63 max=185.55
wall_time_ms[16]: median=164.11 min=153.52 max=175.13
wall_time_pair_diff_ms[256-16]: median=+9.62 min=-4.32 max=+13.90 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10281.0 us (9862..10549) | [16] median=2214.5 us (2061..2325) | delta=+8066.5 us (+8.07 ms)
initcall_sum_us[256]: median=13125.5 (13.13 ms, range 12555..13553)
initcall_sum_us[16]: median=4960.0 (4.96 ms, range 4725..5211)
exit_counters[256]: mmio_exits_median=465.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=461.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 14.89 18.57 18.20)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=165.73 min=160.46 max=173.86
wall_time_ms[16]: median=157.44 min=146.64 max=166.46
wall_time_pair_diff_ms[256-16]: median=+8.98 min=-1.48 max=+18.38 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10126.5 us (9727..10320) | [16] median=2193.5 us (2070..2402) | delta=+7933.0 us (+7.93 ms)
initcall_sum_us[256]: median=12998.0 (13.00 ms, range 12533..16795)
initcall_sum_us[16]: median=4998.5 (5.00 ms, range 4916..5220)
exit_counters[256]: mmio_exits_median=455.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=454.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 14.34 18.40 18.14)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=167.95 min=159.37 max=191.45
wall_time_ms[16]: median=158.63 min=152.08 max=171.31
wall_time_pair_diff_ms[256-16]: median=+7.20 min=-2.19 max=+36.08 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9917.0 us (9742..10521) | [16] median=2199.5 us (2103..2452) | delta=+7717.5 us (+7.72 ms)
initcall_sum_us[256]: median=12818.0 (12.82 ms, range 12424..13786)
initcall_sum_us[16]: median=4952.0 (4.95 ms, range 4734..5574)
exit_counters[256]: mmio_exits_median=457.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=466.0 queue_notify_exits_median=0.0
```

Run 4:

```text
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 13.75 18.21 18.08)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=170.42 min=161.84 max=186.67
wall_time_ms[16]: median=164.43 min=153.07 max=199.26
wall_time_pair_diff_ms[256-16]: median=+7.67 min=-12.59 max=+12.86 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10151.0 us (9592..10799) | [16] median=2278.0 us (2124..2457) | delta=+7873.0 us (+7.87 ms)
initcall_sum_us[256]: median=12907.5 (12.91 ms, range 12193..13502)
initcall_sum_us[16]: median=5116.0 (5.12 ms, range 4784..6729)
exit_counters[256]: mmio_exits_median=460.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=464.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 13.29 18.04 18.03)
    Blocking waiting for file lock on package cache
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=168.22 min=157.48 max=196.33
wall_time_ms[16]: median=162.53 min=156.04 max=179.79
wall_time_pair_diff_ms[256-16]: median=+6.35 min=-5.96 max=+33.27 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9881.0 us (9341..10548) | [16] median=2192.0 us (2081..2499) | delta=+7689.0 us (+7.69 ms)
initcall_sum_us[256]: median=12613.5 (12.61 ms, range 12005..14060)
initcall_sum_us[16]: median=5201.0 (5.20 ms, range 4836..7902)
exit_counters[256]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=459.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 12.39 17.77 17.94)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=168.51 min=161.87 max=191.07
wall_time_ms[16]: median=162.46 min=154.88 max=167.42
wall_time_pair_diff_ms[256-16]: median=+7.21 min=-4.52 max=+36.13 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9829.5 us (9617..10219) | [16] median=2201.0 us (2083..2272) | delta=+7628.5 us (+7.63 ms)
initcall_sum_us[256]: median=12654.5 (12.65 ms, range 12169..13233)
initcall_sum_us[16]: median=5022.0 (5.02 ms, range 4835..6142)
exit_counters[256]: mmio_exits_median=457.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=466.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 11.64 17.52 17.86)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=173.15 min=163.25 max=177.26
wall_time_ms[16]: median=167.47 min=156.59 max=177.43
wall_time_pair_diff_ms[256-16]: median=+5.54 min=-9.23 max=+13.58 favoured_16=8/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10218.5 us (9841..10605) | [16] median=2197.5 us (2032..2313) | delta=+8021.0 us (+8.02 ms)
initcall_sum_us[256]: median=13082.0 (13.08 ms, range 12704..13443)
initcall_sum_us[16]: median=5044.5 (5.04 ms, range 4842..5372)
exit_counters[256]: mmio_exits_median=452.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=456.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 11.27 17.35 17.80)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=168.59 min=162.54 max=201.37
wall_time_ms[16]: median=164.17 min=151.11 max=182.18
wall_time_pair_diff_ms[256-16]: median=+7.42 min=+2.75 max=+24.03 favoured_16=12/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10005.5 us (9699..10672) | [16] median=2180.5 us (2055..2342) | delta=+7825.0 us (+7.83 ms)
initcall_sum_us[256]: median=12744.0 (12.74 ms, range 12318..13389)
initcall_sum_us[16]: median=4907.0 (4.91 ms, range 4662..5198)
exit_counters[256]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=451.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 10.84 17.06 17.70)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=165.68 min=158.24 max=186.46
wall_time_ms[16]: median=160.88 min=146.46 max=176.33
wall_time_pair_diff_ms[256-16]: median=+6.19 min=-3.06 max=+25.33 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9925.5 us (9565..10752) | [16] median=2133.5 us (2092..2320) | delta=+7792.0 us (+7.79 ms)
initcall_sum_us[256]: median=12719.0 (12.72 ms, range 12255..13825)
initcall_sum_us[16]: median=4937.5 (4.94 ms, range 4729..7039)
exit_counters[256]: mmio_exits_median=460.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=453.5 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 10.85 16.96 17.67)
    Blocking waiting for file lock on package cache
    Blocking waiting for file lock on package cache
    Blocking waiting for file lock on package cache
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=165.52 min=160.73 max=177.74
wall_time_ms[16]: median=161.06 min=153.00 max=166.90
wall_time_pair_diff_ms[256-16]: median=+7.31 min=-6.17 max=+15.47 favoured_16=10/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9820.5 us (9625..10105) | [16] median=2137.5 us (2052..2486) | delta=+7683.0 us (+7.68 ms)
initcall_sum_us[256]: median=12513.5 (12.51 ms, range 12229..13066)
initcall_sum_us[16]: median=4972.0 (4.97 ms, range 4699..7299)
exit_counters[256]: mmio_exits_median=458.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=456.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 10.38 16.76 17.60)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=168.63 min=157.44 max=183.17
wall_time_ms[16]: median=158.38 min=149.99 max=172.95
wall_time_pair_diff_ms[256-16]: median=+11.09 min=-1.20 max=+15.37 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10011.5 us (9771..10916) | [16] median=2142.5 us (2028..2528) | delta=+7869.0 us (+7.87 ms)
initcall_sum_us[256]: median=12926.0 (12.93 ms, range 12618..19375)
initcall_sum_us[16]: median=4910.0 (4.91 ms, range 4764..5753)
exit_counters[256]: mmio_exits_median=456.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 9.95 16.56 17.53)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=176.96 min=155.45 max=198.88
wall_time_ms[16]: median=170.94 min=149.42 max=209.03
wall_time_pair_diff_ms[256-16]: median=+6.59 min=-15.52 max=+20.66 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10539.0 us (9656..11141) | [16] median=2268.5 us (2081..2623) | delta=+8270.5 us (+8.27 ms)
initcall_sum_us[256]: median=13325.5 (13.33 ms, range 12301..17711)
initcall_sum_us[16]: median=5153.0 (5.15 ms, range 4621..5839)
exit_counters[256]: mmio_exits_median=463.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=463.0 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 11.40 16.75 17.59)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=189.45 min=172.26 max=214.86
wall_time_ms[16]: median=178.55 min=160.89 max=193.89
wall_time_pair_diff_ms[256-16]: median=+14.25 min=-2.42 max=+37.56 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10901.0 us (10254..11671) | [16] median=2288.0 us (2162..2406) | delta=+8613.0 us (+8.61 ms)
initcall_sum_us[256]: median=13989.5 (13.99 ms, range 12976..14969)
initcall_sum_us[16]: median=5259.5 (5.26 ms, range 5046..7094)
exit_counters[256]: mmio_exits_median=453.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=446.0 queue_notify_exits_median=0.0
--- kernel after (`/proc/loadavg` 1, 5, 15 min before: 13.29 17.06 17.68)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=164.10 min=160.08 max=185.78
wall_time_ms[16]: median=160.64 min=156.20 max=177.90
wall_time_pair_diff_ms[256-16]: median=+3.72 min=-4.63 max=+12.36 favoured_16=9/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=9936.0 us (9631..11073) | [16] median=2216.5 us (2126..2473) | delta=+7719.5 us (+7.72 ms)
initcall_sum_us[256]: median=12745.5 (12.75 ms, range 12296..14092)
initcall_sum_us[16]: median=5034.0 (5.03 ms, range 4758..5779)
exit_counters[256]: mmio_exits_median=454.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=461.5 queue_notify_exits_median=0.0
--- kernel before (`/proc/loadavg` 1, 5, 15 min before: 12.62 16.86 17.61)
console_probe: input_queue_size 256 vs 16, pairs=12 (override with RVISOR_VIVID_PAIRS=<n> or --pairs <n>)
wall_time_ms[256]: median=168.33 min=155.43 max=185.95
wall_time_ms[16]: median=158.18 min=150.18 max=172.80
wall_time_pair_diff_ms[256-16]: median=+10.27 min=-2.44 max=+19.53 favoured_16=11/12
largest_initcall_diff: virtio_console_init+0x0/0xd4 | [256] median=10164.0 us (9552..10724) | [16] median=2185.0 us (2031..2318) | delta=+7979.0 us (+7.98 ms)
initcall_sum_us[256]: median=13023.5 (13.02 ms, range 12216..13781)
initcall_sum_us[16]: median=4982.0 (4.98 ms, range 4714..5459)
exit_counters[256]: mmio_exits_median=458.0 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=460.0 queue_notify_exits_median=0.0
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

## Fetching a guest's root ahead of its reads (`mapped_ahead`)

Issue #1971 asks what a guest-mapped lower costs when its data is not on the host yet, and #2052 asks for the comparison with supplying ahead off and on: the same image, the same delay for a fetch, the time to ready, the fetches and bytes before ready, and the longest pause of a second task. This benchmark boots a one-vCPU guest whose whole root file system is fetched as it is first read. A fetch takes 20 ms whatever it brings, and brings the aligned window around what was asked for.

| root | what the guest mounts | what a fetch is |
|---|---|---|
| `mapped` | `/dev/pmem0` with `dax` (`root=/dev/pmem0 rootflags=dax rw`), on `Mapped::Lazy` | one call of the device's resolver, for one page; the resolver maps the window from the image file |
| `blk` | `/dev/vda`, the virtio-blk root disk | one read request that reaches a window nobody fetched before |

Four windows each: one page (nothing supplied ahead), 64 KiB, 2 MiB, and nothing held back (a plain mapped file, a plain disk file).

The image is the fixture's 64 MiB root file system with a tree added by a guest before the runs: 160 directories of 56 files of 4 KiB, and one 2 MiB file; 38.7 MiB of the image is in use. Each run boots, runs a first command, and then does four pieces of work beside a shell loop that notes the longest step between two of its readings of the clock:

| work | what it is | who touches the image |
|---|---|---|
| `exec` | fourteen busybox applets the guest has not run | the applets, in user mode, and the kernel starting them |
| `meta` | `ls -lR` of the tree | the guest kernel (inode tables and directories) |
| `files` | `cat` of the files of every eighth directory, 1120 files | the guest kernel |
| `read` | `dd` of the 2 MiB file | the guest kernel |

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned; `/proc/loadavg` between 4.3 and 14.4 at the starts and ends of the invocations (in the raw output)
- **OS:** Ubuntu 24.04, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** `503c3f91`, the commit that added the benchmark; this section came in the next one.
- **Guest:** Linux 6.1.193, 256 MiB, one vCPU, `HZ=250`, not preemptible: the fixture as `cargo xtask fixtures --vivid --arch x86_64` builds it at that commit.

### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -p rvisor-vivid --bench mapped_ahead
```

The fixture's kernel needs `CONFIG_VIRTIO_PMEM`, which `fixtures/vivid/x86_64.config` has; with a fixture built before it did, the mapped arms stop at boot, and the benchmark now refuses a fixture whose `kernel.config` lacks the option.

Three invocations back to back with one binary. Each prepares the image once and then runs three rounds of the eight arms in turn, a fresh machine for every run.

### Result

Each cell is the range of the three invocations' medians (one number where they agree); "worst" is the largest value in any of the nine runs. The guest's clock (`/proc/uptime`) steps in 10 ms, so a longest pause of 10 ms is a loop that was never seen to stop. "Waits the guest was told of" is the guest's count of KVM's "page ready" interrupts: a wait for a page that a program touched in user mode, during which the guest ran something else. "Private" is what `save_mapped` would hand over: the pages of the device that belong to the machine alone.

**To ready and the first command:**

| root | a fetch brings | to ready (ms) | first command (ms) | fetches to ready | MiB fetched to ready | waits the guest was told of, by the first command | private at ready (KiB) | private at the end (KiB) |
|---|---|---|---|---|---|---|---|---|
| blk | one page | 734 to 759 | 777 to 801 | 30 | 1.0 | 1 | - | - |
| blk | 64 KiB | 417 to 423 | 460 to 465 | 14 | 1.2 | 1 | - | - |
| blk | 2 MiB | 173 to 176 | 196 to 199 | 2 | 4.0 | 1 | - | - |
| blk | nothing held back | 130 to 132 | 132 to 134 | 0 | 0.0 | 1 | - | - |
| mapped | one page | 2551 to 2569 | 3054 to 3069 | 118 to 119 | 0.5 | 90 | 572 | 11244 |
| mapped | 64 KiB | 513 to 515 | 578 to 580 | 18 | 1.1 | 12 | 88 | 1596 to 1612 |
| mapped | 2 MiB | 180 to 184 | 224 to 229 | 2 | 4.0 | 1 | 20 | 92 |
| mapped | nothing held back | 136 to 139 | 139 to 142 | 0 | 0.0 | 1 | 8 | 8 |

**applets not run before (`exec`)**

| root | a fetch brings | work took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched | waits the guest was told of |
|---|---|---|---|---|---|---|---|
| blk | one page | 140 | 10 | 10 | 5 | 0.2 | 0 |
| blk | 64 KiB | 80 to 90 | 10 | 10 | 2 | 0.1 | 0 |
| blk | 2 MiB | 40 | 10 | 10 | 0 | 0.0 | 0 |
| blk | nothing held back | 40 | 10 | 10 | 0 | 0.0 | 0 |
| mapped | one page | 910 to 920 | 80 | 90 | 43 | 0.2 | 39 |
| mapped | 64 KiB | 90 | 10 | 10 | 2 | 0.1 | 2 |
| mapped | 2 MiB | 40 | 10 | 10 | 0 | 0.0 | 0 |
| mapped | nothing held back | 30 to 40 | 10 | 10 | 0 | 0.0 | 0 |

**`ls -lR` of the tree (`meta`)**

| root | a fetch brings | work took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched | waits the guest was told of |
|---|---|---|---|---|---|---|---|
| blk | one page | 4450 to 4460 | 10 to 20 | 30 | 211 | 2.7 | 0 |
| blk | 64 KiB | 1190 to 1210 | 10 | 20 | 47 to 48 | 2.9 to 3.0 | 0 |
| blk | 2 MiB | 350 | 10 | 10 | 5 | 10.0 | 0 |
| blk | nothing held back | 250 to 260 | 10 | 10 | 0 | 0.0 | 0 |
| mapped | one page | 31280 to 31380 | 2510 to 2520 | 2530 | 831 to 832 | 3.2 | 1 |
| mapped | 64 KiB | 2140 to 2190 | 60 to 70 | 70 | 47 to 48 | 2.9 to 3.0 | 0 |
| mapped | 2 MiB | 450 to 460 | 30 | 30 | 5 | 10.0 | 0 |
| mapped | nothing held back | 260 | 10 | 10 | 0 | 0.0 | 0 |

**the small files of every eighth directory (`files`)**

| root | a fetch brings | work took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched | waits the guest was told of |
|---|---|---|---|---|---|---|---|
| blk | one page | 22830 to 22840 | 10 to 20 | 20 | 1120 | 4.4 | 0 |
| blk | 64 KiB | 2020 to 2150 | 10 | 20 | 91 to 98 | 5.7 to 6.1 | 0 |
| blk | 2 MiB | 410 to 420 | 10 | 20 | 12 | 24.0 | 0 |
| blk | nothing held back | 170 to 180 | 10 | 10 | 0 | 0.0 | 0 |
| mapped | one page | 48670 to 48690 | 980 to 990 | 990 | 1272 | 5.0 | 0 |
| mapped | 64 KiB | 4020 to 4310 | 270 | 280 | 103 to 110 | 6.4 to 6.9 | 0 |
| mapped | 2 MiB | 570 | 30 | 30 | 12 | 24.0 | 0 |
| mapped | nothing held back | 80 | 10 | 10 | 0 | 0.0 | 0 |

**the 2 MiB file (`read`)**

| root | a fetch brings | work took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched | waits the guest was told of |
|---|---|---|---|---|---|---|---|
| blk | one page | 660 | 10 | 10 | 32 | 2.0 | 0 |
| blk | 64 KiB | 660 | 10 | 10 | 32 | 2.1 | 0 |
| blk | 2 MiB | 60 to 70 | 10 | 20 | 2 | 4.0 | 0 |
| blk | nothing held back | 20 | 10 | 10 | 0 | 0.0 | 0 |
| mapped | one page | 21050 to 21110 | 330 to 480 | 490 | 522 | 2.0 | 1 |
| mapped | 64 KiB | 1310 to 1320 | 40 | 50 | 32 | 2.0 | 0 |
| mapped | 2 MiB | 60 | 20 | 30 | 1 | 2.0 | 0 |
| mapped | nothing held back | 20 | 10 | 10 | 0 | 0.0 | 0 |

### What the numbers say

- **Page by page, a mapped root is slow to start and stops the guest for seconds.** 2.55 to 2.57 s to ready against 0.73 to 0.76 s for the disk at the same window, and 0.14 s with nothing held back. Beside the directory walk the loop's longest pause is 2.5 s, beside the small files 1 s.
- **The disk needs no help from the host and the mapped device needs all of it.** With one-page windows the disk reaches ready in 30 fetches that bring 1.0 MiB: the guest's block layer reads ahead, so one request covers many pages. The mapped device takes 118 to 119 fetches for 0.5 MiB: a `dax` mount has no page cache and reads nothing ahead, so whatever is supplied ahead is supplied by the resolver.
- **With 2 MiB windows the mapped root is ready 44 to 45 ms after a plain mapped file** (180 to 184 ms against 136 to 139 ms; two fetches of 20 ms), and 4 to 11 ms after the disk at the same window (173 to 176 ms).
- **Supplying ahead shrinks the stops; it does not remove them.** With 2 MiB windows the loop's longest pause is 30 ms beside the walk and the small files and 20 ms beside the large file (worst 30 ms): one fetch, or two in a row. Each first touch of a window by the guest kernel still stops the one vCPU for that fetch. With 64 KiB windows the pauses are 60 to 70 ms, 270 ms and 40 ms. Beside the disk the loop's longest pause is 10 to 20 ms at every window (worst 30 ms).
- **Who waits.** With one-page windows, 90 waits were ones the guest was told of by the first command, of 118 to 119 fetches by ready, and 39 of the 43 fetches under `exec`: programs touching their own pages, which do not stop the guest. Under `meta`, `files` and `read` it is 0 or 1 of 522 to 1272 fetches: the guest kernel reads those, and every one stops the guest.
- **A wait in the guest kernel costs the waiting task about twice the fetch.** Small files, one-page windows: 1272 fetches are 25.4 s of delay and the work took 48.7 s; on the disk 1120 fetches are 22.4 s and it took 22.8 s. With 2 MiB windows, 12 fetches (0.24 s) put the mapped arm 0.49 s over the plain mapped file. This is the doubling the `mapped_cold` record saw for one page.
- **What supplying ahead costs in bytes.** To ready: 4.0 MiB fetched with 2 MiB windows against 0.5 MiB page by page. For the small files, whose data is 4.4 MiB spread over twenty directories: 24.0 MiB with 2 MiB windows, 6.4 to 6.9 MiB with 64 KiB.
- **What the machine holds alone.** Page by page, 11.0 MiB at the end, for 2786 to 2788 fetches (10.9 MiB of pages): every page the machine waited for is its own afterwards, as the save-and-restore test found. With 2 MiB windows, 92 KiB for 20 fetches; with 64 KiB windows 1.56 to 1.57 MiB for 202 to 210 fetches, of which the part above a page a fetch is not accounted for here (the guest's own writes over a longer run are a candidate). A plain mapped file: 8 KiB.

### Decision

- Nothing in the crate changes on these numbers. `Mapped::Lazy` leaves how much to supply to its resolver, which is where supplying ahead belongs, and the benchmark stays as the tool for it.
- For #1971, where the choice is made: a guest-mapped lower whose resolver supplies a page at a time is not a candidate. With 2 MiB windows it is ready within 11 ms of the disk and the longest stop is a fetch or two, for 40 MiB fetched over the whole run where the page-by-page run fetched 10.9 MiB. What remains against the disk is that the guest still stops for each fetch the guest kernel waits on, and that a waited page stops being shared.

### Not measured

A host that is not shared. A real fetch: the delay is a sleep and the window then comes from a file in the host's page cache. Delays other than 20 ms. Fetches that overlap: a device has one resolver thread, so waits queue. Supplying ahead of any touch, which a resolver cannot do yet. Windows chosen by what was read before, in place of fixed aligned ones. Images and trees of the sizes #1971 names; this image fits in 32 windows of 2 MiB. Two vCPUs and a preemptible guest kernel, which the `mapped_cold` record covers for one page. Guest RAM used for the device's page structures. The arm64 machine, which has no mapped devices.

### Raw output

<details><summary>three invocations, 360 `run` lines and three summaries</summary>

```text
--- invocation 1 (`/proc/loadavg` before: 4.31 7.33 8.24 5/6582 3277516)
mapped_ahead: trials=3 origin_delay_ms=20 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
run root=blk fetch=4K trial=0 ready_ms=756 first_ms=799 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=417 first_ms=460 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2180 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=171 first_ms=193 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=420 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=0 ready_ms=138 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2553 first_ms=3067 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31390 loop_longest_pause_ms=2510 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48750 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=515 first_ms=579 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2190 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4310 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1320 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=184 first_ms=229 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=450 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=580 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=50 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=139 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=734 first_ms=777 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4450 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=422 first_ms=464 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1200 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2150 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=173 first_ms=196 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=400 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=1 ready_ms=130 first_ms=132 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2542 first_ms=3055 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31340 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48680 loop_longest_pause_ms=980 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21080 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=515 first_ms=580 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1616
run root=mapped fetch=64K trial=1 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2180 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4310 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=184 first_ms=228 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=450 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=139 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=730 first_ms=772 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4450 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22810 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=412 first_ms=454 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1200 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=178 first_ms=200 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=340 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=420 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=2 ready_ms=128 first_ms=130 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2551 first_ms=3064 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=90 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31370 loop_longest_pause_ms=2530 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48690 loop_longest_pause_ms=990 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=517 first_ms=582 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2190 loop_longest_pause_ms=60 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4300 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1320 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=192 first_ms=236 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=480 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=80 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=149 first_ms=152 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K  | ready_ms=734 (730..756) | first_command_ms=777 (772..799) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K  work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K  work=meta  | wait_ms=4450 (4450..4470) | loop_longest_pause_ms=20 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K  work=files | wait_ms=22840 (22810..22840) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K  work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K | ready_ms=417 (412..422) | first_command_ms=460 (454..464) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K work=meta  | wait_ms=1200 (1190..1200) | loop_longest_pause_ms=10 (10..10) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=blk    fetch=64K work=files | wait_ms=2150 (2140..2180) | loop_longest_pause_ms=10 (10..10) | requests=98 (98..98) | kib=6272 (6272..6272) | async_ready=0 (0..0)
root=blk    fetch=64K work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M  | ready_ms=173 (171..178) | first_command_ms=196 (193..200) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M  work=meta  | wait_ms=350 (340..350) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=blk    fetch=2M  work=files | wait_ms=420 (400..420) | loop_longest_pause_ms=10 (10..10) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=blk    fetch=2M  work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=all | ready_ms=130 (128..138) | first_command_ms=132 (130..139) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=meta  | wait_ms=250 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=files | wait_ms=180 (180..190) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K  | ready_ms=2551 (2542..2553) | first_command_ms=3064 (3055..3067) | requests_to_ready=118 (118..118) | kib_to_ready=472 (472..472) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11248)
root=mapped fetch=4K  work=exec  | wait_ms=920 (910..920) | loop_longest_pause_ms=80 (80..90) | requests=43 (43..43) | kib=172 (172..172) | async_ready=39 (39..39)
root=mapped fetch=4K  work=meta  | wait_ms=31370 (31340..31390) | loop_longest_pause_ms=2520 (2510..2530) | requests=831 (831..831) | kib=3324 (3324..3324) | async_ready=1 (1..1)
root=mapped fetch=4K  work=files | wait_ms=48690 (48680..48750) | loop_longest_pause_ms=980 (980..990) | requests=1272 (1272..1273) | kib=5088 (5088..5092) | async_ready=0 (0..0)
root=mapped fetch=4K  work=read  | wait_ms=21110 (21080..21110) | loop_longest_pause_ms=330 (330..330) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K | ready_ms=515 (515..517) | first_command_ms=580 (579..582) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1612 (1612..1616)
root=mapped fetch=64K work=exec  | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K work=meta  | wait_ms=2190 (2180..2190) | loop_longest_pause_ms=70 (60..70) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=mapped fetch=64K work=files | wait_ms=4310 (4300..4310) | loop_longest_pause_ms=270 (270..280) | requests=110 (110..110) | kib=7040 (7040..7040) | async_ready=0 (0..0)
root=mapped fetch=64K work=read  | wait_ms=1320 (1310..1320) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M  | ready_ms=184 (184..192) | first_command_ms=229 (228..236) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M  work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M  work=meta  | wait_ms=450 (450..480) | loop_longest_pause_ms=30 (30..30) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=mapped fetch=2M  work=files | wait_ms=570 (570..580) | loop_longest_pause_ms=30 (30..30) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=mapped fetch=2M  work=read  | wait_ms=60 (50..80) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=all | ready_ms=139 (139..149) | first_command_ms=142 (142..152) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=meta  | wait_ms=260 (260..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
--- (`/proc/loadavg` after: 14.36 11.24 9.58 18/6643 3459314)
--- invocation 2 (`/proc/loadavg` before: 14.36 11.24 9.58 17/6645 3459317)
mapped_ahead: trials=3 origin_delay_ms=20 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
run root=blk fetch=4K trial=0 ready_ms=767 first_ms=809 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4490 loop_longest_pause_ms=30 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22800 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=424 first_ms=466 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2020 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=190 first_ms=213 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=420 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=0 ready_ms=151 first_ms=154 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2574 first_ms=3069 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=930 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31330 loop_longest_pause_ms=2510 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48670 loop_longest_pause_ms=990 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21050 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=514 first_ms=579 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1596
run root=mapped fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2130 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4020 loop_longest_pause_ms=270 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1320 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=186 first_ms=230 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=480 loop_longest_pause_ms=20 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=580 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=149 first_ms=152 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=759 first_ms=801 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4460 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=420 first_ms=462 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1180 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2020 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=171 first_ms=193 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=430 loop_longest_pause_ms=20 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=1 ready_ms=128 first_ms=129 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=240 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2550 first_ms=3069 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31280 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48610 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21050 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=513 first_ms=577 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1596
run root=mapped fetch=64K trial=1 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2140 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4030 loop_longest_pause_ms=270 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=179 first_ms=223 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=460 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=560 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=50 loop_longest_pause_ms=30 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=135 first_ms=138 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=736 first_ms=779 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4450 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=414 first_ms=456 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2000 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=176 first_ms=199 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=340 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=400 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=2 ready_ms=130 first_ms=132 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2569 first_ms=3068 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31230 loop_longest_pause_ms=2500 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48670 loop_longest_pause_ms=990 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=20990 loop_longest_pause_ms=480 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=515 first_ms=579 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1596
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2140 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4020 loop_longest_pause_ms=270 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=180 first_ms=224 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=450 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=136 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K  | ready_ms=759 (736..767) | first_command_ms=801 (779..809) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K  work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K  work=meta  | wait_ms=4460 (4450..4490) | loop_longest_pause_ms=20 (10..30) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K  work=files | wait_ms=22840 (22800..22840) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K  work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K | ready_ms=420 (414..424) | first_command_ms=462 (456..466) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K work=exec  | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K work=meta  | wait_ms=1190 (1180..1190) | loop_longest_pause_ms=10 (10..10) | requests=47 (47..47) | kib=3008 (3008..3008) | async_ready=0 (0..0)
root=blk    fetch=64K work=files | wait_ms=2020 (2000..2020) | loop_longest_pause_ms=10 (10..10) | requests=91 (91..91) | kib=5824 (5824..5824) | async_ready=0 (0..0)
root=blk    fetch=64K work=read  | wait_ms=660 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M  | ready_ms=176 (171..190) | first_command_ms=199 (193..213) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M  work=meta  | wait_ms=350 (340..370) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=blk    fetch=2M  work=files | wait_ms=420 (400..430) | loop_longest_pause_ms=10 (10..20) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=blk    fetch=2M  work=read  | wait_ms=70 (60..70) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=all | ready_ms=130 (128..151) | first_command_ms=132 (129..154) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=meta  | wait_ms=250 (240..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=files | wait_ms=180 (180..180) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K  | ready_ms=2569 (2550..2574) | first_command_ms=3069 (3068..3069) | requests_to_ready=119 (118..119) | kib_to_ready=476 (472..476) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11248)
root=mapped fetch=4K  work=exec  | wait_ms=910 (900..930) | loop_longest_pause_ms=80 (80..80) | requests=43 (43..43) | kib=172 (172..172) | async_ready=39 (39..39)
root=mapped fetch=4K  work=meta  | wait_ms=31280 (31230..31330) | loop_longest_pause_ms=2510 (2500..2520) | requests=831 (831..831) | kib=3324 (3324..3324) | async_ready=1 (1..1)
root=mapped fetch=4K  work=files | wait_ms=48670 (48610..48670) | loop_longest_pause_ms=990 (980..990) | requests=1272 (1272..1273) | kib=5088 (5088..5092) | async_ready=0 (0..0)
root=mapped fetch=4K  work=read  | wait_ms=21050 (20990..21050) | loop_longest_pause_ms=480 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K | ready_ms=514 (513..515) | first_command_ms=579 (577..579) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1596 (1596..1596)
root=mapped fetch=64K work=exec  | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K work=meta  | wait_ms=2140 (2130..2140) | loop_longest_pause_ms=70 (70..70) | requests=47 (47..47) | kib=3008 (3008..3008) | async_ready=0 (0..0)
root=mapped fetch=64K work=files | wait_ms=4020 (4020..4030) | loop_longest_pause_ms=270 (270..270) | requests=103 (103..103) | kib=6592 (6592..6592) | async_ready=0 (0..0)
root=mapped fetch=64K work=read  | wait_ms=1310 (1310..1320) | loop_longest_pause_ms=40 (40..40) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M  | ready_ms=180 (179..186) | first_command_ms=224 (223..230) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M  work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M  work=meta  | wait_ms=460 (450..480) | loop_longest_pause_ms=30 (20..30) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=mapped fetch=2M  work=files | wait_ms=570 (560..580) | loop_longest_pause_ms=30 (30..30) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=mapped fetch=2M  work=read  | wait_ms=60 (50..60) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=all | ready_ms=136 (135..149) | first_command_ms=139 (138..152) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=meta  | wait_ms=260 (250..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
--- (`/proc/loadavg` after: 5.17 7.57 8.71 5/6573 3618475)
--- invocation 3 (`/proc/loadavg` before: 5.17 7.57 8.71 6/6573 3618476)
mapped_ahead: trials=3 origin_delay_ms=20 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
run root=blk fetch=4K trial=0 ready_ms=753 first_ms=796 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22830 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=425 first_ms=467 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1200 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2020 loop_longest_pause_ms=20 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=185 first_ms=208 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=0 ready_ms=134 first_ms=136 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=160 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2564 first_ms=3054 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31400 loop_longest_pause_ms=2510 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48690 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21100 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=511 first_ms=576 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1600
run root=mapped fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2180 loop_longest_pause_ms=60 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4020 loop_longest_pause_ms=270 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1320 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=181 first_ms=224 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=460 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=30 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=138 first_ms=141 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=751 first_ms=794 requests_ready=31 kib_ready=1000 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4380 loop_longest_pause_ms=10 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22790 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=417 first_ms=459 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1240 loop_longest_pause_ms=20 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2020 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=171 first_ms=193 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=1 ready_ms=130 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=240 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2555 first_ms=3047 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31160 loop_longest_pause_ms=2500 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48680 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21100 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=517 first_ms=583 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1600
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2170 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4030 loop_longest_pause_ms=270 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=186 first_ms=230 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=460 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=144 first_ms=147 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=735 first_ms=778 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4460 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22860 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=423 first_ms=465 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2020 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=176 first_ms=199 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=blk fetch=all trial=2 ready_ms=132 first_ms=134 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2555 first_ms=3070 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31380 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48720 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=513 first_ms=578 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1600
run root=mapped fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2180 loop_longest_pause_ms=60 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4010 loop_longest_pause_ms=250 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1320 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=182 first_ms=225 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=460 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=135 first_ms=138 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K  | ready_ms=751 (735..753) | first_command_ms=794 (778..796) | requests_to_ready=30 (30..31) | kib_to_ready=996 (996..1000) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K  work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K  work=meta  | wait_ms=4460 (4380..4470) | loop_longest_pause_ms=10 (10..20) | requests=211 (210..211) | kib=2784 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K  work=files | wait_ms=22830 (22790..22860) | loop_longest_pause_ms=10 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K  work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K | ready_ms=423 (417..425) | first_command_ms=465 (459..467) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K work=meta  | wait_ms=1210 (1200..1240) | loop_longest_pause_ms=10 (10..20) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=blk    fetch=64K work=files | wait_ms=2020 (2020..2020) | loop_longest_pause_ms=10 (10..20) | requests=91 (91..91) | kib=5824 (5824..5824) | async_ready=0 (0..0)
root=blk    fetch=64K work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M  | ready_ms=176 (171..185) | first_command_ms=199 (193..208) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M  work=meta  | wait_ms=350 (350..350) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=blk    fetch=2M  work=files | wait_ms=410 (410..410) | loop_longest_pause_ms=10 (10..10) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=blk    fetch=2M  work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=all | ready_ms=132 (130..134) | first_command_ms=134 (133..136) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=meta  | wait_ms=260 (240..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=files | wait_ms=170 (160..180) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K  | ready_ms=2555 (2555..2564) | first_command_ms=3054 (3047..3070) | requests_to_ready=119 (118..119) | kib_to_ready=476 (472..476) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11248)
root=mapped fetch=4K  work=exec  | wait_ms=910 (910..910) | loop_longest_pause_ms=80 (80..80) | requests=43 (43..43) | kib=172 (172..172) | async_ready=39 (39..39)
root=mapped fetch=4K  work=meta  | wait_ms=31380 (31160..31400) | loop_longest_pause_ms=2510 (2500..2520) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K  work=files | wait_ms=48690 (48680..48720) | loop_longest_pause_ms=980 (980..980) | requests=1272 (1271..1272) | kib=5088 (5084..5088) | async_ready=0 (0..0)
root=mapped fetch=4K  work=read  | wait_ms=21100 (21100..21110) | loop_longest_pause_ms=330 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K | ready_ms=513 (511..517) | first_command_ms=578 (576..583) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1600 (1600..1600)
root=mapped fetch=64K work=exec  | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K work=meta  | wait_ms=2180 (2170..2180) | loop_longest_pause_ms=60 (60..70) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=mapped fetch=64K work=files | wait_ms=4020 (4010..4030) | loop_longest_pause_ms=270 (250..270) | requests=103 (103..103) | kib=6592 (6592..6592) | async_ready=0 (0..0)
root=mapped fetch=64K work=read  | wait_ms=1320 (1310..1320) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M  | ready_ms=182 (181..186) | first_command_ms=225 (224..230) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M  work=meta  | wait_ms=460 (460..460) | loop_longest_pause_ms=30 (30..30) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=mapped fetch=2M  work=files | wait_ms=570 (570..570) | loop_longest_pause_ms=30 (30..30) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=mapped fetch=2M  work=read  | wait_ms=60 (60..60) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=all | ready_ms=138 (135..144) | first_command_ms=141 (138..147) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=meta  | wait_ms=260 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
--- (`/proc/loadavg` after: 6.89 7.42 8.18 6/7291 3804251)
```

</details>

### Second record: 8 MiB windows, and a fetch that pays for its bytes

Asked on #2068: the same comparison with an aligned window of 8 MiB beside 2 MiB, and with a fetch that costs more the more it brings. The benchmark gained an `8M` window, `RVISOR_VIVID_ORIGIN_MBIT` (a fetch then takes the delay and its bytes at that rate; unset, the delay alone, as in the record above), and an order of arms that rotates by one each trial.

- **Machine, OS, toolchain, guest:** as above; `/proc/loadavg` between 6.2 and 12.0 at the starts of the invocations (in the raw output).
- **Commit:** `c5a500b8`.

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench --locked -p rvisor-vivid --bench mapped_ahead
RVISOR_VIVID_ORIGIN_MBIT=1000 RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench --locked -p rvisor-vivid --bench mapped_ahead
```

The two commands twice, alternating, with one binary: four invocations, each three rounds of the ten arms. Each cell is the range of the two invocations' medians; "worst" is the largest value in any of the six runs. The one-page and 64 KiB arms are in the first table of each pair and repeat the record above.

**A fetch takes 20 ms:**

| root | a fetch brings | to ready (ms) | first command (ms) | fetches to ready | MiB fetched to ready | private at the end (KiB) |
|---|---|---|---|---|---|---|
| blk | one page | 738 to 743 | 781 to 786 | 30 | 1.0 | - |
| blk | 64 KiB | 421 to 422 | 464 to 465 | 14 | 1.2 | - |
| blk | 2 MiB | 173 to 180 | 195 to 201 | 2 | 4.0 | - |
| blk | 8 MiB | 169 to 173 | 171 to 176 | 2 | 16.0 | - |
| blk | nothing held back | 127 to 128 | 129 to 130 | 0 | 0.0 | - |
| mapped | one page | 2542 to 2553 | 3056 to 3068 | 118 | 0.5 | 11244 to 11248 |
| mapped | 64 KiB | 510 to 516 | 574 to 581 | 18 | 1.1 | 1604 to 1612 |
| mapped | 2 MiB | 180 to 187 | 224 to 231 | 2 | 4.0 | 92 |
| mapped | 8 MiB | 178 to 185 | 202 to 208 | 2 | 16.0 | 28 |
| mapped | nothing held back | 131 to 133 | 135 | 0 | 0.0 | 8 |

| root | a fetch brings | work | took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched |
|---|---|---|---|---|---|---|---|
| blk | 2 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 2 MiB | `meta` | 360 to 370 | 10 | 10 | 5 to 6 | 10.0 to 12.0 |
| blk | 2 MiB | `files` | 400 to 410 | 10 | 10 | 11 to 12 | 22.0 to 24.0 |
| blk | 2 MiB | `read` | 60 to 70 | 10 to 20 | 20 | 2 | 4.0 |
| blk | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 8 MiB | `meta` | 290 | 10 | 10 | 2 | 16.0 |
| blk | 8 MiB | `files` | 220 | 10 | 10 | 2 | 16.0 |
| blk | 8 MiB | `read` | 20 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `meta` | 250 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `files` | 180 to 190 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `read` | 20 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `meta` | 450 to 510 | 20 to 30 | 30 | 5 to 6 | 10.0 to 12.0 |
| mapped | 2 MiB | `files` | 530 to 570 | 30 | 30 | 11 to 12 | 22.0 to 24.0 |
| mapped | 2 MiB | `read` | 60 | 20 | 30 | 1 | 2.0 |
| mapped | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | 8 MiB | `meta` | 330 to 340 | 30 | 30 | 2 | 16.0 |
| mapped | 8 MiB | `files` | 130 | 20 | 30 | 1 | 8.0 |
| mapped | 8 MiB | `read` | 20 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `exec` | 30 to 40 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `meta` | 250 to 260 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `files` | 80 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `read` | 10 | 10 | 10 | 0 | 0.0 |

**A fetch takes 20 ms and its bytes at 1 Gbit/s** (2 MiB: 36.8 ms; 8 MiB: 87.1 ms):

| root | a fetch brings | to ready (ms) | first command (ms) | fetches to ready | MiB fetched to ready | private at the end (KiB) |
|---|---|---|---|---|---|---|
| blk | one page | 743 to 753 | 786 to 796 | 30 | 1.0 | - |
| blk | 64 KiB | 427 to 434 | 472 to 478 | 14 | 1.2 | - |
| blk | 2 MiB | 206 to 212 | 245 to 252 | 2 | 4.0 | - |
| blk | 8 MiB | 305 to 306 | 307 | 2 | 16.0 | - |
| blk | nothing held back | 131 to 132 | 133 | 0 | 0.0 | - |
| mapped | one page | 2555 to 2565 | 3070 to 3073 | 118 to 119 | 0.5 | 11244 |
| mapped | 64 KiB | 523 to 526 | 590 to 592 | 18 | 1.1 | 1608 to 1612 |
| mapped | 2 MiB | 214 to 219 | 291 to 297 | 2 | 4.0 | 92 |
| mapped | 8 MiB | 319 to 321 | 409 to 411 | 2 | 16.0 | 28 |
| mapped | nothing held back | 139 to 142 | 142 to 144 | 0 | 0.0 | 8 |

| root | a fetch brings | work | took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched |
|---|---|---|---|---|---|---|---|
| blk | 2 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 2 MiB | `meta` | 440 to 480 | 10 | 10 | 5 to 6 | 10.0 to 12.0 |
| blk | 2 MiB | `files` | 580 to 610 | 10 | 20 | 11 to 12 | 22.0 to 24.0 |
| blk | 2 MiB | `read` | 100 | 10 | 10 | 2 | 4.0 |
| blk | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 8 MiB | `meta` | 430 to 440 | 10 | 10 | 2 | 16.0 |
| blk | 8 MiB | `files` | 370 to 380 | 10 | 20 | 2 | 16.0 |
| blk | 8 MiB | `read` | 20 to 30 | 10 | 20 | 0 | 0.0 |
| blk | nothing held back | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `meta` | 250 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `files` | 180 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `read` | 20 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `meta` | 630 to 710 | 40 to 50 | 50 | 5 to 6 | 10.0 to 12.0 |
| mapped | 2 MiB | `files` | 910 to 980 | 40 | 40 | 11 to 12 | 22.0 to 24.0 |
| mapped | 2 MiB | `read` | 90 | 40 | 40 | 1 | 2.0 |
| mapped | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | 8 MiB | `meta` | 610 to 620 | 90 to 100 | 100 | 2 | 16.0 |
| mapped | 8 MiB | `files` | 260 | 90 | 90 | 1 | 8.0 |
| mapped | 8 MiB | `read` | 10 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `exec` | 30 to 40 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `meta` | 260 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `files` | 80 to 90 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `read` | 10 to 20 | 10 | 10 | 0 | 0.0 |

What the numbers say:

- **Start-up touches two windows whatever their size.** To ready, 8 MiB windows fetch 16.0 MiB where 2 MiB windows fetch 4.0 MiB, in two fetches either way, on both roots.
- **When a fetch costs the same whatever it brings, the larger window is not slower anywhere.** First command: 195 to 201 ms with 2 MiB and 171 to 176 ms with 8 MiB on the disk, 224 to 231 ms and 202 to 208 ms mapped. The small files: 400 to 410 ms and 220 ms on the disk, 530 to 570 ms and 130 ms mapped.
- **When the bytes cost, the two sizes trade start-up against the rest.** At 1 Gbit/s the guest is ready about 100 ms later with 8 MiB windows on both roots (206 to 212 ms against 305 to 306 ms on the disk; 214 to 219 ms against 319 to 321 ms mapped), and the first command ends 55 to 62 ms later on the disk and 112 to 120 ms later mapped. The small files still take less with 8 MiB: 580 to 610 ms against 370 to 380 ms on the disk, 910 to 980 ms against 260 ms mapped.
- **Beside a mapped root the longest pause is the length of a fetch.** At 1 Gbit/s: 40 to 50 ms with 2 MiB windows and 90 to 100 ms with 8 MiB, beside the walk and the small files. Beside the disk it is 10 ms in every cell (worst 20 ms).
- **What the machine holds alone follows the number of fetches**: 92 KiB at the end with 2 MiB windows, 28 KiB with 8 MiB, 8 KiB for a plain mapped file.
- The 2 MiB arms fetch 5 or 6 windows under the walk and 11 or 12 under the small files, 17 together in every invocation and the same in every run of one invocation: each invocation builds its image anew, and one window falls in one phase or the other.

Decision: nothing in the crate changes. The size of a window is the embedder's choice and depends on what a fetch's bytes cost; these numbers are for that choice in #1971. A fixed window cannot be right for both start-up and bulk reading when bytes cost, which is the case for supplying what a start is known to need ahead of the guest, in its order.

Not measured, beyond the list above: a rate other than 1 Gbit/s; a link shared between fetches (each fetch here has the whole rate to itself); windows between 2 and 8 MiB or above 8 MiB.

Corrected after this record, from the review of #2068: a fetch was charged a whole window for a last window that the image's end cuts short. It is now charged the bytes that window holds, on both roots, and the benchmark checks that at its start. The 64 MiB image divides by every window measured, so no number above changes.

<details><summary>four invocations, 600 `run` lines and four summaries</summary>

```text
=== invocation 1 mbit=unset 2026-12-02T10:55:00Z load 8.32 7.10 7.29
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
run root=blk fetch=4K trial=0 ready_ms=760 first_ms=803 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4480 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22860 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=422 first_ms=465 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2070 loop_longest_pause_ms=10 requests=93 kib=5952 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=173 first_ms=195 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=400 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=169 first_ms=171 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=127 first_ms=129 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2542 first_ms=3056 requests_ready=118 kib_ready=472 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=0 work=meta wait_ms=31300 loop_longest_pause_ms=2510 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48700 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21120 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=518 first_ms=583 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1600
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2200 loop_longest_pause_ms=60 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4100 loop_longest_pause_ms=270 requests=105 kib=6720 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=192 first_ms=235 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=520 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=188 first_ms=212 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=360 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=136 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=406 first_ms=449 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1250 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2090 loop_longest_pause_ms=10 requests=93 kib=5952 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=172 first_ms=195 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=360 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=390 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=168 first_ms=169 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=126 first_ms=128 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=240 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2530 first_ms=3046 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31360 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48720 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21090 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=516 first_ms=581 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1604
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2180 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4120 loop_longest_pause_ms=270 requests=105 kib=6720 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=183 first_ms=227 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=500 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=520 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=50 loop_longest_pause_ms=30 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=176 first_ms=199 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=120 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=133 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=730 first_ms=772 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4390 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22770 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=177 first_ms=199 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=400 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=183 first_ms=184 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=128 first_ms=130 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2545 first_ms=3061 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31250 loop_longest_pause_ms=2510 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48730 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21100 loop_longest_pause_ms=500 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=503 first_ms=566 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1604
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2190 loop_longest_pause_ms=60 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4120 loop_longest_pause_ms=280 requests=105 kib=6720 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=187 first_ms=231 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=510 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=185 first_ms=208 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=340 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=30 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=132 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=743 first_ms=786 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4400 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22760 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=670 loop_longest_pause_ms=20 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=429 first_ms=472 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2030 loop_longest_pause_ms=10 requests=93 kib=5952 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K  | ready_ms=743 (730..760) | first_command_ms=786 (772..803) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K  work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K  work=meta  | wait_ms=4400 (4390..4480) | loop_longest_pause_ms=10 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K  work=files | wait_ms=22770 (22760..22860) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K  work=read  | wait_ms=670 (660..670) | loop_longest_pause_ms=10 (10..20) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K | ready_ms=422 (406..429) | first_command_ms=465 (449..472) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K work=meta  | wait_ms=1210 (1210..1250) | loop_longest_pause_ms=10 (10..10) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=blk    fetch=64K work=files | wait_ms=2070 (2030..2090) | loop_longest_pause_ms=10 (10..10) | requests=93 (93..93) | kib=5952 (5952..5952) | async_ready=0 (0..0)
root=blk    fetch=64K work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M  | ready_ms=173 (172..177) | first_command_ms=195 (195..199) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M  work=meta  | wait_ms=370 (360..370) | loop_longest_pause_ms=10 (10..10) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=blk    fetch=2M  work=files | wait_ms=400 (390..400) | loop_longest_pause_ms=10 (10..10) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=blk    fetch=2M  work=read  | wait_ms=60 (60..60) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M  | ready_ms=169 (168..183) | first_command_ms=171 (169..184) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M  work=meta  | wait_ms=290 (290..290) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=files | wait_ms=220 (220..230) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all | ready_ms=127 (126..128) | first_command_ms=129 (128..130) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=meta  | wait_ms=250 (240..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=files | wait_ms=180 (170..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K  | ready_ms=2542 (2530..2545) | first_command_ms=3056 (3046..3061) | requests_to_ready=118 (118..118) | kib_to_ready=472 (472..472) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11248..11248)
root=mapped fetch=4K  work=exec  | wait_ms=900 (880..910) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K  work=meta  | wait_ms=31300 (31250..31360) | loop_longest_pause_ms=2510 (2510..2520) | requests=832 (832..832) | kib=3328 (3328..3328) | async_ready=1 (1..1)
root=mapped fetch=4K  work=files | wait_ms=48720 (48700..48730) | loop_longest_pause_ms=980 (980..980) | requests=1272 (1272..1272) | kib=5088 (5088..5088) | async_ready=0 (0..0)
root=mapped fetch=4K  work=read  | wait_ms=21100 (21090..21120) | loop_longest_pause_ms=490 (330..500) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K | ready_ms=516 (503..518) | first_command_ms=581 (566..583) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1604 (1600..1604)
root=mapped fetch=64K work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K work=meta  | wait_ms=2190 (2180..2200) | loop_longest_pause_ms=60 (60..70) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=mapped fetch=64K work=files | wait_ms=4120 (4100..4120) | loop_longest_pause_ms=270 (270..280) | requests=105 (105..105) | kib=6720 (6720..6720) | async_ready=0 (0..0)
root=mapped fetch=64K work=read  | wait_ms=1310 (1310..1310) | loop_longest_pause_ms=40 (40..40) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M  | ready_ms=187 (183..192) | first_command_ms=231 (227..235) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M  work=meta  | wait_ms=510 (500..520) | loop_longest_pause_ms=30 (30..30) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=mapped fetch=2M  work=files | wait_ms=530 (520..530) | loop_longest_pause_ms=30 (30..30) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2M  work=read  | wait_ms=60 (50..60) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M  | ready_ms=185 (176..188) | first_command_ms=208 (199..212) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M  work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M  work=meta  | wait_ms=340 (340..360) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M  work=files | wait_ms=130 (120..130) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M  work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all | ready_ms=133 (132..136) | first_command_ms=135 (135..139) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=meta  | wait_ms=260 (260..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== invocation 1 mbit=1000 2026-12-02T11:02:45Z load 11.99 9.56 8.28
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=1000 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
run root=blk fetch=4K trial=0 ready_ms=765 first_ms=807 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4500 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22860 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=440 first_ms=484 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1260 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2190 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=216 first_ms=255 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=630 loop_longest_pause_ms=20 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=321 first_ms=322 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=380 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=131 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2565 first_ms=3081 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31380 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48670 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21100 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=533 first_ms=599 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2250 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4340 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1330 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=219 first_ms=297 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=710 loop_longest_pause_ms=40 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=900 loop_longest_pause_ms=40 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=321 first_ms=411 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=630 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=145 first_ms=147 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=420 first_ms=464 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1280 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2220 loop_longest_pause_ms=20 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=206 first_ms=246 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=470 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=580 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=305 first_ms=307 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=390 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=132 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=240 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2572 first_ms=3070 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31420 loop_longest_pause_ms=2540 requests=833 kib=3332 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48750 loop_longest_pause_ms=960 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21130 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=526 first_ms=592 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=1 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2260 loop_longest_pause_ms=60 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4320 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1320 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=230 first_ms=307 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=720 loop_longest_pause_ms=40 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=930 loop_longest_pause_ms=40 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=321 first_ms=412 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=620 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=142 first_ms=144 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=743 first_ms=786 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4460 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22860 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=212 first_ms=252 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=580 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=306 first_ms=307 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=350 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=129 first_ms=131 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2546 first_ms=3058 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31380 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48730 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21200 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=523 first_ms=588 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2250 loop_longest_pause_ms=60 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4320 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1330 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=214 first_ms=291 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=700 loop_longest_pause_ms=40 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=910 loop_longest_pause_ms=40 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=313 first_ms=403 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=610 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=135 first_ms=137 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=741 first_ms=784 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4410 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22850 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=434 first_ms=478 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1260 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2190 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K  | ready_ms=743 (741..765) | first_command_ms=786 (784..807) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K  work=exec  | wait_ms=140 (140..150) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K  work=meta  | wait_ms=4460 (4410..4500) | loop_longest_pause_ms=10 (10..10) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K  work=files | wait_ms=22860 (22850..22860) | loop_longest_pause_ms=20 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K  work=read  | wait_ms=680 (680..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K | ready_ms=434 (420..440) | first_command_ms=478 (464..484) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K work=meta  | wait_ms=1260 (1260..1280) | loop_longest_pause_ms=10 (10..10) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=blk    fetch=64K work=files | wait_ms=2190 (2190..2220) | loop_longest_pause_ms=10 (10..20) | requests=97 (97..97) | kib=6208 (6208..6208) | async_ready=0 (0..0)
root=blk    fetch=64K work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M  | ready_ms=212 (206..216) | first_command_ms=252 (246..255) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M  work=meta  | wait_ms=480 (470..480) | loop_longest_pause_ms=10 (10..10) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=blk    fetch=2M  work=files | wait_ms=580 (580..630) | loop_longest_pause_ms=10 (10..20) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=blk    fetch=2M  work=read  | wait_ms=100 (100..100) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M  | ready_ms=306 (305..321) | first_command_ms=307 (307..322) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M  work=meta  | wait_ms=430 (420..440) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=files | wait_ms=380 (350..390) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=read  | wait_ms=30 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all | ready_ms=131 (129..132) | first_command_ms=133 (131..133) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=meta  | wait_ms=250 (240..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=files | wait_ms=180 (180..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K  | ready_ms=2565 (2546..2572) | first_command_ms=3070 (3058..3081) | requests_to_ready=119 (118..119) | kib_to_ready=476 (472..476) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11248)
root=mapped fetch=4K  work=exec  | wait_ms=910 (910..910) | loop_longest_pause_ms=80 (80..80) | requests=43 (43..43) | kib=172 (172..172) | async_ready=39 (39..39)
root=mapped fetch=4K  work=meta  | wait_ms=31380 (31380..31420) | loop_longest_pause_ms=2520 (2520..2540) | requests=832 (832..833) | kib=3328 (3328..3332) | async_ready=1 (1..1)
root=mapped fetch=4K  work=files | wait_ms=48730 (48670..48750) | loop_longest_pause_ms=980 (960..980) | requests=1271 (1271..1271) | kib=5084 (5084..5084) | async_ready=0 (0..0)
root=mapped fetch=4K  work=read  | wait_ms=21130 (21100..21200) | loop_longest_pause_ms=330 (330..340) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K | ready_ms=526 (523..533) | first_command_ms=592 (588..599) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1608 (1608..1608)
root=mapped fetch=64K work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K work=meta  | wait_ms=2250 (2250..2260) | loop_longest_pause_ms=60 (60..70) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=mapped fetch=64K work=files | wait_ms=4320 (4320..4340) | loop_longest_pause_ms=280 (280..280) | requests=109 (109..109) | kib=6976 (6976..6976) | async_ready=0 (0..0)
root=mapped fetch=64K work=read  | wait_ms=1330 (1320..1330) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M  | ready_ms=219 (214..230) | first_command_ms=297 (291..307) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M  work=meta  | wait_ms=710 (700..720) | loop_longest_pause_ms=40 (40..40) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=mapped fetch=2M  work=files | wait_ms=910 (900..930) | loop_longest_pause_ms=40 (40..40) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2M  work=read  | wait_ms=90 (90..90) | loop_longest_pause_ms=40 (40..40) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M  | ready_ms=321 (313..321) | first_command_ms=411 (403..412) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M  work=meta  | wait_ms=620 (610..630) | loop_longest_pause_ms=100 (90..100) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M  work=files | wait_ms=260 (260..260) | loop_longest_pause_ms=90 (90..90) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M  work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all | ready_ms=142 (135..145) | first_command_ms=144 (137..147) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=meta  | wait_ms=260 (260..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== invocation 2 mbit=unset 2026-12-02T11:10:37Z load 6.64 8.89 8.68
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
run root=blk fetch=4K trial=0 ready_ms=752 first_ms=794 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22860 loop_longest_pause_ms=30 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=426 first_ms=469 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2160 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=189 first_ms=211 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=183 first_ms=186 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=210 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=147 first_ms=149 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2575 first_ms=3069 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31400 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48840 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=509 first_ms=574 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2160 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4290 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1320 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=180 first_ms=223 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=440 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=177 first_ms=201 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=330 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=132 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=411 first_ms=454 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1200 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2120 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=172 first_ms=194 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=70 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=173 first_ms=176 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=126 first_ms=127 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2545 first_ms=3059 requests_ready=118 kib_ready=472 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=1 work=meta wait_ms=31360 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48710 loop_longest_pause_ms=980 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21090 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=510 first_ms=574 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2160 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4260 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=180 first_ms=224 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=450 loop_longest_pause_ms=20 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=178 first_ms=202 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=330 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=131 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=738 first_ms=781 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4450 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22780 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=180 first_ms=201 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=360 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=171 first_ms=173 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=128 first_ms=130 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2553 first_ms=3068 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31360 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48850 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21120 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=511 first_ms=575 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2160 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4260 loop_longest_pause_ms=250 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1330 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=182 first_ms=226 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=460 loop_longest_pause_ms=20 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=50 loop_longest_pause_ms=30 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=180 first_ms=203 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=131 first_ms=134 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=736 first_ms=778 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=160 loop_longest_pause_ms=10 requests=6 kib=180 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4380 loop_longest_pause_ms=10 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22810 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=421 first_ms=464 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2120 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K  | ready_ms=738 (736..752) | first_command_ms=781 (778..794) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K  work=exec  | wait_ms=140 (140..160) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..6) | kib=176 (176..180) | async_ready=0 (0..0)
root=blk    fetch=4K  work=meta  | wait_ms=4450 (4380..4470) | loop_longest_pause_ms=10 (10..20) | requests=211 (210..211) | kib=2784 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K  work=files | wait_ms=22810 (22780..22860) | loop_longest_pause_ms=10 (10..30) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K  work=read  | wait_ms=660 (660..670) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K | ready_ms=421 (411..426) | first_command_ms=464 (454..469) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K work=meta  | wait_ms=1200 (1190..1230) | loop_longest_pause_ms=10 (10..10) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=blk    fetch=64K work=files | wait_ms=2120 (2120..2160) | loop_longest_pause_ms=10 (10..10) | requests=97 (97..97) | kib=6208 (6208..6208) | async_ready=0 (0..0)
root=blk    fetch=64K work=read  | wait_ms=660 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M  | ready_ms=180 (172..189) | first_command_ms=201 (194..211) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M  work=meta  | wait_ms=360 (350..370) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=blk    fetch=2M  work=files | wait_ms=410 (410..410) | loop_longest_pause_ms=10 (10..10) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=blk    fetch=2M  work=read  | wait_ms=70 (60..70) | loop_longest_pause_ms=20 (10..20) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M  | ready_ms=173 (171..183) | first_command_ms=176 (173..186) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M  work=meta  | wait_ms=290 (280..310) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=files | wait_ms=220 (210..230) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all | ready_ms=128 (126..147) | first_command_ms=130 (127..149) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=meta  | wait_ms=250 (250..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=files | wait_ms=190 (170..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K  | ready_ms=2553 (2545..2575) | first_command_ms=3068 (3059..3069) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11248)
root=mapped fetch=4K  work=exec  | wait_ms=900 (880..920) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K  work=meta  | wait_ms=31360 (31360..31400) | loop_longest_pause_ms=2520 (2520..2520) | requests=831 (831..832) | kib=3324 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K  work=files | wait_ms=48840 (48710..48850) | loop_longest_pause_ms=980 (980..980) | requests=1272 (1271..1273) | kib=5088 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K  work=read  | wait_ms=21110 (21090..21120) | loop_longest_pause_ms=330 (330..330) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K | ready_ms=510 (509..511) | first_command_ms=574 (574..575) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1612 (1612..1612)
root=mapped fetch=64K work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K work=meta  | wait_ms=2160 (2160..2160) | loop_longest_pause_ms=70 (70..70) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=mapped fetch=64K work=files | wait_ms=4260 (4260..4290) | loop_longest_pause_ms=280 (250..280) | requests=109 (109..109) | kib=6976 (6976..6976) | async_ready=0 (0..0)
root=mapped fetch=64K work=read  | wait_ms=1320 (1310..1330) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M  | ready_ms=180 (180..182) | first_command_ms=224 (223..226) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M  work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M  work=meta  | wait_ms=450 (440..460) | loop_longest_pause_ms=20 (20..30) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=mapped fetch=2M  work=files | wait_ms=570 (570..570) | loop_longest_pause_ms=30 (30..30) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=mapped fetch=2M  work=read  | wait_ms=60 (50..60) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M  | ready_ms=178 (177..180) | first_command_ms=202 (201..203) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M  work=meta  | wait_ms=330 (330..340) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M  work=files | wait_ms=130 (130..130) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M  work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all | ready_ms=131 (131..132) | first_command_ms=135 (134..135) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=meta  | wait_ms=250 (250..250) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== invocation 2 mbit=1000 2026-12-02T11:18:21Z load 6.17 7.18 7.96
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=1000 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
run root=blk fetch=4K trial=0 ready_ms=758 first_ms=801 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4480 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22840 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=427 first_ms=472 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2180 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=206 first_ms=245 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=640 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=304 first_ms=306 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=370 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=132 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2555 first_ms=3073 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=930 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31410 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48740 loop_longest_pause_ms=980 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21080 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=531 first_ms=596 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2220 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4360 loop_longest_pause_ms=290 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1330 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=212 first_ms=288 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=630 loop_longest_pause_ms=40 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=980 loop_longest_pause_ms=40 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=319 first_ms=409 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=610 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=139 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=419 first_ms=463 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1270 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2220 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=207 first_ms=246 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=610 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=305 first_ms=307 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=380 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=134 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=240 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2553 first_ms=3069 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31350 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48760 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21190 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=523 first_ms=590 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2210 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4320 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1320 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=227 first_ms=304 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=650 loop_longest_pause_ms=50 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=1000 loop_longest_pause_ms=40 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=322 first_ms=412 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=630 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=148 first_ms=151 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=747 first_ms=791 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4440 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22860 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=201 first_ms=240 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=610 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=306 first_ms=307 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=340 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=20 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=129 first_ms=131 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2561 first_ms=3079 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=2 work=meta wait_ms=31400 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48720 loop_longest_pause_ms=990 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=522 first_ms=588 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2200 loop_longest_pause_ms=60 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4310 loop_longest_pause_ms=270 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1340 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=214 first_ms=291 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=630 loop_longest_pause_ms=50 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=970 loop_longest_pause_ms=40 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=314 first_ms=405 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=600 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=135 first_ms=138 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=753 first_ms=796 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4470 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22860 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=431 first_ms=474 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2180 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K  | ready_ms=753 (747..758) | first_command_ms=796 (791..801) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K  work=exec  | wait_ms=150 (150..150) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K  work=meta  | wait_ms=4470 (4440..4480) | loop_longest_pause_ms=10 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K  work=files | wait_ms=22860 (22840..22860) | loop_longest_pause_ms=20 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K  work=read  | wait_ms=680 (680..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K | ready_ms=427 (419..431) | first_command_ms=472 (463..474) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K work=meta  | wait_ms=1230 (1230..1270) | loop_longest_pause_ms=10 (10..10) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=blk    fetch=64K work=files | wait_ms=2180 (2180..2220) | loop_longest_pause_ms=10 (10..10) | requests=97 (97..97) | kib=6208 (6208..6208) | async_ready=0 (0..0)
root=blk    fetch=64K work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M  | ready_ms=206 (201..207) | first_command_ms=245 (240..246) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M  work=meta  | wait_ms=440 (420..440) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=blk    fetch=2M  work=files | wait_ms=610 (610..640) | loop_longest_pause_ms=10 (10..10) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=blk    fetch=2M  work=read  | wait_ms=100 (90..100) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M  | ready_ms=305 (304..306) | first_command_ms=307 (306..307) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M  work=meta  | wait_ms=440 (430..440) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=files | wait_ms=370 (340..380) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M  work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..20) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all | ready_ms=132 (129..134) | first_command_ms=133 (131..135) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=meta  | wait_ms=250 (240..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=files | wait_ms=180 (170..180) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K  | ready_ms=2555 (2553..2561) | first_command_ms=3073 (3069..3079) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11248)
root=mapped fetch=4K  work=exec  | wait_ms=910 (880..930) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K  work=meta  | wait_ms=31400 (31350..31410) | loop_longest_pause_ms=2520 (2520..2520) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K  work=files | wait_ms=48740 (48720..48760) | loop_longest_pause_ms=980 (980..990) | requests=1271 (1271..1273) | kib=5084 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K  work=read  | wait_ms=21110 (21080..21190) | loop_longest_pause_ms=330 (330..330) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K | ready_ms=523 (522..531) | first_command_ms=590 (588..596) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1612 (1608..1612)
root=mapped fetch=64K work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K work=meta  | wait_ms=2210 (2200..2220) | loop_longest_pause_ms=70 (60..70) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=mapped fetch=64K work=files | wait_ms=4320 (4310..4360) | loop_longest_pause_ms=280 (270..290) | requests=109 (109..109) | kib=6976 (6976..6976) | async_ready=0 (0..0)
root=mapped fetch=64K work=read  | wait_ms=1330 (1320..1340) | loop_longest_pause_ms=50 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M  | ready_ms=214 (212..227) | first_command_ms=291 (288..304) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M  work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M  work=meta  | wait_ms=630 (630..650) | loop_longest_pause_ms=50 (40..50) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=mapped fetch=2M  work=files | wait_ms=980 (970..1000) | loop_longest_pause_ms=40 (40..40) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=mapped fetch=2M  work=read  | wait_ms=90 (90..90) | loop_longest_pause_ms=40 (40..40) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M  | ready_ms=319 (314..322) | first_command_ms=409 (405..412) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M  work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M  work=meta  | wait_ms=610 (600..630) | loop_longest_pause_ms=90 (90..90) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M  work=files | wait_ms=260 (260..260) | loop_longest_pause_ms=90 (90..90) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M  work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all | ready_ms=139 (135..148) | first_command_ms=142 (138..151) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=meta  | wait_ms=260 (260..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=files | wait_ms=90 (90..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
2026-12-02T11:26:12Z
```

</details>

### Third record: supplying ahead of the guest

The second record ends on the case for supplying what a start is known to need before the guest asks. `PreparedMachine::mapped_memory` and `Machine::mapped_memory` allow it, and the benchmark gained an arm that does it, `2Mahead`: a mapped root whose resolver fetches aligned 2 MiB windows on a first touch, as in the `2 MiB` arm, and beside it one host thread that fetches the windows one after another and maps each, from the moment the machine is built, before its vCPU starts. The order is the one a run before the trials asked for them, start-up and all four pieces of work: 22 windows, 44 MiB. A fetch by either costs what it costs in the other arms, and a window one of the two is fetching is waited for by the other, not fetched twice.

- **Machine, OS, toolchain, guest:** as above; `/proc/loadavg` between 3.6 and 12.7 at the starts of the invocations (in the raw output).
- **Commit:** `5cc326af`.
- **Where the files were:** the fixture and the benchmark's work directory (`std::env::temp_dir()`: each run's copy of the image, written just before the run) on the host's `ext4` root volume for the four invocations of the tables. How much of them was in the page cache was not sampled. The last table repeats the two commands with both on a memory file system (`TMPDIR` and `RVISOR_VIVID_FIXTURE` under `/dev/shm`).

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench --locked -p rvisor-vivid --bench mapped_ahead
RVISOR_VIVID_ORIGIN_MBIT=1000 RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench --locked -p rvisor-vivid --bench mapped_ahead
```

The two commands twice, alternating, with one binary: four invocations, each three rounds of the eleven arms. Each cell is the range of the two invocations' medians; "worst" is the largest value in any of the six runs. For the new arm, "fetches" counts the host thread's as well as the resolver's. The other ten arms repeat the second record; compare within this record, whose invocations ran together.

**A fetch takes 20 ms:**

| root | a fetch brings | to ready (ms) | first command (ms) | fetches to ready | MiB fetched to ready | private at the end (KiB) |
|---|---|---|---|---|---|---|
| blk | one page | 758 | 801 to 802 | 30 | 1.0 | - |
| blk | 64 KiB | 424 to 428 | 467 to 470 | 14 | 1.2 | - |
| blk | 2 MiB | 182 to 185 | 206 to 207 | 2 | 4.0 | - |
| blk | 8 MiB | 176 to 182 | 179 to 183 | 2 | 16.0 | - |
| blk | nothing held back | 132 to 135 | 135 to 137 | 0 | 0.0 | - |
| mapped | one page | 2558 to 2565 | 3074 to 3075 | 118 | 0.5 | 11244 to 11248 |
| mapped | 64 KiB | 521 to 525 | 586 to 590 | 18 | 1.1 | 1612 to 1616 |
| mapped | 2 MiB | 190 to 193 | 233 to 236 | 2 | 4.0 | 92 |
| mapped | 8 MiB | 192 to 195 | 216 to 218 | 2 | 16.0 | 28 |
| mapped | nothing held back | 143 to 153 | 146 to 156 | 0 | 0.0 | 8 |
| mapped | 2 MiB, and ahead | 149 to 150 | 152 to 154 | 7 | 14.0 | 8 |

| root | a fetch brings | work | took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched |
|---|---|---|---|---|---|---|---|
| blk | 2 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 2 MiB | `meta` | 380 | 10 | 10 | 6 | 12.0 |
| blk | 2 MiB | `files` | 390 | 10 | 20 | 11 | 22.0 |
| blk | 2 MiB | `read` | 60 | 10 | 20 | 2 | 4.0 |
| blk | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 8 MiB | `meta` | 290 | 10 | 10 | 2 | 16.0 |
| blk | 8 MiB | `files` | 230 | 10 | 10 | 2 | 16.0 |
| blk | 8 MiB | `read` | 20 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `meta` | 250 to 260 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `files` | 180 to 200 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `read` | 20 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `meta` | 520 to 530 | 30 | 30 | 6 | 12.0 |
| mapped | 2 MiB | `files` | 530 | 30 | 30 | 11 | 22.0 |
| mapped | 2 MiB | `read` | 60 to 70 | 20 | 20 | 1 | 2.0 |
| mapped | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | 8 MiB | `meta` | 360 | 30 | 30 | 2 | 16.0 |
| mapped | 8 MiB | `files` | 130 | 20 | 20 | 1 | 8.0 |
| mapped | 8 MiB | `read` | 10 to 20 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `meta` | 280 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `files` | 80 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `read` | 10 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB, and ahead | `exec` | 40 | 10 | 10 | 3 | 6.0 |
| mapped | 2 MiB, and ahead | `meta` | 280 | 10 | 10 | 10 | 20.0 |
| mapped | 2 MiB, and ahead | `files` | 80 to 90 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB, and ahead | `read` | 10 to 20 | 10 | 10 | 0 | 0.0 |

**A fetch takes 20 ms and its bytes at 1 Gbit/s** (2 MiB: 36.8 ms):

| root | a fetch brings | to ready (ms) | first command (ms) | fetches to ready | MiB fetched to ready | private at the end (KiB) |
|---|---|---|---|---|---|---|
| blk | one page | 751 to 776 | 794 to 819 | 30 | 1.0 | - |
| blk | 64 KiB | 432 to 435 | 476 to 478 | 14 | 1.2 | - |
| blk | 2 MiB | 216 | 255 | 2 | 4.0 | - |
| blk | 8 MiB | 311 to 316 | 312 to 318 | 2 | 16.0 | - |
| blk | nothing held back | 135 to 143 | 136 to 145 | 0 | 0.0 | - |
| mapped | one page | 2556 to 2568 | 3068 to 3077 | 118 to 119 | 0.5 | 11248 |
| mapped | 64 KiB | 526 to 530 | 592 to 596 | 18 | 1.1 | 1564 to 1596 |
| mapped | 2 MiB | 216 to 220 | 293 to 298 | 2 | 4.0 | 92 |
| mapped | 8 MiB | 318 to 320 | 409 to 411 | 2 | 16.0 | 28 |
| mapped | nothing held back | 140 to 141 | 142 to 143 | 0 | 0.0 | 8 |
| mapped | 2 MiB, and ahead | 137 to 138 | 161 | 4 | 8.0 | 28 to 40 |

| root | a fetch brings | work | took (ms) | loop's longest pause (ms) | worst | fetches | MiB fetched |
|---|---|---|---|---|---|---|---|
| blk | 2 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 2 MiB | `meta` | 480 to 540 | 10 | 10 | 6 to 8 | 12.0 to 16.0 |
| blk | 2 MiB | `files` | 560 to 590 | 10 | 20 | 10 to 11 | 20.0 to 22.0 |
| blk | 2 MiB | `read` | 60 to 100 | 10 | 10 | 1 to 2 | 2.0 to 4.0 |
| blk | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | 8 MiB | `meta` | 430 to 520 | 10 | 10 | 2 to 3 | 16.0 to 24.0 |
| blk | 8 MiB | `files` | 300 to 380 | 10 to 20 | 20 | 1 to 2 | 8.0 to 16.0 |
| blk | 8 MiB | `read` | 30 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `meta` | 260 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `files` | 180 to 190 | 10 | 10 | 0 | 0.0 |
| blk | nothing held back | `read` | 20 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `exec` | 30 to 40 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB | `meta` | 700 to 860 | 40 to 50 | 50 | 6 to 8 | 12.0 to 16.0 |
| mapped | 2 MiB | `files` | 820 to 910 | 40 | 50 | 10 to 11 | 20.0 to 22.0 |
| mapped | 2 MiB | `read` | 10 to 90 | 10 to 40 | 40 | 0 to 1 | 0.0 to 2.0 |
| mapped | 8 MiB | `exec` | 40 | 10 | 10 | 0 | 0.0 |
| mapped | 8 MiB | `meta` | 610 to 620 | 90 to 100 | 100 | 2 | 16.0 |
| mapped | 8 MiB | `files` | 260 | 90 | 90 | 1 | 8.0 |
| mapped | 8 MiB | `read` | 10 to 20 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `exec` | 30 to 40 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `meta` | 260 to 270 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `files` | 80 | 10 | 10 | 0 | 0.0 |
| mapped | nothing held back | `read` | 20 | 10 | 10 | 0 | 0.0 |
| mapped | 2 MiB, and ahead | `exec` | 40 | 10 | 10 | 2 | 4.0 |
| mapped | 2 MiB, and ahead | `meta` | 260 to 330 | 10 to 30 | 30 | 7 to 9 | 14.0 to 18.0 |
| mapped | 2 MiB, and ahead | `files` | 260 to 270 | 30 | 40 | 6 to 8 | 12.0 to 16.0 |
| mapped | 2 MiB, and ahead | `read` | 20 | 10 | 10 | 0 | 0.0 |

What the numbers say (the walk and the small files are given together: each invocation builds its image anew, and how its windows fall between the two differs from one invocation to the next):

- **When a fetch costs the same whatever it brings, a mapped root supplied ahead starts like a mapped file that is all there.** To ready 149 to 150 ms and first command 152 to 154 ms, against 143 to 153 ms and 146 to 156 ms for the plain mapped file, and 190 to 193 ms and 233 to 236 ms for the same windows fetched only on a first touch. The walk and the small files take 360 to 370 ms together, against 360 ms on the plain mapped file and 1050 to 1060 ms on demand.
- **It is ahead of the disk at the same window.** First command 152 to 154 ms against 206 to 207 ms for the disk with 2 MiB windows and 179 to 183 ms with 8 MiB; the walk and the small files 360 to 370 ms against 770 ms and 520 ms. A disk with nothing held back reaches its first command in 135 to 137 ms and takes 430 to 460 ms for the walk and the small files.
- **Nothing waits, so nothing becomes the machine's own.** 8 KiB private at the end, as for the plain mapped file, against 92 KiB on demand; the loop's longest pause is 10 ms in every run, against up to 30 ms on demand.
- **When the bytes cost, the guest catches up with one thread.** At 1 Gbit/s a window takes 36.8 ms, so the 22 take 0.81 s one after another, and the walk starts before they are all there. To ready 137 to 138 ms and first command 161 ms (216 to 220 ms and 293 to 298 ms on demand). The walk and the small files take 530 to 590 ms together: 340 to 350 ms on the plain mapped file, 1610 to 1680 ms on demand, 1070 to 1100 ms on the disk with 2 MiB windows and 810 to 820 ms with 8 MiB. The longest pause beside them is up to 30 ms (worst 40 ms), and 28 to 40 KiB are private at the end: the guest waited for some windows.
- By ready 7 windows had been fetched at 20 ms and 4 at 1 Gbit/s. Start-up itself touches two.

Decision: `mapped_memory` is how an embedder supplies ahead, and the crate does no fetching or ordering of its own. For #1971: with an order recorded from one start, a mapped root whose fetches are cheap costs a start nothing over a file that is all there; when bytes cost, the bound is the rate of supply, which was one thread and one window at a time here.

Where the files were, for #2097. One invocation of each command with the fixture and the work directory on a memory file system, run after the four above with the same binary ("memory"), beside the range of the two on the volume:

| median, ms unless said | 20 ms: volume | 20 ms: memory | 1 Gbit/s: volume | 1 Gbit/s: memory |
|---|---|---|---|---|
| disk, 2 MiB: first command | 206 to 207 | 203 | 255 | 243 |
| disk, 2 MiB: walk and small files together | 770 | 760 | 1070 to 1100 | 1080 |
| disk, nothing held back: first command | 135 to 137 | 136 | 136 to 145 | 130 |
| mapped, 2 MiB: first command | 233 to 236 | 232 | 293 to 298 | 298 |
| mapped, 2 MiB: walk and small files together | 1050 to 1060 | 1030 | 1610 to 1680 | 1600 |
| mapped, nothing held back: to ready | 143 to 153 | 134 | 140 to 141 | 139 |
| mapped, nothing held back: first command | 146 to 156 | 137 | 142 to 143 | 141 |
| mapped, nothing held back: walk and small files together | 360 | 340 | 340 to 350 | 340 |
| mapped, 2 MiB and ahead: to ready | 149 to 150 | 131 | 137 to 138 | 130 |
| mapped, 2 MiB and ahead: first command | 152 to 154 | 134 | 161 | 161 |
| mapped, 2 MiB and ahead: walk and small files together | 360 to 370 | 340 | 530 to 590 | 530 |
| mapped, 2 MiB and ahead: private at the end (KiB) | 8 | 8 | 28 to 40 | 36 |

No cell is more than 20 ms from the volume's range and the arms keep their order. The largest moves are the mapped starts of the 20 ms invocation, 9 to 18 ms below the volume's: ready in 134 ms against 143 to 153 ms for the plain file, and in 131 ms against 149 to 150 ms supplied ahead. At 1 Gbit/s the same two are 1 and 7 ms below. On the volume alone the plain file's time to ready already differs by up to 13 ms between invocations (143 to 153 ms in the two at 20 ms, 140 to 141 ms in the two at 1 Gbit/s, and that arm fetches nothing). One memory invocation of each command does not separate the two: the volume may have cost a mapped start up to 18 ms, or nothing. Within every invocation at 20 ms the root supplied ahead stays with the plain mapped file (first command 134 and 137 ms in memory, 152 to 154 and 146 to 156 ms on the volume), which is what the findings above rest on.

A first attempt at the 20 ms memory invocation passed an empty rate, which the benchmark refuses; it is not in the raw output.

**Settled by a second run.** At `8b411b04` (the same benchmark with the review's correction of #2068, which changes nothing for this image): the 20 ms command four times with one binary, alternating volume, memory, volume, memory; `/proc/loadavg` 4.0 to 12.3 at the starts. Medians of each invocation, ms, in the order they ran:

| | volume | memory | volume | memory |
|---|---|---|---|---|
| mapped, nothing held back: to ready | 136 | 138 | 141 | 141 |
| mapped, nothing held back: first command | 139 | 141 | 144 | 145 |
| mapped, 2 MiB and ahead: to ready | 134 | 144 | 137 | 139 |
| mapped, 2 MiB and ahead: first command | 136 | 147 | 139 | 142 |
| mapped, 2 MiB: first command | 231 | 235 | 237 | 240 |
| disk, nothing held back: first command | 133 | 138 | 140 | 133 |
| disk, 2 MiB: first command | 203 | 202 | 205 | 199 |
| mapped, nothing held back: walk and small files together | 350 | 340 | 350 | 350 |
| mapped, 2 MiB and ahead: walk and small files together | 330 | 360 | 350 | 350 |

The memory invocations are not below the volume's. A mapped start is 0 to 11 ms later in memory than in the volume invocation before it, and the disk's moves by up to 7 ms in either direction. So the 9 to 18 ms of the single memory invocation above was the spread between invocations, and where the files are moves nothing this benchmark can see. The raw output of the four is the second block below.

Not measured, beyond the lists above: more than one thread supplying, or fetches that overlap; an order recorded from another image, or a start that leaves the recorded order; supplying only what start-up asked for; 8 MiB windows supplied ahead; the page cache's state for the volume runs, which was never sampled; the 1 Gbit/s command in the alternating run; arm64.

<details><summary>6 invocations, 990 `run` lines and their summaries</summary>

```text
=== invocation 1 mbit=unset 2026-12-02T11:26:46Z load 4.07 5.35 6.80
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=758 first_ms=801 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22840 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=428 first_ms=470 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1240 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2130 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=182 first_ms=206 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=390 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=70 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=182 first_ms=183 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=240 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=135 first_ms=137 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2580 first_ms=3075 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11240
run root=mapped fetch=4K trial=0 work=exec wait_ms=920 loop_longest_pause_ms=90 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31500 loop_longest_pause_ms=2530 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48740 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21150 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=525 first_ms=590 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1616
run root=mapped fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2230 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4260 loop_longest_pause_ms=270 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1310 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=193 first_ms=236 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=520 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=530 loop_longest_pause_ms=20 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=184 first_ms=208 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=140 first_ms=143 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=134 first_ms=137 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=422 first_ms=465 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=181 first_ms=204 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=380 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=400 loop_longest_pause_ms=20 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=174 first_ms=176 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=132 first_ms=134 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2561 first_ms=3075 requests_ready=118 kib_ready=472 async_ready_boot=91 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=890 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=1 work=meta wait_ms=31340 loop_longest_pause_ms=2510 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48720 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21120 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=520 first_ms=585 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=1 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2240 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4270 loop_longest_pause_ms=270 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=192 first_ms=236 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=530 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=70 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=195 first_ms=218 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=360 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=153 first_ms=156 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=149 first_ms=152 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=760 first_ms=802 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4420 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22840 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=228 first_ms=250 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=380 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=390 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=194 first_ms=196 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=142 first_ms=143 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2565 first_ms=3079 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31370 loop_longest_pause_ms=2510 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48820 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21140 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=526 first_ms=591 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2240 loop_longest_pause_ms=60 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4270 loop_longest_pause_ms=270 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=197 first_ms=241 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=530 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=196 first_ms=219 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=360 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=120 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=155 first_ms=159 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=156 first_ms=158 requests_ready=8 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=755 first_ms=798 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4440 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22820 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=428 first_ms=470 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1240 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2130 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=758 (755..760) | first_command_ms=801 (798..802) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4440 (4420..4470) | loop_longest_pause_ms=20 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22840 (22820..22840) | loop_longest_pause_ms=10 (10..10) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..670) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=428 (422..428) | first_command_ms=470 (465..470) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1240 (1230..1240) | loop_longest_pause_ms=10 (10..10) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2130 (2130..2140) | loop_longest_pause_ms=10 (10..10) | requests=97 (97..97) | kib=6208 (6208..6208) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=650 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=182 (181..228) | first_command_ms=206 (204..250) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..50) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=380 (370..380) | loop_longest_pause_ms=10 (10..10) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=390 (390..400) | loop_longest_pause_ms=10 (10..20) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=182 (174..194) | first_command_ms=183 (176..196) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=290 (290..310) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=230 (230..240) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=135 (132..142) | first_command_ms=137 (134..143) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=260 (250..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=200 (170..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2565 (2561..2580) | first_command_ms=3075 (3075..3079) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11240..11244)
root=mapped fetch=4K      work=exec  | wait_ms=920 (890..920) | loop_longest_pause_ms=80 (80..90) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31370 (31340..31500) | loop_longest_pause_ms=2510 (2510..2530) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48740 (48720..48820) | loop_longest_pause_ms=980 (980..980) | requests=1271 (1271..1271) | kib=5084 (5084..5084) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21140 (21120..21150) | loop_longest_pause_ms=330 (330..340) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=525 (520..526) | first_command_ms=590 (585..591) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1612 (1608..1616)
root=mapped fetch=64K     work=exec  | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2240 (2230..2240) | loop_longest_pause_ms=70 (60..70) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4270 (4260..4270) | loop_longest_pause_ms=270 (270..270) | requests=109 (109..109) | kib=6976 (6976..6976) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1310 (1310..1310) | loop_longest_pause_ms=50 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=193 (192..197) | first_command_ms=236 (236..241) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=530 (520..530) | loop_longest_pause_ms=30 (30..30) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=530 (530..530) | loop_longest_pause_ms=30 (20..30) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=70 (60..70) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=195 (184..196) | first_command_ms=218 (208..219) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=360 (350..360) | loop_longest_pause_ms=30 (30..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=130 (120..130) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=153 (140..155) | first_command_ms=156 (143..159) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=280 (260..290) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=149 (134..156) | first_command_ms=152 (137..158) | requests_to_ready=7 (7..8) | kib_to_ready=14336 (14336..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=3 (2..3) | kib=6144 (4096..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=280 (270..300) | loop_longest_pause_ms=10 (10..10) | requests=10 (10..11) | kib=20480 (20480..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== invocation 1 mbit=1000 2026-12-02T11:34:41Z load 12.68 8.97 7.79
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=1000 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=805 first_ms=847 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4440 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=431 first_ms=474 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1300 loop_longest_pause_ms=10 requests=51 kib=3264 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=1940 loop_longest_pause_ms=10 requests=85 kib=5440 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=216 first_ms=255 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=530 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=590 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=310 first_ms=312 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=520 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=10 requests=1 kib=8192 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=143 first_ms=145 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2568 first_ms=3065 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=0 work=meta wait_ms=31510 loop_longest_pause_ms=2530 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48950 loop_longest_pause_ms=990 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21260 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=530 first_ms=596 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1564
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2350 loop_longest_pause_ms=70 requests=51 kib=3264 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=3820 loop_longest_pause_ms=280 requests=97 kib=6208 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1280 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=220 first_ms=298 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=860 loop_longest_pause_ms=50 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=820 loop_longest_pause_ms=40 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=320 first_ms=411 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=620 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=140 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=136 first_ms=161 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=44
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=330 loop_longest_pause_ms=20 requests=9 kib=18432 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=260 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=434 first_ms=477 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1340 loop_longest_pause_ms=10 requests=51 kib=3264 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=1970 loop_longest_pause_ms=20 requests=85 kib=5440 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=215 first_ms=254 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=540 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=550 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=311 first_ms=312 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=520 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=310 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=138 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2560 first_ms=3077 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31550 loop_longest_pause_ms=2530 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48790 loop_longest_pause_ms=990 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21210 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=538 first_ms=604 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1564
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2380 loop_longest_pause_ms=70 requests=51 kib=3264 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=3860 loop_longest_pause_ms=280 requests=97 kib=6208 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1290 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=227 first_ms=304 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=860 loop_longest_pause_ms=50 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=820 loop_longest_pause_ms=40 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=329 first_ms=420 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=640 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=148 first_ms=151 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=141 first_ms=160 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=32
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=310 loop_longest_pause_ms=30 requests=9 kib=18432 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=230 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=776 first_ms=819 requests_ready=31 kib_ready=1000 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4490 loop_longest_pause_ms=20 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22900 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=218 first_ms=257 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=550 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=560 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=311 first_ms=312 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=510 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=300 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=145 first_ms=148 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2582 first_ms=3080 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31490 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48750 loop_longest_pause_ms=990 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21190 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=526 first_ms=593 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1564
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2350 loop_longest_pause_ms=70 requests=51 kib=3264 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=3850 loop_longest_pause_ms=280 requests=97 kib=6208 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1290 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=220 first_ms=298 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=850 loop_longest_pause_ms=40 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=820 loop_longest_pause_ms=40 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=320 first_ms=411 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=620 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=270 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=140 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=138 first_ms=162 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=40
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=330 loop_longest_pause_ms=30 requests=9 kib=18432 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=260 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=754 first_ms=798 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4500 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22890 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=432 first_ms=476 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1300 loop_longest_pause_ms=10 requests=51 kib=3264 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=1950 loop_longest_pause_ms=10 requests=85 kib=5440 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=776 (754..805) | first_command_ms=819 (798..847) | requests_to_ready=30 (30..31) | kib_to_ready=996 (996..1000) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=150 (140..150) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4490 (4440..4500) | loop_longest_pause_ms=20 (10..20) | requests=211 (210..211) | kib=2784 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22890 (22840..22900) | loop_longest_pause_ms=20 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=680 (680..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=432 (431..434) | first_command_ms=476 (474..477) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1300 (1300..1340) | loop_longest_pause_ms=10 (10..10) | requests=51 (51..51) | kib=3264 (3264..3264) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=1950 (1940..1970) | loop_longest_pause_ms=10 (10..20) | requests=85 (85..85) | kib=5440 (5440..5440) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=216 (215..218) | first_command_ms=255 (254..257) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=540 (530..550) | loop_longest_pause_ms=10 (10..10) | requests=8 (8..8) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=560 (550..590) | loop_longest_pause_ms=10 (10..10) | requests=10 (10..10) | kib=20480 (20480..20480) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..60) | loop_longest_pause_ms=10 (10..10) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=311 (310..311) | first_command_ms=312 (312..312) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=520 (510..520) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=300 (260..310) | loop_longest_pause_ms=20 (10..20) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=30 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=143 (138..145) | first_command_ms=145 (139..148) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=260 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (180..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2568 (2560..2582) | first_command_ms=3077 (3065..3080) | requests_to_ready=119 (118..119) | kib_to_ready=476 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11244..11248)
root=mapped fetch=4K      work=exec  | wait_ms=900 (880..910) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31510 (31490..31550) | loop_longest_pause_ms=2530 (2520..2530) | requests=831 (831..832) | kib=3324 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48790 (48750..48950) | loop_longest_pause_ms=990 (990..990) | requests=1273 (1271..1273) | kib=5092 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21210 (21190..21260) | loop_longest_pause_ms=340 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=530 (526..538) | first_command_ms=596 (593..604) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1564 (1564..1564)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2350 (2350..2380) | loop_longest_pause_ms=70 (70..70) | requests=51 (51..51) | kib=3264 (3264..3264) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=3850 (3820..3860) | loop_longest_pause_ms=280 (280..280) | requests=97 (97..97) | kib=6208 (6208..6208) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1290 (1280..1290) | loop_longest_pause_ms=30 (30..30) | requests=31 (31..31) | kib=1984 (1984..1984) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=220 (220..227) | first_command_ms=298 (298..304) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=860 (850..860) | loop_longest_pause_ms=50 (40..50) | requests=8 (8..8) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=820 (820..820) | loop_longest_pause_ms=40 (40..40) | requests=10 (10..10) | kib=20480 (20480..20480) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=320 (320..329) | first_command_ms=411 (411..420) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=620 (620..640) | loop_longest_pause_ms=90 (90..90) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=260 (260..270) | loop_longest_pause_ms=90 (90..90) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=140 (140..148) | first_command_ms=142 (142..151) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=270 (260..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=138 (136..141) | first_command_ms=161 (160..162) | requests_to_ready=4 (4..4) | kib_to_ready=8192 (8192..8192) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=40 (32..44)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=2 (1..2) | kib=4096 (2048..4096) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=330 (310..330) | loop_longest_pause_ms=30 (20..30) | requests=9 (9..9) | kib=18432 (18432..18432) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=260 (230..260) | loop_longest_pause_ms=30 (30..30) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== invocation 2 mbit=unset 2026-12-02T11:42:39Z load 4.91 7.62 7.87
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=758 first_ms=803 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22830 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=424 first_ms=467 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2130 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=180 first_ms=202 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=380 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=410 loop_longest_pause_ms=20 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=176 first_ms=179 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=132 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2556 first_ms=3072 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31420 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48850 loop_longest_pause_ms=990 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21180 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=521 first_ms=586 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2230 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4270 loop_longest_pause_ms=270 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=187 first_ms=231 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=520 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=185 first_ms=209 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=139 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=139 first_ms=142 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=418 first_ms=460 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1270 loop_longest_pause_ms=20 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2170 loop_longest_pause_ms=20 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=185 first_ms=207 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=380 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=390 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=174 first_ms=175 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=132 first_ms=134 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2582 first_ms=3077 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=890 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=1 work=meta wait_ms=31470 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48840 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21190 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=521 first_ms=586 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1616
run root=mapped fetch=64K trial=1 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2220 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4300 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=190 first_ms=233 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=520 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=192 first_ms=216 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=360 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=143 first_ms=146 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=151 first_ms=154 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=760 first_ms=802 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4420 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22850 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=186 first_ms=208 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=390 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=390 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=177 first_ms=179 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=133 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2558 first_ms=3074 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=90 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31430 loop_longest_pause_ms=2530 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48960 loop_longest_pause_ms=980 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21160 loop_longest_pause_ms=500 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=518 first_ms=583 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1616
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2220 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4280 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=190 first_ms=235 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=530 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=520 loop_longest_pause_ms=20 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=193 first_ms=217 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=360 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=151 first_ms=153 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=150 first_ms=154 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=748 first_ms=793 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4420 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22900 loop_longest_pause_ms=70 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=442 first_ms=486 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1270 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2160 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=758 (748..760) | first_command_ms=802 (793..803) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4420 (4420..4470) | loop_longest_pause_ms=20 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22850 (22830..22900) | loop_longest_pause_ms=20 (20..70) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..670) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=424 (418..442) | first_command_ms=467 (460..486) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1270 (1230..1270) | loop_longest_pause_ms=10 (10..20) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2160 (2130..2170) | loop_longest_pause_ms=10 (10..20) | requests=97 (97..97) | kib=6208 (6208..6208) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=185 (180..186) | first_command_ms=207 (202..208) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=380 (380..390) | loop_longest_pause_ms=10 (10..10) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=390 (390..410) | loop_longest_pause_ms=10 (10..20) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=176 (174..177) | first_command_ms=179 (175..179) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=290 (280..300) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=230 (230..230) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=132 (132..133) | first_command_ms=135 (134..135) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=250 (250..250) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (180..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2558 (2556..2582) | first_command_ms=3074 (3072..3077) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11248..11248)
root=mapped fetch=4K      work=exec  | wait_ms=900 (890..910) | loop_longest_pause_ms=80 (80..90) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31430 (31420..31470) | loop_longest_pause_ms=2520 (2520..2530) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48850 (48840..48960) | loop_longest_pause_ms=980 (980..990) | requests=1272 (1272..1273) | kib=5088 (5088..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21180 (21160..21190) | loop_longest_pause_ms=490 (330..500) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=521 (518..521) | first_command_ms=586 (583..586) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1616 (1612..1616)
root=mapped fetch=64K     work=exec  | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2220 (2220..2230) | loop_longest_pause_ms=70 (70..70) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4280 (4270..4300) | loop_longest_pause_ms=280 (270..280) | requests=109 (109..109) | kib=6976 (6976..6976) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1310 (1310..1310) | loop_longest_pause_ms=50 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=190 (187..190) | first_command_ms=233 (231..235) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=520 (520..530) | loop_longest_pause_ms=30 (30..30) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=530 (520..530) | loop_longest_pause_ms=30 (20..30) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=192 (185..193) | first_command_ms=216 (209..217) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=360 (350..360) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=130 (130..130) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=143 (139..151) | first_command_ms=146 (142..153) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=280 (260..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=150 (139..151) | first_command_ms=154 (142..154) | requests_to_ready=7 (7..7) | kib_to_ready=14336 (14336..14336) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=280 (260..280) | loop_longest_pause_ms=10 (10..10) | requests=10 (10..11) | kib=20480 (20480..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== invocation 2 mbit=1000 2026-12-02T11:50:28Z load 7.11 7.52 7.70
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=1000 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=777 first_ms=819 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4480 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22830 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=439 first_ms=482 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1250 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2070 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=216 first_ms=255 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=470 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=610 loop_longest_pause_ms=20 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=110 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=316 first_ms=318 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=350 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=135 first_ms=136 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2571 first_ms=3067 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=930 loop_longest_pause_ms=90 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31410 loop_longest_pause_ms=2510 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48730 loop_longest_pause_ms=990 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21190 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=526 first_ms=591 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1592
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2220 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4070 loop_longest_pause_ms=280 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1340 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=216 first_ms=293 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=710 loop_longest_pause_ms=40 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=900 loop_longest_pause_ms=40 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=318 first_ms=410 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=610 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=138 first_ms=140 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=140 first_ms=161 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=36
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=270 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=428 first_ms=472 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1270 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2080 loop_longest_pause_ms=20 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=219 first_ms=258 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=590 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=316 first_ms=318 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=450 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=390 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=145 first_ms=147 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2550 first_ms=3068 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31340 loop_longest_pause_ms=2530 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48600 loop_longest_pause_ms=970 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21120 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=526 first_ms=592 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1596
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2210 loop_longest_pause_ms=60 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4080 loop_longest_pause_ms=280 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1320 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=220 first_ms=297 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=700 loop_longest_pause_ms=40 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=910 loop_longest_pause_ms=50 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=317 first_ms=407 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=610 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=141 first_ms=143 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=137 first_ms=162 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=28
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=270 loop_longest_pause_ms=30 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=751 first_ms=794 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4420 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=213 first_ms=252 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=580 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=311 first_ms=313 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=380 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=132 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2556 first_ms=3072 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31390 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48700 loop_longest_pause_ms=990 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21100 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=527 first_ms=594 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1596
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2210 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4060 loop_longest_pause_ms=280 requests=103 kib=6592 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1320 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=216 first_ms=293 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=700 loop_longest_pause_ms=40 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=930 loop_longest_pause_ms=40 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=319 first_ms=409 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=620 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=143 first_ms=146 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=129 first_ms=159 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=24
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=270 loop_longest_pause_ms=40 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=738 first_ms=781 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4420 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22830 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=435 first_ms=478 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1220 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2070 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=751 (738..777) | first_command_ms=794 (781..819) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4420 (4420..4480) | loop_longest_pause_ms=10 (10..10) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22830 (22830..22840) | loop_longest_pause_ms=20 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=670 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=435 (428..439) | first_command_ms=478 (472..482) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1250 (1220..1270) | loop_longest_pause_ms=10 (10..10) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2070 (2070..2080) | loop_longest_pause_ms=10 (10..20) | requests=91 (91..91) | kib=5824 (5824..5824) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=216 (213..219) | first_command_ms=255 (252..258) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..50) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=480 (470..480) | loop_longest_pause_ms=10 (10..10) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=590 (580..610) | loop_longest_pause_ms=10 (10..20) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=100 (90..110) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=316 (311..316) | first_command_ms=318 (313..318) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=430 (420..450) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=380 (350..390) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=30 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=135 (132..145) | first_command_ms=136 (135..147) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=260 (250..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=190 (170..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2556 (2550..2571) | first_command_ms=3068 (3067..3072) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11244..11248)
root=mapped fetch=4K      work=exec  | wait_ms=910 (900..930) | loop_longest_pause_ms=80 (80..90) | requests=43 (43..43) | kib=172 (172..172) | async_ready=39 (39..39)
root=mapped fetch=4K      work=meta  | wait_ms=31390 (31340..31410) | loop_longest_pause_ms=2520 (2510..2530) | requests=831 (831..832) | kib=3324 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48700 (48600..48730) | loop_longest_pause_ms=990 (970..990) | requests=1273 (1271..1273) | kib=5092 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21120 (21100..21190) | loop_longest_pause_ms=340 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=526 (526..527) | first_command_ms=592 (591..594) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1596 (1592..1596)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2210 (2210..2220) | loop_longest_pause_ms=70 (60..70) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4070 (4060..4080) | loop_longest_pause_ms=280 (280..280) | requests=103 (103..103) | kib=6592 (6592..6592) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1320 (1320..1340) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=216 (216..220) | first_command_ms=293 (293..297) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=700 (700..710) | loop_longest_pause_ms=40 (40..40) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=910 (900..930) | loop_longest_pause_ms=40 (40..50) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=90 (90..90) | loop_longest_pause_ms=40 (40..40) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=318 (317..319) | first_command_ms=409 (407..410) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=610 (610..620) | loop_longest_pause_ms=100 (100..100) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=260 (260..260) | loop_longest_pause_ms=90 (90..90) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=141 (138..143) | first_command_ms=143 (140..146) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=260 (260..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=137 (129..140) | first_command_ms=161 (159..162) | requests_to_ready=4 (4..4) | kib_to_ready=8192 (8192..8192) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=28 (24..36)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=260 (260..260) | loop_longest_pause_ms=10 (10..10) | requests=7 (7..7) | kib=14336 (14336..14336) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=270 (270..270) | loop_longest_pause_ms=30 (30..40) | requests=8 (7..8) | kib=16384 (14336..16384) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (20..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
2026-12-02T11:58:24Z
=== tmpfs invocation 1 mbit=1000 2026-12-02T11:58:41Z load 3.56 6.51 7.55
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=1000 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=749 first_ms=792 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4400 loop_longest_pause_ms=10 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22850 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=422 first_ms=465 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1200 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2220 loop_longest_pause_ms=10 requests=99 kib=6336 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=203 first_ms=243 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=360 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=710 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=296 first_ms=298 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=370 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=127 first_ms=130 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2554 first_ms=3069 requests_ready=118 kib_ready=472 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=0 work=meta wait_ms=31370 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48700 loop_longest_pause_ms=970 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21170 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=523 first_ms=588 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2150 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4400 loop_longest_pause_ms=280 requests=111 kib=7104 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1320 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=220 first_ms=298 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=480 loop_longest_pause_ms=40 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=1150 loop_longest_pause_ms=40 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=317 first_ms=408 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=610 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=139 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=131 first_ms=161 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=36
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=290 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=420 first_ms=464 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2230 loop_longest_pause_ms=10 requests=99 kib=6336 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=205 first_ms=243 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=710 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=306 first_ms=308 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=360 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=128 first_ms=130 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=210 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2573 first_ms=3068 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31390 loop_longest_pause_ms=2510 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48780 loop_longest_pause_ms=990 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21150 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=532 first_ms=598 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2150 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4410 loop_longest_pause_ms=280 requests=111 kib=7104 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1340 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=222 first_ms=300 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=490 loop_longest_pause_ms=40 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=1120 loop_longest_pause_ms=40 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=321 first_ms=412 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=610 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=139 first_ms=141 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=130 first_ms=160 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=36
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=280 loop_longest_pause_ms=20 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=741 first_ms=784 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22870 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=214 first_ms=253 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=380 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=690 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=313 first_ms=315 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=370 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=131 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2543 first_ms=3059 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31370 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48730 loop_longest_pause_ms=990 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21140 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=524 first_ms=590 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2120 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4410 loop_longest_pause_ms=280 requests=111 kib=7104 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1340 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=220 first_ms=297 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=470 loop_longest_pause_ms=40 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=1110 loop_longest_pause_ms=40 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=317 first_ms=407 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=600 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=133 first_ms=137 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=130 first_ms=161 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=32
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=240 loop_longest_pause_ms=20 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=746 first_ms=789 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4510 loop_longest_pause_ms=30 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22800 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=436 first_ms=479 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2230 loop_longest_pause_ms=10 requests=99 kib=6336 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=746 (741..749) | first_command_ms=789 (784..792) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..150) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4470 (4400..4510) | loop_longest_pause_ms=20 (10..30) | requests=211 (210..211) | kib=2784 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22850 (22800..22870) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=422 (420..436) | first_command_ms=465 (464..479) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1200 (1190..1230) | loop_longest_pause_ms=10 (10..10) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2230 (2220..2230) | loop_longest_pause_ms=10 (10..10) | requests=99 (99..99) | kib=6336 (6336..6336) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=670 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=205 (203..214) | first_command_ms=243 (243..253) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=370 (360..380) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=710 (690..710) | loop_longest_pause_ms=10 (10..10) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=100 (90..100) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=306 (296..313) | first_command_ms=308 (298..315) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=430 (420..430) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=370 (360..370) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=128 (127..131) | first_command_ms=130 (130..133) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=250 (250..250) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (180..210) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2554 (2543..2573) | first_command_ms=3068 (3059..3069) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11244..11248)
root=mapped fetch=4K      work=exec  | wait_ms=910 (910..910) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31370 (31370..31390) | loop_longest_pause_ms=2520 (2510..2520) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48730 (48700..48780) | loop_longest_pause_ms=990 (970..990) | requests=1272 (1271..1273) | kib=5088 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21150 (21140..21170) | loop_longest_pause_ms=330 (330..340) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=524 (523..532) | first_command_ms=590 (588..598) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1608 (1608..1608)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2150 (2120..2150) | loop_longest_pause_ms=70 (70..70) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4410 (4400..4410) | loop_longest_pause_ms=280 (280..280) | requests=111 (111..111) | kib=7104 (7104..7104) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1340 (1320..1340) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=220 (220..222) | first_command_ms=298 (297..300) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=480 (470..490) | loop_longest_pause_ms=40 (40..40) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=1120 (1110..1150) | loop_longest_pause_ms=40 (40..40) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=90 (90..90) | loop_longest_pause_ms=40 (40..40) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=317 (317..321) | first_command_ms=408 (407..412) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=610 (600..610) | loop_longest_pause_ms=100 (90..100) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=260 (260..260) | loop_longest_pause_ms=90 (90..90) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=139 (133..139) | first_command_ms=141 (137..142) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=250 (250..250) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=90 (90..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=130 (130..131) | first_command_ms=161 (160..161) | requests_to_ready=4 (4..4) | kib_to_ready=8192 (8192..8192) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=36 (32..36)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=1 (1..2) | kib=2048 (2048..4096) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=250 (250..250) | loop_longest_pause_ms=10 (10..10) | requests=7 (7..8) | kib=14336 (14336..16384) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=280 (240..290) | loop_longest_pause_ms=20 (20..30) | requests=8 (7..8) | kib=16384 (14336..16384) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== tmpfs invocation 1 mbit=unset 2026-12-02T12:06:46Z load 6.78 7.13 7.41
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=746 first_ms=788 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=439 first_ms=481 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2170 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=180 first_ms=203 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=340 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=460 loop_longest_pause_ms=20 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=190 first_ms=191 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=210 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=150 first_ms=152 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2583 first_ms=3074 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=890 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=0 work=meta wait_ms=31400 loop_longest_pause_ms=2530 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48760 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21120 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=519 first_ms=584 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2100 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4300 loop_longest_pause_ms=260 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1310 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=188 first_ms=232 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=380 loop_longest_pause_ms=30 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=650 loop_longest_pause_ms=30 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=50 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=180 first_ms=203 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=320 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=120 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=134 first_ms=137 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=131 first_ms=134 requests_ready=6 kib_ready=12288 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=408 first_ms=451 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2160 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=172 first_ms=195 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=450 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=167 first_ms=169 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=126 first_ms=127 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2574 first_ms=3070 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31390 loop_longest_pause_ms=2510 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48720 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=520 first_ms=584 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2110 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4300 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1300 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=189 first_ms=234 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=380 loop_longest_pause_ms=30 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=660 loop_longest_pause_ms=30 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=180 first_ms=203 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=137 first_ms=140 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=136 first_ms=139 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=733 first_ms=775 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=6 kib=180 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4450 loop_longest_pause_ms=10 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22800 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=180 first_ms=203 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=440 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=176 first_ms=178 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=134 first_ms=136 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2547 first_ms=3062 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31330 loop_longest_pause_ms=2500 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48680 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21120 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=514 first_ms=580 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2100 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4300 loop_longest_pause_ms=260 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=183 first_ms=226 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=390 loop_longest_pause_ms=20 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=650 loop_longest_pause_ms=30 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=179 first_ms=203 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=134 first_ms=136 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=131 first_ms=134 requests_ready=6 kib_ready=12288 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=240 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=733 first_ms=777 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4450 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22790 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=423 first_ms=467 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1220 loop_longest_pause_ms=20 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=733 (733..746) | first_command_ms=777 (775..788) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..150) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..6) | kib=176 (176..180) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4450 (4450..4470) | loop_longest_pause_ms=10 (10..20) | requests=211 (210..211) | kib=2784 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22800 (22790..22840) | loop_longest_pause_ms=10 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=423 (408..439) | first_command_ms=467 (451..481) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1210 (1190..1220) | loop_longest_pause_ms=10 (10..20) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2160 (2140..2170) | loop_longest_pause_ms=10 (10..10) | requests=98 (98..98) | kib=6272 (6272..6272) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=660 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=180 (172..180) | first_command_ms=203 (195..203) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=310 (310..340) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=450 (440..460) | loop_longest_pause_ms=10 (10..20) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=176 (167..190) | first_command_ms=178 (169..191) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=300 (280..320) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=220 (210..230) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=134 (126..150) | first_command_ms=136 (127..152) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=250 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=190 (180..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2574 (2547..2583) | first_command_ms=3070 (3062..3074) | requests_to_ready=119 (118..119) | kib_to_ready=476 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11244..11248)
root=mapped fetch=4K      work=exec  | wait_ms=910 (890..910) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31390 (31330..31400) | loop_longest_pause_ms=2510 (2500..2530) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48720 (48680..48760) | loop_longest_pause_ms=980 (980..980) | requests=1272 (1272..1272) | kib=5088 (5088..5088) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21120 (21110..21120) | loop_longest_pause_ms=330 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=519 (514..520) | first_command_ms=584 (580..584) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1608 (1608..1608)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2100 (2100..2110) | loop_longest_pause_ms=70 (70..70) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4300 (4300..4300) | loop_longest_pause_ms=260 (260..270) | requests=110 (110..110) | kib=7040 (7040..7040) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1310 (1300..1310) | loop_longest_pause_ms=50 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=188 (183..189) | first_command_ms=232 (226..234) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=380 (380..390) | loop_longest_pause_ms=30 (20..30) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=650 (650..660) | loop_longest_pause_ms=30 (30..30) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=60 (50..60) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=180 (179..180) | first_command_ms=203 (203..203) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=340 (320..340) | loop_longest_pause_ms=30 (30..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=130 (120..130) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=134 (134..137) | first_command_ms=137 (136..140) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=260 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=131 (131..136) | first_command_ms=134 (134..139) | requests_to_ready=6 (6..7) | kib_to_ready=12288 (12288..14336) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=250 (240..250) | loop_longest_pause_ms=10 (10..10) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
```

</details>

<details><summary>the second run: 4 invocations, 660 `run` lines and their summaries</summary>

```text
=== volume invocation 1 mbit=unset 2026-12-02T12:28:36Z load 3.99 4.91 6.35
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=755 first_ms=797 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4450 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22830 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=417 first_ms=459 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1220 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=181 first_ms=203 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=380 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=390 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=170 first_ms=174 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=210 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=130 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2567 first_ms=3061 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31300 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48700 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21110 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=514 first_ms=578 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2210 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4260 loop_longest_pause_ms=270 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=181 first_ms=224 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=500 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=50 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=178 first_ms=202 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=120 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=133 first_ms=137 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=134 first_ms=137 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=417 first_ms=459 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1220 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2120 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=182 first_ms=204 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=400 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=420 loop_longest_pause_ms=20 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=200 first_ms=201 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=210 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=150 first_ms=152 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2585 first_ms=3081 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=890 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=1 work=meta wait_ms=31350 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48860 loop_longest_pause_ms=990 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21100 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=515 first_ms=579 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2230 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4280 loop_longest_pause_ms=280 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1320 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=188 first_ms=233 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=510 loop_longest_pause_ms=20 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=50 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=185 first_ms=208 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=136 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=131 first_ms=134 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=745 first_ms=788 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4400 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22830 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=178 first_ms=200 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=6 kib=12288 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=420 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=171 first_ms=173 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=130 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2570 first_ms=3067 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=930 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31410 loop_longest_pause_ms=2510 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48730 loop_longest_pause_ms=970 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21120 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=512 first_ms=576 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1616
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2210 loop_longest_pause_ms=60 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4260 loop_longest_pause_ms=270 requests=109 kib=6976 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=187 first_ms=231 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=500 loop_longest_pause_ms=30 requests=6 kib=12288 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=530 loop_longest_pause_ms=30 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=183 first_ms=206 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=30 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=138 first_ms=141 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=134 first_ms=136 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=754 first_ms=797 requests_ready=31 kib_ready=1000 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4430 loop_longest_pause_ms=20 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22820 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=422 first_ms=465 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=97 kib=6208 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=754 (745..755) | first_command_ms=797 (788..797) | requests_to_ready=30 (30..31) | kib_to_ready=996 (996..1000) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4430 (4400..4450) | loop_longest_pause_ms=20 (10..20) | requests=211 (210..211) | kib=2784 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22830 (22820..22830) | loop_longest_pause_ms=10 (10..10) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=417 (417..422) | first_command_ms=459 (459..465) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1220 (1210..1220) | loop_longest_pause_ms=10 (10..10) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2140 (2120..2140) | loop_longest_pause_ms=10 (10..10) | requests=97 (97..97) | kib=6208 (6208..6208) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=650 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=181 (178..182) | first_command_ms=203 (200..204) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..50) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=380 (370..400) | loop_longest_pause_ms=10 (10..10) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=420 (390..420) | loop_longest_pause_ms=10 (10..20) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=171 (170..200) | first_command_ms=174 (173..201) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=290 (280..320) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=210 (210..220) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=30 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=130 (130..150) | first_command_ms=133 (133..152) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=260 (250..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (180..190) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2570 (2567..2585) | first_command_ms=3067 (3061..3081) | requests_to_ready=119 (119..119) | kib_to_ready=476 (476..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11244)
root=mapped fetch=4K      work=exec  | wait_ms=900 (890..930) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31350 (31300..31410) | loop_longest_pause_ms=2520 (2510..2520) | requests=831 (831..831) | kib=3324 (3324..3324) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48730 (48700..48860) | loop_longest_pause_ms=980 (970..990) | requests=1271 (1271..1272) | kib=5084 (5084..5088) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21110 (21100..21120) | loop_longest_pause_ms=330 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=514 (512..515) | first_command_ms=578 (576..579) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1612 (1612..1616)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2210 (2210..2230) | loop_longest_pause_ms=70 (60..70) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4260 (4260..4280) | loop_longest_pause_ms=270 (270..280) | requests=109 (109..109) | kib=6976 (6976..6976) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1310 (1310..1320) | loop_longest_pause_ms=40 (40..40) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=187 (181..188) | first_command_ms=231 (224..233) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=500 (500..510) | loop_longest_pause_ms=30 (20..30) | requests=6 (6..6) | kib=12288 (12288..12288) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=530 (530..530) | loop_longest_pause_ms=30 (30..30) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=50 (50..60) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=183 (178..185) | first_command_ms=206 (202..208) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=350 (340..350) | loop_longest_pause_ms=30 (30..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=130 (120..130) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=136 (133..138) | first_command_ms=139 (137..141) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=260 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=134 (131..134) | first_command_ms=136 (134..137) | requests_to_ready=7 (7..7) | kib_to_ready=14336 (14336..14336) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=250 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== tmpfs invocation 1 mbit=unset 2026-12-02T12:36:24Z load 6.56 6.52 6.59
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=748 first_ms=792 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4460 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22830 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=430 first_ms=472 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2150 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=190 first_ms=212 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=4 kib=8192 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=450 loop_longest_pause_ms=10 requests=13 kib=26624 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=190 first_ms=193 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=145 first_ms=147 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2591 first_ms=3086 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=0 work=meta wait_ms=31440 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48790 loop_longest_pause_ms=990 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21140 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=521 first_ms=585 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2150 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4340 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1330 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=187 first_ms=231 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=420 loop_longest_pause_ms=30 requests=4 kib=8192 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=610 loop_longest_pause_ms=30 requests=13 kib=26624 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=50 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=186 first_ms=210 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=120 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=136 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=139 first_ms=142 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=417 first_ms=460 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2170 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=177 first_ms=199 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=340 loop_longest_pause_ms=10 requests=4 kib=8192 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=450 loop_longest_pause_ms=10 requests=13 kib=26624 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=178 first_ms=180 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=137 first_ms=138 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2591 first_ms=3089 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31470 loop_longest_pause_ms=2530 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48770 loop_longest_pause_ms=980 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21130 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=521 first_ms=585 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2140 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4300 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=194 first_ms=238 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=450 loop_longest_pause_ms=30 requests=4 kib=8192 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=620 loop_longest_pause_ms=30 requests=13 kib=26624 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=70 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=194 first_ms=217 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=120 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=138 first_ms=141 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=144 first_ms=147 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=746 first_ms=788 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4420 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22800 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=180 first_ms=202 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=330 loop_longest_pause_ms=10 requests=4 kib=8192 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=440 loop_longest_pause_ms=10 requests=13 kib=26624 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=178 first_ms=179 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=210 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=133 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2582 first_ms=3078 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=2 work=meta wait_ms=31400 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48780 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21170 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=524 first_ms=588 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2150 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4310 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1330 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=191 first_ms=235 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=440 loop_longest_pause_ms=30 requests=4 kib=8192 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=610 loop_longest_pause_ms=30 requests=13 kib=26624 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=193 first_ms=216 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=360 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=151 first_ms=154 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=145 first_ms=147 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=747 first_ms=789 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4420 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22820 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=427 first_ms=469 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2170 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=747 (746..748) | first_command_ms=789 (788..792) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4420 (4420..4460) | loop_longest_pause_ms=10 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22820 (22800..22830) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=670 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=427 (417..430) | first_command_ms=469 (460..472) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1190 (1190..1230) | loop_longest_pause_ms=10 (10..10) | requests=47 (47..47) | kib=3008 (3008..3008) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2170 (2150..2170) | loop_longest_pause_ms=10 (10..10) | requests=98 (98..98) | kib=6272 (6272..6272) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=650 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=180 (177..190) | first_command_ms=202 (199..212) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=340 (330..350) | loop_longest_pause_ms=10 (10..10) | requests=4 (4..4) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=450 (440..450) | loop_longest_pause_ms=10 (10..10) | requests=13 (13..13) | kib=26624 (26624..26624) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=178 (178..190) | first_command_ms=180 (179..193) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=300 (300..310) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=220 (210..220) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=137 (133..145) | first_command_ms=138 (135..147) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=260 (250..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (170..200) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2591 (2582..2591) | first_command_ms=3086 (3078..3089) | requests_to_ready=119 (119..119) | kib_to_ready=476 (476..476) | async_ready_at_first_command=91 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11244..11248)
root=mapped fetch=4K      work=exec  | wait_ms=900 (880..920) | loop_longest_pause_ms=80 (80..80) | requests=42 (42..43) | kib=168 (168..172) | async_ready=38 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31440 (31400..31470) | loop_longest_pause_ms=2520 (2520..2530) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48780 (48770..48790) | loop_longest_pause_ms=980 (980..990) | requests=1272 (1271..1273) | kib=5088 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21140 (21130..21170) | loop_longest_pause_ms=340 (330..340) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=521 (521..524) | first_command_ms=585 (585..588) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1612 (1612..1612)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2150 (2140..2150) | loop_longest_pause_ms=70 (70..70) | requests=47 (47..47) | kib=3008 (3008..3008) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4310 (4300..4340) | loop_longest_pause_ms=280 (270..280) | requests=110 (110..110) | kib=7040 (7040..7040) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1330 (1310..1330) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=191 (187..194) | first_command_ms=235 (231..238) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=440 (420..450) | loop_longest_pause_ms=30 (30..30) | requests=4 (4..4) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=610 (610..620) | loop_longest_pause_ms=30 (30..30) | requests=13 (13..13) | kib=26624 (26624..26624) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=60 (50..70) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=193 (186..194) | first_command_ms=216 (210..217) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=350 (340..360) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=120 (120..130) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=138 (136..151) | first_command_ms=141 (139..154) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=260 (260..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=144 (139..145) | first_command_ms=147 (142..147) | requests_to_ready=7 (7..7) | kib_to_ready=14336 (14336..14336) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=3 (2..3) | kib=6144 (4096..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=270 (260..270) | loop_longest_pause_ms=10 (10..10) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== volume invocation 2 mbit=unset 2026-12-02T12:44:13Z load 12.26 10.96 9.07
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=765 first_ms=808 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=425 first_ms=467 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1220 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=183 first_ms=205 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=360 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=177 first_ms=178 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=240 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=138 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2555 first_ms=3070 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31340 loop_longest_pause_ms=2530 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48810 loop_longest_pause_ms=1000 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21150 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=524 first_ms=589 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1616
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2190 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4320 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=190 first_ms=234 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=470 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=50 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=184 first_ms=208 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=360 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=141 first_ms=144 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=136 first_ms=139 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=414 first_ms=457 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=177 first_ms=199 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=360 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=177 first_ms=178 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=240 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=138 first_ms=140 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2549 first_ms=3062 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31440 loop_longest_pause_ms=2510 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48810 loop_longest_pause_ms=960 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21160 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=511 first_ms=577 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=1 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2190 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4330 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=192 first_ms=237 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=480 loop_longest_pause_ms=30 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=193 first_ms=216 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=135 first_ms=138 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=137 first_ms=139 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=744 first_ms=787 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4410 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22820 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=186 first_ms=209 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=360 loop_longest_pause_ms=10 requests=5 kib=10240 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=410 loop_longest_pause_ms=10 requests=12 kib=24576 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=182 first_ms=184 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=146 first_ms=148 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2559 first_ms=3073 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=920 loop_longest_pause_ms=90 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31420 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48840 loop_longest_pause_ms=990 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21220 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=525 first_ms=589 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1612
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2190 loop_longest_pause_ms=70 requests=48 kib=3072 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4310 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=193 first_ms=237 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=490 loop_longest_pause_ms=20 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=570 loop_longest_pause_ms=30 requests=12 kib=24576 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=30 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=192 first_ms=216 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=360 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=161 first_ms=163 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=145 first_ms=148 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=747 first_ms=789 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4410 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22890 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=423 first_ms=465 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1200 loop_longest_pause_ms=10 requests=48 kib=3072 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2170 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=747 (744..765) | first_command_ms=789 (787..808) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4410 (4410..4470) | loop_longest_pause_ms=10 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22840 (22820..22890) | loop_longest_pause_ms=10 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..670) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=423 (414..425) | first_command_ms=465 (457..467) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1210 (1200..1220) | loop_longest_pause_ms=10 (10..10) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2140 (2140..2170) | loop_longest_pause_ms=10 (10..10) | requests=98 (98..98) | kib=6272 (6272..6272) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=660 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=183 (177..186) | first_command_ms=205 (199..209) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=360 (360..360) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=410 (410..410) | loop_longest_pause_ms=10 (10..10) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..60) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=177 (177..182) | first_command_ms=178 (178..184) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=300 (300..310) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=240 (220..240) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=138 (138..146) | first_command_ms=140 (139..148) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=260 (260..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (170..190) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2555 (2549..2559) | first_command_ms=3070 (3062..3073) | requests_to_ready=118 (118..118) | kib_to_ready=472 (472..472) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11248)
root=mapped fetch=4K      work=exec  | wait_ms=910 (880..920) | loop_longest_pause_ms=80 (80..90) | requests=43 (43..43) | kib=172 (172..172) | async_ready=39 (39..39)
root=mapped fetch=4K      work=meta  | wait_ms=31420 (31340..31440) | loop_longest_pause_ms=2520 (2510..2530) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48810 (48810..48840) | loop_longest_pause_ms=990 (960..1000) | requests=1271 (1271..1273) | kib=5084 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21160 (21150..21220) | loop_longest_pause_ms=330 (330..340) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=524 (511..525) | first_command_ms=589 (577..589) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1612 (1612..1616)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2190 (2190..2190) | loop_longest_pause_ms=70 (70..70) | requests=48 (48..48) | kib=3072 (3072..3072) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4320 (4310..4330) | loop_longest_pause_ms=270 (270..270) | requests=110 (110..110) | kib=7040 (7040..7040) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1310 (1310..1310) | loop_longest_pause_ms=40 (40..40) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=192 (190..193) | first_command_ms=237 (234..237) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=480 (470..490) | loop_longest_pause_ms=30 (20..30) | requests=5 (5..5) | kib=10240 (10240..10240) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=570 (570..570) | loop_longest_pause_ms=30 (30..30) | requests=12 (12..12) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=60 (50..70) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=192 (184..193) | first_command_ms=216 (208..216) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=360 (340..360) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=130 (130..130) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=141 (135..161) | first_command_ms=144 (138..163) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=260 (260..290) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=90 (90..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=137 (136..145) | first_command_ms=139 (139..148) | requests_to_ready=7 (7..7) | kib_to_ready=14336 (14336..14336) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=2Mahead work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=3 (2..3) | kib=6144 (4096..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=260 (260..270) | loop_longest_pause_ms=10 (10..10) | requests=11 (11..11) | kib=22528 (22528..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
=== tmpfs invocation 2 mbit=unset 2026-12-02T12:52:02Z load 9.37 9.00 8.73
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=763 first_ms=806 requests_ready=31 kib_ready=1000 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4440 loop_longest_pause_ms=10 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22840 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=426 first_ms=468 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1160 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2140 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=176 first_ms=199 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=450 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=175 first_ms=178 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=210 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=130 first_ms=132 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=210 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2561 first_ms=3078 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11240
run root=mapped fetch=4K trial=0 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31450 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48760 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21180 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=517 first_ms=581 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=0 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2100 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4310 loop_longest_pause_ms=250 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1320 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=187 first_ms=232 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=380 loop_longest_pause_ms=30 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=650 loop_longest_pause_ms=30 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=50 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=186 first_ms=209 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=130 loop_longest_pause_ms=30 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=141 first_ms=145 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=140 first_ms=143 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=416 first_ms=458 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2200 loop_longest_pause_ms=20 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=172 first_ms=195 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=460 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=175 first_ms=176 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=240 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=132 first_ms=135 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=200 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2563 first_ms=3081 requests_ready=118 kib_ready=472 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=1 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=1 work=meta wait_ms=31410 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48780 loop_longest_pause_ms=990 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=518 first_ms=583 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2100 loop_longest_pause_ms=60 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4310 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1310 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=196 first_ms=240 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=390 loop_longest_pause_ms=30 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=660 loop_longest_pause_ms=30 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=70 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=190 first_ms=214 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=340 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=153 first_ms=155 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=135 first_ms=138 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=737 first_ms=780 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=160 loop_longest_pause_ms=10 requests=6 kib=180 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4390 loop_longest_pause_ms=10 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22830 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=179 first_ms=200 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=470 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=176 first_ms=177 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=131 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2587 first_ms=3082 requests_ready=120 kib_ready=480 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=2 work=meta wait_ms=31500 loop_longest_pause_ms=2530 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48770 loop_longest_pause_ms=980 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21130 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=520 first_ms=585 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2100 loop_longest_pause_ms=60 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4320 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1310 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=196 first_ms=241 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=390 loop_longest_pause_ms=30 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=650 loop_longest_pause_ms=30 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=189 first_ms=213 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=130 loop_longest_pause_ms=20 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=141 first_ms=145 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=139 first_ms=142 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=4 kib=8192 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=742 first_ms=786 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4460 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22860 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=423 first_ms=466 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1170 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2150 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=20 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=742 (737..763) | first_command_ms=786 (780..806) | requests_to_ready=30 (30..31) | kib_to_ready=996 (996..1000) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=150 (140..160) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..6) | kib=176 (176..180) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4440 (4390..4460) | loop_longest_pause_ms=10 (10..10) | requests=210 (210..211) | kib=2780 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22840 (22830..22860) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=423 (416..426) | first_command_ms=466 (458..468) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1170 (1160..1210) | loop_longest_pause_ms=10 (10..10) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2150 (2140..2200) | loop_longest_pause_ms=10 (10..20) | requests=98 (98..98) | kib=6272 (6272..6272) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=660 (650..660) | loop_longest_pause_ms=10 (10..20) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=176 (172..179) | first_command_ms=199 (195..200) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..50) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=320 (300..320) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=460 (450..470) | loop_longest_pause_ms=10 (10..10) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..70) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=175 (175..176) | first_command_ms=177 (176..178) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=300 (290..300) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=220 (210..240) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=131 (130..132) | first_command_ms=133 (132..135) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=250 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=200 (190..210) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2563 (2561..2587) | first_command_ms=3081 (3078..3082) | requests_to_ready=118 (118..120) | kib_to_ready=472 (472..480) | async_ready_at_first_command=91 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11240..11248)
root=mapped fetch=4K      work=exec  | wait_ms=910 (900..920) | loop_longest_pause_ms=80 (80..80) | requests=42 (42..43) | kib=168 (168..172) | async_ready=38 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31450 (31410..31500) | loop_longest_pause_ms=2520 (2520..2530) | requests=831 (831..832) | kib=3324 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48770 (48760..48780) | loop_longest_pause_ms=980 (980..990) | requests=1272 (1271..1273) | kib=5088 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21130 (21110..21180) | loop_longest_pause_ms=330 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=518 (517..520) | first_command_ms=583 (581..585) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1608 (1608..1608)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2100 (2100..2100) | loop_longest_pause_ms=60 (60..70) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4310 (4310..4320) | loop_longest_pause_ms=280 (250..280) | requests=110 (110..110) | kib=7040 (7040..7040) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1310 (1310..1320) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=196 (187..196) | first_command_ms=240 (232..241) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=390 (380..390) | loop_longest_pause_ms=30 (30..30) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=650 (650..660) | loop_longest_pause_ms=30 (30..30) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=60 (50..70) | loop_longest_pause_ms=20 (20..20) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=189 (186..190) | first_command_ms=213 (209..214) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=350 (340..350) | loop_longest_pause_ms=30 (30..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=130 (130..130) | loop_longest_pause_ms=20 (20..30) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=141 (141..153) | first_command_ms=145 (145..155) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=260 (260..320) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=139 (135..140) | first_command_ms=142 (138..143) | requests_to_ready=7 (7..7) | kib_to_ready=14336 (14336..14336) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=2Mahead work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..4) | kib=6144 (6144..8192) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=260 (260..270) | loop_longest_pause_ms=10 (10..10) | requests=11 (10..11) | kib=22528 (20480..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
bench exit 0
```

</details>

### Fourth record: mapped-root read-ahead at 2 MiB and 8 MiB

Benchmarked commit `82435372e0936362f3e901e7496b25bb53139adc` on a shared Intel Xeon 6975P-C VM with nested KVM, 96 available vCPUs and 743 GiB RAM, Ubuntu 24.04.5 x86-64, Linux `7.0.0-1017-aws`, rustc `1.100.0 (0ef1bc386 2026-11-09)`, optimized bench profile. The Linux pmem fixture and benchmark working directory were both on host tmpfs. Each guest had one vCPU, 256 MiB RAM and a private 64 MiB ext4 root. The fixture adds 160 directories with 56 small files per directory. Two back-to-back invocations each rotated the 12 arms over three trials. All 72 measured guests reached the first command and completed all four phases. The two training guests per invocation are separate.

From a checkout with the x86-64 Linux fixture built using `cargo xtask fixtures --vivid --arch x86_64`, run the following on a host that supports kernel-mode userfaultfd and KVM.

```sh
work=$(mktemp -d /dev/shm/vivid-window.XXXXXXXX)
mkdir "$work/fixture" "$work/tmp"
cp target/fixtures/x86_64-vivid/{vmlinux,rootfs.ext4,kernel.config} "$work/fixture/"
for run in 1 2; do
  TMPDIR="$work/tmp" RVISOR_VIVID_FIXTURE="$work/fixture" \
    RVISOR_VIVID_TRIALS=3 RVISOR_VIVID_ORIGIN_DELAY_MS=20 RVISOR_VIVID_ORIGIN_MBIT=1000 \
    cargo bench --locked -p rvisor-vivid --bench mapped_ahead
done
```

Each origin request incurs a modeled 20 ms plus the transfer time of its bytes at 1 Gbit/s. Concurrent requests can overlap. The source bytes are resident and the actual guest boots, faults, and executes commands. Production transport, link contention, SDK overhead and checkpoint writes are outside this measurement. Each profiled arm learns its own aligned window order on the same workload before measurement. Windows requested by Ready include in-flight transfers. Boot time starts immediately before machine build, and first command ends when the host sees the guest echo its unique marker. The walk is the sum of the recursive directory listing and small-file read phases in the same trial.

Median (min–max) over six guests per arm.

| Mapped root | Ready (ms) | First command (ms) | Requests by Ready | KiB requested by Ready | Walk (ms) | Private KiB at end |
|---|---:|---:|---:|---:|---:|---:|
| Fully resident | 136.5 (134–143) | 139.5 (137–146) | 0 | 0 | 340 (340–360) | 8 |
| 2 MiB demand | 219 (214–221) | 297 (291–299) | 2 | 4096 | 1615 (1590–1640) | 92 |
| 8 MiB demand | 316.5 (315–323) | 408 (405–413) | 2 | 16384 | 870 (860–900) | 28 |
| 2 MiB profiled | 132.5 (128–140) | 160 (159–162) | 4 | 8192 | 535 (520–560) | 34 (16–40) |
| 8 MiB profiled | 190 (189–192) | 274.5 (274–276) | 3 | 24576 | 340 (330–370) | 12 |

The two invocations learned 22 and 22 windows at 2 MiB, and 6 and 6 at 8 MiB. Supplying whole aligned blobs ahead reduced time spent in the later directory and file phases on this image. With one request at a time, the first command completed sooner with smaller windows. The measured first commands include the serial fetch of four 2 MiB windows or three 8 MiB windows. A production fetch policy still needs measurements with concurrent requests, a physical origin and representative start profiles.

Raw mapped-root rows below retain the rounded trials in execution order within each arm. Trials 1–3 are invocation one, trials 4–6 invocation two.

| Mapped root | Ready (ms) | First command (ms) | Requests by Ready | KiB by Ready | List (ms) | Small-file reads (ms) | Private KiB at end |
|---|---|---|---|---|---|---|---|
| Fully resident | 143, 136, 143, 135, 137, 134 | 146, 139, 146, 138, 140, 137 | 0, 0, 0, 0, 0, 0 | 0, 0, 0, 0, 0, 0 | 270, 250, 270, 250, 250, 250 | 80, 90, 90, 90, 90, 90 | 8, 8, 8, 8, 8, 8 |
| 2 MiB demand | 221, 219, 221, 214, 219, 214 | 298, 297, 299, 292, 297, 291 | 2, 2, 2, 2, 2, 2 | 4096, 4096, 4096, 4096, 4096, 4096 | 560, 550, 560, 490, 480, 480 | 1080, 1040, 1070, 1120, 1140, 1110 | 92, 92, 92, 92, 92, 92 |
| 8 MiB demand | 323, 315, 319, 316, 317, 316 | 413, 405, 409, 407, 408, 408 | 2, 2, 2, 2, 2, 2 | 16384, 16384, 16384, 16384, 16384, 16384 | 640, 600, 620, 610, 610, 610 | 260, 260, 270, 260, 260, 260 | 28, 28, 28, 28, 28, 28 |
| 2 MiB profiled | 136, 131, 140, 134, 128, 129 | 160, 160, 162, 160, 160, 159 | 4, 4, 4, 4, 4, 4 | 8192, 8192, 8192, 8192, 8192, 8192 | 380, 250, 260, 260, 250, 250 | 150, 310, 280, 300, 270, 270 | 16, 36, 32, 40, 28, 36 |
| 8 MiB profiled | 191, 190, 192, 190, 189, 190 | 275, 274, 276, 274, 274, 275 | 3, 3, 3, 3, 3, 3 | 24576, 24576, 24576, 24576, 24576, 24576 | 280, 260, 270, 250, 250, 250 | 90, 80, 80, 80, 90, 90 | 12, 12, 12, 12, 12, 12 |

<details><summary>Full benchmark output from both invocations in execution order</summary>

```text
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=1000 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
8Mahead: supplies 6 windows of 8 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=749 first_ms=792 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4430 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22890 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=432 first_ms=476 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2210 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=216 first_ms=255 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=4 kib=8192 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=690 loop_longest_pause_ms=20 requests=13 kib=26624 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=312 first_ms=313 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=350 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=135 first_ms=138 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2559 first_ms=3076 requests_ready=118 kib_ready=472 async_ready_boot=91 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=0 work=exec wait_ms=890 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=0 work=meta wait_ms=31480 loop_longest_pause_ms=2520 requests=831 kib=3324 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48810 loop_longest_pause_ms=980 requests=1273 kib=5092 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21180 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=527 first_ms=594 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1604
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2170 loop_longest_pause_ms=60 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4370 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1330 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=221 first_ms=298 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=560 loop_longest_pause_ms=40 requests=4 kib=8192 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=1080 loop_longest_pause_ms=40 requests=13 kib=26624 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=323 first_ms=413 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=640 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=143 first_ms=146 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=136 first_ms=160 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=16
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=380 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=150 loop_longest_pause_ms=20 requests=5 kib=10240 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 ready_ms=191 first_ms=275 requests_ready=3 kib_ready=24576 async_ready_boot=1 private_kib_ready=12 private_kib_end=12
run root=mapped fetch=8Mahead trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=427 first_ms=471 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1210 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2210 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=207 first_ms=246 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=390 loop_longest_pause_ms=10 requests=4 kib=8192 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=670 loop_longest_pause_ms=10 requests=13 kib=26624 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=303 first_ms=304 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=350 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=129 first_ms=131 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2570 first_ms=3065 requests_ready=119 kib_ready=476 async_ready_boot=91 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=890 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=1 work=meta wait_ms=31390 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48740 loop_longest_pause_ms=990 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21140 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=524 first_ms=590 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1608
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2170 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4380 loop_longest_pause_ms=270 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1340 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=219 first_ms=297 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=550 loop_longest_pause_ms=40 requests=4 kib=8192 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=1040 loop_longest_pause_ms=40 requests=13 kib=26624 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=315 first_ms=405 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=600 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=136 first_ms=139 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=131 first_ms=160 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=36
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=310 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 ready_ms=190 first_ms=274 requests_ready=3 kib_ready=24576 async_ready_boot=1 private_kib_ready=12 private_kib_end=12
run root=mapped fetch=8Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=742 first_ms=785 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4470 loop_longest_pause_ms=20 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22850 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=217 first_ms=256 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=4 kib=8192 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=650 loop_longest_pause_ms=10 requests=13 kib=26624 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=317 first_ms=319 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=450 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=370 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=139 first_ms=141 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2562 first_ms=3074 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11248
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31400 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48760 loop_longest_pause_ms=990 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21080 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=531 first_ms=598 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1604
run root=mapped fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2190 loop_longest_pause_ms=70 requests=47 kib=3008 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4380 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1340 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=221 first_ms=299 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=560 loop_longest_pause_ms=40 requests=4 kib=8192 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=1070 loop_longest_pause_ms=40 requests=13 kib=26624 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=319 first_ms=409 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=620 loop_longest_pause_ms=100 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=270 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=143 first_ms=146 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=140 first_ms=162 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=32
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=280 loop_longest_pause_ms=20 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 ready_ms=192 first_ms=276 requests_ready=3 kib_ready=24576 async_ready_boot=1 private_kib_ready=12 private_kib_end=12
run root=mapped fetch=8Mahead trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=756 first_ms=799 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4430 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22850 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=690 loop_longest_pause_ms=20 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=435 first_ms=479 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1230 loop_longest_pause_ms=10 requests=47 kib=3008 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2200 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
root=blk    fetch=4K      | ready_ms=749 (742..756) | first_command_ms=792 (785..799) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..150) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4430 (4430..4470) | loop_longest_pause_ms=10 (10..20) | requests=211 (211..211) | kib=2784 (2784..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22850 (22850..22890) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=680 (670..690) | loop_longest_pause_ms=10 (10..20) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=432 (427..435) | first_command_ms=476 (471..479) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1230 (1210..1230) | loop_longest_pause_ms=10 (10..10) | requests=47 (47..47) | kib=3008 (3008..3008) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2210 (2200..2210) | loop_longest_pause_ms=10 (10..10) | requests=98 (98..98) | kib=6272 (6272..6272) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=216 (207..217) | first_command_ms=255 (246..256) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=420 (390..420) | loop_longest_pause_ms=10 (10..10) | requests=4 (4..4) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=670 (650..690) | loop_longest_pause_ms=10 (10..20) | requests=13 (13..13) | kib=26624 (26624..26624) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=100 (100..100) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=312 (303..317) | first_command_ms=313 (304..319) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..50) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=440 (430..450) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=350 (350..370) | loop_longest_pause_ms=10 (10..20) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=30 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=135 (129..139) | first_command_ms=138 (131..141) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=250 (250..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (170..190) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2562 (2559..2570) | first_command_ms=3074 (3065..3076) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=91 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11248 (11244..11248)
root=mapped fetch=4K      work=exec  | wait_ms=890 (890..910) | loop_longest_pause_ms=80 (80..80) | requests=42 (42..43) | kib=168 (168..172) | async_ready=38 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31400 (31390..31480) | loop_longest_pause_ms=2520 (2520..2520) | requests=832 (831..832) | kib=3328 (3324..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48760 (48740..48810) | loop_longest_pause_ms=990 (980..990) | requests=1272 (1271..1273) | kib=5088 (5084..5092) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21140 (21080..21180) | loop_longest_pause_ms=330 (330..340) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=527 (524..531) | first_command_ms=594 (590..598) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1604 (1604..1608)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2170 (2170..2190) | loop_longest_pause_ms=70 (60..70) | requests=47 (47..47) | kib=3008 (3008..3008) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4380 (4370..4380) | loop_longest_pause_ms=280 (270..280) | requests=110 (110..110) | kib=7040 (7040..7040) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1340 (1330..1340) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=221 (219..221) | first_command_ms=298 (297..299) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=560 (550..560) | loop_longest_pause_ms=40 (40..40) | requests=4 (4..4) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=1070 (1040..1080) | loop_longest_pause_ms=40 (40..40) | requests=13 (13..13) | kib=26624 (26624..26624) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=90 (90..90) | loop_longest_pause_ms=40 (40..40) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=319 (315..323) | first_command_ms=409 (405..413) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=620 (600..640) | loop_longest_pause_ms=90 (90..100) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=260 (260..270) | loop_longest_pause_ms=90 (90..90) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=143 (136..143) | first_command_ms=146 (139..146) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=270 (250..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=136 (131..140) | first_command_ms=160 (160..162) | requests_to_ready=4 (4..4) | kib_to_ready=8192 (8192..8192) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=32 (16..36)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=260 (250..380) | loop_longest_pause_ms=10 (10..10) | requests=7 (7..10) | kib=14336 (14336..20480) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=280 (150..310) | loop_longest_pause_ms=20 (20..30) | requests=8 (5..8) | kib=16384 (10240..16384) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead | ready_ms=191 (190..192) | first_command_ms=275 (274..276) | requests_to_ready=3 (3..3) | kib_to_ready=24576 (24576..24576) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=12 (12..12) | private_kib_at_end=12 (12..12)
root=mapped fetch=8Mahead work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=meta  | wait_ms=270 (260..280) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=1000 ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39608 umount=0
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
8Mahead: supplies 6 windows of 8 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=754 first_ms=798 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=0 work=exec wait_ms=160 loop_longest_pause_ms=10 requests=6 kib=180 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4400 loop_longest_pause_ms=10 requests=210 kib=2780 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22820 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=431 first_ms=475 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1190 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2220 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=211 first_ms=250 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=370 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=720 loop_longest_pause_ms=20 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=310 first_ms=312 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=360 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=131 first_ms=133 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2546 first_ms=3063 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=0 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31390 loop_longest_pause_ms=2510 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48780 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21160 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=525 first_ms=592 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1604
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2150 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4380 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1320 loop_longest_pause_ms=50 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=214 first_ms=292 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=490 loop_longest_pause_ms=50 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=1120 loop_longest_pause_ms=40 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=100 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=316 first_ms=407 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=610 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=135 first_ms=138 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=134 first_ms=160 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=40
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=300 loop_longest_pause_ms=20 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 ready_ms=190 first_ms=274 requests_ready=3 kib_ready=24576 async_ready_boot=1 private_kib_ready=12 private_kib_end=12
run root=mapped fetch=8Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=416 first_ms=460 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1220 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2240 loop_longest_pause_ms=20 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=203 first_ms=242 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=680 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=305 first_ms=306 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=360 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=125 first_ms=127 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2537 first_ms=3053 requests_ready=118 kib_ready=472 async_ready_boot=91 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=1 work=exec wait_ms=890 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=38
run root=mapped fetch=4K trial=1 work=meta wait_ms=31390 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48890 loop_longest_pause_ms=980 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21120 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=524 first_ms=591 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1604
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2140 loop_longest_pause_ms=60 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4370 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1330 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=219 first_ms=297 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=480 loop_longest_pause_ms=40 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=1140 loop_longest_pause_ms=40 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=317 first_ms=408 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=610 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=90 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=137 first_ms=140 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=128 first_ms=160 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=28
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=270 loop_longest_pause_ms=40 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 ready_ms=189 first_ms=274 requests_ready=3 kib_ready=24576 async_ready_boot=1 private_kib_ready=12 private_kib_end=12
run root=mapped fetch=8Mahead trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=742 first_ms=785 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4420 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22860 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=201 first_ms=240 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=360 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=690 loop_longest_pause_ms=10 requests=14 kib=28672 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=100 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=299 first_ms=301 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=360 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=20 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=131 first_ms=132 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=260 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2560 first_ms=3056 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=572 private_kib_end=11244
run root=mapped fetch=4K trial=2 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31390 loop_longest_pause_ms=2520 requests=832 kib=3328 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48710 loop_longest_pause_ms=1000 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21100 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=519 first_ms=585 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=88 private_kib_end=1604
run root=mapped fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2130 loop_longest_pause_ms=70 requests=46 kib=2944 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4370 loop_longest_pause_ms=280 requests=110 kib=7040 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1340 loop_longest_pause_ms=40 requests=32 kib=2048 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=214 first_ms=291 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=20 private_kib_end=92
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=480 loop_longest_pause_ms=50 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=1110 loop_longest_pause_ms=40 requests=14 kib=28672 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=40 requests=1 kib=2048 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=316 first_ms=408 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=28
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=610 loop_longest_pause_ms=90 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=260 loop_longest_pause_ms=80 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=134 first_ms=137 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8
run root=mapped fetch=all trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=129 first_ms=159 requests_ready=4 kib_ready=8192 async_ready_boot=1 private_kib_ready=8 private_kib_end=36
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=1 kib=2048 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=7 kib=14336 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=270 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=60 loop_longest_pause_ms=20 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 ready_ms=190 first_ms=275 requests_ready=3 kib_ready=24576 async_ready_boot=1 private_kib_ready=12 private_kib_end=12
run root=mapped fetch=8Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=meta wait_ms=250 loop_longest_pause_ms=10 requests=1 kib=8192 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=745 first_ms=789 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4460 loop_longest_pause_ms=10 requests=211 kib=2784 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22840 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=427 first_ms=473 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=-
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1180 loop_longest_pause_ms=10 requests=46 kib=2944 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2200 loop_longest_pause_ms=10 requests=98 kib=6272 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=680 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
root=blk    fetch=4K      | ready_ms=745 (742..754) | first_command_ms=789 (785..798) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..160) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..6) | kib=176 (176..180) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4420 (4400..4460) | loop_longest_pause_ms=10 (10..10) | requests=211 (210..211) | kib=2784 (2780..2784) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22840 (22820..22860) | loop_longest_pause_ms=20 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=427 (416..431) | first_command_ms=473 (460..475) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1190 (1180..1220) | loop_longest_pause_ms=10 (10..10) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2220 (2200..2240) | loop_longest_pause_ms=10 (10..20) | requests=98 (98..98) | kib=6272 (6272..6272) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=680 (670..680) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=203 (201..211) | first_command_ms=242 (240..250) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=360 (350..370) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=690 (680..720) | loop_longest_pause_ms=10 (10..20) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=100 (90..100) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=305 (299..310) | first_command_ms=306 (301..312) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=430 (420..440) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=360 (360..360) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=30 (20..40) | loop_longest_pause_ms=10 (10..20) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=131 (125..131) | first_command_ms=132 (127..133) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=-
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=260 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=190 (180..190) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2546 (2537..2560) | first_command_ms=3056 (3053..3063) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..91) | private_kib_at_ready=572 (572..572) | private_kib_at_end=11244 (11244..11244)
root=mapped fetch=4K      work=exec  | wait_ms=910 (890..920) | loop_longest_pause_ms=80 (80..80) | requests=43 (42..43) | kib=172 (168..172) | async_ready=39 (38..39)
root=mapped fetch=4K      work=meta  | wait_ms=31390 (31390..31390) | loop_longest_pause_ms=2520 (2510..2520) | requests=832 (832..832) | kib=3328 (3328..3328) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48780 (48710..48890) | loop_longest_pause_ms=980 (980..1000) | requests=1271 (1271..1271) | kib=5084 (5084..5084) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21120 (21100..21160) | loop_longest_pause_ms=330 (330..330) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=524 (519..525) | first_command_ms=591 (585..592) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=88 (88..88) | private_kib_at_end=1604 (1604..1604)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2140 (2130..2150) | loop_longest_pause_ms=70 (60..70) | requests=46 (46..46) | kib=2944 (2944..2944) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4370 (4370..4380) | loop_longest_pause_ms=280 (280..280) | requests=110 (110..110) | kib=7040 (7040..7040) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1330 (1320..1340) | loop_longest_pause_ms=40 (40..50) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=214 (214..219) | first_command_ms=292 (291..297) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=20 (20..20) | private_kib_at_end=92 (92..92)
root=mapped fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=480 (480..490) | loop_longest_pause_ms=50 (40..50) | requests=3 (3..3) | kib=6144 (6144..6144) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=1120 (1110..1140) | loop_longest_pause_ms=40 (40..40) | requests=14 (14..14) | kib=28672 (28672..28672) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=90 (90..100) | loop_longest_pause_ms=40 (40..40) | requests=1 (1..1) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=316 (316..317) | first_command_ms=408 (407..408) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=28 (28..28)
root=mapped fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=610 (610..610) | loop_longest_pause_ms=90 (90..90) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=260 (260..260) | loop_longest_pause_ms=90 (80..90) | requests=1 (1..1) | kib=8192 (8192..8192) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=135 (134..137) | first_command_ms=138 (137..140) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8)
root=mapped fetch=all     work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=250 (250..250) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=90 (90..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=129 (128..134) | first_command_ms=160 (159..160) | requests_to_ready=4 (4..4) | kib_to_ready=8192 (8192..8192) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=36 (28..40)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=1 (1..2) | kib=2048 (2048..4096) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=250 (250..260) | loop_longest_pause_ms=10 (10..10) | requests=7 (7..7) | kib=14336 (14336..14336) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=270 (270..300) | loop_longest_pause_ms=30 (20..40) | requests=8 (8..8) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=30 (20..60) | loop_longest_pause_ms=10 (10..20) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead | ready_ms=190 (189..190) | first_command_ms=274 (274..275) | requests_to_ready=3 (3..3) | kib_to_ready=24576 (24576..24576) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=12 (12..12) | private_kib_at_end=12 (12..12)
root=mapped fetch=8Mahead work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..1) | kib=0 (0..8192) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=meta  | wait_ms=250 (250..250) | loop_longest_pause_ms=10 (10..10) | requests=2 (1..2) | kib=16384 (8192..16384) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
```

</details>

### Fifth record: an overlay root (EROFS lower, ext4 upper) beside the ext4 root

Issue #1971 proposes a root made of a shared read-only lower and a private writable upper in place of one writable ext4 image per sandbox. This record puts that root beside the ext4 root in the same benchmark: the same tree, the same fetch delay, the same four pieces of work, on virtio-blk and on mapped memory.

| root | what the guest boots from | what is fetched as it is first read |
|---|---|---|
| `blk` | `/dev/vda`, the 64 MiB ext4 image, read-write | that image |
| `mapped` | `/dev/pmem0`, the same image, `rootflags=dax` | that image |
| `overlay-blk` | `/dev/vda`, the ext4 image read-only and all there, for its `/sbin/vivid-overlay-init` only | `/dev/vdb`, the EROFS lower |
| `overlay-mapped` | the same | `/dev/pmem0`, the EROFS lower, mounted `dax=always` |

The lower is `rvisor_image::build_root_lower` over the tar of the tree the ext4 image holds (40 MiB); the upper is `build_root_upper`, an empty 64 MiB ext4, copied for each guest and all there. The overlay's init mounts the lower, the upper and overlayfs (`lowerdir=/lower,upperdir=/upper/upper,workdir=/upper/work`), pivots into it and runs the fixture's init, so from there on both roots run the same programs. It takes its devices from the kernel command line (`rvisor.lower=`, `rvisor.upper=`, `rvisor.lower_opts=`), the words agreed on #2149. "Overlay set-up" is the three mounts by the guest's clock, which steps in 10 ms.

What the two roots do not share:

- The overlay's init comes from a disk that is all there, so the overlay arms do not fetch the programs that run before the pivot. That stands in for the initial RAM disk of #2149, which is local too.
- The upper is local: nothing the overlay root writes, and none of the upper's own metadata, is ever fetched.
- The same files lie differently in the two images. The ext4 image is as the guest kernel's allocator placed them when a preparation guest wrote the corpus; the lower is as the EROFS writer orders them.

What is the same for both, and what is not controlled: every measured machine, guest cache and origin starts empty. The kernel is the fixture's file, there before both invocations; the base images are local files made at the start of each invocation and reused through it. The host's page cache of all of them is not controlled. The copy made for each guest (the ext4 image for `blk`, the upper for the overlay roots) is outside every timed stretch. Arms run in the order of the table above, five windows each, then the two fetch-ahead arms of the third record; each round starts one arm later, and each invocation starts the order again.

#### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs, 743 GiB RAM; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned; one-minute `/proc/loadavg` 17.67, 24.20 and 9.27 at the start of the first invocation, between the two and at the end (in the raw output)
- **OS:** Ubuntu 24.04.5, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** `31a76ead655919e3513dbd8004210c3dfb7bc89d`, an ancestor of the commit that added this section. One later commit, `6391be04`, changes the preparation and nothing a measured guest runs: it no longer lists the corpus's last directory while the image is writable, and it counts every visible entry of the corpus where this one counted names beginning with `f`. **The recorded preparation did list the last directory, `d159`**, as the benchmark on `main` does, so in this series that directory's access time was set before the measured guests ran and an ext4 guest's walk set the other 159; a single guest of the mapped ext4 root at the later commit walked the tree at one page in 835 fetches, inside this series' 834 to 835, so the one directory does not show at that resolution, and no series was run there. It is on storage's #2155 at `987aedf1`, where `build_root_lower` and `build_root_upper` come from; #2155 has since merged to `main` as `403839ce` with the same `rvisor-image`, so **the numbers are for the lower writer that merged**. The commit does not hold the rest of what `main` gained meanwhile in `rvisor-vivid`.
- **Guest:** Linux 6.1.193, 256 MiB, one vCPU: the fixture as `cargo xtask fixtures --vivid --arch x86_64` builds it, whose kernel has EROFS, overlayfs and virtio-pmem. Both ext4 roots are mounted with the kernel's default `relatime`.

#### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -j 8 -p rvisor-vivid --bench mapped_ahead
```

Two invocations back to back with one binary. Each boots one preparation guest that writes the images and two untimed guests that record the order for the fetch-ahead arms, and then runs three rounds of the 22 arms (four roots by five windows, and the two fetch-ahead arms), a fresh machine for every run: 132 measured guests. The preparation is refused unless both halves of the pipeline that writes each corpus directory succeed and every directory holds 56 names beginning with `f`, counted when the image is read-only again; names of another form, file types and sizes were not checked. Every measured guest reached the first command and finished the four pieces of work with exit status 0, which the benchmark requires before it prints that guest's rows. A fetch takes 20 ms whatever it brings.

#### Result

Median (min–max) of the six guests of an arm; one number where all six agree. "Requests" are fetches. "Whole run" is the origin's own count when the last piece of work has ended, read once for each guest; it includes what was fetched between Ready and the first piece of work, which no other column does. "Private mapped-device KiB at end" counts pages of the mapped device only that the guest holds privately; it is not a total of a machine's memory or storage.

**Root on virtio-blk**

| window | root | Ready (ms) | requests by Ready | KiB by Ready | overlay set-up (ms) | `meta` (ms) | `meta` requests | `files` (ms) | `files` requests | `read` (ms) | `read` requests | requests, whole run | KiB, whole run |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 4 KiB | ext4 | 757 (744–770) | 30 | 996 | - | 4500 (4460–4550) | 213 | 22795 (22750–22850) | 1120 | 660 (660–670) | 32 | 1401 | 10524 |
| 4 KiB | overlay | 658.5 (651–664) | 25 | 856 | 30 (20–30) | 3830 (3750–3870) | 179 | 22790 (22760–22830) | 1120 | 660 (650–660) | 32 | 1361 | 8276 |
| 64 KiB | ext4 | 433 (430–446) | 14 | 1216 | - | 1255 (1240–1280) | 49.5 (49–50) | 2010 (1990–2050) | 92 (91–93) | 660 (650–660) | 32 | 190.5 (189–192) | 12576 (12480–12672) |
| 64 KiB | overlay | 420.5 (417–428) | 13 | 1152 | 10 (0–20) | 480 (470–500) | 10 | 1955 (1950–2010) | 89 | 640 (630–640) | 31 | 144 | 9536 |
| 2 MiB | ext4 | 186.5 (184–194) | 2 | 4096 | - | 430 (420–440) | 8 | 390 (370–400) | 10 | 65 (60–70) | 2 | 22 | 45056 |
| 2 MiB | overlay | 204.5 (192–215) | 2 | 4096 | 10 (0–20) | 285 (280–310) | 0 | 540 (530–550) | 18 | 20 (20–30) | 0 | 20 | 40960 |
| 8 MiB | ext4 | 184.5 (179–188) | 2 | 16384 | - | 305 (300–320) | 2 | 220 (200–240) | 2 | 25 (20–30) | 0 | 6 | 49152 |
| 8 MiB | overlay | 198.5 (188–215) | 2 | 16384 | 5 (0–10) | 295 (270–300) | 0 | 235 (230–260) | 3 | 20 (20–30) | 0 | 5 | 40960 |
| all there | ext4 | 144.5 (135–158) | 0 | 0 | - | 270 (270–280) | 0 | 175 (170–190) | 0 | 20 (20–30) | 0 | 0 | 0 |
| all there | overlay | 164.5 (141–174) | 0 | 0 | 10 (0–20) | 295 (280–300) | 0 | 175 (170–180) | 0 | 20 (20–30) | 0 | 0 | 0 |

**Root on mapped memory (`dax`)**

| window | root | Ready (ms) | requests by Ready | KiB by Ready | overlay set-up (ms) | `meta` (ms) | `meta` requests | `files` (ms) | `files` requests | `read` (ms) | `read` requests | requests, whole run | KiB, whole run | private mapped-device KiB at end |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 4 KiB | ext4 | 2576.5 (2546–2599) | 118.5 (118–119) | 474 (472–476) | - | 31600 (31550–31650) | 834 (834–835) | 48660 (48610–48710) | 1271 (1270–1272) | 21090 (21050–21120) | 522 | 2804.5 (2804–2805) | 11218 (11216–11220) | 11218 (11216–11220) |
| 4 KiB | overlay | 1901.5 (1885–1921) | 85 | 340 | 10 (0–20) | 7510 (7420–7530) | 180 | 45620 (45580–45740) | 1120 | 20875 (20850–20900) | 513 | 1955 | 7820 | 7820 |
| 64 KiB | ext4 | 521 (516–530) | 18 | 1152 | - | 2255 (2220–2270) | 49.5 (49–50) | 4090 (4030–4150) | 105 (104–106) | 1350 (1350–1360) | 33 | 208.5 (207–210) | 13344 (13248–13440) | 1578 (1576–1580) |
| 64 KiB | overlay | 470.5 (468–481) | 15 | 960 | 0 (0–10) | 690 (690–700) | 10 | 3690 (3670–3690) | 89 | 1270 (1260–1280) | 31 | 149 | 9536 | 596 |
| 2 MiB | ext4 | 193 (193–210) | 2 | 4096 | - | 600 (600–620) | 8 | 500 (490–500) | 10 | 100 (90–110) | 2 | 22 | 45056 | 96 |
| 2 MiB | overlay | 207.5 (205–215) | 2 | 4096 | 5 (0–10) | 305 (290–340) | 0 | 820 (810–830) | 18 | 15 (10–30) | 0 | 20 | 40960 | 80 |
| 8 MiB | ext4 | 192.5 (188–220) | 2 | 16384 | - | 365 (350–380) | 2 | 170 | 2 | 20 (10–20) | 0 | 6 | 49152 | 32 |
| 8 MiB | overlay | 211 (200–228) | 2 | 16384 | 0 (0–10) | 310 (300–330) | 0 | 200 | 3 | 20 (10–20) | 0 | 5 | 40960 | 20 |
| all there | ext4 | 146.5 (140–154) | 0 | 0 | - | 280 (270–300) | 0 | 80 (80–90) | 0 | 20 (10–20) | 0 | 0 | 0 | 8 |
| all there | overlay | 165.5 (159–172) | 0 | 0 | 10 (0–10) | 315 (300–330) | 0 | 75 (70–80) | 0 | 10 (10–20) | 0 | 0 | 0 | 0 |

**Per invocation, medians of three guests (Ready ms; `meta` ms; `files` ms)**

| root | window | Ready, 1st | Ready, 2nd | `meta`, 1st | `meta`, 2nd | `files`, 1st | `files`, 2nd |
|---|---|---|---|---|---|---|---|
| blk | 4 KiB | 749 | 763 | 4500 | 4500 | 22820 | 22790 |
| blk | 64 KiB | 433 | 439 | 1240 | 1270 | 1990 | 2040 |
| blk | 2 MiB | 187 | 186 | 430 | 430 | 390 | 390 |
| blk | 8 MiB | 182 | 187 | 300 | 310 | 220 | 220 |
| blk | all there | 143 | 146 | 270 | 270 | 170 | 180 |
| overlay-blk | 4 KiB | 656 | 661 | 3850 | 3810 | 22790 | 22790 |
| overlay-blk | 64 KiB | 422 | 420 | 480 | 480 | 1960 | 1950 |
| overlay-blk | 2 MiB | 209 | 192 | 310 | 280 | 550 | 540 |
| overlay-blk | 8 MiB | 205 | 190 | 300 | 280 | 250 | 230 |
| overlay-blk | all there | 165 | 149 | 300 | 290 | 180 | 170 |
| mapped | 4 KiB | 2582 | 2571 | 31600 | 31600 | 48660 | 48650 |
| mapped | 64 KiB | 522 | 520 | 2230 | 2270 | 4050 | 4120 |
| mapped | 2 MiB | 193 | 193 | 600 | 610 | 500 | 500 |
| mapped | 8 MiB | 191 | 198 | 360 | 370 | 170 | 170 |
| mapped | all there | 149 | 144 | 290 | 280 | 80 | 80 |
| overlay-mapped | 4 KiB | 1905 | 1898 | 7520 | 7500 | 45620 | 45620 |
| overlay-mapped | 64 KiB | 469 | 472 | 690 | 700 | 3690 | 3690 |
| overlay-mapped | 2 MiB | 205 | 211 | 300 | 320 | 810 | 830 |
| overlay-mapped | 8 MiB | 203 | 221 | 300 | 320 | 200 | 200 |
| overlay-mapped | all there | 160 | 171 | 300 | 320 | 80 | 70 |

#### What the numbers say

- **Where nothing small is fetched, the overlay root's median Ready was later in every invocation.** With nothing to fetch: by 22 and 3 ms on virtio-blk, the six guests' ranges overlapping, and by 11 and 27 ms on mapped memory, the ranges apart (140–154 ms against 159–172 ms). With 2 MiB and 8 MiB windows, where both roots fetch two windows before Ready: by 3 to 23 ms in all eight invocation medians, the ranges overlapping in three rows and meeting at one endpoint in the fourth. So twelve differences of twelve have one sign, 3 to 27 ms, and in five of the six rows the guests' ranges overlap or touch. The three mounts measured 0 to 30 ms; the arms' medians are 0 to 30 ms.
- **With small windows it reached Ready sooner, on fewer fetches, the ranges apart in all four rows.** One page at a time: 25 fetches against 30 on virtio-blk (658.5 ms against 757 ms) and 85 against 118.5 on mapped memory (1901.5 ms against 2576.5 ms). At 64 KiB: 13 against 14 (420.5 ms against 433 ms) and 15 against 18 (470.5 ms against 521 ms).
- **The directory walk (`meta`) needs far less of the image.** One page at a time it took 179 fetches against 213 on virtio-blk and 180 against 834 on mapped memory (7.5 s against 31.6 s); at 64 KiB, 10 against 49.5 on both (480 ms against 1255 ms, and 690 ms against 2255 ms). At 2 MiB and 8 MiB the overlay's walk fetched nothing: what it reads was in the two windows fetched by Ready. The ext4 root's walk fetched 8 and 2.
- **Reading every file of every eighth directory (`files`) is where a large window costs the overlay more.** At 2 MiB it fetched 18 windows, 36 of the lower's 40 MiB, against 10 for ext4: 540 ms against 390 ms on virtio-blk and 820 ms against 500 ms on mapped memory, the ranges apart. At 8 MiB, 3 windows against 2 (235 ms against 220 ms with the ranges overlapping, and 200 ms against 170 ms). At 64 KiB and one page it fetched no more than ext4 did (89 against 92 and 105; 1120 against 1120 and 1271).
- **Why 18 windows.** A reading, not a measurement of this record. The writer puts all metadata first and then file data directory by directory, in byte order of name (the storage lead on #1971, from the writer's code). A directory of the corpus is 224 KiB in the lower. The work reads directories 0, 8, …, 152 by number; in byte order (`d0`, `d1`, `d10`, `d100`, …) those twenty are 1, 7, 8 or 9 directories apart, at most 2,016 KiB from one start to the next, which is less than a window. So every 2 MiB window between the first and the last of them holds part of a directory that is read. My reviewer located them in the lower on #2207: their data lies in 19 of its 20 windows, one of which Ready had fetched. That is this workload against an order that does not know it, not a property of the format: placed together, the twenty directories are 4.375 MiB. The ext4 root's 10 windows are where the guest's allocator placed the same files in this series' images. Metadata first is also why the walk fetched nothing after Ready at the large windows: the lower's metadata, 736 KiB by the reviewer's probe, lies inside the first window.
- **Over a whole run the overlay fetched less at every fetched window size**, by the origin's count at the end of each guest: 8,276 KiB against 10,524 (virtio-blk) and 7,820 against 11,218 (mapped) one page at a time; 9,536 against 12,576 and 13,344 at 64 KiB; 40,960 against 45,056 at 2 MiB and against 49,152 at 8 MiB. At the two large windows that is the whole lower. All six guests of an arm agree on these except the ext4 root at 64 KiB on both devices (12,480 to 12,672 and 13,248 to 13,440) and at one page on mapped memory (11,216 to 11,220).
- **The first timed piece of work (`exec`, not in the tables) went the other way in one arm**: at 64 KiB on mapped memory the overlay took 4 fetches against 2 (120 ms against 80 ms, the ranges apart). In the other three small-window arms it took fewer than ext4 (4 against 5, 1 against 2, 42 against 43.5).
- **A second task on the mapped ext4 root stalled for up to 2.52 s** during the walk with one page per fetch (0.97 s during `files`, 0.49 s during `read`); on the mapped overlay the longest was 30 ms, 40 ms and 330 ms. On virtio-blk neither root's loop was seen to stop for more than 30 ms. In the probe below, most of the stall during the walk went with the guest's first read of each directory.
- **Part of the mapped ext4 root's walk goes with its first read of each directory, which I read as the setting of access times.** A probe, not part of the series and not a committed arm: one round of the mapped ext4 root at this commit; the same with every corpus directory read once while the preparation guest still had the image writable, so that the measured guest finds each directory's access time already set and, under `relatime`, leaves it; and the first again. One guest for each. With one page per fetch the walk took 835, 712 and 836 fetches and the second task's longest stall during it was 2.51 s, 0.68 s and 2.51 s; `files` took 1272, 1237 and 1271 fetches at one page and 111, 96 and 106 at 64 KiB. So about 123 of the walk's 835 fetches, and most of the stall, come with the measured guest's first read of each directory; that they are the writing of the access times is my reading and was not traced. My reviewer read the inodes on #2207: a listing on the writable image moved a directory's access time past its modification time, and a measured ext4 guest's walk then advanced a neighbour's and left that one's; an overlay guest's walk changed neither. That shows the writes happen, and assigns no number of fetches or milliseconds to them. No `noatime` arm was run, and the overlay's lower, being read-only, has nothing of the kind to do. An earlier head of this pull request made the difference by accident, by counting the corpus's files before the image was read-only; the count was moved for that reason.
- **The two invocations agree.** The per-invocation medians are in the last table; every difference above whose ranges are apart has the same sign in both.

#### Decision

None is taken here; the layout is #1971's to decide, and these are its rows for boot and first reads. What they say for it: where nothing or two large windows have to be fetched, the overlay root's median Ready was 3 to 27 ms later in all twelve invocation medians, of the order of what its three mounts measure. The sign is the same throughout; in five rows of six the guests' spread is as wide as the gap, so the size is not settled. With one page or 64 KiB per fetch it is sooner to Ready, and it walks a tree on 20% to 84% of ext4's fetches. A fetch window of 2 MiB over this lower pulls most of it in for a read of every file in every eighth directory, so the window for a lower's data wants its own measurement. In the probe, about 123 of the 835 fetches of the mapped ext4 root's walk at one page went with its first read of each directory, which I read as access times under `relatime`; that bears on how the ext4 row is to be read against the overlay's, and a `noatime` arm would settle it.

#### Not measured

A lower from a writer later than `987aedf1`. An initial RAM disk in place of the local boot disk, and the init of #2149 in place of this benchmark's shell script. Writes: none of the four pieces of work writes a file on the root, so copy-up and the upper's growth are not here; the ext4 root still writes access times. Reads of the local boot disk and of the upper: they cost time and are not in any fetch count. An ext4 root mounted `noatime`. A window between 64 KiB and 2 MiB. More than one vCPU, a fetch that pays for its bytes (`RVISOR_VIVID_ORIGIN_MBIT`), a physical origin. A host that is not shared, and a host whose page cache is cold. arm64.

#### Raw output

<details><summary>Both invocations in execution order</summary>

```text
=== invocation 1 start 2026-12-02T18:09:56Z load 17.67 16.41 15.58
RVISOR_VIVID_ROOTS=blk,mapped,overlay-blk,overlay-mapped RVISOR_VIVID_OVERLAY_OPTS=
overlay: lower_mib=40 upper_mib=64
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39628 rc=0 files=8960
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
8Mahead: supplies 6 windows of 8 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=770 first_ms=791 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=1401 kib_end=10524
run root=blk fetch=4K trial=0 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4550 loop_longest_pause_ms=30 requests=213 kib=2820 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22850 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=433 first_ms=455 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=189 kib_end=12480
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1240 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2000 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=186 first_ms=189 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=22 kib_end=45056
run root=blk fetch=2M trial=0 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=390 loop_longest_pause_ms=20 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=182 first_ms=185 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=6 kib_end=49152
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=200 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=143 first_ms=145 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=0 kib_end=0
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2564 first_ms=2874 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=532 private_kib_end=11220 overlay_setup_ms=- requests_end=2805 kib_end=11220
run root=mapped fetch=4K trial=0 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=44 kib=176 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31630 loop_longest_pause_ms=2520 requests=834 kib=3336 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48660 loop_longest_pause_ms=970 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21110 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=522 first_ms=545 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=80 private_kib_end=1576 overlay_setup_ms=- requests_end=207 kib_end=13248
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2230 loop_longest_pause_ms=60 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4030 loop_longest_pause_ms=300 requests=104 kib=6656 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1350 loop_longest_pause_ms=40 requests=33 kib=2112 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=193 first_ms=196 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=16 private_kib_end=96 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=600 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=500 loop_longest_pause_ms=30 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=110 loop_longest_pause_ms=40 requests=2 kib=4096 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=189 first_ms=192 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=32 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=350 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=170 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=140 first_ms=143 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=0 kib_end=0
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=4K trial=0 ready_ms=651 first_ms=677 requests_ready=25 kib_ready=856 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=30 requests_end=1361 kib_end=8276
run root=overlay-blk fetch=4K trial=0 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=172 async_ready=0
run root=overlay-blk fetch=4K trial=0 work=meta wait_ms=3770 loop_longest_pause_ms=10 requests=179 kib=716 async_ready=0
run root=overlay-blk fetch=4K trial=0 work=files wait_ms=22760 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=overlay-blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=overlay-blk fetch=64K trial=0 ready_ms=428 first_ms=434 requests_ready=13 kib_ready=1152 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=20 requests_end=144 kib_end=9536
run root=overlay-blk fetch=64K trial=0 work=exec wait_ms=60 loop_longest_pause_ms=10 requests=1 kib=64 async_ready=0
run root=overlay-blk fetch=64K trial=0 work=meta wait_ms=500 loop_longest_pause_ms=10 requests=10 kib=640 async_ready=0
run root=overlay-blk fetch=64K trial=0 work=files wait_ms=2010 loop_longest_pause_ms=20 requests=89 kib=5696 async_ready=0
run root=overlay-blk fetch=64K trial=0 work=read wait_ms=640 loop_longest_pause_ms=10 requests=31 kib=1984 async_ready=0
run root=overlay-blk fetch=2M trial=0 ready_ms=215 first_ms=241 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=20 kib_end=40960
run root=overlay-blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=0 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=0 work=files wait_ms=530 loop_longest_pause_ms=10 requests=18 kib=36864 async_ready=0
run root=overlay-blk fetch=2M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=0 ready_ms=215 first_ms=223 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=5 kib_end=40960
run root=overlay-blk fetch=8M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=0 work=files wait_ms=240 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=overlay-blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 ready_ms=174 first_ms=183 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=4K trial=0 ready_ms=1919 first_ms=2234 requests_ready=85 kib_ready=340 async_ready_boot=92 private_kib_ready=400 private_kib_end=7820 overlay_setup_ms=20 requests_end=1955 kib_end=7820
run root=overlay-mapped fetch=4K trial=0 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=39
run root=overlay-mapped fetch=4K trial=0 work=meta wait_ms=7530 loop_longest_pause_ms=30 requests=180 kib=720 async_ready=1
run root=overlay-mapped fetch=4K trial=0 work=files wait_ms=45730 loop_longest_pause_ms=30 requests=1120 kib=4480 async_ready=0
run root=overlay-mapped fetch=4K trial=0 work=read wait_ms=20900 loop_longest_pause_ms=330 requests=513 kib=2052 async_ready=1
run root=overlay-mapped fetch=64K trial=0 ready_ms=469 first_ms=474 requests_ready=15 kib_ready=960 async_ready_boot=12 private_kib_ready=60 private_kib_end=596 overlay_setup_ms=0 requests_end=149 kib_end=9536
run root=overlay-mapped fetch=64K trial=0 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=256 async_ready=4
run root=overlay-mapped fetch=64K trial=0 work=meta wait_ms=690 loop_longest_pause_ms=30 requests=10 kib=640 async_ready=0
run root=overlay-mapped fetch=64K trial=0 work=files wait_ms=3670 loop_longest_pause_ms=30 requests=89 kib=5696 async_ready=0
run root=overlay-mapped fetch=64K trial=0 work=read wait_ms=1260 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=overlay-mapped fetch=2M trial=0 ready_ms=205 first_ms=210 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=8 private_kib_end=80 overlay_setup_ms=0 requests_end=20 kib_end=40960
run root=overlay-mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=0 work=files wait_ms=810 loop_longest_pause_ms=30 requests=18 kib=36864 async_ready=0
run root=overlay-mapped fetch=2M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=0 ready_ms=215 first_ms=221 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=20 overlay_setup_ms=10 requests_end=5 kib_end=40960
run root=overlay-mapped fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=0 work=meta wait_ms=330 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=0 work=files wait_ms=200 loop_longest_pause_ms=30 requests=3 kib=24576 async_ready=0
run root=overlay-mapped fetch=8M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 ready_ms=172 first_ms=177 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=0 private_kib_end=0 overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 work=meta wait_ms=330 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=156 first_ms=158 requests_ready=8 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 ready_ms=155 first_ms=158 requests_ready=6 kib_ready=49152 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=433 first_ms=457 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=189 kib_end=12480
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1250 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=1990 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=187 first_ms=189 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=22 kib_end=45056
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=390 loop_longest_pause_ms=20 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=188 first_ms=190 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=6 kib_end=49152
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=240 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=158 first_ms=160 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=0 kib_end=0
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2589 first_ms=2898 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=536 private_kib_end=11216 overlay_setup_ms=- requests_end=2804 kib_end=11216
run root=mapped fetch=4K trial=1 work=exec wait_ms=900 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31590 loop_longest_pause_ms=2510 requests=834 kib=3336 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48660 loop_longest_pause_ms=970 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21050 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=524 first_ms=547 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=80 private_kib_end=1576 overlay_setup_ms=- requests_end=207 kib_end=13248
run root=mapped fetch=64K trial=1 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2240 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4060 loop_longest_pause_ms=300 requests=104 kib=6656 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1350 loop_longest_pause_ms=40 requests=33 kib=2112 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=202 first_ms=206 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=16 private_kib_end=96 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=600 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=490 loop_longest_pause_ms=30 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=100 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=191 first_ms=193 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=32 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=360 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=170 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=154 first_ms=157 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=0 kib_end=0
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=4K trial=1 ready_ms=664 first_ms=689 requests_ready=25 kib_ready=856 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=30 requests_end=1361 kib_end=8276
run root=overlay-blk fetch=4K trial=1 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=172 async_ready=0
run root=overlay-blk fetch=4K trial=1 work=meta wait_ms=3870 loop_longest_pause_ms=20 requests=179 kib=716 async_ready=0
run root=overlay-blk fetch=4K trial=1 work=files wait_ms=22830 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=overlay-blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=overlay-blk fetch=64K trial=1 ready_ms=422 first_ms=428 requests_ready=13 kib_ready=1152 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=144 kib_end=9536
run root=overlay-blk fetch=64K trial=1 work=exec wait_ms=60 loop_longest_pause_ms=10 requests=1 kib=64 async_ready=0
run root=overlay-blk fetch=64K trial=1 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=10 kib=640 async_ready=0
run root=overlay-blk fetch=64K trial=1 work=files wait_ms=1960 loop_longest_pause_ms=10 requests=89 kib=5696 async_ready=0
run root=overlay-blk fetch=64K trial=1 work=read wait_ms=640 loop_longest_pause_ms=10 requests=31 kib=1984 async_ready=0
run root=overlay-blk fetch=2M trial=1 ready_ms=209 first_ms=216 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=20 requests_end=20 kib_end=40960
run root=overlay-blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=1 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=1 work=files wait_ms=550 loop_longest_pause_ms=30 requests=18 kib=36864 async_ready=0
run root=overlay-blk fetch=2M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=1 ready_ms=201 first_ms=208 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=5 kib_end=40960
run root=overlay-blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=1 work=files wait_ms=260 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=overlay-blk fetch=8M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 ready_ms=165 first_ms=172 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=20 requests_end=0 kib_end=0
run root=overlay-blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=4K trial=1 ready_ms=1905 first_ms=2216 requests_ready=85 kib_ready=340 async_ready_boot=92 private_kib_ready=400 private_kib_end=7820 overlay_setup_ms=10 requests_end=1955 kib_end=7820
run root=overlay-mapped fetch=4K trial=1 work=exec wait_ms=880 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=39
run root=overlay-mapped fetch=4K trial=1 work=meta wait_ms=7470 loop_longest_pause_ms=30 requests=180 kib=720 async_ready=1
run root=overlay-mapped fetch=4K trial=1 work=files wait_ms=45620 loop_longest_pause_ms=30 requests=1120 kib=4480 async_ready=0
run root=overlay-mapped fetch=4K trial=1 work=read wait_ms=20870 loop_longest_pause_ms=330 requests=513 kib=2052 async_ready=1
run root=overlay-mapped fetch=64K trial=1 ready_ms=481 first_ms=486 requests_ready=15 kib_ready=960 async_ready_boot=12 private_kib_ready=60 private_kib_end=596 overlay_setup_ms=0 requests_end=149 kib_end=9536
run root=overlay-mapped fetch=64K trial=1 work=exec wait_ms=130 loop_longest_pause_ms=10 requests=4 kib=256 async_ready=4
run root=overlay-mapped fetch=64K trial=1 work=meta wait_ms=690 loop_longest_pause_ms=30 requests=10 kib=640 async_ready=0
run root=overlay-mapped fetch=64K trial=1 work=files wait_ms=3690 loop_longest_pause_ms=30 requests=89 kib=5696 async_ready=0
run root=overlay-mapped fetch=64K trial=1 work=read wait_ms=1270 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=overlay-mapped fetch=2M trial=1 ready_ms=205 first_ms=210 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=8 private_kib_end=80 overlay_setup_ms=0 requests_end=20 kib_end=40960
run root=overlay-mapped fetch=2M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=1 work=files wait_ms=810 loop_longest_pause_ms=30 requests=18 kib=36864 async_ready=0
run root=overlay-mapped fetch=2M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=1 ready_ms=203 first_ms=208 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=20 overlay_setup_ms=0 requests_end=5 kib_end=40960
run root=overlay-mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=1 work=files wait_ms=200 loop_longest_pause_ms=20 requests=3 kib=24576 async_ready=0
run root=overlay-mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 ready_ms=160 first_ms=165 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=0 private_kib_end=0 overlay_setup_ms=0 requests_end=0 kib_end=0
run root=overlay-mapped fetch=all trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 work=files wait_ms=70 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=143 first_ms=145 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 ready_ms=138 first_ms=140 requests_ready=6 kib_ready=49152 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8Mahead trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=744 first_ms=766 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=1401 kib_end=10524
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4500 loop_longest_pause_ms=10 requests=213 kib=2820 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22820 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=193 first_ms=195 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=22 kib_end=45056
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=370 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=60 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=180 first_ms=182 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=6 kib_end=49152
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=140 first_ms=142 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=0 kib_end=0
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2582 first_ms=2890 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=536 private_kib_end=11220 overlay_setup_ms=- requests_end=2805 kib_end=11220
run root=mapped fetch=4K trial=2 work=exec wait_ms=920 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31600 loop_longest_pause_ms=2510 requests=835 kib=3340 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48710 loop_longest_pause_ms=970 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21080 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=516 first_ms=539 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=80 private_kib_end=1576 overlay_setup_ms=- requests_end=207 kib_end=13248
run root=mapped fetch=64K trial=2 work=exec wait_ms=90 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2220 loop_longest_pause_ms=70 requests=49 kib=3136 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4050 loop_longest_pause_ms=290 requests=104 kib=6656 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1360 loop_longest_pause_ms=40 requests=33 kib=2112 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=193 first_ms=196 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=16 private_kib_end=96 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=600 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=500 loop_longest_pause_ms=30 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=90 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=194 first_ms=198 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=32 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=370 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=170 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=149 first_ms=152 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=0 kib_end=0
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=4K trial=2 ready_ms=656 first_ms=681 requests_ready=25 kib_ready=856 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=20 requests_end=1361 kib_end=8276
run root=overlay-blk fetch=4K trial=2 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=172 async_ready=0
run root=overlay-blk fetch=4K trial=2 work=meta wait_ms=3850 loop_longest_pause_ms=20 requests=179 kib=716 async_ready=0
run root=overlay-blk fetch=4K trial=2 work=files wait_ms=22790 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=overlay-blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=overlay-blk fetch=64K trial=2 ready_ms=419 first_ms=424 requests_ready=13 kib_ready=1152 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=144 kib_end=9536
run root=overlay-blk fetch=64K trial=2 work=exec wait_ms=60 loop_longest_pause_ms=10 requests=1 kib=64 async_ready=0
run root=overlay-blk fetch=64K trial=2 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=10 kib=640 async_ready=0
run root=overlay-blk fetch=64K trial=2 work=files wait_ms=1950 loop_longest_pause_ms=10 requests=89 kib=5696 async_ready=0
run root=overlay-blk fetch=64K trial=2 work=read wait_ms=640 loop_longest_pause_ms=10 requests=31 kib=1984 async_ready=0
run root=overlay-blk fetch=2M trial=2 ready_ms=207 first_ms=213 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=20 kib_end=40960
run root=overlay-blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=2 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=2 work=files wait_ms=550 loop_longest_pause_ms=20 requests=18 kib=36864 async_ready=0
run root=overlay-blk fetch=2M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=2 ready_ms=205 first_ms=211 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=0 requests_end=5 kib_end=40960
run root=overlay-blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=2 work=files wait_ms=250 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=overlay-blk fetch=8M trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 ready_ms=165 first_ms=169 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=0 requests_end=0 kib_end=0
run root=overlay-blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=4K trial=2 ready_ms=1898 first_ms=2209 requests_ready=85 kib_ready=340 async_ready_boot=92 private_kib_ready=400 private_kib_end=7820 overlay_setup_ms=0 requests_end=1955 kib_end=7820
run root=overlay-mapped fetch=4K trial=2 work=exec wait_ms=870 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=39
run root=overlay-mapped fetch=4K trial=2 work=meta wait_ms=7520 loop_longest_pause_ms=30 requests=180 kib=720 async_ready=1
run root=overlay-mapped fetch=4K trial=2 work=files wait_ms=45590 loop_longest_pause_ms=30 requests=1120 kib=4480 async_ready=0
run root=overlay-mapped fetch=4K trial=2 work=read wait_ms=20850 loop_longest_pause_ms=330 requests=513 kib=2052 async_ready=1
run root=overlay-mapped fetch=64K trial=2 ready_ms=468 first_ms=473 requests_ready=15 kib_ready=960 async_ready_boot=12 private_kib_ready=60 private_kib_end=596 overlay_setup_ms=0 requests_end=149 kib_end=9536
run root=overlay-mapped fetch=64K trial=2 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=256 async_ready=4
run root=overlay-mapped fetch=64K trial=2 work=meta wait_ms=690 loop_longest_pause_ms=30 requests=10 kib=640 async_ready=0
run root=overlay-mapped fetch=64K trial=2 work=files wait_ms=3690 loop_longest_pause_ms=30 requests=89 kib=5696 async_ready=0
run root=overlay-mapped fetch=64K trial=2 work=read wait_ms=1270 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=overlay-mapped fetch=2M trial=2 ready_ms=208 first_ms=215 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=8 private_kib_end=80 overlay_setup_ms=10 requests_end=20 kib_end=40960
run root=overlay-mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=2 work=files wait_ms=810 loop_longest_pause_ms=30 requests=18 kib=36864 async_ready=0
run root=overlay-mapped fetch=2M trial=2 work=read wait_ms=30 loop_longest_pause_ms=20 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=2 ready_ms=200 first_ms=205 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=20 overlay_setup_ms=0 requests_end=5 kib_end=40960
run root=overlay-mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=2 work=files wait_ms=200 loop_longest_pause_ms=30 requests=3 kib=24576 async_ready=0
run root=overlay-mapped fetch=8M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 ready_ms=159 first_ms=164 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=0 private_kib_end=0 overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=145 first_ms=148 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=11 kib=22528 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 ready_ms=142 first_ms=145 requests_ready=6 kib_ready=49152 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=749 first_ms=771 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=1401 kib_end=10524
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4460 loop_longest_pause_ms=10 requests=213 kib=2820 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22760 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=433 first_ms=455 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=189 kib_end=12480
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1240 loop_longest_pause_ms=10 requests=49 kib=3136 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=1990 loop_longest_pause_ms=10 requests=91 kib=5824 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=749 (744..770) | first_command_ms=771 (766..791) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=1401 (1401..1401) | kib_at_end=10524 (10524..10524)
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..140) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4500 (4460..4550) | loop_longest_pause_ms=10 (10..30) | requests=213 (213..213) | kib=2820 (2820..2820) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22820 (22760..22850) | loop_longest_pause_ms=20 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=433 (433..433) | first_command_ms=455 (455..457) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=189 (189..189) | kib_at_end=12480 (12480..12480)
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1240 (1240..1250) | loop_longest_pause_ms=10 (10..10) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=1990 (1990..2000) | loop_longest_pause_ms=10 (10..10) | requests=91 (91..91) | kib=5824 (5824..5824) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=187 (186..193) | first_command_ms=189 (189..195) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=22 (22..22) | kib_at_end=45056 (45056..45056)
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..50) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=430 (420..430) | loop_longest_pause_ms=10 (10..10) | requests=8 (8..8) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=390 (370..390) | loop_longest_pause_ms=20 (10..20) | requests=10 (10..10) | kib=20480 (20480..20480) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=60 (60..60) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=182 (180..188) | first_command_ms=185 (182..190) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=6 (6..6) | kib_at_end=49152 (49152..49152)
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=300 (300..320) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=220 (200..240) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=143 (140..158) | first_command_ms=145 (142..160) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=270 (270..270) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=170 (170..180) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2582 (2564..2589) | first_command_ms=2890 (2874..2898) | requests_to_ready=119 (118..119) | kib_to_ready=476 (472..476) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=536 (532..536) | private_kib_at_end=11220 (11216..11220) | overlay_setup_ms=- | requests_at_end=2805 (2804..2805) | kib_at_end=11220 (11216..11220)
root=mapped fetch=4K      work=exec  | wait_ms=920 (900..920) | loop_longest_pause_ms=80 (80..80) | requests=43 (43..44) | kib=172 (172..176) | async_ready=39 (39..39)
root=mapped fetch=4K      work=meta  | wait_ms=31600 (31590..31630) | loop_longest_pause_ms=2510 (2510..2520) | requests=834 (834..835) | kib=3336 (3336..3340) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48660 (48660..48710) | loop_longest_pause_ms=970 (970..970) | requests=1271 (1271..1272) | kib=5084 (5084..5088) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21080 (21050..21110) | loop_longest_pause_ms=330 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=522 (516..524) | first_command_ms=545 (539..547) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=80 (80..80) | private_kib_at_end=1576 (1576..1576) | overlay_setup_ms=- | requests_at_end=207 (207..207) | kib_at_end=13248 (13248..13248)
root=mapped fetch=64K     work=exec  | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2230 (2220..2240) | loop_longest_pause_ms=70 (60..70) | requests=49 (49..49) | kib=3136 (3136..3136) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4050 (4030..4060) | loop_longest_pause_ms=300 (290..300) | requests=104 (104..104) | kib=6656 (6656..6656) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1350 (1350..1360) | loop_longest_pause_ms=40 (40..40) | requests=33 (33..33) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=193 (193..202) | first_command_ms=196 (196..206) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=96 (96..96) | overlay_setup_ms=- | requests_at_end=22 (22..22) | kib_at_end=45056 (45056..45056)
root=mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=600 (600..600) | loop_longest_pause_ms=30 (30..30) | requests=8 (8..8) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=500 (490..500) | loop_longest_pause_ms=30 (30..30) | requests=10 (10..10) | kib=20480 (20480..20480) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=100 (90..110) | loop_longest_pause_ms=20 (20..40) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=191 (189..194) | first_command_ms=193 (192..198) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=32 (32..32) | overlay_setup_ms=- | requests_at_end=6 (6..6) | kib_at_end=49152 (49152..49152)
root=mapped fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=360 (350..370) | loop_longest_pause_ms=20 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=170 (170..170) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=149 (140..154) | first_command_ms=152 (143..157) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8) | overlay_setup_ms=- | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=290 (270..300) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      | ready_ms=656 (651..664) | first_command_ms=681 (677..689) | requests_to_ready=25 (25..25) | kib_to_ready=856 (856..856) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=30 (20..30) | requests_at_end=1361 (1361..1361) | kib_at_end=8276 (8276..8276)
root=overlay-blk fetch=4K      work=exec  | wait_ms=120 (120..120) | loop_longest_pause_ms=10 (10..10) | requests=4 (4..4) | kib=172 (172..172) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      work=meta  | wait_ms=3850 (3770..3870) | loop_longest_pause_ms=20 (10..20) | requests=179 (179..179) | kib=716 (716..716) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      work=files | wait_ms=22790 (22760..22830) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      work=read  | wait_ms=660 (660..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     | ready_ms=422 (419..428) | first_command_ms=428 (424..434) | requests_to_ready=13 (13..13) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=10 (10..20) | requests_at_end=144 (144..144) | kib_at_end=9536 (9536..9536)
root=overlay-blk fetch=64K     work=exec  | wait_ms=60 (60..60) | loop_longest_pause_ms=10 (10..10) | requests=1 (1..1) | kib=64 (64..64) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     work=meta  | wait_ms=480 (480..500) | loop_longest_pause_ms=10 (10..10) | requests=10 (10..10) | kib=640 (640..640) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     work=files | wait_ms=1960 (1950..2010) | loop_longest_pause_ms=10 (10..20) | requests=89 (89..89) | kib=5696 (5696..5696) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     work=read  | wait_ms=640 (640..640) | loop_longest_pause_ms=10 (10..10) | requests=31 (31..31) | kib=1984 (1984..1984) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      | ready_ms=209 (207..215) | first_command_ms=216 (213..241) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=10 (10..20) | requests_at_end=20 (20..20) | kib_at_end=40960 (40960..40960)
root=overlay-blk fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      work=meta  | wait_ms=310 (290..310) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      work=files | wait_ms=550 (530..550) | loop_longest_pause_ms=20 (10..30) | requests=18 (18..18) | kib=36864 (36864..36864) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      | ready_ms=205 (201..215) | first_command_ms=211 (208..223) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=10 (0..10) | requests_at_end=5 (5..5) | kib_at_end=40960 (40960..40960)
root=overlay-blk fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      work=meta  | wait_ms=300 (300..300) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      work=files | wait_ms=250 (240..260) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      work=read  | wait_ms=30 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     | ready_ms=165 (165..174) | first_command_ms=172 (169..183) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=10 (0..20) | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=overlay-blk fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     work=meta  | wait_ms=300 (290..300) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     work=files | wait_ms=180 (170..180) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=4K      | ready_ms=1905 (1898..1919) | first_command_ms=2216 (2209..2234) | requests_to_ready=85 (85..85) | kib_to_ready=340 (340..340) | async_ready_at_first_command=92 (92..92) | private_kib_at_ready=400 (400..400) | private_kib_at_end=7820 (7820..7820) | overlay_setup_ms=10 (0..20) | requests_at_end=1955 (1955..1955) | kib_at_end=7820 (7820..7820)
root=overlay-mapped fetch=4K      work=exec  | wait_ms=880 (870..880) | loop_longest_pause_ms=80 (80..80) | requests=42 (42..42) | kib=168 (168..168) | async_ready=39 (39..39)
root=overlay-mapped fetch=4K      work=meta  | wait_ms=7520 (7470..7530) | loop_longest_pause_ms=30 (30..30) | requests=180 (180..180) | kib=720 (720..720) | async_ready=1 (1..1)
root=overlay-mapped fetch=4K      work=files | wait_ms=45620 (45590..45730) | loop_longest_pause_ms=30 (30..30) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=overlay-mapped fetch=4K      work=read  | wait_ms=20870 (20850..20900) | loop_longest_pause_ms=330 (330..330) | requests=513 (513..513) | kib=2052 (2052..2052) | async_ready=1 (1..1)
root=overlay-mapped fetch=64K     | ready_ms=469 (468..481) | first_command_ms=474 (473..486) | requests_to_ready=15 (15..15) | kib_to_ready=960 (960..960) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=60 (60..60) | private_kib_at_end=596 (596..596) | overlay_setup_ms=0 (0..0) | requests_at_end=149 (149..149) | kib_at_end=9536 (9536..9536)
root=overlay-mapped fetch=64K     work=exec  | wait_ms=120 (120..130) | loop_longest_pause_ms=10 (10..10) | requests=4 (4..4) | kib=256 (256..256) | async_ready=4 (4..4)
root=overlay-mapped fetch=64K     work=meta  | wait_ms=690 (690..690) | loop_longest_pause_ms=30 (30..30) | requests=10 (10..10) | kib=640 (640..640) | async_ready=0 (0..0)
root=overlay-mapped fetch=64K     work=files | wait_ms=3690 (3670..3690) | loop_longest_pause_ms=30 (30..30) | requests=89 (89..89) | kib=5696 (5696..5696) | async_ready=0 (0..0)
root=overlay-mapped fetch=64K     work=read  | wait_ms=1270 (1260..1270) | loop_longest_pause_ms=30 (30..30) | requests=31 (31..31) | kib=1984 (1984..1984) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      | ready_ms=205 (205..208) | first_command_ms=210 (210..215) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=80 (80..80) | overlay_setup_ms=0 (0..10) | requests_at_end=20 (20..20) | kib_at_end=40960 (40960..40960)
root=overlay-mapped fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      work=meta  | wait_ms=300 (290..300) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      work=files | wait_ms=810 (810..810) | loop_longest_pause_ms=30 (30..30) | requests=18 (18..18) | kib=36864 (36864..36864) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      work=read  | wait_ms=20 (10..30) | loop_longest_pause_ms=10 (10..20) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      | ready_ms=203 (200..215) | first_command_ms=208 (205..221) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=20 (20..20) | overlay_setup_ms=0 (0..10) | requests_at_end=5 (5..5) | kib_at_end=40960 (40960..40960)
root=overlay-mapped fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      work=meta  | wait_ms=300 (300..330) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      work=files | wait_ms=200 (200..200) | loop_longest_pause_ms=30 (20..30) | requests=3 (3..3) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     | ready_ms=160 (159..172) | first_command_ms=165 (164..177) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=0 (0..0) | private_kib_at_end=0 (0..0) | overlay_setup_ms=10 (0..10) | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=overlay-mapped fetch=all     work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     work=meta  | wait_ms=300 (300..330) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     work=files | wait_ms=80 (70..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=145 (143..156) | first_command_ms=148 (145..158) | requests_to_ready=7 (7..8) | kib_to_ready=14336 (14336..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8) | overlay_setup_ms=- | requests_at_end=22 (22..22) | kib_at_end=45056 (45056..45056)
root=mapped fetch=2Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..3) | kib=4096 (4096..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=270 (270..300) | loop_longest_pause_ms=10 (10..10) | requests=11 (10..11) | kib=22528 (20480..22528) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead | ready_ms=142 (138..155) | first_command_ms=145 (140..158) | requests_to_ready=6 (6..6) | kib_to_ready=49152 (49152..49152) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8) | overlay_setup_ms=- | requests_at_end=6 (6..6) | kib_at_end=49152 (49152..49152)
root=mapped fetch=8Mahead work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=meta  | wait_ms=280 (270..300) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=files | wait_ms=80 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
=== invocation 1 exit 0 end 2026-12-02T18:23:56Z load 24.20 19.65 17.67
=== invocation 2 start 2026-12-02T18:23:56Z load 24.20 19.65 17.67
RVISOR_VIVID_ROOTS=blk,mapped,overlay-blk,overlay-mapped RVISOR_VIVID_OVERLAY_OPTS=
overlay: lower_mib=40 upper_mib=64
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 files_a_dir=56 image_used_kib=39628 rc=0 files=8960
2Mahead: supplies 22 windows of 2 MiB, in the order a run before the trials asked
8Mahead: supplies 6 windows of 8 MiB, in the order a run before the trials asked
run root=blk fetch=4K trial=0 ready_ms=763 first_ms=785 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=1401 kib_end=10524
run root=blk fetch=4K trial=0 work=exec wait_ms=150 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=0 work=meta wait_ms=4510 loop_longest_pause_ms=20 requests=213 kib=2820 async_ready=0
run root=blk fetch=4K trial=0 work=files wait_ms=22750 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=0 work=read wait_ms=670 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=0 ready_ms=430 first_ms=453 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=192 kib_end=12672
run root=blk fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=0 work=meta wait_ms=1270 loop_longest_pause_ms=10 requests=50 kib=3200 async_ready=0
run root=blk fetch=64K trial=0 work=files wait_ms=2020 loop_longest_pause_ms=10 requests=93 kib=5952 async_ready=0
run root=blk fetch=64K trial=0 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=0 ready_ms=186 first_ms=188 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=22 kib_end=45056
run root=blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=0 work=meta wait_ms=430 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=0 work=files wait_ms=400 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=0 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=0 ready_ms=187 first_ms=190 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=6 kib_end=49152
run root=blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=0 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=files wait_ms=230 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 ready_ms=146 first_ms=148 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=0 kib_end=0
run root=blk fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=0 ready_ms=2599 first_ms=2910 requests_ready=119 kib_ready=476 async_ready_boot=90 private_kib_ready=536 private_kib_end=11216 overlay_setup_ms=- requests_end=2804 kib_end=11216
run root=mapped fetch=4K trial=0 work=exec wait_ms=910 loop_longest_pause_ms=80 requests=43 kib=172 async_ready=39
run root=mapped fetch=4K trial=0 work=meta wait_ms=31550 loop_longest_pause_ms=2500 requests=835 kib=3340 async_ready=1
run root=mapped fetch=4K trial=0 work=files wait_ms=48610 loop_longest_pause_ms=960 requests=1270 kib=5080 async_ready=0
run root=mapped fetch=4K trial=0 work=read wait_ms=21050 loop_longest_pause_ms=490 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=0 ready_ms=530 first_ms=554 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=80 private_kib_end=1580 overlay_setup_ms=- requests_end=210 kib_end=13440
run root=mapped fetch=64K trial=0 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=0 work=meta wait_ms=2270 loop_longest_pause_ms=70 requests=50 kib=3200 async_ready=0
run root=mapped fetch=64K trial=0 work=files wait_ms=4120 loop_longest_pause_ms=290 requests=106 kib=6784 async_ready=0
run root=mapped fetch=64K trial=0 work=read wait_ms=1350 loop_longest_pause_ms=40 requests=33 kib=2112 async_ready=0
run root=mapped fetch=2M trial=0 ready_ms=210 first_ms=213 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=16 private_kib_end=96 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=0 work=meta wait_ms=620 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=0 work=files wait_ms=500 loop_longest_pause_ms=30 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=0 work=read wait_ms=90 loop_longest_pause_ms=30 requests=2 kib=4096 async_ready=0
run root=mapped fetch=8M trial=0 ready_ms=198 first_ms=200 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=32 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=0 work=meta wait_ms=380 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=files wait_ms=170 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 ready_ms=150 first_ms=152 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=0 kib_end=0
run root=mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=4K trial=0 ready_ms=656 first_ms=681 requests_ready=25 kib_ready=856 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=30 requests_end=1361 kib_end=8276
run root=overlay-blk fetch=4K trial=0 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=172 async_ready=0
run root=overlay-blk fetch=4K trial=0 work=meta wait_ms=3750 loop_longest_pause_ms=10 requests=179 kib=716 async_ready=0
run root=overlay-blk fetch=4K trial=0 work=files wait_ms=22820 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=overlay-blk fetch=4K trial=0 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=overlay-blk fetch=64K trial=0 ready_ms=417 first_ms=422 requests_ready=13 kib_ready=1152 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=0 requests_end=144 kib_end=9536
run root=overlay-blk fetch=64K trial=0 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=1 kib=64 async_ready=0
run root=overlay-blk fetch=64K trial=0 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=10 kib=640 async_ready=0
run root=overlay-blk fetch=64K trial=0 work=files wait_ms=1950 loop_longest_pause_ms=10 requests=89 kib=5696 async_ready=0
run root=overlay-blk fetch=64K trial=0 work=read wait_ms=640 loop_longest_pause_ms=10 requests=31 kib=1984 async_ready=0
run root=overlay-blk fetch=2M trial=0 ready_ms=192 first_ms=197 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=0 requests_end=20 kib_end=40960
run root=overlay-blk fetch=2M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=0 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=0 work=files wait_ms=530 loop_longest_pause_ms=10 requests=18 kib=36864 async_ready=0
run root=overlay-blk fetch=2M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=0 ready_ms=196 first_ms=201 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=5 kib_end=40960
run root=overlay-blk fetch=8M trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=0 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=0 work=files wait_ms=230 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=overlay-blk fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 ready_ms=164 first_ms=169 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-blk fetch=all trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=0 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=4K trial=0 ready_ms=1921 first_ms=2232 requests_ready=85 kib_ready=340 async_ready_boot=92 private_kib_ready=400 private_kib_end=7820 overlay_setup_ms=10 requests_end=1955 kib_end=7820
run root=overlay-mapped fetch=4K trial=0 work=exec wait_ms=850 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=39
run root=overlay-mapped fetch=4K trial=0 work=meta wait_ms=7420 loop_longest_pause_ms=30 requests=180 kib=720 async_ready=1
run root=overlay-mapped fetch=4K trial=0 work=files wait_ms=45620 loop_longest_pause_ms=30 requests=1120 kib=4480 async_ready=0
run root=overlay-mapped fetch=4K trial=0 work=read wait_ms=20900 loop_longest_pause_ms=330 requests=513 kib=2052 async_ready=1
run root=overlay-mapped fetch=64K trial=0 ready_ms=473 first_ms=479 requests_ready=15 kib_ready=960 async_ready_boot=12 private_kib_ready=60 private_kib_end=596 overlay_setup_ms=10 requests_end=149 kib_end=9536
run root=overlay-mapped fetch=64K trial=0 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=256 async_ready=4
run root=overlay-mapped fetch=64K trial=0 work=meta wait_ms=700 loop_longest_pause_ms=30 requests=10 kib=640 async_ready=0
run root=overlay-mapped fetch=64K trial=0 work=files wait_ms=3690 loop_longest_pause_ms=30 requests=89 kib=5696 async_ready=0
run root=overlay-mapped fetch=64K trial=0 work=read wait_ms=1270 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=overlay-mapped fetch=2M trial=0 ready_ms=215 first_ms=220 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=8 private_kib_end=80 overlay_setup_ms=10 requests_end=20 kib_end=40960
run root=overlay-mapped fetch=2M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=0 work=meta wait_ms=340 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=0 work=files wait_ms=830 loop_longest_pause_ms=30 requests=18 kib=36864 async_ready=0
run root=overlay-mapped fetch=2M trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=0 ready_ms=221 first_ms=226 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=20 overlay_setup_ms=0 requests_end=5 kib_end=40960
run root=overlay-mapped fetch=8M trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=0 work=meta wait_ms=330 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=0 work=files wait_ms=200 loop_longest_pause_ms=30 requests=3 kib=24576 async_ready=0
run root=overlay-mapped fetch=8M trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 ready_ms=172 first_ms=177 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=0 private_kib_end=0 overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-mapped fetch=all trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 work=meta wait_ms=330 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 work=files wait_ms=70 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 ready_ms=162 first_ms=164 requests_ready=8 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2Mahead trial=0 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=0 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 ready_ms=166 first_ms=169 requests_ready=6 kib_ready=49152 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8Mahead trial=0 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=0 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=64K trial=1 ready_ms=446 first_ms=468 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=192 kib_end=12672
run root=blk fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=1 work=meta wait_ms=1280 loop_longest_pause_ms=10 requests=50 kib=3200 async_ready=0
run root=blk fetch=64K trial=1 work=files wait_ms=2050 loop_longest_pause_ms=10 requests=93 kib=5952 async_ready=0
run root=blk fetch=64K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
run root=blk fetch=2M trial=1 ready_ms=194 first_ms=196 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=22 kib_end=45056
run root=blk fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=1 work=meta wait_ms=440 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=1 work=files wait_ms=390 loop_longest_pause_ms=20 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=1 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=1 ready_ms=187 first_ms=190 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=6 kib_end=49152
run root=blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=1 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 ready_ms=148 first_ms=150 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=0 kib_end=0
run root=blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=files wait_ms=190 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=1 ready_ms=2571 first_ms=2881 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=532 private_kib_end=11220 overlay_setup_ms=- requests_end=2805 kib_end=11220
run root=mapped fetch=4K trial=1 work=exec wait_ms=930 loop_longest_pause_ms=80 requests=44 kib=176 async_ready=39
run root=mapped fetch=4K trial=1 work=meta wait_ms=31600 loop_longest_pause_ms=2510 requests=834 kib=3336 async_ready=1
run root=mapped fetch=4K trial=1 work=files wait_ms=48710 loop_longest_pause_ms=970 requests=1272 kib=5088 async_ready=0
run root=mapped fetch=4K trial=1 work=read wait_ms=21100 loop_longest_pause_ms=330 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=1 ready_ms=520 first_ms=543 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=80 private_kib_end=1580 overlay_setup_ms=- requests_end=210 kib_end=13440
run root=mapped fetch=64K trial=1 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=1 work=meta wait_ms=2270 loop_longest_pause_ms=60 requests=50 kib=3200 async_ready=0
run root=mapped fetch=64K trial=1 work=files wait_ms=4150 loop_longest_pause_ms=300 requests=106 kib=6784 async_ready=0
run root=mapped fetch=64K trial=1 work=read wait_ms=1360 loop_longest_pause_ms=40 requests=33 kib=2112 async_ready=0
run root=mapped fetch=2M trial=1 ready_ms=193 first_ms=196 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=16 private_kib_end=96 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=1 work=meta wait_ms=600 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=1 work=files wait_ms=490 loop_longest_pause_ms=30 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=1 work=read wait_ms=100 loop_longest_pause_ms=20 requests=2 kib=4096 async_ready=0
run root=mapped fetch=8M trial=1 ready_ms=188 first_ms=190 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=32 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=1 work=meta wait_ms=350 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=files wait_ms=170 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 ready_ms=140 first_ms=143 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=0 kib_end=0
run root=mapped fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=4K trial=1 ready_ms=661 first_ms=685 requests_ready=25 kib_ready=856 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=30 requests_end=1361 kib_end=8276
run root=overlay-blk fetch=4K trial=1 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=172 async_ready=0
run root=overlay-blk fetch=4K trial=1 work=meta wait_ms=3850 loop_longest_pause_ms=20 requests=179 kib=716 async_ready=0
run root=overlay-blk fetch=4K trial=1 work=files wait_ms=22790 loop_longest_pause_ms=10 requests=1120 kib=4480 async_ready=0
run root=overlay-blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=overlay-blk fetch=64K trial=1 ready_ms=421 first_ms=428 requests_ready=13 kib_ready=1152 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=144 kib_end=9536
run root=overlay-blk fetch=64K trial=1 work=exec wait_ms=50 loop_longest_pause_ms=10 requests=1 kib=64 async_ready=0
run root=overlay-blk fetch=64K trial=1 work=meta wait_ms=480 loop_longest_pause_ms=10 requests=10 kib=640 async_ready=0
run root=overlay-blk fetch=64K trial=1 work=files wait_ms=1960 loop_longest_pause_ms=10 requests=89 kib=5696 async_ready=0
run root=overlay-blk fetch=64K trial=1 work=read wait_ms=630 loop_longest_pause_ms=10 requests=31 kib=1984 async_ready=0
run root=overlay-blk fetch=2M trial=1 ready_ms=202 first_ms=209 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=20 kib_end=40960
run root=overlay-blk fetch=2M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=1 work=files wait_ms=540 loop_longest_pause_ms=10 requests=18 kib=36864 async_ready=0
run root=overlay-blk fetch=2M trial=1 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=1 ready_ms=190 first_ms=199 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=0 requests_end=5 kib_end=40960
run root=overlay-blk fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=1 work=files wait_ms=230 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=overlay-blk fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 ready_ms=149 first_ms=154 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=0 requests_end=0 kib_end=0
run root=overlay-blk fetch=all trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=4K trial=1 ready_ms=1898 first_ms=2211 requests_ready=85 kib_ready=340 async_ready_boot=92 private_kib_ready=400 private_kib_end=7820 overlay_setup_ms=10 requests_end=1955 kib_end=7820
run root=overlay-mapped fetch=4K trial=1 work=exec wait_ms=860 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=39
run root=overlay-mapped fetch=4K trial=1 work=meta wait_ms=7520 loop_longest_pause_ms=30 requests=180 kib=720 async_ready=1
run root=overlay-mapped fetch=4K trial=1 work=files wait_ms=45740 loop_longest_pause_ms=30 requests=1120 kib=4480 async_ready=0
run root=overlay-mapped fetch=4K trial=1 work=read wait_ms=20850 loop_longest_pause_ms=330 requests=513 kib=2052 async_ready=1
run root=overlay-mapped fetch=64K trial=1 ready_ms=472 first_ms=478 requests_ready=15 kib_ready=960 async_ready_boot=12 private_kib_ready=60 private_kib_end=596 overlay_setup_ms=0 requests_end=149 kib_end=9536
run root=overlay-mapped fetch=64K trial=1 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=256 async_ready=4
run root=overlay-mapped fetch=64K trial=1 work=meta wait_ms=700 loop_longest_pause_ms=30 requests=10 kib=640 async_ready=0
run root=overlay-mapped fetch=64K trial=1 work=files wait_ms=3690 loop_longest_pause_ms=30 requests=89 kib=5696 async_ready=0
run root=overlay-mapped fetch=64K trial=1 work=read wait_ms=1280 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=overlay-mapped fetch=2M trial=1 ready_ms=211 first_ms=218 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=8 private_kib_end=80 overlay_setup_ms=10 requests_end=20 kib_end=40960
run root=overlay-mapped fetch=2M trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=1 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=1 work=files wait_ms=830 loop_longest_pause_ms=30 requests=18 kib=36864 async_ready=0
run root=overlay-mapped fetch=2M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=1 ready_ms=228 first_ms=235 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=20 overlay_setup_ms=10 requests_end=5 kib_end=40960
run root=overlay-mapped fetch=8M trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=1 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=1 work=files wait_ms=200 loop_longest_pause_ms=20 requests=3 kib=24576 async_ready=0
run root=overlay-mapped fetch=8M trial=1 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 ready_ms=171 first_ms=178 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=0 private_kib_end=0 overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-mapped fetch=all trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 work=meta wait_ms=320 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 work=files wait_ms=70 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 ready_ms=160 first_ms=164 requests_ready=8 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2Mahead trial=1 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 ready_ms=156 first_ms=158 requests_ready=6 kib_ready=49152 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8Mahead trial=1 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=1 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=1 ready_ms=764 first_ms=786 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=1401 kib_end=10524
run root=blk fetch=4K trial=1 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=1 work=meta wait_ms=4500 loop_longest_pause_ms=20 requests=213 kib=2820 async_ready=0
run root=blk fetch=4K trial=1 work=files wait_ms=22790 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=1 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=2M trial=2 ready_ms=184 first_ms=186 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=22 kib_end=45056
run root=blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=2M trial=2 work=meta wait_ms=420 loop_longest_pause_ms=10 requests=8 kib=16384 async_ready=0
run root=blk fetch=2M trial=2 work=files wait_ms=370 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=blk fetch=2M trial=2 work=read wait_ms=70 loop_longest_pause_ms=10 requests=2 kib=4096 async_ready=0
run root=blk fetch=8M trial=2 ready_ms=179 first_ms=181 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=6 kib_end=49152
run root=blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=files wait_ms=220 loop_longest_pause_ms=10 requests=2 kib=16384 async_ready=0
run root=blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 ready_ms=135 first_ms=137 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=0 kib_end=0
run root=blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=files wait_ms=180 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=all trial=2 work=read wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=4K trial=2 ready_ms=2546 first_ms=2855 requests_ready=118 kib_ready=472 async_ready_boot=90 private_kib_ready=532 private_kib_end=11216 overlay_setup_ms=- requests_end=2804 kib_end=11216
run root=mapped fetch=4K trial=2 work=exec wait_ms=940 loop_longest_pause_ms=80 requests=44 kib=176 async_ready=39
run root=mapped fetch=4K trial=2 work=meta wait_ms=31650 loop_longest_pause_ms=2510 requests=834 kib=3336 async_ready=1
run root=mapped fetch=4K trial=2 work=files wait_ms=48650 loop_longest_pause_ms=970 requests=1271 kib=5084 async_ready=0
run root=mapped fetch=4K trial=2 work=read wait_ms=21120 loop_longest_pause_ms=340 requests=522 kib=2088 async_ready=1
run root=mapped fetch=64K trial=2 ready_ms=520 first_ms=543 requests_ready=18 kib_ready=1152 async_ready_boot=12 private_kib_ready=80 private_kib_end=1580 overlay_setup_ms=- requests_end=210 kib_end=13440
run root=mapped fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=2
run root=mapped fetch=64K trial=2 work=meta wait_ms=2270 loop_longest_pause_ms=70 requests=50 kib=3200 async_ready=0
run root=mapped fetch=64K trial=2 work=files wait_ms=4120 loop_longest_pause_ms=290 requests=106 kib=6784 async_ready=0
run root=mapped fetch=64K trial=2 work=read wait_ms=1350 loop_longest_pause_ms=40 requests=33 kib=2112 async_ready=0
run root=mapped fetch=2M trial=2 ready_ms=193 first_ms=195 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=16 private_kib_end=96 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2M trial=2 work=meta wait_ms=610 loop_longest_pause_ms=30 requests=8 kib=16384 async_ready=0
run root=mapped fetch=2M trial=2 work=files wait_ms=500 loop_longest_pause_ms=20 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2M trial=2 work=read wait_ms=110 loop_longest_pause_ms=30 requests=2 kib=4096 async_ready=0
run root=mapped fetch=8M trial=2 ready_ms=220 first_ms=222 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=16 private_kib_end=32 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8M trial=2 work=meta wait_ms=370 loop_longest_pause_ms=30 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=files wait_ms=170 loop_longest_pause_ms=20 requests=2 kib=16384 async_ready=0
run root=mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 ready_ms=144 first_ms=146 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=0 kib_end=0
run root=mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=4K trial=2 ready_ms=661 first_ms=686 requests_ready=25 kib_ready=856 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=30 requests_end=1361 kib_end=8276
run root=overlay-blk fetch=4K trial=2 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=172 async_ready=0
run root=overlay-blk fetch=4K trial=2 work=meta wait_ms=3810 loop_longest_pause_ms=10 requests=179 kib=716 async_ready=0
run root=overlay-blk fetch=4K trial=2 work=files wait_ms=22780 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=overlay-blk fetch=4K trial=2 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=overlay-blk fetch=64K trial=2 ready_ms=420 first_ms=425 requests_ready=13 kib_ready=1152 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=144 kib_end=9536
run root=overlay-blk fetch=64K trial=2 work=exec wait_ms=60 loop_longest_pause_ms=10 requests=1 kib=64 async_ready=0
run root=overlay-blk fetch=64K trial=2 work=meta wait_ms=470 loop_longest_pause_ms=10 requests=10 kib=640 async_ready=0
run root=overlay-blk fetch=64K trial=2 work=files wait_ms=1950 loop_longest_pause_ms=10 requests=89 kib=5696 async_ready=0
run root=overlay-blk fetch=64K trial=2 work=read wait_ms=640 loop_longest_pause_ms=10 requests=31 kib=1984 async_ready=0
run root=overlay-blk fetch=2M trial=2 ready_ms=192 first_ms=197 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=20 kib_end=40960
run root=overlay-blk fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=2 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=2M trial=2 work=files wait_ms=540 loop_longest_pause_ms=10 requests=18 kib=36864 async_ready=0
run root=overlay-blk fetch=2M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=2 ready_ms=188 first_ms=193 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=0 requests_end=5 kib_end=40960
run root=overlay-blk fetch=8M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=2 work=meta wait_ms=270 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=8M trial=2 work=files wait_ms=230 loop_longest_pause_ms=10 requests=3 kib=24576 async_ready=0
run root=overlay-blk fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 ready_ms=141 first_ms=147 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-blk fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 work=files wait_ms=170 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-blk fetch=all trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=4K trial=2 ready_ms=1885 first_ms=2195 requests_ready=85 kib_ready=340 async_ready_boot=92 private_kib_ready=400 private_kib_end=7820 overlay_setup_ms=10 requests_end=1955 kib_end=7820
run root=overlay-mapped fetch=4K trial=2 work=exec wait_ms=870 loop_longest_pause_ms=80 requests=42 kib=168 async_ready=39
run root=overlay-mapped fetch=4K trial=2 work=meta wait_ms=7500 loop_longest_pause_ms=30 requests=180 kib=720 async_ready=1
run root=overlay-mapped fetch=4K trial=2 work=files wait_ms=45580 loop_longest_pause_ms=40 requests=1120 kib=4480 async_ready=0
run root=overlay-mapped fetch=4K trial=2 work=read wait_ms=20880 loop_longest_pause_ms=330 requests=513 kib=2052 async_ready=1
run root=overlay-mapped fetch=64K trial=2 ready_ms=468 first_ms=472 requests_ready=15 kib_ready=960 async_ready_boot=12 private_kib_ready=60 private_kib_end=596 overlay_setup_ms=0 requests_end=149 kib_end=9536
run root=overlay-mapped fetch=64K trial=2 work=exec wait_ms=120 loop_longest_pause_ms=10 requests=4 kib=256 async_ready=4
run root=overlay-mapped fetch=64K trial=2 work=meta wait_ms=690 loop_longest_pause_ms=30 requests=10 kib=640 async_ready=0
run root=overlay-mapped fetch=64K trial=2 work=files wait_ms=3690 loop_longest_pause_ms=30 requests=89 kib=5696 async_ready=0
run root=overlay-mapped fetch=64K trial=2 work=read wait_ms=1270 loop_longest_pause_ms=30 requests=31 kib=1984 async_ready=0
run root=overlay-mapped fetch=2M trial=2 ready_ms=207 first_ms=212 requests_ready=2 kib_ready=4096 async_ready_boot=1 private_kib_ready=8 private_kib_end=80 overlay_setup_ms=0 requests_end=20 kib_end=40960
run root=overlay-mapped fetch=2M trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=2 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=2M trial=2 work=files wait_ms=830 loop_longest_pause_ms=30 requests=18 kib=36864 async_ready=0
run root=overlay-mapped fetch=2M trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=2 ready_ms=207 first_ms=212 requests_ready=2 kib_ready=16384 async_ready_boot=1 private_kib_ready=8 private_kib_end=20 overlay_setup_ms=0 requests_end=5 kib_end=40960
run root=overlay-mapped fetch=8M trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=2 work=meta wait_ms=300 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=8M trial=2 work=files wait_ms=200 loop_longest_pause_ms=20 requests=3 kib=24576 async_ready=0
run root=overlay-mapped fetch=8M trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 ready_ms=159 first_ms=165 requests_ready=0 kib_ready=0 async_ready_boot=1 private_kib_ready=0 private_kib_end=0 overlay_setup_ms=10 requests_end=0 kib_end=0
run root=overlay-mapped fetch=all trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 work=meta wait_ms=310 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=overlay-mapped fetch=all trial=2 work=read wait_ms=10 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 ready_ms=151 first_ms=153 requests_ready=7 kib_ready=14336 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=22 kib_end=45056
run root=mapped fetch=2Mahead trial=2 work=exec wait_ms=30 loop_longest_pause_ms=10 requests=3 kib=6144 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=meta wait_ms=280 loop_longest_pause_ms=10 requests=10 kib=20480 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=files wait_ms=90 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=2Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 ready_ms=154 first_ms=157 requests_ready=6 kib_ready=49152 async_ready_boot=1 private_kib_ready=8 private_kib_end=8 overlay_setup_ms=- requests_end=6 kib_end=49152
run root=mapped fetch=8Mahead trial=2 work=exec wait_ms=40 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=meta wait_ms=290 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=files wait_ms=80 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=mapped fetch=8Mahead trial=2 work=read wait_ms=20 loop_longest_pause_ms=10 requests=0 kib=0 async_ready=0
run root=blk fetch=4K trial=2 ready_ms=751 first_ms=773 requests_ready=30 kib_ready=996 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=1401 kib_end=10524
run root=blk fetch=4K trial=2 work=exec wait_ms=140 loop_longest_pause_ms=10 requests=5 kib=176 async_ready=0
run root=blk fetch=4K trial=2 work=meta wait_ms=4480 loop_longest_pause_ms=10 requests=213 kib=2820 async_ready=0
run root=blk fetch=4K trial=2 work=files wait_ms=22800 loop_longest_pause_ms=20 requests=1120 kib=4480 async_ready=0
run root=blk fetch=4K trial=2 work=read wait_ms=660 loop_longest_pause_ms=10 requests=32 kib=2048 async_ready=0
run root=blk fetch=64K trial=2 ready_ms=439 first_ms=461 requests_ready=14 kib_ready=1216 async_ready_boot=1 private_kib_ready=- private_kib_end=- overlay_setup_ms=- requests_end=192 kib_end=12672
run root=blk fetch=64K trial=2 work=exec wait_ms=80 loop_longest_pause_ms=10 requests=2 kib=128 async_ready=0
run root=blk fetch=64K trial=2 work=meta wait_ms=1260 loop_longest_pause_ms=10 requests=50 kib=3200 async_ready=0
run root=blk fetch=64K trial=2 work=files wait_ms=2040 loop_longest_pause_ms=10 requests=93 kib=5952 async_ready=0
run root=blk fetch=64K trial=2 work=read wait_ms=650 loop_longest_pause_ms=10 requests=32 kib=2112 async_ready=0
summary: median (min..max) over 3 runs
root=blk    fetch=4K      | ready_ms=763 (751..764) | first_command_ms=785 (773..786) | requests_to_ready=30 (30..30) | kib_to_ready=996 (996..996) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=1401 (1401..1401) | kib_at_end=10524 (10524..10524)
root=blk    fetch=4K      work=exec  | wait_ms=140 (140..150) | loop_longest_pause_ms=10 (10..10) | requests=5 (5..5) | kib=176 (176..176) | async_ready=0 (0..0)
root=blk    fetch=4K      work=meta  | wait_ms=4500 (4480..4510) | loop_longest_pause_ms=20 (10..20) | requests=213 (213..213) | kib=2820 (2820..2820) | async_ready=0 (0..0)
root=blk    fetch=4K      work=files | wait_ms=22790 (22750..22800) | loop_longest_pause_ms=20 (20..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=blk    fetch=4K      work=read  | wait_ms=660 (660..670) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=blk    fetch=64K     | ready_ms=439 (430..446) | first_command_ms=461 (453..468) | requests_to_ready=14 (14..14) | kib_to_ready=1216 (1216..1216) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=192 (192..192) | kib_at_end=12672 (12672..12672)
root=blk    fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=0 (0..0)
root=blk    fetch=64K     work=meta  | wait_ms=1270 (1260..1280) | loop_longest_pause_ms=10 (10..10) | requests=50 (50..50) | kib=3200 (3200..3200) | async_ready=0 (0..0)
root=blk    fetch=64K     work=files | wait_ms=2040 (2020..2050) | loop_longest_pause_ms=10 (10..10) | requests=93 (93..93) | kib=5952 (5952..5952) | async_ready=0 (0..0)
root=blk    fetch=64K     work=read  | wait_ms=650 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=blk    fetch=2M      | ready_ms=186 (184..194) | first_command_ms=188 (186..196) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=22 (22..22) | kib_at_end=45056 (45056..45056)
root=blk    fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=2M      work=meta  | wait_ms=430 (420..440) | loop_longest_pause_ms=10 (10..10) | requests=8 (8..8) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=2M      work=files | wait_ms=390 (370..400) | loop_longest_pause_ms=10 (10..20) | requests=10 (10..10) | kib=20480 (20480..20480) | async_ready=0 (0..0)
root=blk    fetch=2M      work=read  | wait_ms=70 (70..70) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=blk    fetch=8M      | ready_ms=187 (179..187) | first_command_ms=190 (181..190) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=6 (6..6) | kib_at_end=49152 (49152..49152)
root=blk    fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=8M      work=meta  | wait_ms=310 (300..310) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=files | wait_ms=220 (220..230) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=blk    fetch=8M      work=read  | wait_ms=30 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     | ready_ms=146 (135..148) | first_command_ms=148 (137..150) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=- | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=blk    fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=meta  | wait_ms=270 (270..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=files | wait_ms=180 (170..190) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=blk    fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=4K      | ready_ms=2571 (2546..2599) | first_command_ms=2881 (2855..2910) | requests_to_ready=118 (118..119) | kib_to_ready=472 (472..476) | async_ready_at_first_command=90 (90..90) | private_kib_at_ready=532 (532..536) | private_kib_at_end=11216 (11216..11220) | overlay_setup_ms=- | requests_at_end=2804 (2804..2805) | kib_at_end=11216 (11216..11220)
root=mapped fetch=4K      work=exec  | wait_ms=930 (910..940) | loop_longest_pause_ms=80 (80..80) | requests=44 (43..44) | kib=176 (172..176) | async_ready=39 (39..39)
root=mapped fetch=4K      work=meta  | wait_ms=31600 (31550..31650) | loop_longest_pause_ms=2510 (2500..2510) | requests=834 (834..835) | kib=3336 (3336..3340) | async_ready=1 (1..1)
root=mapped fetch=4K      work=files | wait_ms=48650 (48610..48710) | loop_longest_pause_ms=970 (960..970) | requests=1271 (1270..1272) | kib=5084 (5080..5088) | async_ready=0 (0..0)
root=mapped fetch=4K      work=read  | wait_ms=21100 (21050..21120) | loop_longest_pause_ms=340 (330..490) | requests=522 (522..522) | kib=2088 (2088..2088) | async_ready=1 (1..1)
root=mapped fetch=64K     | ready_ms=520 (520..530) | first_command_ms=543 (543..554) | requests_to_ready=18 (18..18) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=80 (80..80) | private_kib_at_end=1580 (1580..1580) | overlay_setup_ms=- | requests_at_end=210 (210..210) | kib_at_end=13440 (13440..13440)
root=mapped fetch=64K     work=exec  | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..2) | kib=128 (128..128) | async_ready=2 (2..2)
root=mapped fetch=64K     work=meta  | wait_ms=2270 (2270..2270) | loop_longest_pause_ms=70 (60..70) | requests=50 (50..50) | kib=3200 (3200..3200) | async_ready=0 (0..0)
root=mapped fetch=64K     work=files | wait_ms=4120 (4120..4150) | loop_longest_pause_ms=290 (290..300) | requests=106 (106..106) | kib=6784 (6784..6784) | async_ready=0 (0..0)
root=mapped fetch=64K     work=read  | wait_ms=1350 (1350..1360) | loop_longest_pause_ms=40 (40..40) | requests=33 (33..33) | kib=2112 (2112..2112) | async_ready=0 (0..0)
root=mapped fetch=2M      | ready_ms=193 (193..210) | first_command_ms=196 (195..213) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=96 (96..96) | overlay_setup_ms=- | requests_at_end=22 (22..22) | kib_at_end=45056 (45056..45056)
root=mapped fetch=2M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2M      work=meta  | wait_ms=610 (600..620) | loop_longest_pause_ms=30 (30..30) | requests=8 (8..8) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=2M      work=files | wait_ms=500 (490..500) | loop_longest_pause_ms=30 (20..30) | requests=10 (10..10) | kib=20480 (20480..20480) | async_ready=0 (0..0)
root=mapped fetch=2M      work=read  | wait_ms=100 (90..110) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=4096 (4096..4096) | async_ready=0 (0..0)
root=mapped fetch=8M      | ready_ms=198 (188..220) | first_command_ms=200 (190..222) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=16 (16..16) | private_kib_at_end=32 (32..32) | overlay_setup_ms=- | requests_at_end=6 (6..6) | kib_at_end=49152 (49152..49152)
root=mapped fetch=8M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8M      work=meta  | wait_ms=370 (350..380) | loop_longest_pause_ms=30 (20..30) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=files | wait_ms=170 (170..170) | loop_longest_pause_ms=20 (20..20) | requests=2 (2..2) | kib=16384 (16384..16384) | async_ready=0 (0..0)
root=mapped fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     | ready_ms=144 (140..150) | first_command_ms=146 (143..152) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8) | overlay_setup_ms=- | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=mapped fetch=all     work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=meta  | wait_ms=280 (270..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=all     work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      | ready_ms=661 (656..661) | first_command_ms=685 (681..686) | requests_to_ready=25 (25..25) | kib_to_ready=856 (856..856) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=30 (30..30) | requests_at_end=1361 (1361..1361) | kib_at_end=8276 (8276..8276)
root=overlay-blk fetch=4K      work=exec  | wait_ms=120 (120..120) | loop_longest_pause_ms=10 (10..10) | requests=4 (4..4) | kib=172 (172..172) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      work=meta  | wait_ms=3810 (3750..3850) | loop_longest_pause_ms=10 (10..20) | requests=179 (179..179) | kib=716 (716..716) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      work=files | wait_ms=22790 (22780..22820) | loop_longest_pause_ms=20 (10..20) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=overlay-blk fetch=4K      work=read  | wait_ms=660 (650..660) | loop_longest_pause_ms=10 (10..10) | requests=32 (32..32) | kib=2048 (2048..2048) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     | ready_ms=420 (417..421) | first_command_ms=425 (422..428) | requests_to_ready=13 (13..13) | kib_to_ready=1152 (1152..1152) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=10 (0..10) | requests_at_end=144 (144..144) | kib_at_end=9536 (9536..9536)
root=overlay-blk fetch=64K     work=exec  | wait_ms=50 (50..60) | loop_longest_pause_ms=10 (10..10) | requests=1 (1..1) | kib=64 (64..64) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     work=meta  | wait_ms=480 (470..480) | loop_longest_pause_ms=10 (10..10) | requests=10 (10..10) | kib=640 (640..640) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     work=files | wait_ms=1950 (1950..1960) | loop_longest_pause_ms=10 (10..10) | requests=89 (89..89) | kib=5696 (5696..5696) | async_ready=0 (0..0)
root=overlay-blk fetch=64K     work=read  | wait_ms=640 (630..640) | loop_longest_pause_ms=10 (10..10) | requests=31 (31..31) | kib=1984 (1984..1984) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      | ready_ms=192 (192..202) | first_command_ms=197 (197..209) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=10 (0..10) | requests_at_end=20 (20..20) | kib_at_end=40960 (40960..40960)
root=overlay-blk fetch=2M      work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      work=meta  | wait_ms=280 (280..280) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      work=files | wait_ms=540 (530..540) | loop_longest_pause_ms=10 (10..10) | requests=18 (18..18) | kib=36864 (36864..36864) | async_ready=0 (0..0)
root=overlay-blk fetch=2M      work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      | ready_ms=190 (188..196) | first_command_ms=199 (193..201) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=0 (0..10) | requests_at_end=5 (5..5) | kib_at_end=40960 (40960..40960)
root=overlay-blk fetch=8M      work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      work=meta  | wait_ms=280 (270..290) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      work=files | wait_ms=230 (230..230) | loop_longest_pause_ms=10 (10..10) | requests=3 (3..3) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=overlay-blk fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     | ready_ms=149 (141..164) | first_command_ms=154 (147..169) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=- | private_kib_at_end=- | overlay_setup_ms=10 (0..10) | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=overlay-blk fetch=all     work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     work=meta  | wait_ms=290 (280..300) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     work=files | wait_ms=170 (170..180) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-blk fetch=all     work=read  | wait_ms=20 (20..30) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=4K      | ready_ms=1898 (1885..1921) | first_command_ms=2211 (2195..2232) | requests_to_ready=85 (85..85) | kib_to_ready=340 (340..340) | async_ready_at_first_command=92 (92..92) | private_kib_at_ready=400 (400..400) | private_kib_at_end=7820 (7820..7820) | overlay_setup_ms=10 (10..10) | requests_at_end=1955 (1955..1955) | kib_at_end=7820 (7820..7820)
root=overlay-mapped fetch=4K      work=exec  | wait_ms=860 (850..870) | loop_longest_pause_ms=80 (80..80) | requests=42 (42..42) | kib=168 (168..168) | async_ready=39 (39..39)
root=overlay-mapped fetch=4K      work=meta  | wait_ms=7500 (7420..7520) | loop_longest_pause_ms=30 (30..30) | requests=180 (180..180) | kib=720 (720..720) | async_ready=1 (1..1)
root=overlay-mapped fetch=4K      work=files | wait_ms=45620 (45580..45740) | loop_longest_pause_ms=30 (30..40) | requests=1120 (1120..1120) | kib=4480 (4480..4480) | async_ready=0 (0..0)
root=overlay-mapped fetch=4K      work=read  | wait_ms=20880 (20850..20900) | loop_longest_pause_ms=330 (330..330) | requests=513 (513..513) | kib=2052 (2052..2052) | async_ready=1 (1..1)
root=overlay-mapped fetch=64K     | ready_ms=472 (468..473) | first_command_ms=478 (472..479) | requests_to_ready=15 (15..15) | kib_to_ready=960 (960..960) | async_ready_at_first_command=12 (12..12) | private_kib_at_ready=60 (60..60) | private_kib_at_end=596 (596..596) | overlay_setup_ms=0 (0..10) | requests_at_end=149 (149..149) | kib_at_end=9536 (9536..9536)
root=overlay-mapped fetch=64K     work=exec  | wait_ms=120 (120..120) | loop_longest_pause_ms=10 (10..10) | requests=4 (4..4) | kib=256 (256..256) | async_ready=4 (4..4)
root=overlay-mapped fetch=64K     work=meta  | wait_ms=700 (690..700) | loop_longest_pause_ms=30 (30..30) | requests=10 (10..10) | kib=640 (640..640) | async_ready=0 (0..0)
root=overlay-mapped fetch=64K     work=files | wait_ms=3690 (3690..3690) | loop_longest_pause_ms=30 (30..30) | requests=89 (89..89) | kib=5696 (5696..5696) | async_ready=0 (0..0)
root=overlay-mapped fetch=64K     work=read  | wait_ms=1270 (1270..1280) | loop_longest_pause_ms=30 (30..30) | requests=31 (31..31) | kib=1984 (1984..1984) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      | ready_ms=211 (207..215) | first_command_ms=218 (212..220) | requests_to_ready=2 (2..2) | kib_to_ready=4096 (4096..4096) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=80 (80..80) | overlay_setup_ms=10 (0..10) | requests_at_end=20 (20..20) | kib_at_end=40960 (40960..40960)
root=overlay-mapped fetch=2M      work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      work=meta  | wait_ms=320 (310..340) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      work=files | wait_ms=830 (830..830) | loop_longest_pause_ms=30 (30..30) | requests=18 (18..18) | kib=36864 (36864..36864) | async_ready=0 (0..0)
root=overlay-mapped fetch=2M      work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      | ready_ms=221 (207..228) | first_command_ms=226 (212..235) | requests_to_ready=2 (2..2) | kib_to_ready=16384 (16384..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=20 (20..20) | overlay_setup_ms=0 (0..10) | requests_at_end=5 (5..5) | kib_at_end=40960 (40960..40960)
root=overlay-mapped fetch=8M      work=exec  | wait_ms=30 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      work=meta  | wait_ms=320 (300..330) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      work=files | wait_ms=200 (200..200) | loop_longest_pause_ms=20 (20..30) | requests=3 (3..3) | kib=24576 (24576..24576) | async_ready=0 (0..0)
root=overlay-mapped fetch=8M      work=read  | wait_ms=20 (20..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     | ready_ms=171 (159..172) | first_command_ms=177 (165..178) | requests_to_ready=0 (0..0) | kib_to_ready=0 (0..0) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=0 (0..0) | private_kib_at_end=0 (0..0) | overlay_setup_ms=10 (10..10) | requests_at_end=0 (0..0) | kib_at_end=0 (0..0)
root=overlay-mapped fetch=all     work=exec  | wait_ms=40 (30..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     work=meta  | wait_ms=320 (310..330) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     work=files | wait_ms=70 (70..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=overlay-mapped fetch=all     work=read  | wait_ms=10 (10..10) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead | ready_ms=160 (151..162) | first_command_ms=164 (153..164) | requests_to_ready=8 (7..8) | kib_to_ready=16384 (14336..16384) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8) | overlay_setup_ms=- | requests_at_end=22 (22..22) | kib_at_end=45056 (45056..45056)
root=mapped fetch=2Mahead work=exec  | wait_ms=30 (30..30) | loop_longest_pause_ms=10 (10..10) | requests=2 (2..3) | kib=4096 (4096..6144) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=meta  | wait_ms=300 (280..300) | loop_longest_pause_ms=10 (10..10) | requests=10 (10..10) | kib=20480 (20480..20480) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=files | wait_ms=90 (80..90) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=2Mahead work=read  | wait_ms=20 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead | ready_ms=156 (154..166) | first_command_ms=158 (157..169) | requests_to_ready=6 (6..6) | kib_to_ready=49152 (49152..49152) | async_ready_at_first_command=1 (1..1) | private_kib_at_ready=8 (8..8) | private_kib_at_end=8 (8..8) | overlay_setup_ms=- | requests_at_end=6 (6..6) | kib_at_end=49152 (49152..49152)
root=mapped fetch=8Mahead work=exec  | wait_ms=40 (40..40) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=meta  | wait_ms=300 (290..300) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
=== invocation 2 exit 0 end 2026-12-02T18:37:56Z load 9.27 15.76 18.02
```

</details>
