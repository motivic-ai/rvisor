# `rvisor-vivid` Benchmarks

## Partial-restore paging strategy: worker-overlapped async `fetch_image_ranges` vs monitor-only UFFD demand paging (`restore_partial`, #1788)

Compares six restore arms in the same invocation on a 256 MiB / 1 vCPU Vivid Linux guest holding 4 MiB of random bytes in `/tmp/held` (26.27 MiB non-zero guest RAM across four 8 MiB-capped blobs, simulated 20 ms per origin read/head/manifest):
- `mapped`: local private file COW (`restore_mapped`).
- `partial-resident`: pager cache pre-warmed (all 4 blobs resident).
- `partial-cold`: monitor-only `userfaultfd` demand paging (`RamRestorePlan` + `RamRestoreResolver`, zero prefetch).
- `partial-prefetch`: synchronous `fetch_image_ranges(restore_touched_ranges)` before `RamRestorePlan::build`.
- `partial-async-prefetch`: worker-overlapped background thread running `fetch_image_ranges(restore_touched_ranges)` on a second `PagerClient` concurrently with `RamRestorePlan::build`, `restore_partial`, and `prepared.start()`.
- `partial-replay`: upfront replay of 67 profiled first-touch ranges before starting vCPUs.

### Environment

- **Machine:** AMD Ryzen 7 9700X (x86-64, 15 vCPUs, 47 GiB RAM, nested KVM VM with `/dev/kvm` and `/dev/userfaultfd`; not bare metal)
- **OS:** Ubuntu 22.04 LTS, Linux `6.8.0-149-generic` x86_64 (`ext4` workdir)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimised)
- **Measured commit:** `dc7bdd917` (two back-to-back invocations of `TRIALS=5`)

Not measured here: bare-metal x86-64 Linux, arm64 Linux, and multi-vCPU (>1 vCPU) snapshots.

### Command

```sh
RVISOR_VIVID_FIXTURE=target/fixtures/x86_64-vivid \
RVISOR_VIVID_TRIALS=5 RVISOR_VIVID_ORIGIN_DELAY_MS=20 \
cargo bench -p rvisor-vivid --bench restore_partial
```

### Two-Run Summary (5 trials/arm per run; median with min–max)

| Arm | Run 1 `restore_ms` | Run 1 `first_reply_ms` | Run 2 `restore_ms` | Run 2 `first_reply_ms` | Restore / First / End Demand Faults (med) | Upstream Fetches |
|---|---:|---:|---:|---:|---:|---:|
| `mapped` | 0.60 (0.57–1.04) | 10.50 (10.10–10.91) | 0.85 (0.83–1.00) | 11.26 (10.09–11.64) | — | — |
| `partial-resident` | 2.17 (1.91–2.22) | 11.23 (10.92–11.68) | 2.34 (2.12–2.59) | 11.89 (11.36–12.48) | 0 / 0 / 0 | 0 |
| `partial-cold` | 66.90 (66.46–68.88) | 277.51 (273.62–280.15) | 67.24 (66.91–68.50) | 277.04 (273.47–280.01) | 1 / 69 / 90–91 | 4 |
| `partial-prefetch` | 67.70 (66.98–68.02) | 275.97 (272.91–276.56) | 67.62 (67.00–68.81) | 277.15 (274.78–277.50) | 0 / 51 / 70–71 | 4 |
| `partial-async-prefetch` | 67.05 (65.87–67.62) | 275.78 (274.87–277.08) | 66.98 (65.76–68.13) | 276.12 (274.51–278.38) | 1 / 67–69 / 90–91 | 4 |
| `partial-replay` | 264.48 (263.46–267.17) | 274.36 (273.31–276.80) | 264.18 (262.90–265.47) | 274.58 (272.20–275.14) | 0 / 0 / 23–24 | 4 |

All trials passed end-to-end `ls -lR /bin` (`8.9–10.1 ms` median) and verified the exact SHA-256 of the 4 MiB `/tmp/held` tmpfs payload (`23.2–24.3 ms` median).

### Representative Raw Summary Lines (Run 1 & Run 2 medians)

```text
# Run 1 (ram_bytes=268435456 data_bytes=26267648 blobs=4 fetch_unit_bytes=8388608 origin_delay_ms=20)
summary arm=mapped stat=median restore_ms=0.603254 first_reply_ms=10.49646 walk_ms=8.9637 hash_ms=23.247957
summary arm=partial-resident stat=median restore_ms=2.170908 first_reply_ms=11.227989 restore_demand_faults=0 first_demand_faults=0 end_demand_faults=0 end_upstream_fetches=0
summary arm=partial-cold stat=median restore_ms=66.899444 first_reply_ms=277.508995 restore_demand_faults=1 first_demand_faults=69 end_demand_faults=90 end_upstream_fetches=4 end_upstream_bytes=26267648
summary arm=partial-prefetch stat=median restore_ms=67.696477 first_reply_ms=275.973695 prefetch_ms=66.029719 restore_demand_faults=0 first_demand_faults=51 end_demand_faults=70 end_upstream_fetches=4 end_upstream_bytes=26267648
summary arm=partial-async-prefetch stat=median restore_ms=67.049696 first_reply_ms=275.777578 prefetch_ms=66.728383 restore_demand_faults=1 first_demand_faults=67 end_demand_faults=90 end_upstream_fetches=4 end_upstream_bytes=26267648
summary arm=partial-replay stat=median restore_ms=264.475705 first_reply_ms=274.362867 restore_demand_faults=0 first_demand_faults=0 end_demand_faults=23 end_upstream_fetches=4 end_upstream_bytes=26267648

# Run 2 (ram_bytes=268435456 data_bytes=26271744 blobs=4 fetch_unit_bytes=8388608 origin_delay_ms=20)
summary arm=mapped stat=median restore_ms=0.85478 first_reply_ms=11.26201 walk_ms=8.98378 hash_ms=23.620783
summary arm=partial-resident stat=median restore_ms=2.336612 first_reply_ms=11.890909 restore_demand_faults=0 first_demand_faults=0 end_demand_faults=0 end_upstream_fetches=0
summary arm=partial-cold stat=median restore_ms=67.240734 first_reply_ms=277.043663 restore_demand_faults=1 first_demand_faults=69 end_demand_faults=91 end_upstream_fetches=4 end_upstream_bytes=26271744
summary arm=partial-prefetch stat=median restore_ms=67.621712 first_reply_ms=277.148391 prefetch_ms=66.057304 restore_demand_faults=0 first_demand_faults=51 end_demand_faults=71 end_upstream_fetches=4 end_upstream_bytes=26271744
summary arm=partial-async-prefetch stat=median restore_ms=66.977821 first_reply_ms=276.119652 prefetch_ms=66.793362 restore_demand_faults=1 first_demand_faults=69 end_demand_faults=91 end_upstream_fetches=4 end_upstream_bytes=26271744
summary arm=partial-replay stat=median restore_ms=264.182684 first_reply_ms=274.575197 restore_demand_faults=0 first_demand_faults=0 end_demand_faults=24 end_upstream_fetches=4 end_upstream_bytes=26271744
```

### Decision

Keep **monitor-only `userfaultfd` demand paging (`partial-cold`)** for `rvisor-vivid-monitor` `--pager-socket` `StartFromManifest`. Because KVM VM setup + `RamRestorePlan::build` + `restore_partial` take under `0.2 ms` while a cold origin blob fetch (`head + manifest + get`) takes `~66 ms`, overlapping `fetch_image_ranges(restore_touched_ranges)` in a background thread (`partial-async-prefetch`: `275.78–276.12 ms`) stays well inside the trial spread of `partial-cold` (`277.04–277.51 ms`, range `273.47–280.15 ms`) and `partial-prefetch` (`275.97–277.15 ms`, range `272.91–277.50 ms`), while adding a second `PagerClient` connection, a helper thread, and x86-64-only `restore_touched_ranges` handling. Monitor-only UFFD demand paging gives equivalent latency (`11.2–11.9 ms` when cache-warm, `277 ms` cold) with the simplest arch-neutral (`x86_64` + `aarch64`) implementation.

---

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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 51 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 51 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 51 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 112 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 111 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 116 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 111 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 111 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 115 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 81 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 486 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 812 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 1348 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 895 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 479 lines omitted) ...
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
... (per-trial raw logs trimmed in Wave 2A; full history in git; 889 lines omitted) ...
root=mapped fetch=8Mahead work=files | wait_ms=80 (80..80) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=read  | wait_ms=10 (10..20) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
=== invocation 2 exit 0 end 2026-12-02T18:37:56Z load 9.27 15.76 18.02
```

</details>

### Sixth record: 256 KiB fetch window and saved-run counts (`private_runs_at_ready` / `private_runs_at_end`)

Follow-up to #2057 and the fifth record (`148fc7ec0` / PR #2724): adds the `256K` fetch window (between `64K` and `2M`, left unmeasured in the fifth record) across all four roots (`blk`, `mapped`, `overlay-blk`, `overlay-mapped`) and reports contiguous saved-page run counts (`private_runs_at_ready`, `private_runs_at_end`) alongside `private_kib_at_ready` / `private_kib_at_end` on the mapped roots (counted from `X86_64Machine::save_mapped(0, ...)` in `benches/mapped_ahead.rs`). Same corpus (160 directories, 8,960 files, `image_used_kib=41684`, 42 MiB EROFS lower, 64 MiB ext4 upper/root), same 20 ms per-fetch origin delay, and same four pieces of work (`exec`, `meta`, `files`, `read`).

#### Environment

- **Machine:** AMD Ryzen 7 9700X 8-Core Processor, 15 online vCPUs, 47 GiB RAM; nested KVM virtual machine; idle host (one-minute `/proc/loadavg` 1.20, 1.02, and 1.01 at the start of the first invocation, the start of the second, and the end), nothing pinned
- **OS:** Ubuntu 22.04.5, Linux `6.8.0-59-generic` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (built ahead with `cargo build -p rvisor-vivid --release --bench mapped_ahead`, then run twice back to back with the same binary)
- **Commit:** `2edf52bbe65f73bffbdb782ce243b6a6bd5fb1d1` (includes PR #2724 `148fc7ec0`)
- **Guest:** Linux 6.1.193, 256 MiB, one vCPU: the fixture built by `cargo xtask fixtures --vivid --arch x86_64` (EROFS, overlayfs, virtio-pmem). Both ext4 roots are mounted with the kernel's default `relatime`.

#### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -p rvisor-vivid --bench mapped_ahead -- --trials 3
```

Two invocations back to back with one binary. Each boots one preparation guest, two untimed trace guests for the fetch-ahead arms, and three rounds of the 26 arms (four roots by six windows including `256K`, plus `2Mahead` and `8Mahead` on `mapped`), a fresh KVM machine for every run: 156 measured guests. Every measured guest finished all four pieces of work with exit status 0.

#### Result

Median (min–max) of the six guests of an arm; one number where all six agree. `private_runs_at_ready` and `private_runs_at_end` count contiguous runs of private (present, non-shared) 4 KiB pages on the mapped device at Ready and at the end of `read`.

**Root on virtio-blk**

| window | root | Ready (ms) | requests by Ready | KiB by Ready | overlay set-up (ms) | `meta` (ms) | `meta` requests | `files` (ms) | `files` requests | `read` (ms) | `read` requests | requests, whole run | KiB, whole run |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 4 KiB | ext4 | 702 (700–707) | 30 | 996 | - | 4350 (4350–4360) | 213 | 22640 (22640–22670) | 1120 | 650 (650–660) | 32 | 1401 | 10524 |
| 4 KiB | overlay | 629.5 (627–632) | 26 | 860 | 20 (20–30) | 3670 | 179 | 22645 (22640–22650) | 1120 | 650 (650–660) | 32 | 1362 | 8280 |
| 64 KiB | ext4 | 396 (394–397) | 15 | 1280 | - | 1050 (1040–1060) | 46 | 2125 (2120–2130) | 98 | 650 (650–660) | 32 | 195 | 12864 |
| 64 KiB | overlay | 363.5 (363–368) | 13 | 1088 | 0 (0–10) | 340 (330–350) | 10 | 1940 (1940–1950) | 89 | 630 | 31 | 144 | 9600 |
| 256 KiB | ext4 | 253.5 (251–255) | 8 | 2304 | - | 370 (360–370) | 12 | 925 (920–930) | 38 | 170 (160–170) | 8 | 67 | 17664 |
| 256 KiB | overlay | 241 (241–243) | 7 | 1792 | 0 (0–10) | 170 (160–170) | 1 | 920 (920–930) | 38 | 145 (140–150) | 7 | 53 | 13824 |
| 2 MiB | ext4 | 150 (149–151) | 3 | 6144 | - | 220 (210–230) | 4 | 440 (440–450) | 14 | 50 (40–50) | 2 | 23 | 47104 |
| 2 MiB | overlay | 138 (138–141) | 2 | 4096 | 0 (0–10) | 140 (140–150) | 0 | 520 | 18 | 30 (20–30) | 1 | 21 | 43008 |
| 8 MiB | ext4 | 129.5 (128–132) | 2 | 16384 | - | 175 (170–180) | 2 | 200 (200–210) | 2 | 30 (20–50) | 1 | 7 | 57344 |
| 8 MiB | overlay | 138 (137–140) | 2 | 10240 | 0 | 140 (140–150) | 0 | 240 | 4 | 10 | 0 | 6 | 43008 |
| all there | ext4 | 86.5 (86–88) | 0 | 0 | - | 140 (130–140) | 0 | 170 (160–170) | 0 | 10 (10–20) | 0 | 0 | 0 |
| all there | overlay | 97 (96–97) | 0 | 0 | 0 | 150 (140–150) | 0 | 170 (160–170) | 0 | 10 | 0 | 0 | 0 |

**Root on mapped memory (`dax`)**

| window | root | Ready (ms) | requests by Ready | KiB by Ready | overlay set-up (ms) | `meta` (ms) | `meta` requests | `files` (ms) | `files` requests | `read` (ms) | `read` requests | requests, whole run | KiB, whole run | private KiB at Ready | private runs at Ready | private KiB at end | private runs at end |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 4 KiB | ext4 | 2510.5 (2481–2521) | 117 (117–118) | 468 (468–472) | - | 38215 (38180–38340) | 842 (841–843) | 48600 (48300–48710) | 1256 | 21220 (21060–21300) | 525 (524–525) | 2796 (2796–2797) | 11184 (11184–11188) | 528 (528–532) | 31 | 11184 (11184–11188) | 57 |
| 4 KiB | overlay | 1859 (1853–1865) | 85 | 340 | 10 | 13890 (13860–13930) | 180 | 45790 (45740–45820) | 1120 | 20890 (20870–20960) | 513 | 1953 | 7812 | 400 | 24 | 7812 | 43 |
| 64 KiB | ext4 | 512 (511–515) | 19 | 1216 | - | 9255 (9200–9280) | 50 | 4900 (4880–4900) | 105 | 1770 (1770–1780) | 39 | 218 | 13952 | 88 | 21 | 2042 (2036–2044) | 248 (247–248) |
| 64 KiB | overlay | 452 (450–454) | 16 | 1024 | 10 | 7415 (7310–7450) | 10 | 4400 (4390–4410) | 89 | 1620 (1610–1620) | 32 | 150 | 9600 | 64 | 16 | 600 | 150 |
| 256 KiB | ext4 | 307.5 (307–308) | 9 | 2304 | - | 7895 (7810–7940) | 14 | 2460 (2460–2470) | 40 | 690 (680–690) | 9 | 73 | 18688 | 44 | 10 | 1502 (1500–1528) | 153.5 (153–155) |
| 256 KiB | overlay | 268 (267–269) | 7 | 1792 | 10 | 7005 (6930–7130) | 1 | 2410 (2400–2410) | 38 | 650 | 8 | 54 | 13824 | 28 | 7 | 216 | 54 |
| 2 MiB | ext4 | 185 (184–186) | 3 | 6144 | - | 7550 (7480–7570) | 5 | 1490 (1480–1490) | 14 | 400 (400–410) | 2 | 24 | 49152 | 20 | 4 | 912 (904–928) | 123 (122–125) |
| 2 MiB | overlay | 165 (164–166) | 2 | 4096 | 10 | 6985 (6970–7110) | 0 | 1625 (1620–1640) | 18 | 360 (360–370) | 1 | 21 | 43008 | 8 | 2 | 84 | 21 |
| 8 MiB | ext4 | 165.5 (164–166) | 2 | 16384 | - | 7465 (7320–7600) | 2 | 1025 (1010–1030) | 2 | 360 | 1 | 7 | 57344 | 16 | 3 | 860 (852–884) | 109 (108–112) |
| 8 MiB | overlay | 165.5 (164–168) | 2 | 10240 | 10 | 6990 (6960–7100) | 0 | 1090 (1090–1100) | 4 | 320 (320–330) | 0 | 6 | 43008 | 8 | 2 | 24 | 6 |
| all there | ext4 | 124 (122–124) | 0 | 0 | - | 7315 (7270–7420) | 0 | 940 (930–940) | 0 | 320 (320–330) | 0 | 0 | 0 | 8 | 2 | 848 (428–856) | 105 (5–106) |
| all there | overlay | 124 (124–126) | 0 | 0 | 10 | 6990 (6970–7090) | 0 | 940 (930–940) | 0 | 320 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| 2 MiB ahead | ext4 | 125 (124–126) | 6 (6–7) | 12288 (12288–14336) | - | 7415 (7350–7460) | 6 | 940 (930–950) | 0 | 330 (320–330) | 0 | 24 | 49152 | 8 | 2 | 840 (432–848) | 104 (5–105) |
| 8 MiB ahead | ext4 | 125 (124–126) | 6 (6–7) | 49152 (49152–57344) | - | 7375 (7310–7520) | 0 | 940 (930–1010) | 0 | 320 (320–330) | 0 | 7 | 57344 | 8 | 2 | 840 (832–856) | 104 (103–106) |

**Per invocation, medians of three guests (Ready ms; `meta` ms; `files` ms)**

| root | window | Ready, 1st | Ready, 2nd | `meta`, 1st | `meta`, 2nd | `files`, 1st | `files`, 2nd |
|---|---|---|---|---|---|---|---|
| blk | 4 KiB | 702 | 702 | 4350 | 4350 | 22640 | 22640 |
| blk | 64 KiB | 396 | 396 | 1050 | 1050 | 2120 | 2130 |
| blk | 256 KiB | 254 | 253 | 370 | 370 | 920 | 930 |
| blk | 2 MiB | 150 | 150 | 220 | 210 | 440 | 440 |
| blk | 8 MiB | 129 | 130 | 170 | 180 | 200 | 200 |
| blk | all there | 86 | 87 | 140 | 140 | 170 | 170 |
| overlay-blk | 4 KiB | 629 | 630 | 3670 | 3670 | 22650 | 22640 |
| overlay-blk | 64 KiB | 363 | 366 | 340 | 350 | 1940 | 1940 |
| overlay-blk | 256 KiB | 241 | 243 | 170 | 160 | 920 | 920 |
| overlay-blk | 2 MiB | 138 | 138 | 140 | 140 | 520 | 520 |
| overlay-blk | 8 MiB | 139 | 137 | 140 | 140 | 240 | 240 |
| overlay-blk | all there | 97 | 97 | 150 | 150 | 170 | 160 |
| mapped | 4 KiB | 2495 | 2512 | 38200 | 38300 | 48580 | 48620 |
| mapped | 64 KiB | 512 | 512 | 9250 | 9260 | 4900 | 4900 |
| mapped | 256 KiB | 307 | 308 | 7920 | 7870 | 2460 | 2460 |
| mapped | 2 MiB | 185 | 185 | 7550 | 7550 | 1480 | 1490 |
| mapped | 8 MiB | 166 | 165 | 7480 | 7450 | 1030 | 1020 |
| mapped | all there | 124 | 124 | 7420 | 7300 | 940 | 940 |
| mapped | 2 MiB ahead | 125 | 125 | 7420 | 7410 | 940 | 940 |
| mapped | 8 MiB ahead | 125 | 124 | 7400 | 7350 | 940 | 940 |
| overlay-mapped | 4 KiB | 1858 | 1860 | 13920 | 13860 | 45770 | 45810 |
| overlay-mapped | 64 KiB | 451 | 453 | 7420 | 7370 | 4400 | 4390 |
| overlay-mapped | 256 KiB | 268 | 268 | 7080 | 7000 | 2410 | 2400 |
| overlay-mapped | 2 MiB | 165 | 166 | 7090 | 6980 | 1620 | 1630 |
| overlay-mapped | 8 MiB | 166 | 165 | 6990 | 6990 | 1090 | 1090 |
| overlay-mapped | all there | 124 | 124 | 7000 | 6980 | 940 | 940 |

#### What the numbers say

- **256 KiB sits cleanly between 64 KiB and 2 MiB without pulling the whole lower.** On `overlay-blk`, moving from `64K` to `256K` cuts total requests from 144 to 53 (−63%), cuts `files` from 1,940 ms to 920 ms (−53%), drops `meta` from 340 ms (10 fetches) to 170 ms (1 fetch, 256 KiB), and drops `exec` fetches (not in the tables) to 0 (from 1 at `64K` and 4 at `4K`, `exec` wait 50 ms against 70 ms and 130 ms), while fetching 13,824 KiB (13.5 MiB, 32% of the 42 MiB lower) instead of the full 43,008 KiB pulled at `2M` and `8M`. On `blk`, `256K` similarly cuts total requests from 195 (`64K`) to 67 (−66%), cuts `Ready` from 396 ms to 253.5 ms, drops `exec` fetches to 0 (`exec` wait 45 ms), and fetches 17,664 KiB against 47,104 KiB at `2M`. At `256K`, `overlay` still fetches less than `ext4` on both devices (13,824 vs 17,664 KiB on `blk`; 13,824 vs 18,688 KiB on `mapped`), reaches Ready sooner (241 vs 253.5 ms on `blk`; 268 vs 307.5 ms on `mapped`), and walks `meta` in 1 fetch against 12 (`blk`) and 14 (`mapped`).
- **On the read-only mapped lower (`overlay-mapped`), each fetched window above 4 KiB leaves one 4 KiB private page (one run).** At `all there` (`0` fetches), `private_kib_at_end` and `private_runs_at_end` are both `0`. At `8M`, `2M`, `256K`, and `64K`, `private_runs_at_end` equals `requests_at_end` exactly (6 runs / 24 KiB, 21 runs / 84 KiB, 54 runs / 216 KiB, and 150 runs / 600 KiB): only the faulting 4 KiB page of each window is copied privately by `userfaultfd`, while the remaining pages of the window resolve from the shared backing file. At `4K`, the 1,953 fetched pages (7,812 KiB) coalesce into 43 contiguous runs.
- **On the writable mapped ext4 root (`mapped`), ext4 metadata writes dominate private runs even with zero fetches.** At `all there` (`0` fetches), `mapped` has 8 KiB in 2 runs by Ready and 848 (428–856) KiB in 105 (5–106) runs by the end of `read`; `2Mahead` (840 [432–848] KiB in 104 [5–105] runs) and `8Mahead` (840 [832–856] KiB in 104 [103–106] runs) match it. The bimodal spread (428–432 KiB / 5 runs in two of six guests of `all` and one of six of `2Mahead` vs 832–856 KiB / 103–106 runs in the rest) reflects ext4's periodic writeback of dirty inode/atime metadata during the run under default `relatime`. Fetched windows add private pages and runs on top: `8M` ends at 860 KiB / 109 runs, `2M` at 912 KiB / 123 runs, `256K` at 1,502 KiB / 153.5 runs, `64K` at 2,042 KiB / 248 runs, and `4K` coalesces 2,796 fetched pages (11,184 KiB) into 57 runs.
- **Idle-host Ready overhead for `overlay-blk` is 8.5–10.5 ms when fetches match.** On this idle host with `all there` (0 fetches), `overlay-blk` reached Ready in 97 (96–97) ms against 86.5 (86–88) ms for `blk` (+10.5 ms, ranges apart); at `8M` (2 fetches each), 138 (137–140) ms against 129.5 (128–132) ms (+8.5 ms, ranges apart). At `2M`, `256K`, `64K`, and `4K`, `overlay-blk` fetched fewer windows before Ready and reached Ready 12–72.5 ms sooner than `blk`.
- **Host-specific DAX (`mapped` / `overlay-mapped`) timing on this nested AMD KVM VM.** Even at `all there` (`0` fetches), `mapped` and `overlay-mapped` took 7,315 and 6,990 ms in `meta`, 940 ms in `files`, and 320 ms in `read` on this Linux `6.8.0-59-generic` nested AMD SVM VM, compared with 140–150 ms (`meta`), 170 ms (`files`), and 10 ms (`read`) on `blk` / `overlay-blk` on the same machine (and compared with 280–315 ms `meta`, 75–80 ms `files`, and 10–20 ms `read` on the Intel Xeon Linux `7.0` host of the fifth record — different hosts, not pooled). Fetch counts, fetched KiB, `private_kib_*`, and `private_runs_*` are unaffected by that host-side DAX overhead, and both invocations agree tightly across all 26 arms (Ready medians within 0–3 ms in 25 of 26 arms, and within 17 ms / 0.7% — 2,495 vs 2,512 ms — on `mapped` at `4 KiB`).
- **Second-task stalls (`loop_longest_pause_ms`, not in the tables).** On `blk` and `overlay-blk`, max pause stayed 10–20 ms across all windows. On `mapped`, `256K` cut max pause from 1,330 ms (`4K`) and 180 ms (`64K`) to 80 ms; at `256K`, `overlay-mapped` stayed at 20–30 ms in `meta`, 30 ms in `files`, and 40–50 ms in `read`.

#### Decision

None beyond #2057's saved-run instrumentation and #1971's window-sizing evidence. For `overlay-blk` on this 42 MiB lower, `256K` is the first window where `exec` needs 0 fetches and `meta` needs 1 fetch while keeping total fetched bytes to 32% of the lower (13.5 MiB vs 42 MiB at `2M`/`8M`). For snapshot save/restore of a mapped device (#2057), a read-only lower on `overlay-mapped` keeps private state minimal (0 runs at `all`, 54 runs / 216 KiB at `256K`, 21 runs / 84 KiB at `2M`, 6 runs / 24 KiB at `8M`), whereas a writable ext4 mapped root accumulates ~104–106 dirty runs (~840–856 KiB) under default `relatime` even with zero origin fetches.

#### Not measured

A bare-metal x86-64 KVM host (without nested AMD SVM DAX overhead); `noatime` on the ext4 root; a fetch that pays for its bytes (`RVISOR_VIVID_ORIGIN_MBIT`); writes/copy-up to the overlay upper; more than one vCPU; arm64.

#### Raw output

<details><summary>Both invocations in execution order</summary>

```text
=== invocation 1 start 2026-12-03T22:07:03Z load 1.20 0.25 0.11
RVISOR_VIVID_ROOTS=blk,mapped,overlay-blk,overlay-mapped RVISOR_VIVID_OVERLAY_OPTS=
overlay: lower_mib=42 upper_mib=64
mapped_ahead: trials=3 origin_delay_ms=20 origin_mbit=unlimited ram_mib=256 image_mib=64 vcpus=1 (override with RVISOR_VIVID_TRIALS=<n>, RVISOR_VIVID_ORIGIN_DELAY_MS=<n>, RVISOR_VIVID_ORIGIN_MBIT=<n>)
image: the fixture's root file system and CORPUS dirs=160 image_used_kib=41684 rc=0 sealed=0 top=161 files=8960 odd_dirs=0
2Mahead: supplies 24 windows of 2 MiB, in the order a run before the trials asked
... (per-trial raw logs trimmed in Wave 2A; full history in git; 1049 lines omitted) ...
root=mapped fetch=8Mahead work=files | wait_ms=940 (930..940) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
root=mapped fetch=8Mahead work=read  | wait_ms=320 (320..330) | loop_longest_pause_ms=10 (10..10) | requests=0 (0..0) | kib=0 (0..0) | async_ready=0 (0..0)
=== invocation 2 exit 0 end 2026-12-03T22:47:37Z load 1.01 1.03 1.00
```

</details>

## Restoring a machine whose RAM is only partly on the host (`restore_partial`)

Issue #1788 asks for a Vivid machine restored from a RAM image of which only a part is on the host, the rest fetched as the guest first touches it, and for that to be put beside the local restore. The two halves existed apart: `X86_64Machine::restore_partial` in this crate, which takes the missing ranges and a resolver, and the worker pager's planner and resolver (`rvisor_worker_pager::RamRestorePlan`, `RamRestoreResolver`), which storage tested against a region of its own. This benchmark joins them: the resolver is the callback of `restore_partial`, its client talks over a Unix socket to a `PagerDaemon` in the same process, and the daemon reads an origin store that sleeps a fixed time on every read.

One preparation guest an invocation (the fixture, 256 MiB, one vCPU) boots to its shell, writes `HELD_MIB` MiB of `/dev/urandom` to `/tmp/held` on its tmpfs, prints that file's SHA-256, and is paused and saved. The saved RAM is cut into an extent tree whose blobs hold at most 8 MiB (`DEFAULT_BLOB_CAP`); a run of zeroes takes no blob. With 4 MiB held the image has 23.2 MB of data in 3 blobs, with 96 MiB held 119.9 MB in 15.

| arm | how the RAM gets there | the pager's cache when a trial starts |
|---|---|---|
| `mapped` | `restore_mapped`: the saved RAM file, mapped privately. No pager and no origin. | none |
| `partial-cold` | `restore_partial` with every data range missing. A first touch asks the resolver, the resolver the pager, the pager the origin. | empty: a new daemon and cache directory for each trial |
| `partial-replay` | The same, and `prepare` first asks for the ranges a training restore touched before its first reply, in that order (`resolve_in_order`), so they are in place when the machine starts. | empty, as above |
| `partial-resident` | `restore_partial` with every blob in the pager's cache: the plan finds all of it resident, `prepare` maps it, nothing is missing and no watch is set up. | full: one daemon for the invocation, filled before the first trial |

These are the two ends, an empty cache and a full one, and a replay from the empty one. No arm starts with part of the data in the pager's cache and part of it missing; that case is not measured here and is left open on #1788.

A trial copies the root disk, outside the timed stretch. Then, from one start: the plan (`RamRestorePlan::build`, pager arms only), the restore, `start`, and a command typed on the console (`value=$((20+22))`) whose reply ends "first reply". After that `ls -lR /bin`, then `sha256sum /tmp/held`, which reads every held page, each timed on its own. The checksum is compared with the saved one in every trial of every arm. The resolver's counters and the origin's are read three times: when the restore has returned (after that time is taken and before `start`, so the first reply's time includes the read), at the first reply, and after the checksum. Nothing is read between the walk and the checksum. The arms run in rotation, each round starting one arm later, so `partial-cold` runs before `partial-replay` in eight rounds of ten.

The origin is a local directory store behind a wrapper that sleeps `ORIGIN_DELAY_MS`, 20 ms here, on each payload read, each HEAD and each read of a leaf manifest. Every data blob has its leaf manifest beside it in the store, computed when the tree is built, so the pager reads a manifest and never a blob to derive one; verification is the pager's default. The three counts are equal in every trial of the series, so a payload costs three delayed reads. The pager's fetch unit is its default, 8 MiB, which is also the blob cap: a fault fetches the whole blob it falls in, and every wait for a whole blob below is a statement about that unit.

The training restore is one cold restore before the trials, stopped at its first reply. Its first-touch order and the spans the resolver installed are the replay arm's input. It is there for a second reason too: `restore_partial` takes its `missing` list before `prepare` runs, and a range that `prepare` has mapped from a file cannot also be watched, so this arm, which replays inside `prepare`, passes the plan's missing ranges with the training restore's installed spans cut out, and asserts that its replay installed exactly those spans.

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 online vCPUs (`lscpu` in the raw output counts 192 CPU ids; 0 to 95 are online), 743 GiB RAM; KVM virtual machine with nested VT-x; shared with other builds, nothing pinned; no swap. One-minute `/proc/loadavg` between 21.67 and 44.06 at the starts and ends of the six invocations (in the raw output).
- **OS:** Ubuntu 24.04.5, Linux `7.0.0-1017-aws` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Commit:** `c89d69a5ccb70ae717b7bd602397f1f5cedc0d4b`, an ancestor of the commit that added this section.
- **Guest:** Linux 6.1.193, 256 MiB, one vCPU. The fixture was built earlier with `cargo xtask fixtures --vivid --vivid-agent built --arch x86_64` in the checkout of #2173 and was not rebuilt at this commit; the hashes of its manifest are at the top of the raw output.

### Command

```sh
# the two paths are placeholders: the fixture directory and a work directory
export RVISOR_VIVID_FIXTURE=/path/to/fixture RVISOR_VIVID_TRIALS=10 RVISOR_VIVID_WORKDIR=/path/to/workdir
cargo bench -j 8 -p rvisor-vivid --bench restore_partial
RVISOR_VIVID_HELD_MIB=96 cargo bench -j 8 -p rvisor-vivid --bench restore_partial
```

Six invocations back to back from one script with one binary: 4 MiB held twice and 96 MiB held twice with the work directory (the saved RAM, the origin's blobs, the pager's caches and the disk copies) on a tmpfs, then each once with it in the checkout, on ext4. Ten trials an arm in each. All six exited 0.

### Result

Each cell lists three invocations' medians of ten trials, in the order tmpfs, tmpfs, ext4. The last column is a count, the same in every trial of all three.

| held | arm | restore returns (ms) | first reply (ms) | `ls -lR /bin` (ms) | checksum of `/tmp/held` (ms) | origin payloads at first reply, at end |
|---|---|---|---|---|---|---|
| 4 MiB | `mapped` | 2.19, 2.55, 2.51 | 36.6, 36.9, 36.7 | 28.4, 28.1, 28.8 | 47.9, 46.9, 47.4 | no origin |
| 4 MiB | `partial-cold` | 70.66, 70.71, 70.92 | 245.9, 246.5, 245.5 | 29.2, 28.7, 28.8 | 48.6, 47.9, 47.5 | 3, 3 |
| 4 MiB | `partial-replay` | 205.00, 207.91, 205.24 | 239.7, 242.6, 239.4 | 29.1, 30.4, 29.9 | 48.3, 48.2, 47.1 | 3, 3 |
| 4 MiB | `partial-resident` | 5.93, 6.15, 6.49 | 40.6, 40.7, 40.7 | 28.7, 29.3, 28.3 | 48.0, 47.6, 47.4 | 0, 0 |
| 96 MiB | `mapped` | 2.53, 2.37, 2.68 | 38.8, 37.5, 38.0 | 28.4, 28.8, 28.8 | 1027.1, 1013.2, 1030.1 | no origin |
| 96 MiB | `partial-cold` | 73.31, 71.31, 71.54 | 381.2, 380.3, 379.1 | 28.9, 28.7, 28.0 | 1722.2, 1683.4, 1707.9 | 5, 15 |
| 96 MiB | `partial-replay` | 338.15, 336.31, 337.57 | 373.5, 372.1, 372.0 | 29.4, 29.5, 29.9 | 1711.3, 1697.5, 1700.9 | 5, 15 |
| 96 MiB | `partial-resident` | 6.02, 5.82, 7.36 | 42.2, 41.3, 42.1 | 28.1, 28.4, 29.5 | 1028.2, 1026.4, 1017.1 | 0, 0 |

"Restore returns" taken apart, for the pager arms: the plan, `prepare`, and what is left, which is `restore_partial` itself (building the machine, setting up the watch, restoring ISA and device state) together with the benchmark's own checks of the plan and its cutting of the missing list. The last column is what the resolver had done when the restore returned, the same in every trial of all three invocations.

| held | arm | plan (ms) | `prepare` (ms) | the rest of the restore (ms) | demand faults, origin payloads when it returns |
|---|---|---|---|---|---|
| 4 MiB | `partial-cold` | 0.17, 0.20, 0.19 | 0.03, 0.03, 0.03 | 70.35, 70.47, 70.60 | 1, 1 |
| 4 MiB | `partial-replay` | 0.15, 0.18, 0.19 | 201.73, 204.45, 202.76 | 2.63, 2.93, 2.38 | 0, 3 |
| 4 MiB | `partial-resident` | 2.20, 2.34, 2.30 | 1.16, 1.17, 1.58 | 2.50, 2.57, 2.53 | 0, 0 |
| 96 MiB | `partial-cold` | 0.19, 0.19, 0.23 | 0.05, 0.05, 0.05 | 73.06, 70.96, 71.28 | 1, 1 |
| 96 MiB | `partial-replay` | 0.27, 0.22, 0.21 | 335.10, 332.95, 334.57 | 2.81, 2.83, 2.82 | 0, 5 |
| 96 MiB | `partial-resident` | 2.16, 1.88, 2.53 | 1.29, 1.30, 1.78 | 2.66, 2.45, 2.84 | 0, 0 |

In all 180 trials of the three pager arms no request was retried and no byte was placed by copying: every piece was mapped from the pager's cache file.

The first `partial-resident` trial of each invocation is apart from the other nine. Its plan took 33.5 to 57.3 ms, against 1.63 to 3.70 ms in the 54 later trials; its restore returned in 37.8 to 61.2 ms against 4.59 to 9.17 ms, and its first reply came at 71.5 to 96.6 ms against 37.7 to 45.1 ms. It is one trial in ten, so the medians above barely move with it; the ranges in the tables below show it.

#### Each invocation

Median of ten trials, with the lowest and the highest in brackets where they differ at the precision shown. "At end" is after the checksum.

**Invocation 1: held=4 tmpfs** — exit 0, 2026-12-02T20:13:43Z to 2026-12-02T20:13:57Z, load 23.42 20.36 20.19 then 21.67 20.08 20.10; file system tmpfs; image 256 MiB, data 23199744 bytes in 3 blobs, fetch unit 8 MiB; first-touch profile 67 ranges, 274432 bytes asked, 20987904 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.19 (1.76–2.56) | - | - | - | 36.6 (35.8–38.8) | 28.4 (28.1–30.5) | 47.9 (46.5–48.4) |
| partial-cold | 70.66 (70.17–72.16) | 0.17 (0.15–0.55) | 0.03 | 70.35 (69.99–71.98) | 245.9 (243.1–251.7) | 29.2 (27.8–30.8) | 48.6 (47.9–49.1) |
| partial-replay | 205.00 (202.80–206.55) | 0.15 (0.14–0.22) | 201.73 (200.25–203.56) | 2.63 (2.32–3.50) | 239.7 (236.9–245.2) | 29.1 (28.6–31.3) | 48.3 (47.8–49.1) |
| partial-resident | 5.93 (4.59–61.16) | 2.20 (1.63–57.30) | 1.16 (1.09–1.42) | 2.50 (1.77–4.06) | 40.6 (39.3–96.6) | 28.7 (27.7–29.1) | 48.0 (46.4–48.7) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 3 | 23199744 | 20987904 (20979712–20987904) | 0 | 0 | 67 (66–67) | 199 (198–199) | 203.2 (202.6–207.8) |
| partial-cold | end | 3 | 23199744 | 22650880 | 0 | 0 | 88 | 220 | 205.1 (204.0–209.6) |
| partial-replay | first reply | 3 | 23199744 | 20987904 | 0 | 0 | 0 | 199 | 201.7 (200.2–203.5) |
| partial-replay | end | 3 | 23199744 | 22650880 | 0 | 0 | 21 | 220 | 203.9 (202.3–205.5) |
| partial-resident | first reply | 0 | 0 | 23199744 | 0 | 23199744 | 0 | 132 | 0.0 |
| partial-resident | end | 0 | 0 | 23199744 | 0 | 23199744 | 0 | 132 | 0.0 |

**Invocation 2: held=4 tmpfs** — exit 0, 2026-12-02T20:13:57Z to 2026-12-02T20:14:11Z, load 21.67 20.08 20.10 then 27.13 21.35 20.52; file system tmpfs; image 256 MiB, data 23195648 bytes in 3 blobs, fetch unit 8 MiB; first-touch profile 68 ranges, 278528 bytes asked, 20930560 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.55 (2.05–3.29) | - | - | - | 36.9 (32.0–38.4) | 28.1 (26.4–29.5) | 46.9 (40.2–50.2) |
| partial-cold | 70.71 (69.62–72.57) | 0.20 (0.16–0.41) | 0.03 (0.02–0.04) | 70.47 (69.44–72.34) | 246.5 (243.4–259.1) | 28.7 (27.5–29.6) | 47.9 (41.4–50.4) |
| partial-replay | 207.91 (204.55–210.61) | 0.18 (0.15–0.41) | 204.45 (201.50–207.27) | 2.93 (2.35–4.00) | 242.6 (235.7–246.7) | 30.4 (29.0–36.9) | 48.2 (44.5–51.5) |
| partial-resident | 6.15 (5.55–44.11) | 2.34 (1.67–40.36) | 1.17 (1.08–1.55) | 2.57 (2.18–3.18) | 40.7 (39.6–78.7) | 29.3 (27.8–32.5) | 47.6 (41.5–49.3) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 3 | 23195648 | 20922368 (20922368–20930560) | 0 | 0 | 67 (67–68) | 202 (202–203) | 205.4 (202.4–214.0) |
| partial-cold | end | 3 | 23195648 | 22601728 (22597632–22601728) | 0 | 0 | 91 (90–91) | 226 (225–226) | 207.1 (204.4–215.7) |
| partial-replay | first reply | 3 | 23195648 | 20930560 | 0 | 0 | 0 | 203 | 204.4 (201.5–207.2) |
| partial-replay | end | 3 | 23195648 | 22601728 | 0 | 0 | 23 | 226 | 206.5 (203.4–210.0) |
| partial-resident | first reply | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 135 | 0.0 |
| partial-resident | end | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 135 | 0.0 |

**Invocation 3: held=96 tmpfs** — exit 0, 2026-12-02T20:14:11Z to 2026-12-02T20:15:23Z, load 27.13 21.35 20.52 then 44.06 27.79 22.82; file system tmpfs; image 256 MiB, data 119902208 bytes in 15 blobs, fetch unit 8 MiB; first-touch profile 64 ranges, 262144 bytes asked, 28323840 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.53 (2.20–2.71) | - | - | - | 38.8 (33.2–39.9) | 28.4 (26.7–30.2) | 1027.1 (803.9–1033.5) |
| partial-cold | 73.31 (71.26–77.10) | 0.19 (0.17–0.30) | 0.05 (0.05–0.07) | 73.06 (71.03–76.83) | 381.2 (377.9–391.2) | 28.9 (28.4–49.7) | 1722.2 (1598.6–1744.3) |
| partial-replay | 338.15 (335.12–342.14) | 0.27 (0.18–0.52) | 335.10 (331.91–337.77) | 2.81 (2.33–4.01) | 373.5 (369.9–377.0) | 29.4 (28.5–30.3) | 1711.3 (1666.8–1723.3) |
| partial-resident | 6.02 (5.80–58.83) | 2.16 (1.86–54.93) | 1.29 (1.22–1.73) | 2.66 (2.05–4.04) | 42.2 (40.6–94.2) | 28.1 (25.8–29.7) | 1028.2 (956.8–1036.3) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 5 | 36016128 | 28323840 | 0 | 0 | 64 | 208 | 337.2 (335.2–352.3) |
| partial-cold | end | 15 | 119902208 | 119377920 (119324672–119377920) | 0 | 0 | 103 (99–103) | 247 (243–247) | 1017.3 (1012.5–1039.9) |
| partial-replay | first reply | 5 | 36016128 | 28323840 (28323840–28332032) | 0 | 0 | 0 (0–1) | 208 (208–209) | 335.0 (331.8–337.7) |
| partial-replay | end | 15 | 119902208 | 119324672 (119316480–119324672) | 0 | 0 | 35 (34–35) | 243 (242–243) | 1015.5 (1006.5–1022.2) |
| partial-resident | first reply | 0 | 0 | 119902208 | 0 | 119902208 | 0 | 144 | 0.0 |
| partial-resident | end | 0 | 0 | 119902208 | 0 | 119902208 | 0 | 144 | 0.0 |

**Invocation 4: held=96 tmpfs** — exit 0, 2026-12-02T20:15:23Z to 2026-12-02T20:16:34Z, load 44.06 27.79 22.82 then 43.21 31.68 24.60; file system tmpfs; image 256 MiB, data 119902208 bytes in 15 blobs, fetch unit 8 MiB; first-touch profile 63 ranges, 258048 bytes asked, 28332032 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.37 (2.05–3.27) | - | - | - | 37.5 (34.4–39.9) | 28.8 (28.4–29.0) | 1013.2 (901.7–1057.4) |
| partial-cold | 71.31 (70.89–73.76) | 0.19 (0.17–0.43) | 0.05 (0.04–0.05) | 70.96 (70.68–73.49) | 380.3 (374.4–383.2) | 28.7 (27.8–29.5) | 1683.4 (1602.5–1722.5) |
| partial-replay | 336.31 (334.63–341.55) | 0.22 (0.17–0.47) | 332.95 (332.06–338.19) | 2.83 (2.40–3.20) | 372.1 (370.2–377.4) | 29.5 (29.1–31.7) | 1697.5 (1596.0–1720.6) |
| partial-resident | 5.82 (5.31–57.76) | 1.88 (1.79–53.95) | 1.30 (1.25–1.34) | 2.45 (2.20–3.69) | 41.3 (38.1–92.2) | 28.4 (27.0–29.2) | 1026.4 (855.1–1051.7) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 5 | 36016128 | 28332032 (28323840–28332032) | 0 | 0 | 63 (62–63) | 203 (202–203) | 334.9 (334.1–338.9) |
| partial-cold | end | 15 | 119902208 | 119382016 (119324672–119382016) | 0 | 0 | 101 (96–101) | 241 (236–241) | 1008.3 (1004.4–1012.6) |
| partial-replay | first reply | 5 | 36016128 | 28332032 | 0 | 0 | 0 | 203 | 332.9 (332.0–338.1) |
| partial-replay | end | 15 | 119902208 | 119324672 | 0 | 0 | 33 | 236 | 1006.2 (1003.2–1016.5) |
| partial-resident | first reply | 0 | 0 | 119902208 | 0 | 119902208 | 0 | 140 | 0.0 |
| partial-resident | end | 0 | 0 | 119902208 | 0 | 119902208 | 0 | 140 | 0.0 |

**Invocation 5: held=4 ext4** — exit 0, 2026-12-02T20:16:34Z to 2026-12-02T20:16:48Z, load 43.21 31.68 24.60 then 36.52 30.75 24.40; file system ext4; image 256 MiB, data 23187456 bytes in 3 blobs, fetch unit 8 MiB; first-touch profile 66 ranges, 270336 bytes asked, 20955136 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.51 (1.80–2.84) | - | - | - | 36.7 (36.0–39.7) | 28.8 (27.6–30.2) | 47.4 (46.4–50.4) |
| partial-cold | 70.92 (69.43–75.26) | 0.19 (0.15–0.46) | 0.03 (0.03–0.04) | 70.60 (69.20–74.77) | 245.5 (242.1–253.4) | 28.8 (28.1–30.1) | 47.5 (44.5–49.6) |
| partial-replay | 205.24 (203.59–210.26) | 0.19 (0.16–0.82) | 202.76 (200.28–207.44) | 2.38 (2.20–3.04) | 239.4 (235.1–244.5) | 29.9 (28.3–34.1) | 47.1 (44.8–48.0) |
| partial-resident | 6.49 (6.06–37.80) | 2.30 (2.08–33.52) | 1.58 (1.49–2.09) | 2.53 (1.78–3.31) | 40.7 (37.7–71.5) | 28.3 (27.8–30.4) | 47.4 (45.5–48.0) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 3 | 23187456 | 20955136 (20946944–20955136) | 0 | 0 | 66 (65–66) | 202 (201–202) | 204.5 (201.7–212.4) |
| partial-cold | end | 3 | 23187456 | 22646784 | 0 | 0 | 92 | 228 | 206.4 (203.4–213.8) |
| partial-replay | first reply | 3 | 23187456 | 20955136 | 0 | 0 | 0 | 202 | 202.7 (200.2–207.4) |
| partial-replay | end | 3 | 23187456 | 22646784 | 0 | 0 | 26 | 228 | 204.9 (202.1–209.1) |
| partial-resident | first reply | 0 | 0 | 23187456 | 0 | 23187456 | 0 | 136 | 0.0 |
| partial-resident | end | 0 | 0 | 23187456 | 0 | 23187456 | 0 | 136 | 0.0 |

**Invocation 6: held=96 ext4** — exit 0, 2026-12-02T20:16:48Z to 2026-12-02T20:18:00Z, load 36.52 30.75 24.40 then 26.03 29.03 24.28; file system ext4; image 256 MiB, data 119873536 bytes in 15 blobs, fetch unit 8 MiB; first-touch profile 69 ranges, 282624 bytes asked, 28319744 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.68 (2.14–3.34) | - | - | - | 38.0 (37.3–40.1) | 28.8 (27.5–33.2) | 1030.1 (1020.8–1049.2) |
| partial-cold | 71.54 (70.30–74.10) | 0.23 (0.18–0.42) | 0.05 (0.05–0.07) | 71.28 (70.05–73.68) | 379.1 (375.2–387.3) | 28.0 (27.6–28.7) | 1707.9 (1607.4–1784.9) |
| partial-replay | 337.57 (333.34–371.44) | 0.21 (0.18–0.49) | 334.57 (330.18–368.58) | 2.82 (2.58–3.63) | 372.0 (368.9–405.8) | 29.9 (28.4–32.1) | 1700.9 (1598.4–1722.3) |
| partial-resident | 7.36 (5.79–47.04) | 2.53 (1.84–42.85) | 1.78 (1.72–2.07) | 2.84 (2.19–3.76) | 42.1 (40.1–82.0) | 29.5 (28.2–32.5) | 1017.1 (965.6–1030.9) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 5 | 35987456 | 28319744 (28311552–28319744) | 0 | 0 | 69 (68–69) | 215 (214–215) | 334.4 (331.1–344.7) |
| partial-cold | end | 15 | 119873536 | 119316480 (119316480–119369728) | 0 | 0 | 104 (104–108) | 250 (250–254) | 1019.1 (1003.5–1079.9) |
| partial-replay | first reply | 5 | 35987456 | 28319744 | 0 | 0 | 0 | 215 | 334.5 (330.1–368.5) |
| partial-replay | end | 15 | 119873536 | 119316480 | 0 | 0 | 35 | 250 | 1010.1 (1002.3–1058.7) |
| partial-resident | first reply | 0 | 0 | 119873536 | 0 | 119873536 | 0 | 146 | 0.0 |
| partial-resident | end | 0 | 0 | 119873536 | 0 | 119873536 | 0 | 146 | 0.0 |

### What the numbers say

Ranges below are of the six invocations' medians unless a sentence says otherwise.

- **The two halves fit.** 240 measured restores, 180 of them through the pager: every first reply was `42` and every checksum of the held memory equalled the one taken before the save.
- **With the cache full, a partial restore is the local restore plus about 4 ms.** `partial-resident` returns in 5.82 to 7.36 ms against 2.19 to 2.68 ms for `mapped`, 3.45 to 4.68 ms more in each invocation, and its first reply comes 3.4 to 4.2 ms later (40.6 to 42.2 ms against 36.6 to 38.8 ms). The extra is the plan (132 to 146 pieces asked of the pager, 1.86 to 2.51 ms after the first trial) and `prepare` mapping them (1.16 to 1.78 ms). It read nothing from the origin: no payload, HEAD or manifest in any of its 60 trials. The checksum over 96 MiB took 1017.1 to 1028.2 ms against 1013.2 to 1030.1 ms; the invocations disagree on the sign (-13.1 to +13.2 ms), so no difference is shown.
- **On an empty cache this guest's `restore_partial` does not return before one payload has arrived.** In all 60 `partial-cold` trials the resolver had served exactly one fault and the origin exactly one payload when the restore returned. That is the 70.35 to 73.06 ms of "the rest of the restore", where the other two pager arms spend 2.38 to 2.93 ms; a payload costs 66.6 to 69.0 ms of blocked time here (the resolver's whole blocked time over the payloads fetched, in both pager arms, at first reply and at end: it holds the pager's round trips, verification and placement as well as the three delayed reads). The series does not say which page that fault is for. The review of this record traced it with probes that are not committed and not part of the series: the page the guest registered with `MSR_KVM_WALL_CLOCK_NEW`, which KVM writes inside `KVM_SET_MSRS` when the saved MSRs are put back, before Vivid restores the serial device and the virtio transports; and a guest booted with `no-kvmclock` returned from a cold restore with no fault and no payload (one run). So this is what this guest costs in this set-up, not a floor under `restore_partial`.
- **With the 8 MiB unit, what a cold first reply waits for is the blobs its pages lie in, not the pages.** Up to its first reply a cold restore took 62 to 69 demand faults (every trial, the restore's own one included); the training restores counted what those ask for as 258,048 to 282,624 bytes. With 4 MiB held those lie in all 3 blobs: 23.2 MB fetched, first reply at 245.5 to 246.5 ms against 36.6 to 36.9 ms for `mapped` (208.9 to 209.6 ms more), of which 203.2 to 205.4 ms is blocked in the resolver. With 96 MiB held they lie in 5 of the 15: 36.0 MB fetched, first reply at 379.1 to 381.2 ms (341.2 to 342.8 ms more than `mapped`), 334.4 to 337.2 ms of it blocked.
- **After the first reply only the checksum shows a wait.** The median of `ls -lR /bin` was 28.0 to 30.4 ms in every arm of every invocation. The checksum over 4 MiB is within 1.4 ms of `mapped` in every pager arm. Over 96 MiB the other ten blobs are fetched between the first reply and the end of the checksum, and the checksum takes 670.2 to 695.1 ms longer in `partial-cold` and 670.7 to 684.4 ms longer in `partial-replay`; the counters are not read between the walk and the checksum, so the series itself does not say that all ten fall in the checksum.
- **Replay moves the wait into the restore and has not been shown to shorten it.** Its first reply was earlier than `partial-cold`'s in all six invocations' medians, by 3.9 to 8.2 ms, and in 55 of the 60 rounds, but the ranges of the ten trials overlap in five of the six invocations, so the direction is reported and no choice is made on it. It read as many payloads and as many bytes as the cold arm (3, or 5 before the first reply; the counters do not name the blobs), one after another as the cold arm does. What it does change: once the restore has returned, the first reply takes what it takes after a local restore (33.7 to 36.0 ms from the return, against 34.3 to 36.2 ms for `mapped`; each the median of a trial's own difference), with no demand fault before it at 4 MiB and none or one at 96 MiB.

### Decision

- **Storage's planner and resolver go under `restore_partial` as they are.** The benchmark needed a short adapter (`RamRegion` over `RamImage`) and no change to either side.
- **A caller that maps file pages inside `prepare`, beyond what its plan found resident, has to leave them out of `missing` beforehand.** The replay arm does, from a training restore of the same snapshot, and asserts it. Nothing here shows that a worker needs that: it can prefetch into the pager before it builds the plan, or replay through the resolver once the watch is up, and neither was measured. No change to `restore_partial` is decided; letting `prepare` report what is still missing stays an option.
- **Nothing is decided about first-touch replay, the fetch unit or the blob layout.** This series ran one fetch unit (8 MiB, the blob cap) and a sequential resolver, where first touches that the training restores add up to about 270 kB cost 3 to 5 whole blobs. Whether a smaller unit, fetches in parallel, or blobs laid out by first touch is the way to shorten that is storage's to measure; the setting `RVISOR_VIVID_FETCH_UNIT_KIB` is there for the first.
- The first `partial-resident` plan of an invocation (33.5 to 57.3 ms) is reported to storage on #1788 as found; its cause was not looked for.

### Not measured

- **Page residency (#2097).** The host has no `fincore`, and the benchmark's `residency` lines say `not_sampled`. The tmpfs invocations are the ones in which every file is in memory by construction. The ext4 invocations are not claimed as warm or as cold. Their medians lie beside the tmpfs ones in the tables above with one exception that shows at this resolution: `prepare` of `partial-resident`, whose ext4 medians (1.58 and 1.78 ms) are above every tmpfs trial at the same held size (at most 1.55 and 1.73 ms).
- A cache that holds part of the data when the restore starts. Any fetch unit but 8 MiB in this record (the next one sets 256 KiB beside it), any delay but 20 ms, a cost per byte fetched, fetches in parallel, an arm that fetches everything before it starts the machine.
- A real object store: the delay is a sleep and the bytes then come from a local file. The pager as a process of its own: the daemon here is in the benchmark's process, behind its Unix socket.
- A guest that is doing something: this one sits at a shell, so its first-touch set is small. More than one vCPU, more than 256 MiB, a snapshot other than the one the training restore ran, where the replay's profile would not be exact.
- What the first resident plan of an invocation waits for. The restore's own fault by committed code: the trace above is the review's.
- Memory: what the pager's cache files and the private mappings cost beside the one RAM file of `mapped`.
- A host that is not shared, and a second host. arm64: the benchmark builds its body only on x86-64 Linux.

### Raw output

As printed by the series' script, less the benchmark's own `summary` lines (they restate the trials) and cargo's build lines; the name of the tmpfs work directory is replaced.

```text
Wed Dec  2 20:13:42 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
Model name:                              Intel(R) Xeon(R) 6975P-C
Hypervisor vendor:                       KVM
Mem:             743          41          37           0         669         702
... (per-trial raw logs trimmed in Wave 2A; full history in git; 793 lines omitted) ...
0
05300dd7d2473913edd83a8d1ecd644cf0ba41ce268add52ccb4b42af23c081e  crates/rvisor-vivid/benches/restore_partial.rs
Wed Dec  2 20:18:00 UTC 2026
```

### Second record: a 256 KiB fetch unit beside the blob

Storage asked on #1788 for the fetch unit its own tests use, 256 KiB, beside the pager's default of one blob a miss, as the sparse comparison of #1980. The benchmark and everything about a trial are as in the first record: the same four arms, sidecar manifests on every blob, default verification, 20 ms on every read of the origin, the work directory on tmpfs. Only `RVISOR_VIVID_FETCH_UNIT_KIB=256` differs between the two columns.

#### Environment

- **Machine, OS, toolchain and profile, guest and fixture:** as in the first record. One-minute `/proc/loadavg` between 15.16 and 24.46 at the starts and ends of the eight invocations.
- **Commit:** `00af56dbb2fb621532cbaf80d7411a49e9f79e8f`, an ancestor of the commit that added this record. The benchmark's source is the one measured in the first record (the same SHA-256 at the top of both raw outputs); the commits between add that record and merge `main`.

#### Command

```sh
# the two paths are placeholders: the fixture directory and a work directory on a tmpfs
export RVISOR_VIVID_FIXTURE=/path/to/fixture RVISOR_VIVID_TRIALS=10 RVISOR_VIVID_WORKDIR=/path/to/tmpfs/workdir
cargo bench -j 8 -p rvisor-vivid --bench restore_partial
RVISOR_VIVID_FETCH_UNIT_KIB=256 cargo bench -j 8 -p rvisor-vivid --bench restore_partial
RVISOR_VIVID_HELD_MIB=96 cargo bench -j 8 -p rvisor-vivid --bench restore_partial
RVISOR_VIVID_HELD_MIB=96 RVISOR_VIVID_FETCH_UNIT_KIB=256 cargo bench -j 8 -p rvisor-vivid --bench restore_partial
```

Those four, then the same four again, back to back from one script with one binary: eight invocations, ten trials an arm in each, the blob unit first in each pair. All eight exited 0.

#### Result

Each cell lists the two invocations' medians of ten trials. The last two columns are the lowest and highest over all twenty trials where those differ. A new snapshot is made for each invocation: the four arms of an invocation restore one image, and the two units never restore the same one.

| held | fetch unit | arm | restore returns (ms) | first reply (ms) | `ls -lR /bin` (ms) | checksum of `/tmp/held` (ms) | payload reads at first reply; at end | MB read from the origin at first reply; at end |
|---|---|---|---|---|---|---|---|---|
| 4 MiB | 8 MiB (the blob) | `mapped` | 2.47, 2.49 | 37.3, 35.9 | 29.1, 29.1 | 47.7, 49.5 | no origin | no origin |
| 4 MiB | 8 MiB (the blob) | `partial-cold` | 71.71, 70.88 | 249.3, 246.6 | 29.7, 28.4 | 50.3, 52.3 | 3; 3 | 23.2; 23.2 |
| 4 MiB | 8 MiB (the blob) | `partial-replay` | 207.84, 206.74 | 243.5, 240.8 | 30.4, 30.0 | 50.4, 49.7 | 3; 3 | 23.2; 23.2 |
| 4 MiB | 8 MiB (the blob) | `partial-resident` | 5.81, 5.93 | 41.2, 39.9 | 28.8, 28.4 | 48.3, 48.3 | 0; 0 | 0.0; 0.0 |
| 4 MiB | 256 KiB | `mapped` | 2.70, 2.23 | 37.9, 37.3 | 28.4, 29.3 | 48.5, 47.7 | no origin | no origin |
| 4 MiB | 256 KiB | `partial-cold` | 64.28, 64.23 | 1122.1, 1135.9 | 73.0, 27.1 | 346.4, 366.8 | 44 to 45; 60 | 11.4 to 11.7; 15.6 |
| 4 MiB | 256 KiB | `partial-replay` | 1037.96, 1054.48 | 1073.9, 1089.0 | 75.2, 29.1 | 345.6, 366.0 | 44 to 45; 60 | 11.4 to 11.7; 15.6 |
| 4 MiB | 256 KiB | `partial-resident` | 6.26, 5.84 | 42.3, 40.8 | 28.4, 28.3 | 48.2, 48.0 | 0; 0 | 0.0; 0.0 |
| 96 MiB | 8 MiB (the blob) | `mapped` | 2.62, 2.74 | 38.5, 37.8 | 28.8, 28.1 | 1023.0, 1040.8 | no origin | no origin |
| 96 MiB | 8 MiB (the blob) | `partial-cold` | 73.83, 71.67 | 383.1, 384.4 | 29.1, 24.7 | 1714.5, 1709.3 | 5; 15 | 36.0; 119.9 |
| 96 MiB | 8 MiB (the blob) | `partial-replay` | 339.81, 335.71 | 375.5, 370.8 | 29.5, 29.0 | 1717.7, 1708.8 | 5; 15 | 36.0; 119.9 |
| 96 MiB | 8 MiB (the blob) | `partial-resident` | 6.87, 7.13 | 43.1, 42.5 | 29.4, 28.0 | 1025.2, 1037.3 | 0; 0 | 0.0; 0.0 |
| 96 MiB | 256 KiB | `mapped` | 2.55, 2.79 | 38.2, 38.5 | 28.5, 28.4 | 1015.9, 1036.5 | no origin | no origin |
| 96 MiB | 256 KiB | `partial-cold` | 64.41, 64.51 | 1216.4, 1217.3 | 51.1, 50.9 | 9504.3, 9574.8 | 45; 432 | 11.6; 113.1 |
| 96 MiB | 256 KiB | `partial-replay` | 1132.78, 1136.02 | 1167.5, 1169.6 | 51.8, 52.4 | 9461.0, 9541.0 | 45; 432 | 11.6; 113.1 |
| 96 MiB | 256 KiB | `partial-resident` | 6.06, 6.10 | 41.9, 40.5 | 28.2, 28.3 | 1030.5, 1033.0 | 0; 0 | 0.0; 0.0 |

In all 320 trials the first reply was `42` and the checksum the saved one; in the 240 of the pager arms no request was retried and no byte was placed by copying. `partial-resident` read nothing from the origin at either unit. HEADs and manifest reads stay one a blob at both units (3 with 4 MiB held; 5 by the first reply and 15 by the end with 96 MiB held), so at 256 KiB the three counts are no longer equal.

##### Each invocation

As in the first record: median of ten trials, lowest and highest in brackets where they differ at the precision shown; "upstream payload fetches" are the origin's payload reads.

**Invocation 1: held=4 unit=blob tmpfs** — exit 0, 2026-12-02T20:29:26Z to 2026-12-02T20:29:40Z, load 18.82 25.30 25.69 then 19.69 25.16 25.64; file system tmpfs; image 256 MiB, data 23187456 bytes in 3 blobs, fetch unit 8 MiB; first-touch profile 68 ranges, 278528 bytes asked, 20975616 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.47 (1.95–2.99) | - | - | - | 37.3 (36.0–38.7) | 29.1 (28.4–33.0) | 47.7 (46.1–53.4) |
| partial-cold | 71.71 (70.74–73.20) | 0.19 (0.16–0.25) | 0.03 (0.03–0.05) | 71.48 (70.53–72.94) | 249.3 (244.2–254.3) | 29.7 (28.5–34.8) | 50.3 (41.0–57.0) |
| partial-replay | 207.84 (206.59–208.85) | 0.20 (0.16–0.27) | 205.08 (203.82–205.93) | 2.68 (2.34–2.83) | 243.5 (236.4–250.3) | 30.4 (29.4–32.3) | 50.4 (39.4–55.4) |
| partial-resident | 5.81 (5.17–26.50) | 2.43 (1.76–22.63) | 1.18 (1.10–1.28) | 2.36 (1.84–2.75) | 41.2 (39.4–58.1) | 28.8 (28.1–33.0) | 48.3 (38.9–52.1) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 3 | 23187456 | 20975616 (20975616–20983808) | 0 | 0 | 68 (68–69) | 204 (204–205) | 206.6 (205.0–210.4) |
| partial-cold | end | 3 | 23187456 | 22634496 (22626304–22634496) | 0 | 0 | 89 (88–89) | 225 (224–225) | 208.3 (206.6–212.3) |
| partial-replay | first reply | 3 | 23187456 | 20975616 | 0 | 0 | 0 | 204 | 205.0 (203.8–205.9) |
| partial-replay | end | 3 | 23187456 | 22634496 (22634496–22638592) | 0 | 0 | 21 | 225 | 206.9 (205.8–207.8) |
| partial-resident | first reply | 0 | 0 | 23187456 | 0 | 23187456 | 0 | 136 | 0.0 |
| partial-resident | end | 0 | 0 | 23187456 | 0 | 23187456 | 0 | 136 | 0.0 |

**Invocation 2: held=4 unit=256KiB tmpfs** — exit 0, 2026-12-02T20:29:40Z to 2026-12-02T20:30:20Z, load 19.69 25.16 25.64 then 16.26 23.60 25.09; file system tmpfs; image 256 MiB, data 23195648 bytes in 3 blobs, fetch unit 256 KiB; first-touch profile 100 ranges, 409600 bytes asked, 9842688 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.70 (1.89–3.12) | - | - | - | 37.9 (37.3–38.8) | 28.4 (28.0–31.6) | 48.5 (45.4–53.3) |
| partial-cold | 64.28 (63.64–65.00) | 0.16 (0.15–0.23) | 0.03 (0.03–0.04) | 64.08 (63.46–64.82) | 1122.1 (1107.9–1132.1) | 73.0 (71.0–74.7) | 346.4 (342.1–354.5) |
| partial-replay | 1037.96 (1029.54–1042.01) | 0.19 (0.17–0.53) | 1034.67 (1026.19–1038.68) | 2.94 (2.32–3.27) | 1073.9 (1065.9–1079.6) | 75.2 (74.1–77.9) | 345.6 (340.9–351.6) |
| partial-resident | 6.26 (5.02–54.06) | 2.62 (1.73–50.18) | 1.20 (1.16–1.21) | 2.57 (1.78–3.21) | 42.3 (40.0–89.6) | 28.4 (27.9–32.8) | 48.2 (47.3–52.9) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 44 | 11399168 | 9842688 | 0 | 0 | 100 | 233 | 1036.1 (1029.9–1039.8) |
| partial-cold | end | 60 | 15593472 | 14757888 | 0 | 0 | 141 | 274 | 1369.8 (1363.3–1374.9) |
| partial-replay | first reply | 44 | 11399168 | 9842688 | 0 | 0 | 0 | 233 | 1034.6 (1026.1–1038.6) |
| partial-replay | end | 60 | 15593472 | 14753792 | 0 | 0 | 40 | 273 | 1368.6 (1357.9–1373.3) |
| partial-resident | first reply | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 133 | 0.0 |
| partial-resident | end | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 133 | 0.0 |

**Invocation 3: held=96 unit=blob tmpfs** — exit 0, 2026-12-02T20:30:20Z to 2026-12-02T20:31:32Z, load 16.26 23.60 25.09 then 17.49 22.50 24.61; file system tmpfs; image 256 MiB, data 119881728 bytes in 15 blobs, fetch unit 8 MiB; first-touch profile 64 ranges, 262144 bytes asked, 28266496 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.62 (2.15–3.82) | - | - | - | 38.5 (35.4–39.9) | 28.8 (28.2–45.3) | 1023.0 (799.6–1059.5) |
| partial-cold | 73.83 (70.68–79.10) | 0.20 (0.17–0.48) | 0.05 (0.04–0.07) | 73.56 (70.41–78.58) | 383.1 (376.2–391.1) | 29.1 (28.3–29.6) | 1714.5 (1603.9–1732.8) |
| partial-replay | 339.81 (336.98–344.48) | 0.20 (0.17–0.23) | 336.69 (332.93–341.44) | 2.79 (2.40–4.29) | 375.5 (373.0–379.5) | 29.5 (28.5–32.9) | 1717.7 (1638.1–1729.2) |
| partial-resident | 6.87 (6.16–30.23) | 2.78 (2.41–26.36) | 1.31 (1.28–1.37) | 2.73 (2.08–3.38) | 43.1 (38.8–66.1) | 29.4 (27.9–30.9) | 1025.2 (935.2–1046.4) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 5 | 35995648 | 28258304 (28258304–28266496) | 0 | 0 | 63 (63–64) | 205 (205–206) | 338.5 (336.4–343.2) |
| partial-cold | end | 15 | 119881728 | 119255040 (119255040–119308288) | 0 | 0 | 98 (98–102) | 240 (240–244) | 1016.9 (1012.6–1027.7) |
| partial-replay | first reply | 5 | 35995648 | 28266496 | 0 | 0 | 0 | 206 | 336.6 (332.9–341.4) |
| partial-replay | end | 15 | 119881728 | 119255040 | 0 | 0 | 34 | 240 | 1015.7 (1011.4–1019.0) |
| partial-resident | first reply | 0 | 0 | 119881728 | 0 | 119881728 | 0 | 142 | 0.0 |
| partial-resident | end | 0 | 0 | 119881728 | 0 | 119881728 | 0 | 142 | 0.0 |

**Invocation 4: held=96 unit=256KiB tmpfs** — exit 0, 2026-12-02T20:31:32Z to 2026-12-02T20:35:46Z, load 17.49 22.50 24.61 then 24.46 21.24 23.33; file system tmpfs; image 256 MiB, data 119885824 bytes in 15 blobs, fetch unit 256 KiB; first-touch profile 93 ranges, 380928 bytes asked, 10289152 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.55 (2.12–2.75) | - | - | - | 38.2 (32.0–40.8) | 28.5 (27.2–29.1) | 1015.9 (833.2–1034.8) |
| partial-cold | 64.41 (63.99–65.39) | 0.21 (0.17–0.45) | 0.05 (0.04–0.06) | 64.08 (63.72–64.94) | 1216.4 (1203.3–1221.6) | 51.1 (49.6–53.2) | 9504.3 (9463.5–9594.1) |
| partial-replay | 1132.78 (1128.76–1139.70) | 0.22 (0.17–0.53) | 1129.91 (1125.41–1136.14) | 3.06 (2.55–3.30) | 1167.5 (1162.6–1175.3) | 51.8 (49.4–52.8) | 9461.0 (9323.5–9562.7) |
| partial-resident | 6.06 (5.69–36.46) | 2.06 (1.90–32.71) | 1.22 (1.17–1.29) | 2.69 (2.50–3.33) | 41.9 (41.2–72.6) | 28.2 (27.2–30.1) | 1030.5 (984.8–1034.8) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 45 | 11620352 | 10289152 | 0 | 0 | 93 | 233 | 1132.9 (1127.6–1139.4) |
| partial-cold | end | 432 | 113070080 | 112484352 | 0 | 0 | 512 | 652 | 9514.9 (9494.8–9549.6) |
| partial-replay | first reply | 45 | 11620352 | 10289152 | 0 | 0 | 0 | 233 | 1129.8 (1125.3–1136.1) |
| partial-replay | end | 432 | 113070080 | 112484352 | 0 | 0 | 419 | 652 | 9492.7 (9483.5–9547.8) |
| partial-resident | first reply | 0 | 0 | 119885824 | 0 | 119885824 | 0 | 140 | 0.0 |
| partial-resident | end | 0 | 0 | 119885824 | 0 | 119885824 | 0 | 140 | 0.0 |

**Invocation 5: held=4 unit=blob tmpfs** — exit 0, 2026-12-02T20:35:46Z to 2026-12-02T20:36:00Z, load 24.46 21.24 23.33 then 22.36 20.94 23.20; file system tmpfs; image 256 MiB, data 23179264 bytes in 3 blobs, fetch unit 8 MiB; first-touch profile 67 ranges, 274432 bytes asked, 20967424 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.49 (1.99–3.22) | - | - | - | 35.9 (31.7–38.7) | 29.1 (27.3–30.2) | 49.5 (38.3–52.6) |
| partial-cold | 70.88 (70.09–71.81) | 0.18 (0.16–0.55) | 0.03 | 70.44 (69.89–71.58) | 246.6 (243.5–251.6) | 28.4 (27.7–29.0) | 52.3 (41.6–55.3) |
| partial-replay | 206.74 (205.52–211.83) | 0.20 (0.16–0.47) | 203.71 (202.61–207.65) | 2.81 (2.31–3.96) | 240.8 (235.5–246.1) | 30.0 (28.8–39.0) | 49.7 (42.5–52.2) |
| partial-resident | 5.93 (5.30–47.52) | 2.23 (1.70–43.53) | 1.18 (1.13–1.25) | 2.44 (2.25–3.05) | 39.9 (34.3–82.6) | 28.4 (26.9–28.7) | 48.3 (39.3–49.9) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 3 | 23179264 | 20975616 (20967424–20975616) | 0 | 0 | 68 (67–68) | 202 (201–202) | 204.8 (204.0–207.6) |
| partial-cold | end | 3 | 23179264 | 22650880 (22638592–22650880) | 0 | 0 | 92 (90–92) | 226 (224–226) | 206.8 (205.7–209.8) |
| partial-replay | first reply | 3 | 23179264 | 20967424 (20967424–20975616) | 0 | 0 | 0 (0–1) | 201 (201–202) | 203.7 (202.6–207.6) |
| partial-replay | end | 3 | 23179264 | 22638592 (22630400–22642688) | 0 | 0 | 23 (22–23) | 224 (223–224) | 205.7 (204.9–217.9) |
| partial-resident | first reply | 0 | 0 | 23179264 | 0 | 23179264 | 0 | 134 | 0.0 |
| partial-resident | end | 0 | 0 | 23179264 | 0 | 23179264 | 0 | 134 | 0.0 |

**Invocation 6: held=4 unit=256KiB tmpfs** — exit 0, 2026-12-02T20:36:00Z to 2026-12-02T20:36:40Z, load 22.36 20.94 23.20 then 19.72 20.33 22.89; file system tmpfs; image 256 MiB, data 23191552 bytes in 3 blobs, fetch unit 256 KiB; first-touch profile 104 ranges, 425984 bytes asked, 10100736 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.23 (1.73–3.05) | - | - | - | 37.3 (31.8–39.2) | 29.3 (28.1–30.5) | 47.7 (40.5–50.4) |
| partial-cold | 64.23 (63.44–65.19) | 0.22 (0.15–0.58) | 0.03 (0.03–0.04) | 63.90 (63.15–64.78) | 1135.9 (1127.3–1143.0) | 27.1 (25.5–28.7) | 366.8 (363.1–369.7) |
| partial-replay | 1054.48 (1049.76–1059.81) | 0.20 (0.15–0.50) | 1051.12 (1047.08–1056.73) | 2.80 (2.43–3.90) | 1089.0 (1086.1–1094.5) | 29.1 (28.3–29.6) | 366.0 (364.4–368.5) |
| partial-resident | 5.84 (5.21–37.38) | 2.33 (1.73–34.41) | 1.17 (1.10–1.24) | 2.32 (1.79–2.82) | 40.8 (39.8–71.9) | 28.3 (27.8–28.8) | 48.0 (47.0–50.5) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 45 | 11657216 | 10100736 (10096640–10100736) | 0 | 0 | 104 (103–104) | 240 (239–240) | 1055.6 (1050.0–1059.2) |
| partial-cold | end | 60 | 15589376 | 14729216 | 0 | 0 | 143 | 279 | 1367.7 (1359.7–1372.1) |
| partial-replay | first reply | 45 | 11657216 | 10100736 | 0 | 0 | 0 | 240 | 1051.1 (1047.0–1056.7) |
| partial-replay | end | 60 | 15589376 | 14721024 | 0 | 0 | 38 | 278 | 1362.9 (1358.1–1369.5) |
| partial-resident | first reply | 0 | 0 | 23191552 | 0 | 23191552 | 0 | 136 | 0.0 |
| partial-resident | end | 0 | 0 | 23191552 | 0 | 23191552 | 0 | 136 | 0.0 |

**Invocation 7: held=96 unit=blob tmpfs** — exit 0, 2026-12-02T20:36:40Z to 2026-12-02T20:37:52Z, load 19.72 20.33 22.89 then 16.76 19.30 22.35; file system tmpfs; image 256 MiB, data 119873536 bytes in 15 blobs, fetch unit 8 MiB; first-touch profile 71 ranges, 290816 bytes asked, 28495872 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.74 (2.28–3.89) | - | - | - | 37.8 (36.7–40.3) | 28.1 (27.9–31.6) | 1040.8 (812.4–1060.3) |
| partial-cold | 71.67 (70.22–76.73) | 0.18 (0.17–0.62) | 0.05 (0.05–0.06) | 71.29 (70.00–76.50) | 384.4 (380.1–389.6) | 24.7 (21.7–25.5) | 1709.3 (1703.6–1720.8) |
| partial-replay | 335.71 (334.71–346.80) | 0.22 (0.17–0.47) | 332.45 (331.53–343.76) | 2.93 (2.47–3.94) | 370.8 (368.3–383.4) | 29.0 (28.2–30.8) | 1708.8 (1631.1–1722.5) |
| partial-resident | 7.13 (5.32–43.98) | 2.25 (1.78–39.93) | 1.27 (1.24–1.44) | 3.29 (2.22–4.36) | 42.5 (39.2–79.2) | 28.0 (27.5–29.8) | 1037.3 (785.9–1044.3) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 5 | 35987456 | 28495872 (28487680–28495872) | 0 | 0 | 71 (70–71) | 215 (214–215) | 334.6 (333.5–342.3) |
| partial-cold | end | 15 | 119873536 | 119242752 (119242752–119296000) | 0 | 0 | 100 (100–104) | 244 (244–248) | 1006.6 (1002.3–1014.3) |
| partial-replay | first reply | 5 | 35987456 | 28495872 | 0 | 0 | 0 | 215 | 332.4 (331.5–343.7) |
| partial-replay | end | 15 | 119873536 | 119246848 | 0 | 0 | 30 | 245 | 1004.5 (1001.7–1021.6) |
| partial-resident | first reply | 0 | 0 | 119873536 | 0 | 119873536 | 0 | 144 | 0.0 |
| partial-resident | end | 0 | 0 | 119873536 | 0 | 119873536 | 0 | 144 | 0.0 |

**Invocation 8: held=96 unit=256KiB tmpfs** — exit 0, 2026-12-02T20:37:52Z to 2026-12-02T20:42:08Z, load 16.76 19.30 22.35 then 15.16 19.00 21.75; file system tmpfs; image 256 MiB, data 119898112 bytes in 15 blobs, fetch unit 256 KiB; first-touch profile 96 ranges, 393216 bytes asked, 10313728 installed; 40 runs

| arm | restore returns (ms) | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|
| mapped | 2.79 (2.25–3.13) | - | - | - | 38.5 (37.3–39.1) | 28.4 (27.9–29.0) | 1036.5 (977.0–1069.8) |
| partial-cold | 64.51 (63.75–65.20) | 0.21 (0.16–0.63) | 0.05 (0.04–0.06) | 64.29 (63.46–64.57) | 1217.3 (1209.2–1223.4) | 50.9 (50.2–52.7) | 9574.8 (9424.6–9600.9) |
| partial-replay | 1136.02 (1129.76–1139.23) | 0.18 (0.17–0.70) | 1132.62 (1127.13–1135.88) | 3.13 (2.45–3.95) | 1169.6 (1162.4–1174.7) | 52.4 (49.1–53.2) | 9541.0 (9478.3–9597.8) |
| partial-resident | 6.10 (5.26–89.25) | 2.40 (1.74–86.01) | 1.20 (1.18–1.31) | 2.41 (1.93–2.98) | 40.5 (37.2–139.9) | 28.3 (27.6–29.4) | 1033.0 (965.4–1053.4) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 45 | 11632640 | 10313728 | 0 | 0 | 96 | 236 | 1135.4 (1128.8–1138.4) |
| partial-cold | end | 432 | 113082368 | 112517120 | 0 | 0 | 514 | 654 | 9549.5 (9494.7–9569.1) |
| partial-replay | first reply | 45 | 11632640 | 10313728 | 0 | 0 | 0 | 236 | 1132.5 (1127.1–1135.8) |
| partial-replay | end | 432 | 113082368 | 112517120 | 0 | 0 | 418 | 654 | 9529.1 (9500.2–9571.0) |
| partial-resident | first reply | 0 | 0 | 119898112 | 0 | 119898112 | 0 | 140 | 0.0 |
| partial-resident | end | 0 | 0 | 119898112 | 0 | 119898112 | 0 | 140 | 0.0 |

#### What the numbers say

- **At 20 ms a read and nothing a byte, the smaller unit reads fewer bytes and takes longer.** By the first reply a cold restore at 256 KiB had read 11.4 to 11.7 MB in 44 to 45 payload reads where the blob unit read 23.2 MB in 3 (4 MiB held), and 11.6 MB in 45 where the blob unit read 36.0 MB in 5 (96 MiB held). Its first reply came at 1122.1 and 1135.9 ms against 249.3 and 246.6 ms (4.50 and 4.61 times as long), and at 1216.4 and 1217.3 ms against 383.1 and 384.4 ms (3.18 and 3.17 times). The resolver's blocked time over its payload reads is 22.0 to 25.2 ms a read at 256 KiB and 66.5 to 69.4 ms at the blob unit; both hold the HEAD and the manifest of each blob, the pager's round trips, verification and placement, which the small unit spreads over many reads.
- **Reading all of it is where the small unit costs most.** The checksum over 96 MiB took 9504.3 and 9574.8 ms at 256 KiB in `partial-cold` against 1714.5 and 1709.3 ms at the blob unit (5.54 and 5.60 times); the totals by its end, from the start of the restore, are 113.1 MB in 432 reads against 119.9 MB in 15. With 4 MiB held those totals are 15.6 MB in 60 reads against 23.2 MB in 3, and the checksum 346.4 and 366.8 ms against 50.3 and 52.3 ms.
- **With the small unit the walk can wait too.** `ls -lR /bin` in the two cold arms took 50.9 to 52.4 ms in both 96 MiB invocations at 256 KiB, and with 4 MiB held 73.0 and 75.2 ms in one invocation and 27.1 and 29.1 ms in the other; at the blob unit it was 24.7 to 30.4 ms in every pager arm, beside 28.1 to 29.3 ms for `mapped` over all eight invocations. With two snapshots at one unit differing this much, the series cannot say what in a snapshot decides it.
- **The restore's own fault shows the same counts, and is a little cheaper.** One demand fault and one payload read when the restore returned, in all 80 `partial-cold` trials at both units (the series has no fault address); the restore returned in 64.23 to 64.51 ms at 256 KiB against 70.88 to 73.83 ms at the blob unit.
- **At 256 KiB replay is earlier, with the ranges apart.** Its first reply was 46.9 to 48.9 ms earlier than `partial-cold`'s in the four invocations' medians, the ten trials' ranges apart in all four, and earlier in 40 rounds of 40. The two arms read as many payloads and bytes, and replay took none of the 93 to 104 demand faults the cold arm takes before its first reply; how much of the gain is the dispatch of those faults the counters do not say, since the replay still asks the resolver for every range of its training restore. At the blob unit this series repeats the first record: 5.8 to 13.6 ms earlier in the four medians, ranges overlapping in all four, earlier in 36 rounds of 40.
- **`partial-resident` shows no dependence on the unit:** the median restore returned in 5.81 to 7.13 ms in the eight invocations, and it read nothing from the origin at either.

#### Decision

- **Nothing here chooses the pager's fetch unit.** The origin of this benchmark charges for a read and nothing for a byte, which is the case that most favours a large unit, and it fetches one thing at a time. What the record gives storage for #1980 is the two ends at that origin: the blob unit answers a cold guest 3.2 to 4.6 times sooner and reads 2.0 to 3.1 times the bytes by then.
- **Replay: reported, not chosen.** For these snapshots and their own training restores, the median first reply at 256 KiB is 47 to 49 ms earlier with replay, on 1.1 to 1.2 s; at the blob unit it is not separated from the spread. What a training restore costs and how often one could be reused are not measured, so whether replay pays is open.

#### Not measured

The same saved image restored at both units, and the units in the other order. What a training restore costs. A cost per byte fetched, or a real object store. Fetches in parallel. Units between 256 KiB and the blob, and above it. The ext4 work directory, residency (as in the first record: tmpfs only here, nothing sampled). Any guest but the idle fixture, any cache that starts partly full. A host that is not shared.

#### Raw output

Trimmed as in the first record.

```text
Wed Dec  2 20:29:25 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
Model name:                              Intel(R) Xeon(R) 6975P-C
Hypervisor vendor:                       KVM
Mem:             743          41          35           0         671         702
... (per-trial raw logs trimmed in Wave 2A; full history in git; 1053 lines omitted) ...
0
05300dd7d2473913edd83a8d1ecd644cf0ba41ce268add52ccb4b42af23c081e  crates/rvisor-vivid/benches/restore_partial.rs
Wed Dec  2 20:42:08 UTC 2026
```

### Third record: the ranges the restore itself touches, fetched before the plan

The first record found that a cold restore of this guest does not return before one payload has arrived, and left a prefetch into the pager before the plan unmeasured. Both halves of that now exist: `X86_64Machine::restore_touched_ranges` (#2408) gives, from a saved state alone, the RAM image ranges a restore may itself touch before the guest runs, and `rvisor_worker_pager::fetch_image_ranges` (#2420, asked for on #2395) fetches what backs a list of image ranges and returns when it is in the pager's cache. This record puts them under the benchmark as a fifth arm:

| arm | what the restore does | pager cache when the trial starts |
|---|---|---|
| `partial-prefetch` | As `partial-cold`, with one step before the plan: the state's ranges from `restore_touched_ranges`, fetched with `fetch_image_ranges` on the client the plan is then built on. | empty: a new daemon and cache directory for each trial |

For that arm the benchmark asserts that the restore returns with its resolver never asked and no demand fault resolved, and that the origin has served no payload by then beyond what the prefetch read. The other four arms and everything about a trial are as in the two records above; the five arms rotate their order from round to round as the four did.

Fields the run lines gain: `prefetch_ms`, from the start of the trial to the return of the fetch (reading the ranges out of the state included), and `prefetch_upstream_fetches`, the origin's payload reads by then. `restore_ms` still runs from the start of the trial, so for this arm it includes the prefetch, and `restore_upstream_fetches` still counts from the start of the trial, so for this arm it includes the prefetch's read. `plan_ms` is now timed from where the plan starts; in the three older pager arms that is where the trial starts, as before.

#### Environment

- **Machine, OS, guest and fixture:** as in the first record. One-minute `/proc/loadavg` between 6.17 and 9.27 at the starts and ends of the eight invocations, and 19.15 at the end of the last. The load is other users' of the host: no other build or run of this change's author was on it during the series.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile. The `rustc --version` line at the top of the raw output says 1.99.1: the script printed it outside the checkout, where the host's default toolchain answers. The build ran inside the checkout under its pinned toolchain; read after the series, `rustc --version` there prints the line above and the benchmark binary carries `/rustc/0ef1bc386059596dada8fb65b50425aab2ea637a/` paths.
- **Commit:** the series ran at `4035488867aa56b4d425f9c0fda16a40653c5814`, which is #2408's head (`0ef16e3c`) merged with `main` at `b8a6b82e`, plus the benchmark edit of this change. It is not an ancestor of the commit that added this record: #2408 was squashed into `main` after the series, and the change was moved onto `main` at `c576dee5`. The measured tree is `main` at `b8a6b82e` with the patches of `bea38e35` (#2408 as squashed) and of this change's first commit, `453880d7`, on it. Three files are byte-identical in the measured tree and at `453880d7`, by the three SHA-256 lines at the top of the raw output: the benchmark's source, `crates/rvisor-worker-pager/src/ram_restore.rs` and `crates/rvisor-vivid/src/machine.rs`. Besides #2408 itself, `main` gained four pull requests in between that the measured tree does not have, one of them in the pager (#2438, an empty request at the end of a blob). After the series, the review of this record added one thing to the benchmark: a count of the calls to the resolver and the assertion that it is zero when the prefetching restore returns. The counter increments once per callback and adds no field to successful output. The series predates this check.

#### Command

```sh
# the two paths are placeholders: the fixture directory and a work directory on a tmpfs
export RVISOR_VIVID_FIXTURE=/path/to/fixture RVISOR_VIVID_TRIALS=10 RVISOR_VIVID_WORKDIR=/path/to/tmpfs/workdir
cargo bench -j 8 -p rvisor-vivid --bench restore_partial
RVISOR_VIVID_FETCH_UNIT_KIB=256 cargo bench -j 8 -p rvisor-vivid --bench restore_partial
RVISOR_VIVID_HELD_MIB=96 cargo bench -j 8 -p rvisor-vivid --bench restore_partial
RVISOR_VIVID_HELD_MIB=96 RVISOR_VIVID_FETCH_UNIT_KIB=256 cargo bench -j 8 -p rvisor-vivid --bench restore_partial
```

Those four, then the same four again, back to back from one script with one binary: eight invocations, ten trials an arm in each, the blob unit first in each pair. All eight exited 0.

#### Result

Each cell lists the two invocations' medians of ten trials; counts are the same in all twenty trials unless a range is given. A new snapshot is made for each invocation. "The rest of the restore" is the time to the restore's return less the prefetch, the plan and `prepare`: `restore_partial` itself and the benchmark's own checks. The last column counts from the start of the trial, so the one payload of `partial-prefetch` is the prefetch's own.

| held | fetch unit | arm | prefetch (ms) | plan (ms) | `prepare` (ms) | the rest of the restore (ms) | restore returns, prefetch included (ms) | first reply (ms) | demand faults; origin payloads when the restore returns |
|---|---|---|---|---|---|---|---|---|---|
| 4 MiB | 8 MiB | `partial-cold` | -, - | 0.20, 0.20 | 0.03, 0.03 | 70.15, 69.73 | 70.38, 69.92 | 243.7, 240.9 | 1; 1 |
| 4 MiB | 8 MiB | `partial-prefetch` | 67.27, 67.04 | 1.29, 1.22 | 0.70, 0.64 | 2.28, 2.50 | 71.64, 71.43 | 242.8, 239.7 | 0; 1 |
| 4 MiB | 8 MiB | `partial-resident` | -, - | 2.41, 2.00 | 1.15, 1.09 | 2.19, 2.04 | 5.71, 5.04 | 37.7, 36.6 | 0; 0 |
| 4 MiB | 256 KiB | `partial-cold` | -, - | 0.20, 0.21 | 0.03, 0.03 | 64.23, 64.21 | 64.54, 64.56 | 1137.7, 1138.8 | 1; 1 |
| 4 MiB | 256 KiB | `partial-prefetch` | 61.10, 61.12 | 0.40, 0.41 | 0.11, 0.12 | 2.40, 2.70 | 64.08, 64.39 | 1132.7, 1132.9 | 0; 1 |
| 4 MiB | 256 KiB | `partial-resident` | -, - | 2.01, 1.92 | 1.08, 1.07 | 2.11, 2.24 | 5.36, 5.23 | 37.2, 37.6 | 0; 0 |
| 96 MiB | 8 MiB | `partial-cold` | -, - | 0.21, 0.19 | 0.05, 0.05 | 70.72, 71.85 | 70.97, 72.16 | 376.9, 371.1 | 1; 1 |
| 96 MiB | 8 MiB | `partial-prefetch` | 66.71, 67.58 | 1.06, 1.16 | 0.63, 0.65 | 2.76, 3.10 | 71.40, 72.70 | 372.6, 370.0 | 0; 1 |
| 96 MiB | 8 MiB | `partial-resident` | -, - | 2.08, 2.47 | 1.24, 1.21 | 2.50, 2.62 | 5.85, 6.21 | 40.8, 32.7 | 0; 0 |
| 96 MiB | 256 KiB | `partial-cold` | -, - | 0.22, 0.19 | 0.05, 0.05 | 64.67, 64.27 | 64.90, 64.58 | 1200.2, 1191.3 | 1; 1 |
| 96 MiB | 256 KiB | `partial-prefetch` | 61.18, 61.18 | 0.51, 0.45 | 0.15, 0.15 | 2.88, 3.25 | 64.99, 65.00 | 1201.0, 1187.7 | 0; 1 |
| 96 MiB | 256 KiB | `partial-resident` | -, - | 2.17, 2.43 | 1.20, 1.16 | 2.57, 2.63 | 6.11, 6.38 | 39.2, 39.2 | 0; 0 |

| held | fetch unit | arm | `ls -lR /bin` (ms) | checksum of `/tmp/held` (ms) | resident at plan (bytes) | payload reads at first reply; at end | MB read from the origin at first reply; at end | demand faults at first reply; at end |
|---|---|---|---|---|---|---|---|---|
| 4 MiB | 8 MiB | `mapped` | 26.7, 27.8 | 47.0, 46.8 | no pager | no origin | no origin | no pager |
| 4 MiB | 8 MiB | `partial-cold` | 26.5, 26.3 | 48.0, 47.8 | 0 | 3; 3 | 23.2; 23.2 | 67 to 68; 87 to 89 |
| 4 MiB | 8 MiB | `partial-replay` | 27.5, 28.2 | 48.7, 47.4 | 0 | 3; 3 | 23.2; 23.2 | 0; 20 to 21 |
| 4 MiB | 8 MiB | `partial-resident` | 27.3, 27.7 | 47.3, 47.0 | 23187456 to 23195648 | 0; 0 | 0.0; 0.0 | 0; 0 |
| 4 MiB | 8 MiB | `partial-prefetch` | 26.8, 27.7 | 47.7, 47.4 | 8388608 | 3; 3 | 23.2; 23.2 | 25 to 26; 41 to 42 |
| 4 MiB | 256 KiB | `mapped` | 26.7, 27.8 | 47.5, 47.5 | no pager | no origin | no origin | no pager |
| 4 MiB | 256 KiB | `partial-cold` | 24.6, 26.6 | 365.4, 366.6 | 0 | 45; 60 | 11.7; 15.6 | 97 to 103; 140 to 143 |
| 4 MiB | 256 KiB | `partial-replay` | 26.7, 28.9 | 365.2, 366.9 | 0 | 45; 60 | 11.7; 15.6 | 0; 39 to 41 |
| 4 MiB | 256 KiB | `partial-resident` | 26.8, 29.0 | 47.8, 47.7 | 23195648 | 0; 0 | 0.0; 0.0 | 0; 0 |
| 4 MiB | 256 KiB | `partial-prefetch` | 25.8, 27.2 | 365.6, 366.6 | 262144 | 45; 60 | 11.7; 15.6 | 91 to 92; 133 to 134 |
| 96 MiB | 8 MiB | `mapped` | 26.8, 27.5 | 1027.7, 1025.8 | no pager | no origin | no origin | no pager |
| 96 MiB | 8 MiB | `partial-cold` | 26.1, 27.2 | 1696.0, 1698.9 | 0 | 5; 15 | 36.0; 119.9 | 66 to 68; 99 to 100 |
| 96 MiB | 8 MiB | `partial-replay` | 27.2, 27.7 | 1703.0, 1700.1 | 0 | 5; 15 | 36.0; 119.9 | 0 to 1; 32 to 33 |
| 96 MiB | 8 MiB | `partial-resident` | 26.4, 27.0 | 1028.4, 1025.1 | 119885824 | 0; 0 | 0.0; 0.0 | 0; 0 |
| 96 MiB | 8 MiB | `partial-prefetch` | 25.9, 27.9 | 1701.8, 1695.6 | 8388608 | 5; 15 | 36.0; 119.9 | 31 to 32; 62 |
| 96 MiB | 256 KiB | `mapped` | 28.1, 27.0 | 1030.2, 1028.2 | no pager | no origin | no origin | no pager |
| 96 MiB | 256 KiB | `partial-cold` | 73.4, 71.5 | 9568.8, 9554.3 | 0 | 44; 432 | 11.4; 113.1 | 95 to 97; 515 to 516 |
| 96 MiB | 256 KiB | `partial-replay` | 74.9, 73.6 | 9521.1, 9545.9 | 0 | 44; 432 | 11.4; 113.1 | 0; 418 to 420 |
| 96 MiB | 256 KiB | `partial-resident` | 29.3, 26.9 | 1026.8, 1027.9 | 119894016 to 119898112 | 0; 0 | 0.0; 0.0 | 0; 0 |
| 96 MiB | 256 KiB | `partial-prefetch` | 72.7, 71.2 | 9556.4, 9525.1 | 262144 | 44; 432 | 11.4; 113.1 | 89 to 91; 508 |

In all 400 trials the first reply was `42` and the checksum the saved one; in the 320 of the pager arms no request was retried and no byte was placed by copying. In all 80 `partial-prefetch` trials the prefetch read one payload from the origin, one fetch unit was resident when the plan was built (8,388,608 or 262,144 bytes), and the restore returned with no demand fault and no further payload. In all 80 `partial-cold` trials the restore returned after one demand fault and one payload, as in the records above.

##### Each invocation

Median of ten trials, lowest and highest in brackets where they differ at the precision shown.

**Invocation 1: held=4 unit=blob tmpfs** — exit 0, 2026-12-03T02:52:16Z to 2026-12-03T02:52:33Z, load 8.20 12.00 10.17 then 7.64 11.64 10.09; file system tmpfs; image 256 MiB, data 23187456 bytes in 3 blobs, fetch unit 8 MiB; first-touch profile 68 ranges, 278528 bytes asked, 20967424 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.27 (1.96–3.17) | - | - | - | - | 34.4 (31.6–35.5) | 26.7 (26.2–29.1) | 47.0 (41.9–49.2) |
| partial-cold | 70.38 (69.95–72.34) | - | 0.20 (0.16–0.22) | 0.03 (0.03–0.04) | 70.15 (69.72–72.11) | 243.7 (241.0–250.7) | 26.5 (25.7–27.0) | 48.0 (45.1–49.2) |
| partial-replay | 205.04 (204.65–208.98) | - | 0.17 (0.15–0.25) | 201.98 (201.65–205.09) | 3.00 (2.40–3.64) | 237.9 (236.2–240.7) | 27.5 (26.3–27.9) | 48.7 (47.8–49.6) |
| partial-resident | 5.71 (4.90–7.38) | - | 2.41 (1.83–2.97) | 1.15 (1.10–1.19) | 2.19 (1.73–3.64) | 37.7 (36.2–39.6) | 27.3 (24.7–28.3) | 47.3 (44.5–48.8) |
| partial-prefetch | 71.64 (70.94–75.61) | 67.27 (66.83–68.66) | 1.29 (1.23–1.88) | 0.70 (0.66–1.13) | 2.28 (1.97–5.90) | 242.8 (240.7–244.9) | 26.8 (26.2–27.6) | 47.7 (46.8–50.0) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 3 | 23187456 | 20967424 | 0 | 0 | 68 | 202 | 203.9 (203.1–209.7) |
| partial-cold | end | 3 | 23187456 | 22634496 (22626304–22634496) | 0 | 0 | 89 (88–89) | 223 (222–223) | 205.5 (204.7–211.8) |
| partial-replay | first reply | 3 | 23187456 | 20967424 | 0 | 0 | 0 | 202 | 201.9 (201.6–205.1) |
| partial-replay | end | 3 | 23187456 | 22634496 | 0 | 0 | 21 | 223 | 204.1 (203.3–207.0) |
| partial-resident | first reply | 0 | 0 | 23187456 | 0 | 23187456 | 0 | 134 | 0.0 |
| partial-resident | end | 0 | 0 | 23187456 | 0 | 23187456 | 0 | 134 | 0.0 |
| partial-prefetch | first reply | 3 | 23187456 | 22523904 | 0 | 8388608 | 25 | 159 | 134.3 (133.6–136.0) |
| partial-prefetch | end | 3 | 23187456 | 23056384 | 0 | 8388608 | 41 | 175 | 135.7 (134.9–137.2) |

**Invocation 2: held=4 unit=256KiB tmpfs** — exit 0, 2026-12-03T02:52:33Z to 2026-12-03T02:53:28Z, load 7.64 11.64 10.09 then 6.17 10.53 9.80; file system tmpfs; image 256 MiB, data 23195648 bytes in 3 blobs, fetch unit 256 KiB; first-touch profile 103 ranges, 421888 bytes asked, 10113024 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.49 (1.74–3.54) | - | - | - | - | 34.5 (33.0–35.7) | 26.7 (25.6–28.3) | 47.5 (46.8–49.9) |
| partial-cold | 64.54 (63.87–64.94) | - | 0.20 (0.15–0.44) | 0.03 | 64.23 (63.66–64.72) | 1137.7 (1129.2–1142.2) | 24.6 (24.1–25.3) | 365.4 (361.0–367.6) |
| partial-replay | 1057.44 (1051.22–1059.55) | - | 0.21 (0.14–0.79) | 1054.21 (1048.29–1056.41) | 2.79 (2.34–3.57) | 1090.9 (1083.3–1092.6) | 26.7 (26.4–27.1) | 365.2 (362.2–367.2) |
| partial-resident | 5.36 (4.69–7.10) | - | 2.01 (1.77–2.49) | 1.08 (1.06–1.11) | 2.11 (1.80–3.87) | 37.2 (35.9–39.8) | 26.8 (25.5–28.0) | 47.8 (46.9–48.4) |
| partial-prefetch | 64.08 (63.67–65.22) | 61.10 (60.96–61.41) | 0.40 (0.38–0.48) | 0.11 (0.10–0.14) | 2.40 (2.15–3.70) | 1132.7 (1121.9–1136.5) | 25.8 (25.3–28.4) | 365.6 (362.1–367.0) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 45 | 11661312 | 10113024 | 0 | 0 | 103 | 238 | 1056.8 (1051.8–1058.5) |
| partial-cold | end | 60 | 15593472 | 14745600 (14741504–14745600) | 0 | 0 | 143 (142–143) | 278 (277–278) | 1369.8 (1361.7–1371.3) |
| partial-replay | first reply | 45 | 11661312 | 10113024 | 0 | 0 | 0 | 238 | 1054.2 (1048.2–1056.4) |
| partial-replay | end | 60 | 15593472 | 14741504 | 0 | 0 | 39 | 277 | 1367.1 (1358.3–1368.6) |
| partial-resident | first reply | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 135 | 0.0 |
| partial-resident | end | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 135 | 0.0 |
| partial-prefetch | first reply | 45 | 11661312 | 10104832 | 0 | 262144 | 92 | 228 | 994.9 (987.9–995.5) |
| partial-prefetch | end | 60 | 15593472 | 14745600 | 0 | 262144 | 134 | 270 | 1307.5 (1298.2–1308.7) |

**Invocation 3: held=96 unit=blob tmpfs** — exit 0, 2026-12-03T02:53:28Z to 2026-12-03T02:55:01Z, load 6.17 10.53 9.80 then 7.85 9.82 9.60; file system tmpfs; image 256 MiB, data 119885824 bytes in 15 blobs, fetch unit 8 MiB; first-touch profile 67 ranges, 274432 bytes asked, 28274688 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.46 (2.30–6.10) | - | - | - | - | 38.1 (36.4–41.0) | 26.8 (26.0–27.7) | 1027.7 (1020.2–1053.9) |
| partial-cold | 70.97 (69.36–74.14) | - | 0.21 (0.17–0.44) | 0.05 (0.04–0.06) | 70.72 (69.07–73.66) | 376.9 (373.7–379.1) | 26.1 (22.6–29.2) | 1696.0 (1657.5–1716.3) |
| partial-replay | 334.82 (332.80–337.98) | - | 0.20 (0.18–0.55) | 331.60 (329.71–334.59) | 3.03 (2.53–4.01) | 369.3 (363.6–373.2) | 27.2 (24.6–28.8) | 1703.0 (1648.7–1711.8) |
| partial-resident | 5.85 (5.20–7.43) | - | 2.08 (1.90–2.84) | 1.24 (1.19–1.33) | 2.50 (2.08–3.65) | 40.8 (37.7–42.9) | 26.4 (25.6–28.0) | 1028.4 (976.9–1038.4) |
| partial-prefetch | 71.40 (70.77–73.78) | 66.71 (66.26–69.41) | 1.06 (0.99–1.13) | 0.63 (0.59–0.80) | 2.76 (2.38–3.29) | 372.6 (371.5–375.9) | 25.9 (25.3–28.6) | 1701.8 (1692.1–1715.8) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 5 | 35999744 | 28282880 (28274688–28282880) | 0 | 0 | 68 (67–68) | 214 (213–214) | 334.4 (332.0–336.0) |
| partial-cold | end | 15 | 119885824 | 119250944 | 0 | 0 | 100 | 246 | 1004.2 (999.3–1009.1) |
| partial-replay | first reply | 5 | 35999744 | 28274688 (28274688–28282880) | 0 | 0 | 0 (0–1) | 213 (213–214) | 331.6 (329.8–334.7) |
| partial-replay | end | 15 | 119885824 | 119250944 | 0 | 0 | 33 | 246 | 1000.4 (997.8–1005.4) |
| partial-resident | first reply | 0 | 0 | 119885824 | 0 | 119885824 | 0 | 146 | 0.0 |
| partial-resident | end | 0 | 0 | 119885824 | 0 | 119885824 | 0 | 146 | 0.0 |
| partial-prefetch | first reply | 5 | 35999744 | 28803072 | 0 | 8388608 | 32 | 178 | 263.8 (262.8–264.3) |
| partial-prefetch | end | 15 | 119885824 | 119705600 (119705600–119709696) | 0 | 8388608 | 62 | 208 | 934.0 (930.9–936.5) |

**Invocation 4: held=96 unit=256KiB tmpfs** — exit 0, 2026-12-03T02:55:01Z to 2026-12-03T03:01:05Z, load 7.85 9.82 9.60 then 9.27 10.29 9.98; file system tmpfs; image 256 MiB, data 119898112 bytes in 15 blobs, fetch unit 256 KiB; first-touch profile 97 ranges, 397312 bytes asked, 10100736 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.69 (2.29–4.03) | - | - | - | - | 36.6 (34.6–37.5) | 28.1 (27.3–31.0) | 1030.2 (1024.1–1032.8) |
| partial-cold | 64.90 (63.93–65.34) | - | 0.22 (0.16–0.44) | 0.05 (0.04–0.06) | 64.67 (63.65–65.10) | 1200.2 (1186.8–1209.5) | 73.4 (72.4–75.6) | 9568.8 (9489.3–9633.5) |
| partial-replay | 1121.49 (1110.82–1122.52) | - | 0.30 (0.18–0.50) | 1117.93 (1107.41–1118.56) | 3.10 (2.64–4.19) | 1155.4 (1139.0–1157.4) | 74.9 (69.9–76.7) | 9521.1 (9454.3–9644.6) |
| partial-resident | 6.11 (5.71–6.85) | - | 2.17 (1.99–2.89) | 1.20 (1.15–1.29) | 2.57 (2.48–2.91) | 39.2 (38.1–40.2) | 29.3 (29.0–29.6) | 1026.8 (1019.5–1057.7) |
| partial-prefetch | 64.99 (64.36–65.21) | 61.18 (60.80–61.48) | 0.51 (0.40–1.00) | 0.15 (0.13–0.17) | 2.88 (2.63–3.56) | 1201.0 (1179.2–1206.2) | 72.7 (71.8–75.9) | 9556.4 (9432.2–9604.6) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 44 | 11370496 | 10100736 | 0 | 0 | 97 | 237 | 1117.1 (1109.5–1121.0) |
| partial-cold | end | 432 | 113082368 | 112562176 | 0 | 0 | 515 | 655 | 9557.2 (9522.7–9588.6) |
| partial-replay | first reply | 44 | 11370496 | 10100736 | 0 | 0 | 0 | 237 | 1117.9 (1107.3–1118.5) |
| partial-replay | end | 432 | 113082368 | 112562176 | 0 | 0 | 418 | 655 | 9541.8 (9499.3–9593.7) |
| partial-resident | first reply | 0 | 0 | 119898112 | 0 | 119898112 | 0 | 140 | 0.0 |
| partial-resident | end | 0 | 0 | 119898112 | 0 | 119898112 | 0 | 140 | 0.0 |
| partial-prefetch | first reply | 44 | 11370496 | 10145792 | 0 | 262144 | 91 | 232 | 1055.3 (1047.4–1059.7) |
| partial-prefetch | end | 432 | 113082368 | 112574464 | 0 | 262144 | 508 | 649 | 9484.8 (9439.1–9533.1) |

**Invocation 5: held=4 unit=blob tmpfs** — exit 0, 2026-12-03T03:01:06Z to 2026-12-03T03:01:22Z, load 9.27 10.29 9.98 then 8.55 10.08 9.91; file system tmpfs; image 256 MiB, data 23195648 bytes in 3 blobs, fetch unit 8 MiB; first-touch profile 68 ranges, 278528 bytes asked, 20938752 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.21 (1.79–2.62) | - | - | - | - | 34.1 (33.0–36.8) | 27.8 (25.6–28.2) | 46.8 (45.9–51.5) |
| partial-cold | 69.92 (69.06–71.93) | - | 0.20 (0.14–0.45) | 0.03 (0.02–0.03) | 69.73 (68.58–71.70) | 240.9 (240.0–243.9) | 26.3 (25.5–28.2) | 47.8 (46.2–51.6) |
| partial-replay | 203.76 (202.52–205.02) | - | 0.22 (0.15–0.54) | 200.84 (199.85–202.34) | 2.54 (2.06–3.09) | 235.3 (234.7–237.0) | 28.2 (27.0–29.2) | 47.4 (46.5–47.9) |
| partial-resident | 5.04 (4.58–6.28) | - | 2.00 (1.71–2.95) | 1.09 (1.06–1.11) | 2.04 (1.78–2.69) | 36.6 (35.9–38.8) | 27.7 (25.2–28.2) | 47.0 (46.6–47.6) |
| partial-prefetch | 71.43 (70.44–72.17) | 67.04 (66.28–67.70) | 1.22 (1.12–1.35) | 0.64 (0.61–0.77) | 2.50 (2.01–2.78) | 239.7 (236.8–241.2) | 27.7 (26.4–29.1) | 47.4 (46.6–49.1) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 3 | 23195648 | 20930560 | 0 | 0 | 67 | 202 | 202.6 (201.9–206.4) |
| partial-cold | end | 3 | 23195648 | 22577152 (22568960–22577152) | 0 | 0 | 88 (87–88) | 223 (222–223) | 204.1 (203.5–208.3) |
| partial-replay | first reply | 3 | 23195648 | 20938752 | 0 | 0 | 0 | 203 | 200.8 (199.8–202.3) |
| partial-replay | end | 3 | 23195648 | 22577152 | 0 | 0 | 20 | 223 | 202.7 (201.8–204.2) |
| partial-resident | first reply | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 135 | 0.0 |
| partial-resident | end | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 135 | 0.0 |
| partial-prefetch | first reply | 3 | 23195648 | 22536192 | 0 | 8388608 | 26 | 161 | 133.4 (132.8–134.0) |
| partial-prefetch | end | 3 | 23195648 | 23056384 | 0 | 8388608 | 42 | 177 | 134.7 (133.8–135.5) |

**Invocation 6: held=4 unit=256KiB tmpfs** — exit 0, 2026-12-03T03:01:22Z to 2026-12-03T03:02:17Z, load 8.55 10.08 9.91 then 6.24 9.19 9.62; file system tmpfs; image 256 MiB, data 23195648 bytes in 3 blobs, fetch unit 256 KiB; first-touch profile 100 ranges, 409600 bytes asked, 10088448 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.87 (2.16–3.36) | - | - | - | - | 36.5 (33.3–40.0) | 27.8 (27.2–29.8) | 47.5 (46.7–49.3) |
| partial-cold | 64.56 (64.15–65.66) | - | 0.21 (0.15–0.55) | 0.03 (0.02–0.04) | 64.21 (63.96–65.08) | 1138.8 (1126.6–1144.8) | 26.6 (25.5–27.6) | 366.6 (365.1–368.6) |
| partial-replay | 1058.16 (1055.48–1060.04) | - | 0.17 (0.15–0.20) | 1054.96 (1052.56–1056.99) | 2.90 (2.48–4.01) | 1091.7 (1087.8–1094.7) | 28.9 (28.2–30.8) | 366.9 (361.1–368.5) |
| partial-resident | 5.23 (4.83–5.92) | - | 1.92 (1.81–2.61) | 1.07 (1.05–1.10) | 2.24 (1.84–2.48) | 37.6 (36.3–40.4) | 29.0 (27.0–30.9) | 47.7 (46.1–48.3) |
| partial-prefetch | 64.39 (63.66–64.75) | 61.12 (60.68–61.27) | 0.41 (0.37–0.50) | 0.12 (0.12–0.14) | 2.70 (2.13–3.10) | 1132.9 (1119.8–1136.4) | 27.2 (26.6–28.8) | 366.6 (363.9–369.0) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 45 | 11661312 | 10088448 (10047488–10092544) | 0 | 0 | 100 (97–101) | 233 (230–234) | 1057.5 (1052.1–1059.4) |
| partial-cold | end | 60 | 15593472 | 14774272 (14757888–14774272) | 0 | 0 | 142 (140–142) | 275 (273–275) | 1370.9 (1364.1–1372.7) |
| partial-replay | first reply | 45 | 11661312 | 10088448 | 0 | 0 | 0 | 233 | 1054.9 (1052.5–1056.9) |
| partial-replay | end | 60 | 15593472 | 14766080 | 0 | 0 | 41 | 274 | 1368.1 (1362.8–1370.5) |
| partial-resident | first reply | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 133 | 0.0 |
| partial-resident | end | 0 | 0 | 23195648 | 0 | 23195648 | 0 | 133 | 0.0 |
| partial-prefetch | first reply | 45 | 11661312 | 10092544 | 0 | 262144 | 91 | 225 | 995.3 (985.6–996.2) |
| partial-prefetch | end | 60 | 15593472 | 14774272 | 0 | 262144 | 133 | 267 | 1308.3 (1296.1–1309.9) |

**Invocation 7: held=96 unit=blob tmpfs** — exit 0, 2026-12-03T03:02:17Z to 2026-12-03T03:03:50Z, load 6.24 9.19 9.62 then 8.18 8.97 9.49; file system tmpfs; image 256 MiB, data 119885824 bytes in 15 blobs, fetch unit 8 MiB; first-touch profile 67 ranges, 274432 bytes asked, 28319744 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.48 (2.19–3.28) | - | - | - | - | 29.6 (25.5–32.7) | 27.5 (26.8–27.9) | 1025.8 (1005.2–1063.0) |
| partial-cold | 72.16 (69.93–73.01) | - | 0.19 (0.17–0.63) | 0.05 (0.04–0.06) | 71.85 (69.72–72.75) | 371.1 (367.7–378.7) | 27.2 (26.1–29.7) | 1698.9 (1686.3–1708.5) |
| partial-replay | 335.96 (334.59–342.98) | - | 0.21 (0.17–0.48) | 332.50 (331.81–340.04) | 2.71 (2.35–3.94) | 362.9 (361.0–369.9) | 27.7 (27.5–31.0) | 1700.1 (1652.1–1705.5) |
| partial-resident | 6.21 (5.39–8.47) | - | 2.47 (1.91–3.21) | 1.21 (1.16–1.46) | 2.62 (2.15–3.99) | 32.7 (31.7–34.2) | 27.0 (26.4–42.0) | 1025.1 (908.0–1031.0) |
| partial-prefetch | 72.70 (71.48–77.81) | 67.58 (66.60–73.27) | 1.16 (1.01–1.70) | 0.65 (0.55–0.81) | 3.10 (2.28–3.58) | 370.0 (366.6–375.6) | 27.9 (25.7–32.8) | 1695.6 (1671.2–1706.0) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 5 | 35999744 | 28319744 (28311552–28319744) | 0 | 0 | 67 (66–67) | 209 (208–209) | 335.7 (332.5–339.1) |
| partial-cold | end | 15 | 119885824 | 119312384 | 0 | 0 | 99 | 241 | 1006.0 (1001.7–1013.8) |
| partial-replay | first reply | 5 | 35999744 | 28319744 | 0 | 0 | 0 | 209 | 332.4 (331.7–340.0) |
| partial-replay | end | 15 | 119885824 | 119312384 | 0 | 0 | 32 | 241 | 1006.9 (1000.5–1013.8) |
| partial-resident | first reply | 0 | 0 | 119885824 | 0 | 119885824 | 0 | 142 | 0.0 |
| partial-resident | end | 0 | 0 | 119885824 | 0 | 119885824 | 0 | 142 | 0.0 |
| partial-prefetch | first reply | 5 | 35999744 | 28778496 | 0 | 8388608 | 31 | 173 | 264.9 (262.3–266.3) |
| partial-prefetch | end | 15 | 119885824 | 119709696 | 0 | 8388608 | 62 | 204 | 935.8 (930.1–939.2) |

**Invocation 8: held=96 unit=256KiB tmpfs** — exit 0, 2026-12-03T03:03:50Z to 2026-12-03T03:09:54Z, load 8.18 8.97 9.49 then 19.15 15.69 12.16; file system tmpfs; image 256 MiB, data 119894016 bytes in 15 blobs, fetch unit 256 KiB; first-touch profile 95 ranges, 389120 bytes asked, 10121216 installed; 50 runs

| arm | restore returns (ms) | of it: prefetch | of it: plan | of it: prepare | of it: the rest | first reply (ms) | `ls -lR /bin` (ms) | checksum of held memory (ms) |
|---|---|---|---|---|---|---|---|---|
| mapped | 2.69 (2.19–3.74) | - | - | - | - | 35.9 (35.4–39.2) | 27.0 (26.6–28.3) | 1028.2 (972.7–1065.7) |
| partial-cold | 64.58 (63.88–65.44) | - | 0.19 (0.17–0.41) | 0.05 (0.04–0.06) | 64.27 (63.61–65.23) | 1191.3 (1149.8–1200.0) | 71.5 (68.1–73.6) | 9554.3 (9518.1–9584.2) |
| partial-replay | 1115.24 (1111.73–1120.85) | - | 0.19 (0.16–0.46) | 1111.82 (1108.69–1116.77) | 3.45 (2.82–4.18) | 1149.7 (1144.3–1155.4) | 73.6 (72.5–76.2) | 9545.9 (9441.0–9588.8) |
| partial-resident | 6.38 (5.86–6.89) | - | 2.43 (1.98–3.21) | 1.16 (1.15–1.67) | 2.63 (2.21–3.12) | 39.2 (36.8–40.3) | 26.9 (26.0–27.9) | 1027.9 (1015.1–1044.3) |
| partial-prefetch | 65.00 (64.11–65.59) | 61.18 (60.74–61.42) | 0.45 (0.36–0.49) | 0.15 (0.14–0.20) | 3.25 (2.43–3.80) | 1187.7 (1178.7–1194.2) | 71.2 (71.0–74.6) | 9525.1 (9493.8–9572.3) |

| arm | at | upstream payload fetches | upstream payload bytes | bytes mapped | bytes filled | resident at plan | demand faults | pager requests | blocked in the resolver (ms) |
|---|---|---|---|---|---|---|---|---|---|
| partial-cold | first reply | 44 | 11366400 | 10121216 | 0 | 0 | 95 | 237 | 1115.2 (1110.7–1128.7) |
| partial-cold | end | 432 | 113078272 | 112566272 (112566272–112570368) | 0 | 0 | 515 (515–516) | 657 (657–658) | 9538.2 (9516.3–9560.5) |
| partial-replay | first reply | 44 | 11366400 | 10121216 | 0 | 0 | 0 | 237 | 1111.7 (1108.6–1116.7) |
| partial-replay | end | 432 | 113078272 | 112566272 | 0 | 0 | 420 | 657 | 9535.6 (9485.9–9555.5) |
| partial-resident | first reply | 0 | 0 | 119894016 | 0 | 119894016 | 0 | 142 | 0.0 |
| partial-resident | end | 0 | 0 | 119894016 | 0 | 119894016 | 0 | 142 | 0.0 |
| partial-prefetch | first reply | 44 | 11366400 | 10166272 | 0 | 262144 | 89 | 232 | 1052.2 (1046.6–1055.1) |
| partial-prefetch | end | 432 | 113078272 | 112582656 | 0 | 262144 | 508 | 651 | 9472.0 (9434.9–9493.6) |

#### What the numbers say

Ranges below are of the invocations' medians unless a sentence says otherwise: four invocations at each fetch unit.

- **With the state's ranges fetched first, the restore does not wait for the origin.** After the prefetch, the rest of the restore took 2.28 to 3.10 ms at the blob unit and 2.40 to 3.25 ms at 256 KiB, beside 2.04 to 2.63 ms for `partial-resident` and against 69.73 to 71.85 ms and 64.21 to 64.67 ms for `partial-cold`. From the end of the prefetch to the restore's return, plan and `prepare` included, is 4.43 to 4.98 ms at the blob unit (3.84 to 7.84 ms over its forty trials) and 2.94 to 3.89 ms at 256 KiB (2.63 to 4.40 ms); a restore with everything resident returns in 5.04 to 6.38 ms.
- **The wait is moved, not removed.** The prefetch took 66.71 to 67.58 ms at the blob unit (66.26 to 73.27 ms over forty trials) and 61.10 to 61.18 ms at 256 KiB (60.68 to 61.48 ms): what the cold arm spends inside the restore. Counted from the start of the trial, the prefetching restore returned between 0.46 ms earlier and 1.51 ms later than the cold one in the eight invocations' medians. The benchmark issues the fetch on the restoring thread, immediately before the plan, so nothing else could have run beside it.
- **The prefetch costs about the same at either unit, as the restore's own fault did in the second record.** The series prints one payload read of the origin for it; on this path (a new cache, a blob with a sidecar manifest, default verification) the pager reads the blob's manifest and HEAD first, which is from its code and not from a count printed here, and each of the three is delayed 20 ms. 256 KiB instead of 8 MiB of payload takes about 6 ms off.
- **The plan and `prepare` grow by what is now resident.** At the blob unit the plan found 63 to 79 resident pieces and took 1.06 to 1.29 ms where the cold arm's took 0.19 to 0.21 ms, and `prepare` 0.63 to 0.70 ms against 0.03 to 0.05 ms. At 256 KiB, 8 or 9 pieces, 0.40 to 0.51 ms and 0.11 to 0.15 ms.
- **The first reply is not shown to come sooner.** `partial-prefetch` answered between 0.7 ms later and 5.9 ms earlier than `partial-cold` in the eight invocations' medians and earlier in 60 rounds of 80, with the ten trials' ranges overlapping in all eight invocations. It read as many payloads and bytes by the first reply as the cold arm at both units. What differs is where they are waited for: the resolver's blocked time up to the first reply is 61.7 to 70.9 ms lower than the cold arm's, the payload the prefetch took, and at the blob unit the arm took 25 to 32 demand faults before the first reply where the cold arm took 66 to 68, the prefetched blob being mapped in `prepare` (89 to 92 against 95 to 103 at 256 KiB).

#### Decision

- **The route works for this guest: `restore_touched_ranges`, then `fetch_image_ranges` on the plan's client, then the plan.** That answers what the first record's decision left open for a prefetch before the plan. Replay through the resolver once the watch is up is still not measured.
- **When a worker issues the fetch is not decided here.** Issuing the fetch where this benchmark does moves the origin wait before the plan. These trials do not establish a change in time to first reply. Whether a worker can issue it early enough to overlap its other work, and what that saves, is for the worker's launch path to measure.
- No change to `restore_partial`, to the function or to the pager follows from this record.

#### Not measured

The fetch issued beside other work, and any saving in time to first reply. Which ranges were fetched: the benchmark does not print them, and only their effect shows here (one fetch unit resident at the plan, one payload read); #2408's tests are what show two adjacent pages for this fixture guest, its wall clock and its system time. The calls to the resolver during the recorded restores: the count came with the review, whose own single trials at both units saw none in the prefetching arm and one in the cold arm. A host kernel on which the set a restore touches is smaller than the list, which is a bound on every kernel (Linux 5.15 defers the system-time page). A guest booted with `no-kvmclock`, whose list is empty. More than one vCPU. arm64, where the function answers `Unsupported`. The measured tree lacks #2438. As in the second record: the same saved image at both units, a cost per byte fetched, a real object store, fetches in parallel, the ext4 work directory, residency, any guest but the idle fixture, a host that is not shared.

#### Raw output

Trimmed as in the first record, and less the script's line for the free space of the host's root volume.

```text
Thu Dec  3 02:52:16 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
Model name:                              Intel(R) Xeon(R) 6975P-C
Hypervisor vendor:                       KVM
Mem:             743          38          56           0         652         705
... (per-trial raw logs trimmed in Wave 2A; full history in git; 1294 lines omitted) ...
=== invocation 8: exit 0 end 2026-12-03T03:09:54Z load 19.15 15.69 12.16
0
Thu Dec  3 03:09:54 UTC 2026
```

## A job's root in the guest: a private ext4 copy, or a shared lower with a private upper (`root_layouts`)

#1971 compares two shapes of a job's root file system. Storage measured the host side (`crates/rvisor-image/benches/root_disk_control.rs` and its record in `crates/rvisor-image/BENCHMARKS.md`): what it costs the host, for each job, to produce a private copy of an image's ext4 disk or an empty ext4 upper beside a shared read-only EROFS lower. Nothing there boots a guest. This record is the guest side under Vivid on x86-64 KVM: with one image and one kernel, what each shape costs from machine start to a guest that answers, runs a command, reads file data, walks the tree and writes.

| arm | the machine's disks | how it boots |
|---|---|---|
| `ext4-copy` | The image as one ext4 disk (`RootDiskWriter::Native`), copied to a private file for each machine with `fs::copy` and attached writable as `/dev/vda`. | The kernel mounts it (`root=/dev/vda rw`) and runs `init=/sbin/rvisor-vivid-agent rvisor.agent=/dev/hvc1`. No initial RAM disk. |
| `lower-upper` | The image as one EROFS lower (`build_root_lower`), attached read-only as `/dev/vda` and shared by every machine, and a new ext4 upper for each machine (`build_root_upper`) as `/dev/vdb`. | The fixture's `initrd.cpio`, whose `/init` mounts both, assembles the overlay, switches root and serves the agent: `rvisor.lower=/dev/vda rvisor.upper=/dev/vdb rvisor.agent=/dev/hvc1`. |

Both arms boot one image id. The image is the corpus storage measured (`CorpusSpec::parse("files-N", 1971)`) with two programs appended to its tar before ingest, BusyBox at `/busybox` and the agent at `/sbin/rvisor-vivid-agent`, both taken from the fixture. Building the tar, the image, the ext4 disk and the lower is set-up: it is timed and printed, and storage's record owns those numbers.

A trial is one machine, one vCPU, 1024 MiB:

| field | what it times |
|---|---|
| `prepare_ms` | What the host does for this machine before it can be built: the `fs::copy` of the ext4 disk, or `build_root_upper`. |
| `ready_ms` | From just before `X86_64Machine::build` to the agent's answer to `hello`. `build_ms` and `start_ms` are inside it: `build` returned, `start` returned. |
| `exec_ms` | The first exec's round trip, `/busybox true`. |
| `read_ms` | `/busybox sha256sum` over 259 corpus files chosen by `CorpusSpec::sample_indices`, their first read in this machine. The digests are compared with the corpus's own. |
| `walk_ms` | `/busybox find / -xdev ! -path /lost+found \| /busybox wc -l`. The count must be at least the corpus's entries and the same in every trial of both arms. |
| `write_ms` | Create a 4096-byte file, `sync`, read it back. The host compares the bytes after the clock has stopped. |
| `stop_ms` | `stop` on the machine. |
| `private_allocated_bytes` | `st_blocks * 512` of the private disk after the machine has stopped. |

Between `prepare_ms` and the start of `ready_ms` nothing is timed: the benchmark opens the disk or the two disks, copies the initial RAM disk's bytes for `lower-upper` (the file was read once in set-up) and opens the kernel. After the write's read-back is compared and before the timed stop, the trial checks that PID 1's root is the mount it should be (ext4, or the overlay). The two arms alternate, and the arm that goes first swaps every trial; `ext4-copy` is first in the first trial of every invocation. An invocation ends by comparing the lower's SHA-256 with the one taken before the first trial. A failed check in a trial, or an exec that times out, fails the invocation with the guest's console tail; a changed lower fails it with one line.

The benchmark has since changed: from the section "The whole tree enumerated, and every file read and verified, a machine each" on, `walk_ms` is replaced by `enumerate_ms`, a `verify_ms` is added, and a trial is one machine with one of those two workloads. The table and the paragraph above describe the benchmark as the sittings before that section ran it.

### Environment

- **Machine:** Intel Xeon 6975P-C, 96 CPUs online (192 CPU ids), 743 GiB RAM, itself a KVM guest (`Hypervisor vendor: KVM`), so every guest here is nested. Shared with other users. One-minute `/proc/loadavg` was between 17.20 and 24.46 at the starts and ends of the ten invocations.
- **This author's other work on the host:** none during the ten invocations, by the author's own account of what they had started. The raw output's line `own cargo or rustc processes at start` is mislabelled: it counts command lines matching `cargo` or `rustc` under the build account, which several users share, less the benchmark's own, and printed 16 and 21 at the two starts. Read by working directory two minutes into the first sitting, the only matches under this author's directories were the benchmark's. Neither is a continuous trace, and the load figures do not say whose work it was.
- **OS:** Linux 7.0.0-1017-aws x86_64.
- **Guest and fixture:** Linux 6.1.193 with ext4, EROFS without compression, overlayfs and quota, built earlier on this host with `cargo xtask fixtures --vivid --vivid-agent built --vivid-initrd --arch x86_64` at #2408's head, `3511d7d6`. `crates/rvisor-guest` and the x86-64 fixture configuration are the same at that commit and at the measured one; `crates/xtask` is not, so a fixture built at the measured commit was not shown to be identical. The fixture's `MANIFEST` is at the top of each sitting's raw output.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, printed inside the checkout; `bench` profile.
- **Commit:** `de86358b7c75ddf63aca7581a23a9b5bea0bbf00`, which is this change's benchmark on `main` at `7655f85e`. The SHA-256 of `benches/root_layouts.rs` as it ran is in the raw output.
- **Work directory, two sittings:** `tmpfs` (`/dev/shm`), then `ext4` on the host's root volume, an NVMe-attached network volume (`lsblk` names its parent Amazon Elastic Block Store; read by this change's reviewer after the series). On tmpfs every image file is in memory (no swap device was listed when the reviewer looked, also after the series). On ext4 the images had been written by the same invocation's set-up moments before; their resident pages were not sampled (`fincore` is absent) and `/proc/sys/vm/drop_caches` is not writable, so each `run` line says `host_cache=as_left_by_setup_and_prior_runs` and nothing here is a cold-disk number. The two sittings are labelled apart as #2097 asks.

### Command

```sh
# the two paths are placeholders: the fixture directory and a new work directory
export RVISOR_VIVID_FIXTURE=/path/to/fixture
cargo bench -j 8 -p rvisor-vivid --bench root_layouts -- files-1000 --work /path/to/workdir --trials 10
cargo bench -j 8 -p rvisor-vivid --bench root_layouts -- files-50000 --work /path/to/workdir --trials 10
cargo bench -j 8 -p rvisor-vivid --bench root_layouts -- files-2000000 --work /path/to/workdir --trials 5
```

Each line twice, back to back, from one script with one binary: first with the work directory on tmpfs (six invocations), then on ext4 (four: the script skipped `files-2000000` there because the volume had 60 GiB free). All ten exited 0. A third sitting, `files-2000000` on ext4 alone, was stopped by hand after one trial of one arm; it is in no table and has its own section below. A further sitting on XFS, six invocations added after this record was first merged, has its own section and tables below as well. So have two invocations of `files-2000000` that the orchestrator ran on a second host, with the work directory on ext4 on a network volume.

### Result

Each cell lists the two invocations' medians (ten trials an arm; five at `files-2000000`).

| work directory | corpus | arm | prepare (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|
| tmpfs | files-1000 | `ext4-copy` | 18.39, 17.85 | 166.7, 160.5 | 1.75, 1.41 | 30.7, 29.8 | 12.1, 11.5 | 2.0, 2.1 | 67108864 |
| tmpfs | files-1000 | `lower-upper` | 0.15, 0.13 | 184.2, 177.1 | 1.90, 1.70 | 32.4, 30.6 | 11.2, 10.5 | 1.7, 1.7 | 110592 |
| tmpfs | files-50000 | `ext4-copy` | 153.45, 150.10 | 161.9, 163.6 | 1.43, 1.54 | 66.1, 61.5 | 519.5, 513.9 | 4.5, 4.3 | 469762048 |
| tmpfs | files-50000 | `lower-upper` | 0.17, 0.16 | 167.0, 169.0 | 1.51, 1.60 | 66.0, 69.6 | 658.9, 634.8 | 1.8, 2.6 | 163840 |
| tmpfs | files-2000000 | `ext4-copy` | 5434.49, 5211.58 | 159.7, 156.2 | 1.41, 1.43 | 142.5, 146.7 | 27155.1, 32378.9 | 18.2, 14.4 | 17112760320 |
| tmpfs | files-2000000 | `lower-upper` | 1.23, 1.30 | 180.8, 168.5 | 1.69, 1.67 | 103.3, 95.2 | 48501.5, 40790.5 | 28.5, 24.7 | 1310720 |
| ext4 | files-1000 | `ext4-copy` | 24.15, 22.96 | 165.3, 163.1 | 1.33, 1.33 | 28.6, 28.1 | 10.9, 10.6 | 6.3, 5.1 | 67112960 |
| ext4 | files-1000 | `lower-upper` | 0.15, 0.13 | 162.4, 160.8 | 1.67, 1.40 | 29.6, 29.0 | 9.6, 9.6 | 9.6, 9.0 | 110592 |
| ext4 | files-50000 | `ext4-copy` | 169.02, 161.05 | 225.1, 217.9 | 1.40, 1.36 | 61.8, 63.2 | 500.9, 506.9 | 9.9, 10.4 | 469766144 |
| ext4 | files-50000 | `lower-upper` | 0.18, 0.20 | 167.9, 169.2 | 1.48, 1.57 | 63.4, 62.5 | 608.5, 608.8 | 12.2, 11.8 | 167936 |

The private disk's allocated bytes are the same in every trial of a row unless a range is given. On tmpfs the copy of the 17.1 GB disk allocates all of it, though set-up's own file allocates 11,978,166,272 bytes: `fs::copy` there writes the holes.

The sum of the two timed intervals `prepare_ms` and `ready_ms` in each trial, median (range), in milliseconds. It is not one continuous clock: what lies between the two is not timed.


| work directory | corpus | invocation | `ext4-copy` | `lower-upper` |
|---|---|---|---|---|
| tmpfs | files-1000 | 1 | 184.9 (178.1–343.7) | 184.3 (165.5–275.1) |
| tmpfs | files-1000 | 2 | 178.8 (167.6–223.4) | 177.2 (161.4–209.5) |
| tmpfs | files-50000 | 1 | 316.6 (301.9–362.0) | 167.1 (159.7–195.1) |
| tmpfs | files-50000 | 2 | 317.0 (302.1–340.1) | 169.2 (154.4–189.6) |
| tmpfs | files-2000000 | 1 | 5594.2 (5503.5–5606.3) | 182.1 (165.5–210.9) |
| tmpfs | files-2000000 | 2 | 5368.1 (5313.2–5848.6) | 169.7 (158.5–178.8) |
| ext4 | files-1000 | 1 | 189.4 (183.9–196.2) | 162.6 (156.6–173.5) |
| ext4 | files-1000 | 2 | 186.7 (181.9–195.3) | 160.9 (157.0–165.0) |
| ext4 | files-50000 | 1 | 396.1 (382.0–408.3) | 168.1 (160.3–199.3) |
| ext4 | files-50000 | 2 | 391.9 (357.9–961.7) | 169.4 (161.5–204.0) |

#### Each invocation

Median (minimum–maximum) over the trials of the invocation.

**tmpfs, files-1000, invocation 1** — exit 0, 2026-12-03T03:41:34Z to 2026-12-03T03:41:41Z, load 21.27 16.96 15.14 then 21.00 16.97 15.15; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 0.0 s (6010880 bytes), ingest 0.0 s, ext4 disk 0.0 s (67108864 bytes, 8421376 allocated), lower 0.0 s (8388608 bytes); sample 259 files, 791852 bytes; walk 1064 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 18.39 (17.21–19.34) | 9.8 (9.4–38.8) | 10.0 (9.8–39.1) | 166.7 (159.0–324.3) | 1.75 (1.38–3.35) | 30.7 (27.6–68.3) | 12.1 (10.6–22.4) | 2.0 (1.8–10.4) | 0.25 (0.14–0.69) |
| lower-upper | 0.15 (0.11–0.21) | 10.3 (9.8–13.1) | 10.5 (10.0–13.3) | 184.2 (165.4–274.9) | 1.90 (1.50–2.74) | 32.4 (29.5–48.0) | 11.2 (10.1–21.9) | 1.7 (1.5–2.4) | 0.29 (0.18–0.49) |

**tmpfs, files-1000, invocation 2** — exit 0, 2026-12-03T03:41:41Z to 2026-12-03T03:41:46Z, load 21.00 16.97 15.15 then 21.08 17.06 15.19; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 0.0 s (6010880 bytes), ingest 0.0 s, ext4 disk 0.0 s (67108864 bytes, 8421376 allocated), lower 0.0 s (8388608 bytes); sample 259 files, 791852 bytes; walk 1064 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 17.85 (16.17–18.92) | 9.9 (9.2–11.2) | 10.2 (9.4–11.3) | 160.5 (150.8–205.5) | 1.41 (1.34–2.08) | 29.8 (28.2–31.6) | 11.5 (10.5–17.6) | 2.1 (1.8–2.9) | 0.28 (0.10–0.36) |
| lower-upper | 0.13 (0.10–0.17) | 10.1 (9.2–23.4) | 10.4 (9.4–23.6) | 177.1 (161.3–209.3) | 1.70 (1.40–2.73) | 30.6 (28.9–39.6) | 10.5 (9.2–24.4) | 1.7 (1.5–4.7) | 0.29 (0.16–0.55) |

**tmpfs, files-50000, invocation 1** — exit 0, 2026-12-03T03:41:46Z to 2026-12-03T03:42:08Z, load 21.08 17.06 15.19 then 20.47 17.19 15.28; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes); sample 259 files, 693129 bytes; walk 50779 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 153.45 (144.38–175.53) | 9.7 (9.2–10.9) | 9.9 (9.3–11.0) | 161.9 (156.9–186.4) | 1.43 (1.32–2.46) | 66.1 (59.7–72.3) | 519.5 (497.7–614.4) | 4.5 (4.2–7.0) | 0.19 (0.15–0.45) |
| lower-upper | 0.17 (0.15–0.23) | 10.8 (9.8–17.2) | 11.0 (10.0–17.4) | 167.0 (159.5–194.9) | 1.51 (1.31–4.55) | 66.0 (60.7–92.4) | 658.9 (605.2–1199.7) | 1.8 (1.6–9.2) | 0.49 (0.18–1.13) |

**tmpfs, files-50000, invocation 2** — exit 0, 2026-12-03T03:42:08Z to 2026-12-03T03:42:29Z, load 20.47 17.19 15.28 then 17.54 16.77 15.19; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes); sample 259 files, 693129 bytes; walk 50779 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 150.10 (145.50–171.84) | 9.7 (9.2–15.4) | 9.9 (9.4–15.6) | 163.6 (153.9–177.9) | 1.54 (1.32–2.93) | 61.5 (60.6–73.8) | 513.9 (471.0–541.7) | 4.3 (3.9–13.2) | 0.31 (0.17–0.70) |
| lower-upper | 0.16 (0.15–0.19) | 10.4 (9.8–12.1) | 10.6 (9.9–12.3) | 169.0 (154.2–189.4) | 1.60 (1.33–2.02) | 69.6 (60.9–83.7) | 634.8 (604.1–723.7) | 2.6 (1.6–9.2) | 0.40 (0.19–0.57) |

**tmpfs, files-2000000, invocation 1** — exit 0, 2026-12-03T03:42:29Z to 2026-12-03T03:50:56Z, load 17.54 16.77 15.19 then 17.20 20.55 18.15; 5 trials an arm, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 16.2 s (7592069120 bytes), ingest 17.3 s, ext4 disk 7.1 s (17112760320 bytes, 11978166272 allocated), lower 5.9 s (11590959104 bytes); sample 259 files, 656346 bytes; walk 2029251 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 5434.49 (5326.55–5447.82) | 9.8 (9.2–10.6) | 10.0 (9.3–10.8) | 159.7 (158.5–177.0) | 1.41 (1.30–4.18) | 142.5 (133.8–143.9) | 27155.1 (19071.2–28169.8) | 18.2 (13.8–34.0) | 0.22 (0.14–0.35) |
| lower-upper | 1.23 (1.08–1.28) | 10.7 (10.6–18.8) | 10.8 (10.7–18.9) | 180.8 (164.2–209.7) | 1.69 (1.58–2.49) | 103.3 (99.4–108.4) | 48501.5 (38170.3–81149.5) | 28.5 (9.0–40.4) | 0.31 (0.24–0.73) |

**tmpfs, files-2000000, invocation 2** — exit 0, 2026-12-03T03:50:56Z to 2026-12-03T03:58:25Z, load 17.20 20.55 18.15 then 24.46 26.41 21.82; 5 trials an arm, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 16.0 s (7592069120 bytes), ingest 17.3 s, ext4 disk 7.2 s (17112760320 bytes, 11978166272 allocated), lower 5.7 s (11590959104 bytes); sample 259 files, 656346 bytes; walk 2029251 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 5211.58 (5147.33–5692.40) | 9.6 (9.4–10.5) | 9.7 (9.6–10.7) | 156.2 (152.1–165.9) | 1.43 (1.38–2.09) | 146.7 (142.4–149.8) | 32378.9 (21796.8–36724.5) | 14.4 (13.3–18.8) | 0.43 (0.28–0.94) |
| lower-upper | 1.30 (1.23–1.33) | 11.1 (9.9–12.8) | 11.2 (10.1–13.0) | 168.5 (157.3–177.5) | 1.67 (1.43–2.85) | 95.2 (89.9–107.7) | 40790.5 (31298.5–47134.8) | 24.7 (2.1–37.1) | 0.30 (0.23–1.15) |

**ext4, files-1000, invocation 1** — exit 0, 2026-12-03T03:58:25Z to 2026-12-03T03:58:31Z, load 24.46 26.41 21.82 then 23.79 26.24 21.78; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 0.0 s (6010880 bytes), ingest 0.0 s, ext4 disk 0.0 s (67108864 bytes, 8421376 allocated), lower 0.0 s (8388608 bytes); sample 259 files, 791852 bytes; walk 1064 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 24.15 (22.18–29.86) | 9.3 (8.9–10.4) | 9.5 (9.1–10.6) | 165.3 (158.4–171.8) | 1.33 (1.26–1.67) | 28.6 (27.3–32.9) | 10.9 (10.3–12.0) | 6.3 (3.8–7.2) | 0.24 (0.08–0.87) |
| lower-upper | 0.15 (0.13–0.16) | 10.0 (8.7–11.5) | 10.3 (8.8–11.6) | 162.4 (156.5–173.4) | 1.67 (1.32–2.41) | 29.6 (28.0–31.4) | 9.6 (9.3–10.6) | 9.6 (6.8–11.5) | 0.29 (0.14–0.65) |

**ext4, files-1000, invocation 2** — exit 0, 2026-12-03T03:58:31Z to 2026-12-03T03:58:36Z, load 23.79 26.24 21.78 then 22.76 25.99 21.73; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 0.0 s (6010880 bytes), ingest 0.0 s, ext4 disk 0.0 s (67108864 bytes, 8421376 allocated), lower 0.0 s (8388608 bytes); sample 259 files, 791852 bytes; walk 1064 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 22.96 (21.58–24.72) | 9.0 (8.6–10.2) | 9.1 (8.7–10.3) | 163.1 (159.9–171.1) | 1.33 (1.26–2.17) | 28.1 (27.3–35.7) | 10.6 (10.2–11.0) | 5.1 (3.4–10.3) | 0.40 (0.23–0.87) |
| lower-upper | 0.13 (0.12–0.16) | 9.9 (9.1–10.3) | 10.0 (9.3–10.4) | 160.8 (156.8–164.8) | 1.40 (1.30–2.33) | 29.0 (28.3–30.4) | 9.6 (9.1–11.6) | 9.0 (6.2–11.3) | 0.37 (0.15–0.90) |

**ext4, files-50000, invocation 1** — exit 0, 2026-12-03T03:58:36Z to 2026-12-03T03:58:57Z, load 22.76 25.99 21.73 then 19.53 25.05 21.51; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes); sample 259 files, 693129 bytes; walk 50779 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 169.02 (160.52–180.43) | 9.5 (9.1–10.4) | 9.7 (9.2–10.5) | 225.1 (210.3–239.1) | 1.40 (1.30–1.91) | 61.8 (59.4–68.4) | 500.9 (476.3–539.1) | 9.9 (7.1–23.1) | 0.31 (0.15–0.63) |
| lower-upper | 0.18 (0.17–0.20) | 10.5 (9.7–13.6) | 10.6 (9.9–13.8) | 167.9 (160.1–199.1) | 1.48 (1.31–2.79) | 63.4 (60.1–72.6) | 608.5 (589.8–644.6) | 12.2 (8.8–18.3) | 0.32 (0.17–0.92) |

**ext4, files-50000, invocation 2** — exit 0, 2026-12-03T03:58:57Z to 2026-12-03T03:59:20Z, load 19.53 25.05 21.51 then 18.91 24.45 21.40; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes); sample 259 files, 693129 bytes; walk 50779 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 161.05 (152.89–301.46) | 9.6 (8.8–10.4) | 9.9 (8.9–10.6) | 217.9 (201.5–808.9) | 1.36 (1.27–1.62) | 63.2 (59.1–76.0) | 506.9 (489.5–550.8) | 10.4 (8.7–38.7) | 0.31 (0.12–0.59) |
| lower-upper | 0.20 (0.17–0.21) | 10.1 (9.3–11.0) | 10.2 (9.5–11.2) | 169.2 (161.3–203.8) | 1.57 (1.31–2.37) | 62.5 (61.0–79.4) | 608.8 (575.0–627.5) | 11.8 (5.5–48.2) | 0.42 (0.22–0.62) |

### What the numbers say

Ninety rounds in the two sittings: ten an invocation at the two smaller corpora, five at `files-2000000`. A round is one trial of each arm. "Ranges" are the minimum to the maximum of an arm's trials in one invocation. Where two ranges overlap nothing is decided on that measure. Where they are apart the direction held in that invocation; with two invocations of five or ten trials on a shared host, that is an observation and not a settled size.

- **The copy is the cost that grows with the image.** `prepare` for `ext4-copy` is 17.85 to 24.15 ms at 1,000 files, 150.10 to 169.02 ms at 50,000 and 5.21 and 5.43 s at 2,000,000 (medians of the invocations). The upper is 0.13 to 0.20 ms at the two smaller corpora and 1.23 and 1.30 ms at the largest. The upper was faster in all 90 rounds and the two ranges are apart in all ten invocations. The sum of the two timed intervals, `prepare` and `ready`, has medians of 5.59 and 5.37 s for the copy at 2,000,000 files and 182 and 170 ms for the lower and upper.
- **From `build` to the agent's answer neither arm is ahead in both sittings.** On tmpfs `lower-upper` is later by 2.0 to 22.2 ms (the median of the per-round differences in each of the six invocations), it is earlier in 9 of 50 rounds, and the ranges overlap in all six. On ext4 at 1,000 files it is earlier by 1.7 and 2.9 ms with overlapping ranges. On ext4 at 50,000 files it is earlier in 20 of 20 rounds, by 55.7 and 46.3 ms; the ranges are apart in the first invocation and overlap in the second, where the first `ext4-copy` trial took 808.9 ms. `ext4-copy` takes 225.1 and 217.9 ms there against 161.9 and 163.6 ms on tmpfs. `build_ms` and `start_ms` are close in all four, and `ready` less `start` still differs by 56.5 and 47.5 ms between the arms, so most of the difference is after `start` returned. The clocks do not say whether it is the volume, writeback, the guest or the host's scheduler. The sittings ran in one order, tmpfs first.
- **The first trial of an invocation.** `ext4-copy` is the first machine of every invocation. Its first `ready` is above the median of its other trials in 7 of 10 invocations, and the first `lower-upper`'s in 6 of 10. The two largest cases: 286.8 against 165.6 ms (`ext4-copy`, tmpfs, 1,000 files, first invocation) and 808.9 against 217.1 ms (`ext4-copy`, ext4, 50,000 files, second invocation). The first trials are in every figure here.
- **The first exec is not separated:** medians of 1.33 to 1.90 ms in both arms, the invocations' medians of the per-round difference between 0.00 and 0.36 ms, single rounds from 1.82 ms in favour of `lower-upper` to 3.04 ms against it, ranges overlapping in all ten invocations.
- **Reading file data:** at the two smaller corpora the invocations' medians of the per-round difference are 0.4 to 4.2 ms against `lower-upper`, single rounds range from 36.2 ms in its favour to 23.0 ms against it, and the ranges overlap in all eight invocations. At 2,000,000 files `lower-upper` read the sample faster in 10 of 10 rounds, 103.3 and 95.2 ms against 142.5 and 146.7 ms, with the ranges apart in both invocations. This is 259 chosen files after boot, not the image's read throughput.
- **Walking the whole tree favours the copy from 50,000 files up.** At 1,000 files (1,064 entries) `lower-upper` is 0.6 to 1.4 ms faster with overlapping ranges. At 50,000 files (50,779 entries) it is slower in 40 of 40 rounds, by 91.8 to 131.5 ms (medians of the per-round difference): medians of 608.5 to 658.9 ms against 500.9 to 519.5 ms, a ratio of the medians of 1.20 to 1.27. The ranges are apart in three of the four invocations and overlap in the first on tmpfs, where one `lower-upper` walk took 1199.7 ms. At 2,000,000 files (2,029,251 entries, in a 1024 MiB guest, after the sample read) the medians are 48.5 and 40.8 s against 27.2 and 32.4 s, ratios of the medians of 1.79 and 1.26, and `lower-upper` is slower in 9 of 10 rounds. No size of penalty is established there: in the first invocation the `lower-upper` walks span 43.0 s against a difference of 21.3 s between the medians, and in the second the ranges overlap and the medians differ by 8.4 s. Nothing was recorded of the guest's memory, reclaim or directory cache that would explain the spread.
- **The synced write shows no consistent direction.** The medians of the per-round difference favour `lower-upper` by 2.7 and 1.9 ms at 50,000 files on tmpfs and `ext4-copy` by 3.4 and 2.7 ms at 1,000 files on ext4 (`lower-upper` faster in none of those 20 rounds); elsewhere the sign changes between rounds, and at 2,000,000 files single rounds differ by up to 25.3 ms one way and 12.3 ms the other. The ranges overlap in all ten invocations. The write creates a new file; no file of the lower is overwritten.
- **Private bytes for a machine**, measured after it has stopped, having booted, run the steps above and created one 4096-byte file: the whole image for `ext4-copy` (67,108,864, 469,762,048 and 17,112,760,320 bytes on tmpfs), and 110,592, 163,840 and 1,310,720 bytes for the upper. Nothing here measures the upper's size before `build`.
- **The lower's SHA-256 was the same before and after** each of the ten invocations, and in each invocation the walk counted the same number of entries in every trial of both arms. The count is compared, not the names.

Ranges overlap, so nothing is decided between the arms, on: `ready` on tmpfs, at 1,000 files on ext4 and in the second invocation at 50,000 files on ext4; the first exec; the sample read below 2,000,000 files; the write; and the walk at 1,000 files, in the first invocation at 50,000 files on tmpfs and in the second at 2,000,000.

For a job that walks its whole tree once, these runs do not settle whether the walk costs more than the copy saves at 2,000,000 files. The sum within each trial of the timed intervals `prepare`, `ready`, first exec, sample read and walk has medians of 32.9 and 38.3 s for `ext4-copy` and 48.8 and 41.1 s for `lower-upper`: the copy has the lower median in both invocations, and the lower sum in 5 of 5 rounds of the first and 3 of 5 of the second. The `lower-upper` sums span 43.0 and 15.8 s, each wider than its invocation's difference between the medians (15.9 and 2.7 s), and in the second invocation the two ranges overlap. These are sums of recorded intervals, not an end-to-end clock.

### Decision

None is taken here: the layout is #1971's to decide, and neither arm wins every guest measure. What this record adds, for a Vivid guest on this host and, in the last bullet, on the orchestrator's second host:

- **For the lower and upper:** no per-machine copy (medians of 5.4 and 5.2 s of host time for each machine at 2,000,000 files on tmpfs, against 1.2 and 1.3 ms to make the upper), the sample read at 2,000,000 files, and a private disk of 1.3 MB after the trial against 17.1 GB.
- **For the copy:** a walk of the whole tree, in every round at 50,000 files (ratios of the medians of 1.20 to 1.27) and in 9 of 10 at 2,000,000 files, where the size of the difference is not established.
- **Not separated by these runs:** boot to the agent's answer, the first exec, reads of the sample below 2,000,000 files and the synced write.
- **Where the host's file system clones** (the XFS sitting below): the copy's preparation has medians of about a millisecond or less, with a first clone of an invocation that took 605.7 ms once at 2,000,000 files. From 50,000 files up the walk still favours the copy and the sample read favours the lower and upper; the first exec favours the lower and upper at every size. Host cache residency was not measured there.
- **The two whole-tree workloads at 50,000 files, a machine each** (the last section before "Not measured"): enumeration was slower on the lower and upper in 58 of 60 rounds, by ratios of the medians of 1.19 to 1.23, with the ranges apart on ext4 and XFS and overlapping on tmpfs; reading and verifying every file did not separate the arms in any of the six invocations.
- **Where the host copies onto a network volume at 2,000,000 files** (the orchestrator's two invocations on a second host, below): the copy's preparation has medians of 24.6 and 57.1 s and its boot to the agent's answer 13.9 and 9.5 s, against 1.40 and 4.97 ms and 174.4 and 175.4 ms for the lower and upper. The sum of the timed intervals through the walk was lower for the lower and upper in 10 of 10 pairs, with the ranges apart in one invocation and overlapping in the other. The walk favours the copy there too, in 9 of 10 pairs. The first exec and the sample read follow the order within a pair and are not separated between the arms.

### The stopped third sitting

After the two sittings, this author removed two of their own build directories from the root volume and started `files-2000000` on ext4 alone, with 73,776,353,280 bytes free. It finished set-up and one trial of `ext4-copy`, began the first `lower-upper` trial, and was then stopped by its author with SIGTERM. There is one completed arm, no completed pair, no final SHA-256 of the lower and no summary, so it is in no table above. Its one `run` line: `prepare_ms=22718.449`, `ready_ms=17399.885` (of which `build_ms=320.457`), `read_ms=142.662`, `walk_ms=35478.207`, 2,029,251 entries, `private_allocated_bytes=17113022464`. One trial, the first of its invocation, on a volume this run had just written its images and the copy to: an observation with nothing to compare it with.

The reason for stopping was a misreading by the author, not anything the log shows. Two minutes in, the volume had 29 GiB free and the work directory held 38 GiB. The author took the 38 GiB for set-up alone and expected the private copy to take the host below 20 GiB free. The benchmark had already removed its tar and store and the copy was already there, so 29 GiB was about the low point, and the script's budget of 44 GiB was not shown to be too low.

<details><summary>the stopped sitting's output</summary>

The two paths in cargo's last message are replaced by `<bench binary>` and `<work directory>`; nothing else is changed.

```text
sitting=ext4
Thu Dec  3 04:00:01 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
On-line CPU(s) list:                     0-95
Model name:                              Intel(R) Xeon(R) 6975P-C
... (per-trial raw logs trimmed in Wave 2A; full history in git; 32 lines omitted) ...

Caused by:
  process didn't exit successfully: `<bench binary> files-2000000 --work <work directory> --trials 5 --bench` (signal: 15, SIGTERM: termination signal)
```

</details>

### A further sitting on XFS, where the copy is a clone

After the two sittings above had been reviewed, the same script ran once more with the work directory on XFS: all three corpora, each twice, six invocations between 2026-12-03T04:36:30Z and 2026-12-03T04:51:28Z, all exit 0. It answers two lines that were under "Not measured": completed pairs at `files-2000000` with the images on a disk, and a file system that clones. The two come together, so this sitting does not show a full copy on a disk at that size. Its figures are in no table above and are not pooled with them.

- **Volume:** XFS with `reflink=1` on a RAID-0 array of three local NVMe instance-store devices (`xfs_info` on the mount point, `/proc/mdstat` and `lsblk`, read by this author after the sitting; the script's own `xfs_info` line failed because it was given a directory, and is in the raw output as it printed). Other users of the host write to the same volume.
- **The copy is a clone.** Every `ext4-copy` `run` line says `reflink=true`: after the machine had stopped, `filefrag` flagged at least one extent of the private disk as shared. Before the first invocation the script also cloned a 1 GiB file of random bytes on the volume with `copy_file_range`, the call `std::fs::copy` tries first on Linux: 0.090 ms, and the copy's one extent flagged shared. That probe is the script's and is not committed; the benchmark's `reflink` field is the evidence and the probe a second look.
- **Machine, OS, guest, fixture and toolchain:** as above. One-minute load was between 15.55 and 21.94 at the starts and ends of the six invocations. The raw output's line `cargo or rustc processes of this account at start, all users of it` printed 10; the account is shared. This author had no build, test or reviewer on the host during the sitting, by their own account; read by working directory a minute before the start, nothing under their directories matched.
- **Commit:** `d60d19046269388037452e56cc48ea7c1b5cf919`, the head of #2509 as it was queued. `benches/root_layouts.rs` has the SHA-256 it had in the first two sittings; the raw output prints it.
- **Host cache:** as in the ext4 sitting, `drop_caches` is not writable and `fincore` is absent, so resident pages were not sampled and every `run` line says `host_cache=as_left_by_setup_and_prior_runs`. One difference between the arms is not controlled here and may bear on the read figures below: set-up had just written the lower and read all of it for its SHA-256, while a clone is a new file that shares blocks on the device, not pages in the host's cache.
- **Command:** the three lines under "Command", each twice, back to back, from the same script with one binary.

Each timing cell lists the two invocations' medians (ten trials an arm; five at `files-2000000`). The last column is `st_blocks * 512` of the arm's private backing file after the trial, the clone or the upper: one figure where every trial of the row has it, otherwise the least and the greatest over all trials of both invocations.

| work directory | corpus | arm | prepare (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|
| xfs | files-1000 | `ext4-copy` | 0.14, 0.12 | 161.8, 157.7 | 3.13, 3.43 | 31.9, 31.4 | 11.8, 11.9 | 3.8, 3.6 | 9302016 |
| xfs | files-1000 | `lower-upper` | 0.16, 0.14 | 171.3, 162.9 | 1.70, 1.56 | 29.6, 30.2 | 9.9, 9.9 | 3.2, 2.8 | 110592 |
| xfs | files-50000 | `ext4-copy` | 0.15, 0.14 | 161.7, 160.0 | 3.27, 3.41 | 98.3, 101.3 | 496.5, 513.0 | 5.9, 6.2 | 314929152 |
| xfs | files-50000 | `lower-upper` | 0.23, 0.23 | 161.4, 164.5 | 1.42, 1.47 | 63.2, 62.5 | 598.5, 605.1 | 3.5, 3.3 | 163840 |
| xfs | files-2000000 | `ext4-copy` | 1.16, 0.32 | 169.4, 172.8 | 3.50, 3.51 | 327.4, 329.6 | 22004.3, 29314.2 | 22.3, 30.8 | 12041175040 to 12042358784 |
| xfs | files-2000000 | `lower-upper` | 1.54, 1.38 | 183.1, 173.7 | 1.84, 2.01 | 103.1, 95.7 | 40372.4, 36828.9 | 20.9, 27.8 | 1314816 |

For the clone that column counts the blocks it shares with the image's own file.

The sum of the two timed intervals `prepare_ms` and `ready_ms` in each trial, median (range), in milliseconds:

| corpus | invocation | `ext4-copy` | `lower-upper` |
|---|---|---|---|
| files-1000 | 1 | 161.9 (155.4–177.4) | 171.5 (160.4–186.2) |
| files-1000 | 2 | 157.8 (152.4–162.7) | 163.0 (153.5–172.5) |
| files-50000 | 1 | 161.8 (152.1–177.5) | 161.7 (155.8–169.2) |
| files-50000 | 2 | 160.1 (156.6–204.9) | 164.7 (157.4–179.4) |
| files-2000000 | 1 | 172.6 (162.2–788.3) | 184.6 (165.2–198.7) |
| files-2000000 | 2 | 173.0 (167.6–184.3) | 175.3 (173.0–185.1) |

#### Each invocation on XFS

Median (minimum–maximum) over the trials of the invocation.

**xfs, files-1000, invocation 1** — exit 0, 2026-12-03T04:36:30Z to 2026-12-03T04:36:35Z, load 17.25 14.90 18.40 then 17.15 14.92 18.38; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 0.0 s (6010880 bytes), ingest 0.0 s, ext4 disk 0.0 s (67108864 bytes, 8421376 allocated), lower 0.0 s (8388608 bytes); sample 259 files, 791852 bytes; walk 1064 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 0.14 (0.11–0.73) | 9.5 (8.7–10.7) | 9.7 (8.8–10.9) | 161.8 (155.3–177.2) | 3.13 (2.80–3.93) | 31.9 (30.7–34.4) | 11.8 (11.1–13.3) | 3.8 (2.7–4.2) | 0.34 (0.16–0.77) |
| lower-upper | 0.16 (0.16–0.18) | 10.2 (9.9–11.2) | 10.3 (10.0–11.3) | 171.3 (160.2–186.0) | 1.70 (1.42–2.93) | 29.6 (28.7–44.6) | 9.9 (9.4–15.2) | 3.2 (2.4–5.4) | 0.35 (0.17–1.35) |

**xfs, files-1000, invocation 2** — exit 0, 2026-12-03T04:36:35Z to 2026-12-03T04:36:40Z, load 17.15 14.92 18.38 then 16.66 14.86 18.34; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 0.0 s (6010880 bytes), ingest 0.0 s, ext4 disk 0.0 s (67108864 bytes, 8421376 allocated), lower 0.0 s (8388608 bytes); sample 259 files, 791852 bytes; walk 1064 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 0.12 (0.11–0.81) | 8.9 (8.2–11.2) | 9.1 (8.3–11.3) | 157.7 (152.3–161.9) | 3.43 (2.74–4.17) | 31.4 (29.4–35.3) | 11.9 (11.3–14.4) | 3.6 (2.5–4.5) | 0.28 (0.16–0.46) |
| lower-upper | 0.14 (0.14–0.18) | 9.4 (9.0–10.4) | 9.7 (9.1–10.5) | 162.9 (153.4–172.4) | 1.56 (1.35–1.92) | 30.2 (29.7–36.6) | 9.9 (9.5–10.1) | 2.8 (2.2–3.7) | 0.47 (0.28–0.98) |

**xfs, files-50000, invocation 1** — exit 0, 2026-12-03T04:36:40Z to 2026-12-03T04:36:58Z, load 16.66 14.86 18.34 then 15.55 14.70 18.24; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes); sample 259 files, 693129 bytes; walk 50779 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 0.15 (0.13–15.25) | 10.0 (9.1–11.1) | 10.3 (9.2–11.3) | 161.7 (152.0–168.9) | 3.27 (2.94–4.30) | 98.3 (91.2–132.2) | 496.5 (484.6–639.8) | 5.9 (5.1–7.8) | 0.44 (0.20–0.77) |
| lower-upper | 0.23 (0.21–0.29) | 10.4 (9.7–14.3) | 10.6 (9.9–14.5) | 161.4 (155.5–169.0) | 1.42 (1.28–2.33) | 63.2 (59.1–73.4) | 598.5 (584.1–649.1) | 3.5 (2.5–9.6) | 0.53 (0.28–1.08) |

**xfs, files-50000, invocation 2** — exit 0, 2026-12-03T04:36:58Z to 2026-12-03T04:37:17Z, load 15.55 14.70 18.24 then 15.62 14.79 18.19; 10 trials an arm, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.1 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes); sample 259 files, 693129 bytes; walk 50779 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 0.14 (0.12–15.26) | 10.1 (9.0–11.1) | 10.2 (9.1–11.2) | 160.0 (156.4–204.8) | 3.41 (2.91–4.91) | 101.3 (93.8–114.3) | 513.0 (479.2–531.2) | 6.2 (4.9–7.6) | 0.36 (0.23–0.71) |
| lower-upper | 0.23 (0.20–0.37) | 10.2 (9.8–14.6) | 10.4 (10.0–14.8) | 164.5 (157.1–179.1) | 1.47 (1.34–2.51) | 62.5 (60.1–66.8) | 605.1 (570.3–753.1) | 3.3 (2.5–4.9) | 0.53 (0.23–0.81) |

**xfs, files-2000000, invocation 1** — exit 0, 2026-12-03T04:37:17Z to 2026-12-03T04:43:53Z, load 15.62 14.79 18.19 then 21.94 16.54 17.55; 5 trials an arm, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 14.4 s (7592069120 bytes), ingest 16.3 s, ext4 disk 6.7 s (17112760320 bytes, 11978166272 allocated), lower 5.7 s (11590959104 bytes); sample 259 files, 656346 bytes; walk 2029251 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 1.16 (0.28–605.70) | 10.9 (9.8–26.2) | 11.0 (9.9–26.4) | 169.4 (161.9–182.6) | 3.50 (2.89–5.05) | 327.4 (319.0–331.9) | 22004.3 (19413.7–22464.9) | 22.3 (19.1–40.4) | 0.55 (0.18–0.63) |
| lower-upper | 1.54 (1.37–1.98) | 11.6 (10.7–23.0) | 13.5 (10.8–23.2) | 183.1 (163.8–197.3) | 1.84 (1.42–2.88) | 103.1 (90.6–122.2) | 40372.4 (35740.8–56828.4) | 20.9 (7.6–38.7) | 0.36 (0.21–0.79) |

**xfs, files-2000000, invocation 2** — exit 0, 2026-12-03T04:43:53Z to 2026-12-03T04:51:28Z, load 21.94 16.54 17.55 then 16.83 19.02 18.58; 5 trials an arm, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 14.7 s (7592069120 bytes), ingest 17.2 s, ext4 disk 6.5 s (17112760320 bytes, 11978166272 allocated), lower 5.9 s (11590959104 bytes); sample 259 files, 656346 bytes; walk 2029251 entries; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | stop (ms) |
|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | 0.32 (0.28–0.61) | 10.6 (9.9–22.5) | 10.7 (10.2–22.7) | 172.8 (167.3–183.7) | 3.51 (3.04–4.30) | 329.6 (313.7–344.5) | 29314.2 (18220.4–44254.6) | 30.8 (21.6–39.6) | 0.28 (0.15–0.36) |
| lower-upper | 1.38 (1.24–1.74) | 13.1 (11.6–19.6) | 13.3 (11.7–19.8) | 173.7 (171.6–183.8) | 2.01 (1.67–2.24) | 95.7 (92.2–115.0) | 36828.9 (34833.7–69541.6) | 27.8 (17.4–29.3) | 0.37 (0.28–1.27) |

#### What the XFS sitting says

Fifty rounds, read as the ninety above are: overlapping ranges decide nothing, and ranges apart in two invocations are an observation.

- **Preparation: medians of about a millisecond or less, and a first clone that can take far longer.** The clone's medians are 0.14 and 0.12 ms at 1,000 files, 0.15 and 0.14 ms at 50,000 and 1.16 and 0.32 ms at 2,000,000 (medians of the invocations), against 0.16 and 0.14, 0.23 and 0.23 and 1.54 and 1.38 ms for the upper. The first clone of an invocation is the slowest in five of the six, and in those it grows with the image: 0.73 and 0.81 ms, 15.25 and 15.26 ms, and 605.7 ms in the first invocation at 2,000,000 files, whose paired upper took 1.37 ms (`prepare` plus `ready` for that pair: 788.3 against 165.2 ms). The second invocation's first clone at that size took 0.32 ms. The medians of the other clones of each invocation are 0.13 and 0.12 ms, 0.15 and 0.14 ms, and 0.73 and 0.44 ms. At 2,000,000 files the two arms' ranges overlap in the first invocation, and in the second every clone was prepared faster than every upper. So this sitting shows neither a preparation cost that is independent of the image nor one equal to the upper's: it shows small medians and a first machine that can pay more.
- **From `build` to the agent's answer the arms are not separated:** the invocations' medians of the per-round difference run from -0.7 to +9.1 ms (`lower-upper` less `ext4-copy`), and the ranges overlap in all six.
- **The first exec is slower on the clone in 50 of 50 rounds:** medians of 3.13 to 3.51 ms against 1.42 to 2.01 ms, the ranges apart in 5 of the six invocations (they overlap in the first at 1,000 files). In the first two sittings this measure was not separated.
- **Reading file data favours the lower and upper from 50,000 files up, with possible differences in host cache residency.** At 1,000 files the ranges overlap. At 50,000 files `lower-upper` read the sample in 63.2 and 62.5 ms against 98.3 and 101.3 ms, and at 2,000,000 files in 103.1 and 95.7 ms against 327.4 and 329.6 ms: faster in 30 of 30 rounds, the ranges apart in all four invocations. Whether the clone's reads came from the device and the lower's from memory was not measured: no resident pages were sampled and no device counters read. For context only, from a separate sitting that this record does not pool: on tmpfs the same read took 142.5 and 146.7 ms for the full copy and 103.3 and 95.2 ms for the lower and upper at 2,000,000 files.
- **Walking the whole tree still favours the copy from 50,000 files up.** At 1,000 files `lower-upper` is faster by 1.9 and 2.1 ms (medians of the per-round difference; the ranges overlap in the first invocation and are apart in the second). At 50,000 files it is slower in 9 of 10 and 10 of 10 rounds, by 100.2 and 91.6 ms: medians of 598.5 and 605.1 ms against 496.5 and 513.0 ms, ratios of the medians of 1.21 and 1.18; the ranges overlap in the first invocation and are apart in the second. At 2,000,000 files it is slower in 5 of 5 and 4 of 5 rounds: medians of 40.4 and 36.8 s against 22.0 and 29.3 s, ratios of the medians of 1.83 and 1.26. In the first invocation the ranges are apart, with the `lower-upper` walks spanning 21.1 s against a difference of 18.4 s between the medians; in the second they overlap, the `ext4-copy` walks spanning 26.0 s and the `lower-upper` walks 34.7 s against a difference of 7.5 s. As on tmpfs, no size of penalty is established at that size.
- **The synced write is not separated:** the ranges overlap in all six invocations. At 50,000 files `lower-upper` was faster in 8 of 10 and 10 of 10 rounds, by 2.3 and 2.8 ms.
- **Private bytes are not comparable here.** The clone's `st_blocks * 512` after the trial is 9,302,016, 314,929,152 and 12,041,175,040 to 12,042,358,784 bytes, which is 0.88, 14.23 and 63.0 to 64.2 MB above what set-up's own file allocates (8,421,376, 300,699,648 and 11,978,166,272 bytes) and counts every block the two share. How many of the clone's blocks a trial made private was not measured. The upper is 110,592, 163,840 and 1,314,816 bytes.
- **The lower's SHA-256 was the same before and after** each of the six invocations, and in each the walk counted the same number of entries in every trial of both arms.

For a job that walks its whole tree once at 2,000,000 files, the sum within each trial of `prepare`, `ready`, first exec, sample read and walk has medians of 22.5 and 29.8 s for the clone and 40.7 and 37.1 s for `lower-upper`. The clone has the lower sum in 5 of 5 rounds of the first invocation and 4 of 5 of the second. In the first the two ranges are apart (20.5 to 23.0 s against 36.0 to 57.1 s); in the second they overlap (18.7 to 44.8 s against 35.1 to 69.8 s). These are sums of recorded intervals, not an end-to-end clock.

What it adds for #1971, on this host: where the work directory's file system clones, the copy's preparation has medians of 1.2 ms or less at every size, with a first clone of an invocation that took up to 605.7 ms at 2,000,000 files; the private bytes "Decision" counts for the lower and upper were not measured for a clone. From 50,000 files up the walk still favours the copy and the sample read favours the lower and upper; at 1,000 files the walk's medians favour the lower and upper and the read's ranges overlap. The first exec favours the lower and upper at every size. Host cache residency was not measured and may differ between the arms. It does not show what a clone costs once a machine has written much of its disk, nor what many clones of one image cost the volume.

### Two invocations at `files-2000000` on ext4 on a network volume, run by the orchestrator on a second host

The orchestrator ran `files-2000000` twice, five trials an arm, on a second host with the work directory on ext4 on an Amazon Elastic Block Store volume, and posted the result on #1971 ([first post](https://github.com/motivic-ai/rvisor/issues/1971#issuecomment-7368332735), [recovered transcript](https://github.com/motivic-ai/rvisor/issues/1971#issuecomment-7370685758)). It is a case this record's own sittings do not have: completed pairs with a full copy on a disk at that size. This record's author did not run or observe it. This section holds the per-trial CSV and recovered transcript from those two posts, the figures computed from them here, and the host conditions as the posts state them. Its figures are in no table above and are not pooled with them.

- **In the posts, and under "Raw output" as posted:** twenty trials in ten pairs in the CSV, and the recovered 92-line benchmark transcript (`Thu Dec 3 04:37:28 UTC 2026` to `Thu Dec 3 05:03:27 UTC 2026`, `returncode=0`). All twenty `run` lines match the CSV's `prepare_ms`, `ready_ms`, `exec_ms`, `read_ms`, `walk_ms`, `write_ms` and `private_allocated_bytes` exactly, and the CSV's `to_walk_end` is the sum of the first five to within 0.002 ms. The transcript supplies the fixture `MANIFEST` (matching the first host's digests), invocation loads (`11.05, 9.94, 10.97` before invocation 1; `13.43, 13.62, 12.84` between invocations 1 and 2; `18.14, 14.01, 13.80` after invocation 2), free bytes before each invocation (`88,331,149,312` and `71,534,620,672`), set-up timings (`corpus_tar` `60.03` and `17.92 s`, `ingest` `36.71` and `24.98 s`, `build_ext4` `9.23` and `7.52 s` for `17,112,760,320` bytes / `11,978,166,272` allocated, `build_lower` `12.70` and `7.23 s` for `11,590,959,104` bytes / `11,588,980,736` and `11,588,956,160` allocated), `sample` (`259` files, `656,346` bytes), `image_id`, `lower_before` and `lower_after` SHA-256 (`a69e2aef402b94399a4f4dc11a0a187e53ae90306eac7271889fed9644358b1f`, unchanged in both invocations), `drop_caches_requested=false drop_caches_open=unavailable`, `walk_entries=2029251`, `private_quota=false`, `reflink=false` (`ext4-copy`) / `na` (`lower-upper`), `build_ms`, `start_ms`, `stop_ms`, and per-invocation wall/CPU/RSS (`700.07 s` and `858.46 s`).
- **Not in either post, so not in this record:** what else ran on the host, the toolchain (`rustc --version`), the build profile's settings, and a Git revision recorded at build time. The original interrupted trial is excluded, and the one `run` line of the stopped third sitting above is not among the rows.
- **Host, as the first post states it:** a shared Intel Xeon 6975P-C x86-64 KVM host, 192 logical CPUs, 371 GiB RAM, Ubuntu 24.04, Linux 7.0.0-1017-aws. Each guest one vCPU, 1 GiB, Linux 6.1.193. All image and private disk files on the ext4 volume. Host cache as set-up and earlier trials left it, with no forced eviction.
- **Binary:** the posts say a copied release executable was invoked twice as `root_layouts-d855d4da65f402fc files-2000000 --work "$work" --trials 5` with `RVISOR_VIVID_FIXTURE` set, give the executable's SHA-256 as `5c7d81d12d272ccd66c525eb83986c9c1c220e3d05b36ba26143c3c7cb5c88c7` and the benchmark source's as `9349ffe4ec4eb775b633d79b6aeb88f8108345903f3fcb23bd645bec6725b182`. The second is the SHA-256 of `benches/root_layouts.rs` in the raw output of the sittings above, and the second post reports that the retained source directory on the build host matched all 2,312 tracked paths at `#2509` head `d60d190462` by Git blob hash and file mode (though the original build did not record a Git revision or toolchain). The third line under "Command" runs the same benchmark, corpus and trial count from a checkout.

The rows alternate the arm that goes first, `ext4-copy` first in pairs 1, 3 and 5 of each invocation, as the benchmark does. Each timing cell lists the two invocations' medians (five trials an arm). Every trial walked `2,029,251` entries.

| work directory | corpus | arm | prepare (ms) | ready (ms) | first exec (ms) | sample read (ms) | walk (ms) | write (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|
| ext4, network volume, second host | files-2000000 | `ext4-copy` | 24639.48, 57143.74 | 13893.0, 9544.2 | 12.37, 11.32 | 1192.6, 1209.8 | 25092.4, 32003.8 | 24.4, 22.1 | 17113047040 to 17113382912 |
| ext4, network volume, second host | files-2000000 | `lower-upper` | 1.40, 4.97 | 174.4, 175.4 | 9.61, 11.24 | 519.5, 485.1 | 38282.5, 40542.4 | 29.3, 31.3 | 1314816 |

Median (minimum–maximum) over the five trials of each invocation, in milliseconds. `prepare + ready` and `through the walk` are sums within a trial of two and of five timed intervals (`prepare`, `ready`, first exec, sample read, walk), not one clock.

| invocation | arm | prepare | ready | first exec | sample read | walk | write | prepare + ready | through the walk |
|---|---|---|---|---|---|---|---|---|---|
| 1 | ext4-copy | 24639.48 (15155.86–28102.68) | 13893.0 (11189.2–22329.2) | 12.37 (1.35–22.55) | 1192.6 (201.2–1258.1) | 25092.4 (18241.6–26940.4) | 24.4 (13.7–36.9) | 37784.1 (33640.8–39380.7) | 64729.8 (55983.8–66678.0) |
| 1 | lower-upper | 1.40 (1.17–21.78) | 174.4 (167.0–181.9) | 9.61 (1.71–13.81) | 519.5 (216.6–715.3) | 38282.5 (35601.3–52877.3) | 29.3 (21.8–44.8) | 178.4 (174.3–188.8) | 38990.1 (36103.8–53273.0) |
| 2 | ext4-copy | 57143.74 (20339.19–105658.10) | 9544.2 (5458.6–14670.1) | 11.32 (1.68–13.42) | 1209.8 (240.2–1319.6) | 32003.8 (18773.8–46061.0) | 22.1 (16.2–29.3) | 66687.9 (32293.6–112116.9) | 102118.4 (65518.5–140715.0) |
| 2 | lower-upper | 4.97 (3.48–9.53) | 175.4 (167.7–232.5) | 11.24 (1.33–13.57) | 485.1 (185.3–877.9) | 40542.4 (35752.2–68677.5) | 31.3 (24.3–35.6) | 180.4 (171.8–238.8) | 41389.9 (36322.3–69500.1) |

From the recovered transcript, the cumulative VM-construction intervals (`build_ms`, `start_ms`, `ready_ms`, all measured from immediately before `X86_64Machine::build`), the derived guest-boot wait (`ready_ms - start_ms`, computed per trial), and `stop_ms`, median (minimum–maximum) in milliseconds:

| invocation | arm | build | start | ready − start (guest boot to agent) | stop |
|---|---|---|---|---|---|
| 1 | ext4-copy | 64.80 (63.28–67.09) | 65.02 (63.43–68.62) | 13827.8 (11125.4–22260.6) | 0.48 (0.13–0.75) |
| 1 | lower-upper | 10.94 (10.44–11.58) | 11.12 (10.64–11.78) | 163.3 (156.3–170.1) | 0.36 (0.23–0.57) |
| 2 | ext4-copy | 66.91 (65.09–70.73) | 67.08 (65.27–70.91) | 9477.1 (5393.3–14601.3) | 0.44 (0.33–0.56) |
| 2 | lower-upper | 12.11 (10.12–67.57) | 12.30 (10.71–67.74) | 162.0 (157.0–168.3) | 0.66 (0.37–0.73) |

The first exec and the sample read of each machine, by its place in its pair, in milliseconds:

| invocation | pair | first machine | its first exec | its sample read | second machine | its first exec | its sample read |
|---|---|---|---|---|---|---|---|
| 1 | 1 | ext4-copy | 1.35 | 255.7 | lower-upper | 13.81 | 605.6 |
| 1 | 2 | lower-upper | 1.71 | 216.6 | ext4-copy | 12.37 | 1201.0 |
| 1 | 3 | ext4-copy | 1.42 | 201.2 | lower-upper | 11.53 | 715.3 |
| 1 | 4 | lower-upper | 3.98 | 324.2 | ext4-copy | 22.55 | 1258.1 |
| 1 | 5 | ext4-copy | 12.55 | 1192.6 | lower-upper | 9.61 | 519.5 |
| 2 | 1 | ext4-copy | 1.68 | 240.2 | lower-upper | 11.24 | 631.9 |
| 2 | 2 | lower-upper | 1.33 | 185.3 | ext4-copy | 13.42 | 1319.6 |
| 2 | 3 | ext4-copy | 11.38 | 1151.8 | lower-upper | 13.57 | 877.9 |
| 2 | 4 | lower-upper | 3.54 | 333.3 | ext4-copy | 11.22 | 1220.4 |
| 2 | 5 | ext4-copy | 11.32 | 1209.8 | lower-upper | 13.27 | 485.1 |

#### What the rows say

Ten pairs, read as the rounds above are: overlapping ranges decide nothing, and ranges apart in two invocations of five trials on a shared host are an observation.

- **Preparation.** The copy took 24.6 and 57.1 s (medians of the invocations; 15.2 to 28.1 s and 20.3 to 105.7 s), the upper 1.40 and 4.97 ms (1.17 to 21.78 ms and 3.48 to 9.53 ms). The upper was faster in 10 of 10 pairs and the ranges are apart in both invocations. In the second invocation the copy's preparations span 85.3 s against 57.1 s between the medians, so the rows give a direction there and not a size.
- **From `build` to the agent's answer** the copy took 13.9 and 9.5 s (11.2 to 22.3 s and 5.5 to 14.7 s) and the lower and upper 174.4 and 175.4 ms (167.0 to 181.9 ms and 167.7 to 232.5 ms): faster in 10 of 10 pairs, the ranges apart in both invocations. The recovered transcript shows `build_ms` medians of 64.8 and 66.9 ms (`ext4-copy`) against 10.9 and 12.1 ms (`lower-upper`), and `start_ms` medians of 65.0 and 67.1 ms against 11.1 and 12.3 ms (in invocation 2, `lower-upper` pairs 3 and 4 also had `build_ms` of 64.0 and 67.6 ms, while their `ready_ms - start_ms` remained 168.3 and 162.0 ms). Subtracting `start_ms` from `ready_ms` within each trial gives guest-boot waits of 13.83 s (11.13–22.26 s) and 9.48 s (5.39–14.60 s) on `ext4-copy` against 163.3 ms (156.3–170.1 ms) and 162.0 ms (157.0–168.3 ms) on `lower-upper`, placing almost all of the copy's seconds after vCPU start; the runs still did not isolate whether writeback from preparing the copy affected that wait.
- **The first exec follows a machine's place in its pair.** The second machine of a pair took 9.61 to 22.55 ms in all ten pairs. The first took 1.33 to 3.98 ms in seven and 11.32 to 12.55 ms in three, all three `ext4-copy`; it was the faster of the pair in 9 of 10. Between the arms `lower-upper` was faster in 3 of 5 and 2 of 5 pairs and the ranges overlap in both invocations.
- **The sample read is not separated from that order either.** `lower-upper` read the sample faster in 3 of 5 and 4 of 5 pairs, medians of 519.5 and 485.1 ms against 1192.6 and 1209.8 ms, with the ranges overlapping in both invocations. The first machine of a pair read faster in 7 of 10. In the four pairs `lower-upper` began, it read in 185.3 to 333.3 ms and the copy after it in 1201.0 to 1319.6 ms. In the six the copy began, `lower-upper` read in 485.1 to 877.9 ms, and the copy in 201.2 to 255.7 ms in three and 1151.8 to 1209.8 ms in three. Nothing in the rows says why.
- **Walking the whole tree favours the copy.** `lower-upper` was slower in 5 of 5 and 4 of 5 pairs: medians of 38.3 and 40.5 s against 25.1 and 32.0 s, ratios of the medians of 1.53 and 1.27. In the first invocation the ranges are apart (18.2 to 26.9 s against 35.6 to 52.9 s) and the per-pair difference, `lower-upper` less `ext4-copy`, runs from 11.3 to 26.1 s. In the second they overlap (18.8 to 46.1 s against 35.8 to 68.7 s) and it runs from 5.8 s in favour of `lower-upper` to 49.9 s against it. No size of penalty is established.
- **The synced write:** the copy was faster in 4 of 5 and 5 of 5 pairs, by 4.9 and 3.3 ms (medians of the per-pair difference); the ranges overlap in both invocations.
- **Private bytes after the trial:** 17,113,047,040 to 17,113,382,912 for the copy and 1,314,816 for the upper in every trial.
- **The first pair of each invocation.** The copy that opens an invocation had the slowest `ready` of its invocation (22.3 and 14.7 s) and the fastest walk (18.2 and 18.8 s). The opening pairs are included in the medians, ranges and counts of this section above. Without them the counts keep their direction: `lower-upper` ahead in 8 of 8 pairs on preparation, on `ready` and on the sum below, and the copy ahead in 7 of 8 walks.

For a job that walks its whole tree once, the sum within each trial of `prepare`, `ready`, first exec, sample read and walk has medians of 64.7 and 102.1 s for `ext4-copy` and 39.0 and 41.4 s for `lower-upper`. `lower-upper` has the lower sum in 10 of 10 pairs, by 12.5 to 28.6 s in the first invocation and 11.0 to 88.1 s in the second. The ranges are apart in the first (56.0 to 66.7 s against 36.1 to 53.3 s) and overlap in the second (65.5 to 140.7 s against 36.3 to 69.5 s). These are sums of recorded intervals, not an end-to-end clock.

What it adds for #1971, on that host: with a full copy on a network volume at 2,000,000 files, preparing the copy and booting on it together took 32.3 to 112.1 s a machine against 171.8 to 238.8 ms, and in each of the ten pairs that difference was larger than the difference on the walk, which favoured the copy in nine. The walk favours the copy here as in the sittings above. The first exec and the sample read follow the order within a pair and are not separated between the arms. On tmpfs on the first host the medians of the same five-interval sum through the walk favoured the copy in both invocations; that is another host and other storage, so the two stand side by side and no size is taken from the pair.

### The whole tree enumerated, and every file read and verified, a machine each (`enumerate` and `verify`, #2561)

#2561 asks for two workloads over the whole tree on each layout, timed apart: one directory enumeration, and one open, read and verify of every file, each with the entry and byte counts it verified. From this section on the benchmark has them, and it gives each a machine of its own, as storage asked there for the blob-backed disk that is to follow. The sittings above ran the benchmark as it was before; their `walk` is a different command from `enumerate` here, it ran in a machine that had done other steps, and no figure of theirs is pooled or compared with these.

| field | what it times |
|---|---|
| `enumerate_ms` | In place of `walk_ms`. BusyBox `find` over the corpus's top-level directories, piped to `wc -l`. `find` reads every directory and calls `lstat` on every entry; it opens directories and reads no regular file. The count must equal the corpus manifest's regular files, directories, symlinks and hard-link names exactly, in every trial. The names are not compared. |
| `verify_ms` | New. One pipeline in the guest: for every directory that holds corpus files, in the shell's sorted order, every regular file in sorted order goes through `sha256sum` by `xargs -0`, and that listing of `<sha256>  <path>` lines goes through `sha256sum` once more. Set-up builds the same listing on the host from `CorpusSpec`, hashing each file's generated content (`phase=tree`), and the trial compares the one digest. A match verifies every regular file's path and content, so the verified counts are the corpus's own. Symlinks and the second names of hard links are not read. |

A trial is now one machine with one workload: `prepare`, agent ready, first exec, the read of the sampled files (259 of them in these sittings), then `enumerate` or `verify`, then the synced write, the check of PID 1's root and stop. A round is four machines, one for each arm and workload, each with a private disk of its own. `ext4-copy` goes first in odd rounds and `lower-upper` in even ones, and within an arm `enumerate` goes first in odd rounds and `verify` in even ones. So each workload starts in a guest that has booted, run one command and read the sample. `verify` includes hashing every byte in the guest on its one vCPU and starting `sha256sum` once for each batch `xargs` makes; neither is timed apart from the reads. Both commands are printed by every invocation and are in the raw output:

```sh
set -o pipefail; /busybox find /empty /links /nested /wide /names /deep | /busybox wc -l
set -o pipefail; { for d in /nested/*/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /wide/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /names/; do printf '%s\0' "$d"*; done; for d in /deep/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/; do printf '%s\0' "$d"*; done; } | /busybox xargs -0 /busybox sha256sum | /busybox sha256sum
```

- **Machine, OS, guest, fixture and toolchain:** as under "Environment". Three sittings, one after the other from one script with one binary: tmpfs, ext4 on the host's root volume (the network volume of the second sitting above), and XFS on the local array of the XFS sitting above. Six invocations between 2026-12-03T06:52:32Z and 2026-12-03T07:07:37Z, all exit 0. One-minute load was between 10.88 and 19.52 at their starts and ends.
- **This author's other work on the host:** none during the six invocations, by their own account: no build, test or delegate of theirs used the host in that time. Read by working directory just before the start, nothing ran under this author's directories but the shell that read it. The raw output's line `cargo or rustc processes of this account at start, all users of it` printed 16, 18 and 21 at the three starts; the account is shared, and three counts do not show whose work ran throughout.
- **Commit:** `77ca4c00c32f98c49d24cf073790e91812507a63`, the head of this change's branch when the sittings ran. The SHA-256 of `benches/root_layouts.rs` as it ran, `25728895dfda6dbaae2fbd54288a48940739e4fc458f7f11a0a9271b5a5298ba`, is in the raw output.
- **Host cache:** as in the sittings above, `drop_caches` is not writable and `fincore` is absent, so resident pages were not sampled and every `run` line says `host_cache=as_left_by_setup_and_prior_runs`. On XFS every `ext4-copy` `run` line says `reflink=true`: the copy there is a clone. As in the XFS sitting above, set-up has just read the lower and a clone is a new file; what either had resident in the host's cache when a workload began was not measured.
- **Corpus:** `files-50000`, seed 1971, one image id in all six invocations. In every one of the 120 `enumerate` machines 50,771 entries were counted, and in every one of the 120 `verify` machines 50,000 files, 149,762,908 bytes, were verified; the expected listing's SHA-256 is the same in all six invocations. `files-2000000` is not in this section.

```sh
# the two paths are placeholders: the fixture directory and a new work directory
export RVISOR_VIVID_FIXTURE=/path/to/fixture
cargo bench -j 8 -p rvisor-vivid --bench root_layouts -- files-50000 --work /path/to/workdir --trials 10
```

Twice in each sitting, back to back; `--trials` counts rounds. Each cell lists the two invocations' medians over the ten machines of that arm and workload. `through` is the sum within a machine of `prepare`, `ready`, first exec, sample read and the workload: recorded intervals, not one continuous clock.

| work directory | corpus | arm | enumerate (ms) | through enumerate (ms) | verify (ms) | through verify (ms) |
|---|---|---|---|---|---|---|
| tmpfs | files-50000 | `ext4-copy` | 482.7, 475.2 | 871.4, 836.8 | 6046.0, 5965.2 | 6442.9, 6330.2 |
| tmpfs | files-50000 | `lower-upper` | 579.3, 578.8 | 807.9, 800.3 | 6261.7, 6056.5 | 6490.5, 6279.6 |
| ext4 | files-50000 | `ext4-copy` | 476.9, 488.5 | 976.0, 939.4 | 5938.3, 6126.5 | 6441.2, 6568.7 |
| ext4 | files-50000 | `lower-upper` | 580.7, 598.5 | 810.4, 832.4 | 6015.8, 6224.6 | 6244.8, 6459.1 |
| xfs | files-50000 | `ext4-copy` | 488.1, 493.5 | 752.0, 756.2 | 6147.6, 6240.2 | 6404.7, 6491.0 |
| xfs | files-50000 | `lower-upper` | 594.0, 587.4 | 823.2, 815.8 | 6117.9, 6171.7 | 6338.5, 6395.1 |

#### Each invocation, a machine for each workload

Median (minimum–maximum) over the ten machines of the row. `the workload` is `enumerate_ms` or `verify_ms`, as the row says.

**tmpfs, files-50000, invocation 1** — exit 0, 2026-12-03T06:52:32Z to 2026-12-03T06:55:03Z, load 19.46 20.95 24.40 then 19.52 21.98 24.41; 10 rounds, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.2 s (291504128 bytes), expected listing 0.3 s; sample 259 files, 693129 bytes; enumerate 50771 entries; verify 50000 files, 149762908 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 172.83 (155.69–181.90) | 10.0 (9.3–15.7) | 10.1 (9.4–15.8) | 152.7 (150.4–159.3) | 1.36 (1.31–1.70) | 60.3 (59.3–64.5) | 482.7 (472.0–624.3) | 4.3 (3.8–5.5) | 0.28 (0.10–0.39) | 469762048 |
| ext4-copy | verify | 173.55 (162.65–183.58) | 10.0 (9.4–12.7) | 10.1 (9.6–12.9) | 151.2 (148.3–156.2) | 1.45 (1.32–1.82) | 61.4 (59.5–63.6) | 6046.0 (5775.0–6214.1) | 12.0 (8.8–35.1) | 0.35 (0.28–0.55) | 469762048 |
| lower-upper | enumerate | 0.18 (0.16–0.48) | 10.6 (10.1–11.2) | 10.7 (10.2–11.4) | 160.9 (153.3–176.5) | 1.66 (1.35–2.75) | 62.5 (59.7–66.6) | 579.3 (573.9–591.9) | 1.9 (1.7–3.1) | 0.43 (0.23–0.92) | 163840 |
| lower-upper | verify | 0.16 (0.15–0.19) | 10.5 (9.7–11.4) | 10.9 (9.9–11.6) | 158.5 (154.4–176.3) | 1.47 (1.40–2.57) | 63.0 (60.3–86.4) | 6261.7 (5956.5–6462.9) | 4.9 (4.3–5.7) | 0.49 (0.25–0.99) | 184320 |

**tmpfs, files-50000, invocation 2** — exit 0, 2026-12-03T06:55:03Z to 2026-12-03T06:57:31Z, load 19.52 21.98 24.41 then 13.73 18.16 22.58; 10 rounds, guest 1024 MiB, 1 vCPU, file system tmpfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes), expected listing 0.3 s; sample 259 files, 693129 bytes; enumerate 50771 entries; verify 50000 files, 149762908 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `unknown`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 146.37 (134.24–153.73) | 9.6 (9.0–11.1) | 9.7 (9.1–11.5) | 151.2 (148.5–222.4) | 1.42 (1.29–1.67) | 60.8 (59.5–79.2) | 475.2 (471.1–692.0) | 4.4 (4.0–7.0) | 0.56 (0.15–0.80) | 469762048 |
| ext4-copy | verify | 148.02 (132.03–155.71) | 9.6 (8.8–12.9) | 9.9 (8.9–13.0) | 150.0 (147.0–156.2) | 1.42 (1.28–1.62) | 60.6 (60.2–79.9) | 5965.2 (5878.6–6231.4) | 33.6 (8.6–35.7) | 0.33 (0.14–0.72) | 469762048 |
| lower-upper | enumerate | 0.53 (0.15–0.87) | 10.3 (9.8–11.1) | 11.0 (10.0–11.9) | 158.8 (152.8–162.5) | 1.84 (1.36–2.93) | 60.8 (59.0–65.7) | 578.8 (575.0–587.8) | 2.3 (1.6–2.8) | 0.60 (0.16–0.90) | 163840 |
| lower-upper | verify | 0.51 (0.14–2.01) | 10.1 (9.7–11.5) | 10.6 (9.8–11.6) | 158.8 (152.9–163.9) | 2.26 (1.29–2.75) | 60.7 (59.5–62.7) | 6056.5 (5911.2–6094.5) | 4.7 (3.9–5.7) | 0.64 (0.34–0.98) | 184320 |

**ext4, files-50000, invocation 1** — exit 0, 2026-12-03T06:57:31Z to 2026-12-03T07:00:03Z, load 13.73 18.16 22.58 then 17.32 18.87 22.27; 10 rounds, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 0.5 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.3 s (469762048 bytes, 300699648 allocated), lower 0.3 s (291504128 bytes), expected listing 0.3 s; sample 259 files, 693129 bytes; enumerate 50771 entries; verify 50000 files, 149762908 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 216.39 (179.50–255.91) | 9.7 (9.1–10.6) | 9.9 (9.2–10.8) | 216.8 (203.8–226.3) | 1.45 (1.31–1.52) | 60.7 (58.3–77.7) | 476.9 (462.7–492.9) | 10.5 (8.2–11.2) | 0.32 (0.16–0.56) | 469766144 |
| ext4-copy | verify | 200.91 (179.99–712.69) | 9.8 (8.9–10.4) | 9.9 (9.1–10.5) | 211.3 (200.6–903.8) | 1.32 (1.28–2.29) | 59.9 (58.3–61.9) | 5938.3 (5740.8–6121.7) | 19.0 (14.5–43.3) | 0.44 (0.14–0.86) | 469766144 |
| lower-upper | enumerate | 0.20 (0.18–0.47) | 10.5 (9.6–11.2) | 10.6 (9.8–11.3) | 165.5 (160.2–191.9) | 1.42 (1.30–3.93) | 61.1 (60.2–73.0) | 580.7 (564.9–602.8) | 11.4 (5.5–79.1) | 0.29 (0.15–0.40) | 167936 |
| lower-upper | verify | 0.19 (0.18–2.35) | 10.0 (9.2–13.7) | 10.4 (9.3–13.8) | 164.3 (160.1–170.1) | 2.13 (1.38–2.55) | 60.7 (59.3–65.9) | 6015.8 (5893.5–6241.6) | 13.7 (10.9–119.0) | 0.40 (0.13–0.59) | 188416 |

**ext4, files-50000, invocation 2** — exit 0, 2026-12-03T07:00:03Z to 2026-12-03T07:02:38Z, load 17.32 18.87 22.27 then 13.13 18.05 21.56; 10 rounds, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 0.5 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.2 s (469762048 bytes, 300699648 allocated), lower 0.2 s (291504128 bytes), expected listing 0.3 s; sample 259 files, 693129 bytes; enumerate 50771 entries; verify 50000 files, 149762908 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 164.79 (156.41–219.12) | 10.0 (9.0–10.6) | 10.2 (9.2–10.9) | 214.3 (205.5–259.8) | 1.33 (1.29–1.52) | 59.5 (58.3–62.5) | 488.5 (473.7–518.6) | 7.4 (6.3–10.7) | 0.30 (0.17–0.64) | 469766144 |
| ext4-copy | verify | 173.44 (155.67–295.57) | 10.2 (9.2–10.8) | 10.3 (9.3–11.0) | 212.2 (203.0–297.4) | 1.38 (1.29–2.68) | 59.9 (59.0–65.3) | 6126.5 (5889.5–6346.8) | 27.8 (14.3–57.3) | 0.38 (0.17–0.56) | 469766144 |
| lower-upper | enumerate | 0.22 (0.18–0.33) | 10.7 (10.0–11.6) | 10.9 (10.2–11.8) | 168.6 (162.8–200.5) | 1.58 (1.35–2.29) | 60.8 (59.9–68.3) | 598.5 (571.4–627.7) | 11.2 (6.7–15.8) | 0.59 (0.35–0.76) | 167936 |
| lower-upper | verify | 0.22 (0.19–0.24) | 10.8 (9.8–11.8) | 11.0 (10.0–12.0) | 168.2 (159.7–180.1) | 1.68 (1.32–2.84) | 63.9 (61.1–68.0) | 6224.6 (6126.5–6390.9) | 14.4 (11.1–18.1) | 0.37 (0.23–0.65) | 188416 |

**xfs, files-50000, invocation 1** — exit 0, 2026-12-03T07:02:38Z to 2026-12-03T07:05:06Z, load 13.13 18.05 21.56 then 10.88 15.78 20.22; 10 rounds, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.1 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes), expected listing 0.3 s; sample 259 files, 693129 bytes; enumerate 50771 entries; verify 50000 files, 149762908 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 0.17 (0.15–14.25) | 10.6 (9.6–12.7) | 10.7 (9.7–12.9) | 161.3 (155.5–171.2) | 3.21 (2.80–3.60) | 96.5 (91.5–103.8) | 488.1 (478.4–540.8) | 6.0 (5.3–6.8) | 0.56 (0.28–0.86) | 314929152 |
| ext4-copy | verify | 0.17 (0.15–0.48) | 9.9 (9.4–10.8) | 10.1 (9.6–11.0) | 155.4 (151.2–161.5) | 2.95 (2.74–5.55) | 94.6 (87.3–104.2) | 6147.6 (6037.6–6671.7) | 26.3 (11.7–40.8) | 0.27 (0.18–0.66) | 316424192 |
| lower-upper | enumerate | 0.24 (0.22–0.33) | 11.2 (10.4–12.3) | 11.3 (10.5–12.5) | 162.3 (158.2–168.0) | 1.60 (1.32–2.86) | 62.1 (59.7–70.1) | 594.0 (571.5–708.7) | 3.4 (2.2–5.2) | 0.68 (0.22–0.88) | 163840 |
| lower-upper | verify | 0.22 (0.19–0.23) | 10.8 (10.0–11.3) | 10.9 (10.1–11.9) | 158.2 (155.6–201.6) | 1.44 (1.33–2.50) | 61.5 (60.1–64.3) | 6117.9 (5908.1–6415.3) | 5.6 (4.4–13.8) | 0.43 (0.23–0.83) | 184320 |

**xfs, files-50000, invocation 2** — exit 0, 2026-12-03T07:05:06Z to 2026-12-03T07:07:37Z, load 10.88 15.78 20.22 then 13.45 15.93 19.68; 10 rounds, guest 1024 MiB, 1 vCPU, file system xfs; set-up: tar 0.4 s (190668800 bytes), ingest 0.4 s, ext4 disk 0.1 s (469762048 bytes, 300699648 allocated), lower 0.1 s (291504128 bytes), expected listing 0.3 s; sample 259 files, 693129 bytes; enumerate 50771 entries; verify 50000 files, 149762908 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 0.17 (0.16–15.75) | 10.5 (9.5–11.6) | 10.7 (9.7–11.8) | 164.5 (154.8–180.5) | 3.29 (2.99–3.94) | 95.9 (89.5–131.1) | 493.5 (476.7–542.8) | 6.9 (4.9–18.2) | 0.30 (0.16–0.83) | 314929152 |
| ext4-copy | verify | 0.16 (0.14–0.18) | 9.9 (9.1–10.5) | 10.1 (9.4–10.7) | 157.0 (152.6–179.6) | 3.24 (2.92–4.03) | 97.7 (89.5–109.4) | 6240.2 (5872.1–6680.7) | 31.0 (11.3–45.8) | 0.29 (0.18–0.61) | 316424192 |
| lower-upper | enumerate | 0.24 (0.20–0.50) | 11.2 (9.9–14.1) | 11.4 (10.0–14.3) | 164.6 (154.8–189.4) | 1.62 (1.33–2.73) | 61.2 (59.5–72.2) | 587.4 (570.4–645.2) | 3.3 (2.4–7.7) | 0.48 (0.29–0.96) | 163840 |
| lower-upper | verify | 0.21 (0.20–0.24) | 10.9 (10.1–19.0) | 11.1 (10.5–19.1) | 160.1 (156.0–180.9) | 1.64 (1.36–2.71) | 61.1 (60.2–62.4) | 6171.7 (6011.7–6550.2) | 6.6 (4.7–10.9) | 0.45 (0.23–1.10) | 184320 |

#### What the 50,000-file sittings say

Sixty rounds, ten an invocation, read as the rounds above are: overlapping ranges decide nothing, and ranges apart in two invocations of ten on a shared host are an observation, not a settled size. Only the two workloads and the sums that end in them are read here; the other steps' figures are in the tables.

- **Enumerating the tree.** `lower-upper` was slower in 58 of 60 rounds, and the two arms' ranges are apart in 4 of the six invocations. On tmpfs it was slower in 9 of 10 and 9 of 10 rounds, by 98.7 and 103.5 ms (medians of the per-round difference): medians of 579.3 and 578.8 ms against 482.7 and 475.2 ms, ratios of the medians of 1.20 and 1.22, the ranges overlapping in both invocations. On ext4 it was slower in 10 of 10 and 10 of 10 rounds, by 102.5 and 109.7 ms (medians of the per-round difference): medians of 580.7 and 598.5 ms against 476.9 and 488.5 ms, ratios of the medians of 1.22 and 1.23, the ranges apart in both invocations. On XFS it was slower in 10 of 10 and 10 of 10 rounds, by 105.4 and 95.2 ms (medians of the per-round difference): medians of 594.0 and 587.4 ms against 488.1 and 493.5 ms, ratios of the medians of 1.22 and 1.19, the ranges apart in both invocations.
- **Reading and verifying every file.** The two arms' ranges are apart in none of the six invocations. On tmpfs: medians of 6046.0 and 5965.2 ms for `ext4-copy` and 6261.7 and 6056.5 ms for `lower-upper`; `lower-upper` faster in 2 of 10 and 2 of 10 rounds, the medians of the per-round difference +184.0 and +74.6 ms, the ranges overlapping in both invocations. On ext4: medians of 5938.3 and 6126.5 ms for `ext4-copy` and 6015.8 and 6224.6 ms for `lower-upper`; `lower-upper` faster in 2 of 10 and 2 of 10 rounds, the medians of the per-round difference +85.8 and +50.6 ms, the ranges overlapping in both invocations. On XFS: medians of 6147.6 and 6240.2 ms for `ext4-copy` and 6117.9 and 6171.7 ms for `lower-upper`; `lower-upper` faster in 5 of 10 and 6 of 10 rounds, the medians of the per-round difference −21.3 and −82.7 ms, the ranges overlapping in both invocations.
- **What a file costs in `verify`.** The invocations' medians are 118.8 to 125.2 µs a file across both arms and the three sittings, for files of 2995 bytes on average. How much of that is the read, the hashing, or starting `sha256sum` was not measured.
- **Sums through the enumeration, with preparation counted.** On tmpfs `lower-upper` had the lower sum in 10 of 10 and 10 of 10 rounds, the ranges apart in both invocations; the medians differ by 63.6 and 36.5 ms and the wider arm's ten machines span 149.6 and 300.2 ms. On ext4 `lower-upper` had the lower sum in 10 of 10 and 10 of 10 rounds, the ranges apart in both invocations; the medians differ by 165.6 and 107.0 ms and the wider arm's ten machines span 56.8 and 112.4 ms. On XFS `ext4-copy` had the lower sum in 10 of 10 and 10 of 10 rounds, the ranges overlapping in both invocations; the medians differ by 71.2 and 59.6 ms and the wider arm's ten machines span 151.4 and 140.0 ms. Only in the first invocation on ext4 is the difference between the medians larger than the wider arm's span, so these sums give a direction in the rounds observed and do not establish a choice.
- **Sums through `verify`.** `lower-upper` has the lower sum in 5 of 10 and 8 of 10 rounds on tmpfs, 9 of 10 and 8 of 10 on ext4 and 7 of 10 and 6 of 10 on XFS; the ranges overlap in all six invocations.
- **The lower's SHA-256 was the same before and after** each of the six invocations, and every machine of both arms passed its check: the exact entry count, or the listing digest.

What it adds for #2561, on this host at 50,000 files: the two commands run on both layouts, each in a machine of its own, and verify the same counts. Enumeration was slower on the lower and upper in 58 of 60 rounds, by ratios of the medians of 1.19 to 1.23, with the ranges apart in the four invocations on a disk and overlapping in the two on tmpfs: a direction in these runs, not a settled size. Reading and verifying every file does not separate the layouts: the ranges overlap in all six invocations. With preparation counted, the sum through the enumeration was lower for the lower and upper in all 40 rounds on tmpfs and ext4, where the host copies, and lower for the copy in all 20 rounds on XFS, where it clones. In five of those six invocations the wider arm's machines span more than the difference between the medians, and on XFS the ranges overlap, so that is a direction in the rounds observed and not an established choice. The three sittings differ in storage as well as in copying or cloning; nothing here varies cloning alone. It says nothing about 2,000,000 files or about a blob-backed disk.

### Quiet two-million-file sittings on ext4 and loopback XFS (`files-2000000`, `enumerate` and `verify`, #2561)

The 50,000-file sittings above ran on a shared cloud host whose one-minute load sat between 10.88 and 19.52 and left `files-2000000` unmeasured for `enumerate` and `verify`. The two sittings below run `files-2000000` with the same `root_layouts.rs` source (SHA-256 `25728895dfda6dbaae2fbd54288a48940739e4fc458f7f11a0a9271b5a5298ba`, at `main` `565f436d00cc4f7baa54967c22d933455600265e`, immediately before `#2653` added `--arms` and the lazy arms) on a quiet third host, first on its ext4 root volume (`reflink=false`) and then on a 60 GiB sparse loopback XFS image (`mkfs.xfs -m reflink=1`) mounted over that same ext4 volume (`reflink=true`).

- **Machine, OS, guest, fixture and toolchain:** nested-KVM virtual machine on AMD Ryzen 7 9700X (15 vCPUs, 47 GiB RAM, 0 swap), Ubuntu 22.04.5 (`Linux 6.8.0-59-generic x86_64`), `mkfs.xfs 5.13.0`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (`release` profile). Pinned Vivid x86-64 guest fixture built from Linux 6.1.193 (`vmlinux_sha256=ea2a20af...`, matching the kernel and config hashes of the sittings above, with the current `rvisor-vivid-agent` and `initrd.cpio` recorded in the raw output's `MANIFEST`).
- **Quietness:** dedicated VM with no other builds, tests or delegates running; one-minute load was `0.50–1.53` across all four invocation boundaries (reflecting only the benchmark's own host setup and single-vCPU KVM trials).
- **Host cache:** `/proc/sys/vm/drop_caches` is writable as root on this VM, but `--drop-caches` was **not** passed (`drop_caches_requested=false`, `host_cache=as_left_by_setup_and_prior_runs`) so the cache policy matches the 50,000-file sittings above; resident page counts were not sampled.
- **Corpus:** `files-2000000`, seed 1971, one `image_id` (`810cd3b842e05df5f5a6b38e73d22668251b232cf1310c29e6269694859eaacbf3`), one `corpus_tar_sha256` (`2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708`), and one `listing_sha256` (`3a99499026dda4df7b1729d174c8d799db2b29f60b7b137539bd6c55a5246d26`) across all four invocations. Every one of the 40 `enumerate` machines counted `2,029,243` entries, every one of the 40 `verify` machines verified `2,000,000` files and `6,038,363,176` bytes by listing SHA-256, `lower_before == lower_after` (`065e28786a7c7a12f260a8f6228bdd6c69bcc6339744f1e913f5e7c5f981dda9`) in every invocation, and every work directory had `0` leftover entries at exit.
- **Why loopback XFS and no tmpfs sitting here:** this VM has 47 GiB RAM (24 GiB `/dev/shm`) and our other available x86-64 host has 16 GiB `/dev/shm`, neither large enough for a `files-2000000` tmpfs sitting (~55 GiB peak). The XFS sitting ran on a 60 GiB sparse loopback XFS image (`mkfs.xfs -m reflink=1`) over the VM's ext4 root volume rather than a dedicated raw block device, so its figures show XFS reflink behaviour on the same host rather than bare-metal or dedicated-NVMe XFS throughput. Note also that `private_allocated_bytes` reads `stat.st_blocks * 512`, which on XFS includes extents shared via reflink (~11.22 GiB) rather than incremental private CoW blocks alone.

```sh
# the two paths are placeholders: the fixture directory and a new work directory
export RVISOR_VIVID_FIXTURE=/path/to/fixture
cargo bench -j 8 -p rvisor-vivid --bench root_layouts -- files-2000000 --work /path/to/workdir --trials 5
```

Twice in each sitting, back to back (5 rounds × 4 machines = 20 KVM machines per invocation, 80 total across both sittings). Each cell lists the two invocations' medians over the five machines of that arm and workload. `through` is the same five-interval sum within a machine (`prepare + ready + exec + read + workload`) as in the 50,000-file table above.

| work directory | corpus | arm | enumerate (ms) | through enumerate (ms) | verify (ms) | through verify (ms) |
|---|---|---|---|---|---|---|
| ext4 (`reflink=false`) | files-2000000 | `ext4-copy` | 9663.5, 10325.4 | 14415.9, 15135.7 | 77911.7, 79961.8 | 83585.3, 85040.7 |
| ext4 (`reflink=false`) | files-2000000 | `lower-upper` | 17703.1, 17808.1 | 17875.3, 17987.0 | 83906.1, 84210.9 | 84082.5, 84382.0 |
| loopback XFS (`reflink=true`) | files-2000000 | `ext4-copy` | 9693.6, 9706.9 | 9914.1, 9924.9 | 79624.3, 82594.7 | 79833.3, 82804.2 |
| loopback XFS (`reflink=true`) | files-2000000 | `lower-upper` | 17695.4, 17549.9 | 17875.6, 17724.9 | 85126.3, 83441.3 | 85302.4, 83615.3 |

#### Each two-million-file invocation

Median (minimum–maximum) over the five machines of each row. `the workload` is `enumerate_ms` or `verify_ms`.

**ext4, files-2000000, invocation 1** — exit 0, 2026-12-03T18:57:41Z to 2026-12-03T19:15:32Z, load 1.30 0.41 0.14 then 1.05 1.33 1.03; 5 rounds, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 10.8 s (7592069120 bytes), ingest 10.9 s, ext4 disk 4.2 s (17112760320 bytes, 11978170368 allocated), lower 3.5 s (11590959104 bytes), expected listing 6.6 s; sample 259 files, 656346 bytes; enumerate 2029243 entries; verify 2000000 files, 6038363176 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 4107.26 (3900.88–4326.47) | 4.8 (3.9–8.1) | 4.8 (4.0–8.3) | 429.1 (318.7–522.6) | 1.26 (1.20–2.37) | 62.0 (59.6–167.2) | 9663.5 (9541.3–10974.9) | 8.0 (2.3–9.6) | 0.10 (0.07–0.13) | 17112764416 |
| ext4-copy | verify | 4171.90 (3900.05–5720.89) | 4.3 (4.0–5.2) | 4.3 (4.0–5.2) | 330.4 (146.6–441.9) | 1.25 (1.21–2.52) | 62.8 (59.8–164.1) | 77911.7 (77470.2–80725.9) | 66.4 (61.3–91.3) | 0.13 (0.08–0.17) | 17112764416 |
| lower-upper | enumerate | 0.70 (0.68–0.82) | 4.8 (4.7–5.3) | 4.9 (4.7–5.4) | 129.7 (129.2–131.8) | 1.42 (1.25–2.58) | 40.8 (40.7–92.9) | 17703.1 (17670.2–17895.8) | 13.7 (8.9–16.8) | 0.14 (0.10–0.15) | 1314816 |
| lower-upper | verify | 0.70 (0.66–0.85) | 4.6 (4.4–4.6) | 4.6 (4.5–4.7) | 130.1 (128.2–132.1) | 1.34 (1.28–1.45) | 40.1 (38.3–42.2) | 83906.1 (81481.7–97403.9) | 4.5 (3.4–4.9) | 0.11 (0.10–0.13) | 1314816 |

**ext4, files-2000000, invocation 2** — exit 0, 2026-12-03T19:15:32Z to 2026-12-03T19:33:26Z, load 1.05 1.33 1.03 then 1.00 1.13 1.16; 5 rounds, guest 1024 MiB, 1 vCPU, file system ext4; set-up: tar 9.8 s (7592069120 bytes), ingest 10.4 s, ext4 disk 4.2 s (17112760320 bytes, 11978170368 allocated), lower 3.3 s (11590959104 bytes), expected listing 6.6 s; sample 259 files, 656346 bytes; enumerate 2029243 entries; verify 2000000 files, 6038363176 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `false`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 4306.48 (4202.81–4976.96) | 4.9 (4.7–5.2) | 5.0 (4.7–5.2) | 368.2 (124.6–443.6) | 2.32 (1.19–2.37) | 161.7 (58.7–163.2) | 10325.4 (9556.2–10463.1) | 6.9 (2.0–10.2) | 0.09 (0.07–0.10) | 17112764416 |
| ext4-copy | verify | 4337.47 (4208.45–5830.29) | 5.0 (4.3–7.3) | 5.1 (4.3–7.4) | 441.2 (134.6–465.4) | 2.31 (1.21–2.54) | 161.3 (60.6–163.8) | 79961.8 (78541.2–81309.7) | 62.2 (35.9–82.6) | 0.11 (0.10–0.14) | 17112764416 |
| lower-upper | enumerate | 0.71 (0.68–0.78) | 4.8 (4.7–5.9) | 4.9 (4.8–6.0) | 131.2 (129.5–134.6) | 1.45 (1.35–2.64) | 41.4 (40.3–84.1) | 17808.1 (17657.5–17865.6) | 15.4 (10.5–18.7) | 0.12 (0.10–0.22) | 1314816 |
| lower-upper | verify | 0.73 (0.68–0.75) | 4.7 (4.5–5.1) | 4.7 (4.6–5.2) | 129.0 (128.0–130.0) | 1.36 (1.28–1.44) | 41.0 (40.8–41.6) | 84210.9 (83432.8–88354.3) | 4.3 (4.0–5.1) | 0.12 (0.09–0.15) | 1314816 |

**loopback XFS, files-2000000, invocation 1** — exit 0, 2026-12-03T19:37:11Z to 2026-12-03T19:54:08Z, load 0.50 0.77 1.00 then 1.53 1.18 1.10; 5 rounds, guest 1024 MiB, 1 vCPU, file system xfs (60 GiB sparse loopback image over ext4, reflink=1); set-up: tar 8.8 s (7592069120 bytes), ingest 9.7 s, ext4 disk 7.5 s (17112760320 bytes, 11978166272 allocated), lower 6.5 s (11590959104 bytes), expected listing 6.6 s; sample 259 files, 656346 bytes; enumerate 2029243 entries; verify 2000000 files, 6038363176 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 0.26 (0.15–1.33) | 5.8 (4.3–8.2) | 5.9 (4.5–8.3) | 130.4 (125.6–132.0) | 1.43 (1.40–1.63) | 81.1 (75.9–88.4) | 9693.6 (9574.1–9746.4) | 15.0 (14.1–19.0) | 0.11 (0.09–0.11) | 12042846208 (12042805248–12042878976) |
| ext4-copy | verify | 0.25 (0.12–0.26) | 5.1 (4.1–5.9) | 5.1 (4.2–6.0) | 128.3 (124.5–128.9) | 1.43 (1.32–1.76) | 80.3 (74.1–81.3) | 79624.3 (76664.0–81506.9) | 77.0 (48.0–78.0) | 0.12 (0.08–0.12) | 12049588224 (12049584128–12050628608) |
| lower-upper | enumerate | 0.82 (0.74–0.87) | 5.3 (4.8–9.6) | 5.3 (4.9–9.7) | 132.5 (129.8–136.7) | 1.37 (1.18–1.64) | 42.2 (40.5–45.5) | 17695.4 (17580.7–17920.4) | 15.4 (5.3–19.7) | 0.12 (0.10–0.17) | 1310720 |
| lower-upper | verify | 0.76 (0.73–0.83) | 5.5 (4.7–5.6) | 5.6 (4.7–5.7) | 131.9 (128.3–136.6) | 1.35 (1.32–1.47) | 42.1 (40.2–49.7) | 85126.3 (83241.3–87313.7) | 4.9 (3.7–6.0) | 0.12 (0.10–0.13) | 1310720 |

**loopback XFS, files-2000000, invocation 2** — exit 0, 2026-12-03T19:54:08Z to 2026-12-03T20:11:07Z, load 1.53 1.18 1.10 then 1.09 1.10 1.15; 5 rounds, guest 1024 MiB, 1 vCPU, file system xfs (60 GiB sparse loopback image over ext4, reflink=1); set-up: tar 9.4 s (7592069120 bytes), ingest 9.1 s, ext4 disk 3.4 s (17112760320 bytes, 11978170368 allocated), lower 6.5 s (11590959104 bytes), expected listing 6.7 s; sample 259 files, 656346 bytes; enumerate 2029243 entries; verify 2000000 files, 6038363176 bytes; host cache `as_left_by_setup_and_prior_runs`; reflink `true`; private quota `false`; lower unchanged

| arm | workload | prepare (ms) | build (ms) | start (ms) | ready (ms) | first exec (ms) | sample read (ms) | the workload (ms) | write (ms) | stop (ms) | private disk allocated after the trial (bytes) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| ext4-copy | enumerate | 0.23 (0.22–0.43) | 6.7 (5.2–10.2) | 6.8 (5.3–10.3) | 129.0 (127.6–145.5) | 1.47 (1.41–1.57) | 81.9 (78.3–91.4) | 9706.9 (9622.3–11740.5) | 15.1 (8.5–19.3) | 0.10 (0.08–0.12) | 12042825728 (12040585216–12042887168) |
| ext4-copy | verify | 0.32 (0.17–0.44) | 5.7 (5.0–8.4) | 5.7 (5.0–8.5) | 129.9 (126.5–145.1) | 1.42 (1.36–1.51) | 80.8 (78.3–94.8) | 82594.7 (78862.3–83982.5) | 69.8 (51.1–85.3) | 0.14 (0.11–0.21) | 12078661632 (12049588224–12079771648) |
| lower-upper | enumerate | 0.96 (0.71–1.23) | 6.8 (5.4–8.5) | 6.9 (5.5–8.7) | 131.9 (130.9–134.2) | 1.40 (1.26–1.57) | 41.0 (40.1–44.5) | 17549.9 (17478.4–17900.9) | 14.1 (7.2–16.2) | 0.13 (0.11–0.17) | 1310720 |
| lower-upper | verify | 0.74 (0.71–0.78) | 5.8 (5.4–6.6) | 5.8 (5.5–6.6) | 131.0 (130.5–140.9) | 1.41 (1.28–1.48) | 41.1 (40.7–43.3) | 83441.3 (82123.0–87053.3) | 4.4 (4.3–6.9) | 0.10 (0.10–0.15) | 1310720 |

#### What the quiet two-million-file sittings say

Twenty rounds total (ten on ext4, ten on loopback XFS), read with the same discipline as above: overlapping ranges decide nothing, and ranges apart on one nested-KVM host establish behaviour on this host and storage class, not on every host or on a blob-backed lower.

- **Enumerating the tree (`enumerate_ms`).** At 2,000,000 files the layout gap widens sharply compared with 50,000 files: `lower-upper` was slower in **20 of 20 rounds** across all four invocations, with completely non-overlapping ranges in every invocation. On ext4: medians `17703.1` and `17808.1 ms` against `9663.5` and `10325.4 ms` (per-round median differences `+8013.7` and `+7465.2 ms`, ratios `1.83` and `1.72`). On loopback XFS: medians `17695.4` and `17549.9 ms` against `9693.6` and `9706.9 ms` (per-round median differences `+8042.5` and `+7893.7 ms`, ratios `1.83` and `1.81`).
- **Sums through enumeration, with preparation counted (`through enumerate`).** Even on ext4 without reflink—where copying the 15.94 GiB sparse image adds `4107.3` and `4306.5 ms` to `prepare_ms` and pushes `ready_ms` from `130–131 ms` to `368–429 ms`—`ext4-copy` still had the lower five-interval sum in **5 of 5 and 5 of 5 rounds**, with non-overlapping ranges (`14415.9` vs `17875.3 ms` and `15135.7` vs `17987.0 ms`; median gaps `3459.4` and `2851.3 ms`, both larger than the wider arm's span of `1553.5` and `1784.6 ms`). On loopback XFS with `reflink=true`, `ext4-copy` `prepare_ms` drops to `0.26` and `0.23 ms` (below `lower-upper`'s `0.82` and `0.96 ms`) and `ready_ms` returns to `129–130 ms`, widening the `through enumerate` advantage to `9914.1` vs `17875.6 ms` and `9924.9` vs `17724.9 ms` (5/5 wins in both invocations, non-overlapping ranges, median gaps `7961.5` and `7800.1 ms` against wider-arm spans of `342.2` and `2149.0 ms`).
- **Reading and verifying every file (`verify_ms`).** `lower-upper` was slower in **19 of 20 rounds** (`5/5` and `5/5` on ext4; `5/5` and `4/5` on loopback XFS), with ranges apart in three of the four invocations:
  - ext4: medians `77911.7` and `79961.8 ms` (`ext4-copy`) vs `83906.1` and `84210.9 ms` (`lower-upper`), per-round median differences `+6341.1` and `+4891.6 ms`, ratios `1.077` and `1.053`, ranges apart in both invocations.
  - loopback XFS: medians `79624.3` and `82594.7 ms` (`ext4-copy`) vs `85126.3` and `83441.3 ms` (`lower-upper`), per-round median differences `+6190.8` and `+2025.3 ms`, ratios `1.069` and `1.010`, ranges apart in invocation 1 (`76664.0–81506.9` vs `83241.3–87313.7 ms`) and overlapping in invocation 2 (`78862.3–83982.5` vs `82123.0–87053.3 ms`).
  - Across all four invocations, median `verify_ms` is `38.96–42.56 µs` per file (average 3,019 bytes per file, including guest SHA-256 hashing and `xargs` process spawns on one vCPU).
- **Sums through `verify`, with preparation counted (`through verify`).** On ext4 without reflink, adding the `4.17–4.34 s` copy and ~`0.2–0.3 s` extra boot time absorbs most of `ext4-copy`'s in-guest `verify` lead: `ext4-copy` is lower in `3/5` and `3/5` rounds with overlapping ranges (`83585.3` vs `84082.5 ms` in invocation 1; `85040.7` vs `84382.0 ms` in invocation 2). On loopback XFS with `reflink=true`, `prepare_ms` is `0.25–0.32 ms`, so `through verify` tracks `verify_ms` directly: `ext4-copy` is lower in `5/5` rounds in invocation 1 (`79833.3` vs `85302.4 ms`, non-overlapping ranges, median gap `5469.1 ms` > wider-arm span `4852.7 ms`) and `4/5` rounds in invocation 2 (`82804.2` vs `83615.3 ms`, overlapping ranges).
- **What this adds for #2561 and #1971:** on a quiet local-disk host at 2,000,000 files, in-guest full-tree `enumerate` is consistently ~`1.7–1.8×` faster on `ext4-copy` than on EROFS `lower-upper`, large enough to outweigh even a ~4.2 s non-reflink ext4 copy in total time; full-tree `verify` (reading and hashing 6.04 GB across 2M files on 1 vCPU) is ~`1–8%` faster in-guest on `ext4-copy`, which is roughly offset by a non-reflink ext4 copy (~4.2 s) and remains slightly ahead under XFS reflink (~0.3 ms prepare). Meanwhile, `lower-upper` keeps per-machine private disk allocation at `1.25 MiB` (vs `15.94 GiB` full ext4 copy or `11.22 GiB` reflink-reported extents) and requires no host reflink filesystem. Neither sitting measures a blob-backed lazy lower (`lazy-64k`, `lazy-8m`, `lazy-8m-prefetch`), which landed in `#2653` after these sittings ran.

### Not measured

- **Completed pairs with a full copy at `files-2000000` and the work directory on a disk, on this record's own host.** The second sitting skipped it for want of free space, the third was stopped after one arm, and on XFS the copy is a clone. The orchestrator's two invocations on a second host are that case there; their section says what of them this record does not hold.
- **`enumerate` and `verify` at `files-2000000` on tmpfs or a dedicated raw XFS block device, and on a blob-backed lower** (`lazy-64k`, `lazy-8m`, `lazy-8m-prefetch`, landed in `#2653` after these sittings ran; #2561). In `verify`, the read apart from the hashing and from starting `sha256sum`.
- **A cold host cache, or a known one.** `/proc/sys/vm/drop_caches` is not writable on this host, so `--drop-caches` was not used; the resident pages of the images were not sampled, and no device read counters were recorded. On XFS that leaves the clone's and the lower's cache states unknown and possibly different.
- **More than one machine at a time**, and so what sharing one lower saves or costs when many machines read it together; the host's memory for a machine or for its page cache; the guest's own memory and CPU during the walk.
- **Exclusive storage after guest writes, and concurrent clones.** `reflink=false` on ext4 and `unknown` on tmpfs, where `prepare` for `ext4-copy` is a full copy in every trial; on XFS it is a clone, and how many of its blocks a machine makes private, and what many clones of one image cost the volume, were not measured.
- **Writes over the lower's files** (a copy-up), reopening a stopped private disk, and a second run of any step in a guest that is already warm.
- **Quota features on the private disk** (`private_quota=false` in every run, including all twenty trials in the second host's recovered transcript), a lower over mapped memory, guests of another size or with more vCPUs, images with larger files, and arm64.
- **Native Linux and `runsc`.** This compares two layouts under one runtime, not the runtime with others.

### Raw output

The sittings' output as the script wrote it: host facts, the fixture's `MANIFEST`, the benchmark source's SHA-256, then each invocation between `=== begin` and `=== end` lines carrying the UTC time, the exit status and `/proc/loadavg`.

<details><summary>sitting on tmpfs</summary>

```text
sitting=tmpfs
Thu Dec  3 03:41:34 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
On-line CPU(s) list:                     0-95
Model name:                              Intel(R) Xeon(R) 6975P-C
... (per-trial raw logs trimmed in Wave 2A; full history in git; 322 lines omitted) ...
entries left in the work directory: 0
Thu Dec  3 03:58:25 UTC 2026
SERIES-DONE
```

</details>

<details><summary>sitting on ext4</summary>

```text
sitting=ext4
Thu Dec  3 03:58:25 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
On-line CPU(s) list:                     0-95
Model name:                              Intel(R) Xeon(R) 6975P-C
... (per-trial raw logs trimmed in Wave 2A; full history in git; 250 lines omitted) ...
entries left in the work directory: 0
Thu Dec  3 03:59:20 UTC 2026
SERIES-DONE
```

</details>

<details><summary>sitting on XFS</summary>

The path in the `xfs_info` error line is replaced by `<work directory>`; nothing else is changed. The script differs from the one above by that line, the two `clone_probe` lines and the wording of the process-count line.

```text
sitting=xfs
Thu Dec  3 04:36:27 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
On-line CPU(s) list:                     0-95
Model name:                              Intel(R) Xeon(R) 6975P-C
... (per-trial raw logs trimmed in Wave 2A; full history in git; 325 lines omitted) ...
entries left in the work directory: 0
Thu Dec  3 04:51:28 UTC 2026
SERIES-DONE
```

</details>

<details><summary>rows posted by the orchestrator for the second host (ext4 on a network volume)</summary>

The per-trial CSV of the first post linked in that section, as posted; times in milliseconds. `repetition` is the invocation and `trial` the pair. The benchmark's own output follows in the next block.

```csv
repetition,trial,arm,prepare_ms,ready_ms,exec_ms,read_ms,walk_ms,write_ms,private_allocated_bytes,to_walk_end
1,1,ext4-copy,15155.861,22329.2,1.353,255.714,18241.637,24.386,17113128960.0,55983.765
1,1,lower-upper,1.396,181.864,13.812,605.584,42207.378,29.301,1314816.0,43010.034
1,2,lower-upper,3.083,174.38,1.712,216.56,52877.264,21.82,1314816.0,53272.999
1,2,ext4-copy,26594.934,11189.184,12.374,1200.998,26749.305,33.808,17113374720.0,65746.795
1,3,ext4-copy,18216.36,15424.456,1.424,201.179,25092.363,23.127,17113382912.0,58935.782
1,3,lower-upper,21.783,166.97,11.525,715.326,37954.241,23.27,1314816.0,38869.845
1,4,lower-upper,1.166,173.169,3.983,324.2,35601.299,44.769,1314816.0,36103.816999999995
1,4,ext4-copy,28102.677,11278.058,22.549,1258.061,24068.476,36.865,17113341952.0,64729.820999999996
1,5,ext4-copy,24639.476,13892.988,12.549,1192.613,26940.379,13.745,17113346048.0,66678.005
1,5,lower-upper,1.299,177.142,9.611,519.488,38282.521,39.31,1314816.0,38990.061
2,1,ext4-copy,46816.057,14670.075,1.679,240.18,18773.811,29.269,17113325568.0,80501.802
2,1,lower-upper,9.528,169.93,11.238,631.885,68677.533,31.317,1314816.0,69500.114
2,2,lower-upper,4.111,167.707,1.33,185.261,52283.229,30.256,1314816.0,52641.638
2,2,ext4-copy,105658.095,6458.85,13.423,1319.557,27265.11,26.917,17113051136.0,140715.035
2,3,ext4-copy,64930.547,5458.609,11.376,1151.839,46061.016,22.069,17113047040.0,117613.387
2,3,lower-upper,6.252,232.504,13.574,877.885,40259.732,24.251,1314816.0,41389.947
2,4,lower-upper,3.485,229.766,3.541,333.31,35752.173,35.451,1314816.0,36322.275
2,4,ext4-copy,57143.736,9544.179,11.223,1220.441,34198.855,19.062,17113059328.0,102118.434
2,5,ext4-copy,20339.187,11954.404,11.316,1209.816,32003.752,16.162,17113088000.0,65518.475000000006
2,5,lower-upper,4.97,175.403,13.271,485.076,40542.448,35.65,1314816.0,41221.168
```

</details>

<details><summary>recovered transcript posted by the orchestrator for the second host (ext4 on a network volume)</summary>

The benchmark output, fixture manifest and invocation loads as posted in the follow-up comment linked in that section (`#1971`, comment `7370685758`).

```text
Thu Dec  3 04:37:28 UTC 2026
kernel_version=6.1.193
source_archive_sha256=e47276bbbc8aa191c5421ff2f6e0da87e25073042bc242e4afb1e53ab4ddcd80
config_fragment_sha256=c624200eb2447c0f6a7d4f931a20b732db5a5bbc9e1ae6102f64c7e3c1658b20
vmlinux_sha256=ea2a20aff978ca6cb4f0e176433ace825e8e8fffd986049bb280beeed8736717
bzImage_sha256=e330844d32cf75539ce3716793da6a3fb0e6a8a21e80b134fd5977b9d72070fb
... (per-trial raw logs trimmed in Wave 2A; full history in git; 83 lines omitted) ...
loadavg_1m_5m_15m=18.14,14.01,13.80
Thu Dec  3 05:03:27 UTC 2026
returncode=0
```

</details>

<details><summary>sitting on tmpfs with `enumerate` and `verify`, files-50000</summary>

The script's output as written.

```text
sitting=tmpfs
Thu Dec  3 06:52:32 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
On-line CPU(s) list:                     0-95
Model name:                              Intel(R) Xeon(R) 6975P-C
... (per-trial raw logs trimmed in Wave 2A; full history in git; 230 lines omitted) ...
entries left in the work directory: 0
Thu Dec  3 06:57:31 UTC 2026
SERIES-DONE
```

</details>

<details><summary>sitting on ext4 with `enumerate` and `verify`, files-50000</summary>

The script's output as written, except that a block device's name on the `work filesystem` line is replaced by `<block device>`.

```text
sitting=ext4
Thu Dec  3 06:57:31 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
On-line CPU(s) list:                     0-95
Model name:                              Intel(R) Xeon(R) 6975P-C
... (per-trial raw logs trimmed in Wave 2A; full history in git; 230 lines omitted) ...
entries left in the work directory: 0
Thu Dec  3 07:02:38 UTC 2026
SERIES-DONE
```

</details>

<details><summary>sitting on XFS with `enumerate` and `verify`, files-50000</summary>

The script's output as written, except that a block device's name on the `work filesystem` line is replaced by `<block device>`.

```text
sitting=xfs
Thu Dec  3 07:02:38 UTC 2026
Linux 7.0.0-1017-aws x86_64
CPU(s):                                  192
On-line CPU(s) list:                     0-95
Model name:                              Intel(R) Xeon(R) 6975P-C
... (per-trial raw logs trimmed in Wave 2A; full history in git; 231 lines omitted) ...
entries left in the work directory: 0
Thu Dec  3 07:07:37 UTC 2026
SERIES-DONE
```

</details>

<details><summary>sitting on ext4, quiet third host, files-2000000 (enumerate and verify)</summary>

```text
sitting=ext4
Thu Dec  3 18:57:41 UTC 2026
Linux 6.8.0-59-generic x86_64
CPU(s):                               15
Model name:                           AMD Ryzen 7 9700X 8-Core Processor
Hypervisor vendor:                    KVM
... (per-trial raw logs trimmed in Wave 2A; full history in git; 155 lines omitted) ...
=== end utc=2026-12-03T19:33:26Z corpus=files-2000000 trials=5 repetition=2 exit=0 load="1.00 1.13 1.16"
entries left in the work directory: 0
SERIES-DONE
```

</details>

<details><summary>sitting on loopback XFS (reflink=1), quiet third host, files-2000000 (enumerate and verify)</summary>

```text
sitting=xfs-loopback-reflink-quiet-2m
Linux 6.8.0-59-generic x86_64
CPU(s):                               15
Model name:                           AMD Ryzen 7 9700X 8-Core Processor
Hypervisor vendor:                    KVM
Mem:            47Gi       1.1Gi        39Gi       1.0Mi       6.7Gi        45Gi
... (per-trial raw logs trimmed in Wave 2A; full history in git; 153 lines omitted) ...
=== end utc=2026-12-03T20:11:07Z corpus=files-2000000 trials=5 repetition=2 exit=0 load="1.09 1.10 1.15" ===
entries left in the work directory: 0
XFS-SERIES-DONE
```

</details>

## Guest kernel with minimal ACPI S5 power-off: boot against the kernel before (`console_probe`, #2666)

Enabling guest power-off on x86-64 adds minimal ACPI 6.3 tables (`RSDP`, `XSDT`, `FADT` with `PM1a_EVT_BLK`/`PM1a_CNT_BLK`, `DSDT` with `\_S5`, `MADT` with `PCAT_COMPAT`) and enables `CONFIG_ACPI=y` plus minimal `CONFIG_PCI=y` (required by Linux 6.1.193 ACPICA's unconditional default `PCI_Config` opregion handler in `drivers/acpi/acpica/evhandler.c`, with PCIe/MSI/MMCONFIG/hotplug disabled) in `fixtures/vivid/x86_64.config`. Per the owner decision on #2666, this records the boot-time delta of the new kernel against the prior non-ACPI kernel using the committed `console_probe` benchmark.

### Environment

- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 vCPUs), 78 GiB RAM; WSL2 Ubuntu 24.04 x86_64 with nested AMD-V `/dev/kvm`; shared host with other builds running (`loadavg` `20.84`–`25.30` 1-min across the six invocations; runnable threads peaked at `34` during round 3 `after`), nothing pinned
- **OS:** Ubuntu 24.04 LTS, Linux `6.18.58.1-microsoft-standard-WSL2` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised)
- **Commit:** `f310b6c84` (one compiled binary used for all six alternating invocations). Both fixtures are Linux `6.1.193` (`source_archive_sha256=e47276bbbc8aa191c5421ff2f6e0da87e25073042bc242e4afb1e53ab4ddcd80`):
  - Kernel **before** (`CONFIG_ACPI=n`, `config_fragment_sha256=c624200eb2447c0f6a7d4f931a20b732db5a5bbc9e1ae6102f64c7e3c1658b20`): `vmlinux` `18,934,352` bytes, `bzImage` `3,146,752` bytes, `546` resolved `=y` symbols.
  - Kernel **after** (`CONFIG_ACPI=y` + minimal `CONFIG_PCI=y`, `config_fragment_sha256=0251fd7e40c39420df88ea582b3eb36da7f16bd47b2414763fac9c7a2a9b7832`): `vmlinux` `21,550,440` bytes (`+2,616,088` bytes / `+2.49 MiB`), `bzImage` `3,515,392` bytes (`+368,640` bytes / `+360 KiB`), `571` resolved `=y` symbols (`+25`).

### Command

```sh
RVISOR_VIVID_FIXTURE=<fixture directory> cargo bench -p rvisor-vivid --bench console_probe
```

Six back-to-back invocations with one compiled binary, alternating `before`, `after`, `before`, `after`, `before`, `after`. Each invocation boots 12 alternating pairs (24 boots; 144 boots total).

### Three-round summary (`input_queue_size = 16`, default)

| metric | kernel before (`CONFIG_ACPI=n`, 3 rounds) | kernel after (`CONFIG_ACPI=y`, 3 rounds) | per-round delta (`after - before`) |
|---|---|---|---|
| `wall_time_ms[16]` median | `120.97`, `116.60`, `114.31 ms` (med `116.60 ms`) | `127.79`, `119.25`, `132.91 ms` (med `127.79 ms`) | `+6.82`, `+2.65`, `+18.60 ms` (round 3 `after` hit 34 runnable threads; `min` across rounds `109.28–113.06` vs `113.46–119.13 ms`) |
| `initcall_sum_us[16]` median | `4320.5`, `4245.5`, `4215.5 us` (`4.22–4.32 ms`) | `4635.0`, `4569.0`, `4608.0 us` (`4.57–4.63 ms`) | **`+314.5`, `+323.5`, `+392.5 us` (`+0.31–0.39 ms`, non-overlapping)** |
| `virtio_console_init` `[16]` median | `2049.0`, `2013.5`, `2001.0 us` | `2050.0`, `2065.5`, `2134.0 us` | `+1.0`, `+52.0`, `+133.0 us` |
| `mmio_exits_median[16]` | `448.0`, `441.0`, `452.0` | `452.0`, `469.5`, `467.5` | `+4.0`, `+28.5`, `+15.5` |

### Decision

Keep minimal ACPI S5 power-off (`CONFIG_ACPI=y` + minimal `CONFIG_PCI=y`) enabled in `fixtures/vivid/x86_64.config`. Captured guest initcall time increases by **`+0.31` to `+0.39 ms`** (non-overlapping across all three rounds, `4.22–4.32 ms` -> `4.57–4.63 ms`). Total wall-time median moved by `+2.65` to `+6.82 ms` in rounds 1–2 and `+18.60 ms` under a load spike in round 3 (with the boot-time floor `min` moving by `+3.08` to `+9.85 ms`), which is consistent with copying and nested-NPT faulting `+2.49 MiB` (~640 extra 4 KiB pages) of `vmlinux` plus early ACPI table parsing on nested AMD-V KVM. Because wall-time spread across rounds on this loaded host (`13.66 ms` within `after`) is wider than the cleaner `+2.65–6.82 ms` gap, the wall-time delta is bounded to single-digit milliseconds on nested KVM rather than pinned to sub-millisecond precision, while the `+0.31–0.39 ms` initcall cost is resolved and small.

### Not measured

Bare-metal KVM (nested AMD-V inflates guest page faults), an idle host (`loadavg` was `20.84–25.30`), arm64 (PSCI already provides power-off without ACPI), guest memory footprint, and `poweroff` teardown latency.

### Raw output

<details>
<summary>Six alternating back-to-back console_probe invocations at f310b6c84</summary>

```text
kernel_before_manifest:
kernel_version=6.1.193
source_archive_sha256=e47276bbbc8aa191c5421ff2f6e0da87e25073042bc242e4afb1e53ab4ddcd80
config_fragment_sha256=c624200eb2447c0f6a7d4f931a20b732db5a5bbc9e1ae6102f64c7e3c1658b20
vmlinux_sha256=ea2a20aff978ca6cb4f0e176433ace825e8e8fffd986049bb280beeed8736717
bzImage_sha256=e330844d32cf75539ce3716793da6a3fb0e6a8a21e80b134fd5977b9d72070fb
... (per-trial raw logs trimmed in Wave 2A; full history in git; 81 lines omitted) ...
exit_counters[256]: mmio_exits_median=455.5 queue_notify_exits_median=0.0
exit_counters[16]: mmio_exits_median=467.5 queue_notify_exits_median=0.0
--- loadavg after: 20.84 17.60 11.22 34/774 819623 ---
```

</details>

---

## Isolated Vivid vs Firecracker v1.18.0 comparison (`firecracker_compare`, #1388 / `docs/designs/vivid-machine.md` §5)

- **Benchmark:** `crates/rvisor-vivid/benches/firecracker_compare.rs`
- **Commit:** `027240306` (`027240306a2c0c7ee064eb257e85e4d02af09cca`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo bench` (`--release` / `bench` profile, `CARGO_INCREMENTAL=0`, `CARGO_PROFILE_BENCH_DEBUG=0`)
- **Comparator:** `Firecracker v1.18.0` (stock release binary, default seccomp enabled, `--api-sock`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), nested AMD-V `/dev/kvm`, shared host (`loadavg` `2.24`–`5.98` across runs)
- **Guest fixture:** Linux `6.1.193` `vmlinux` (`CONFIG_ACPI=y` minimal config, SHA-256 `976e38428e94882a801e7fbe0d36a9733241f5a490342ecf3b99c673baa897ac`), `rootfs.ext4` (64 MiB, BusyBox 1.37.0 + `rvisor-vivid-agent`, SHA-256 `4ad0b44d2d5d673c77cb4b7a1b874658d41b04f7ad89e7dcc1ad721664c91548`), 1 vCPU, 256 MiB guest RAM, plus a 64 MiB raw scratch virtio-blk disk (`/dev/vdb`). Both VMMs boot the exact same `vmlinux` and `rootfs.ext4` with `quiet` in kernel cmdline (eliminating ~240 ms of verbose 16550 UART dmesg overhead on Firecracker so boot times are compared fairly).
- **Commands:**
  ```sh
  # Three back-to-back ext4 invocations (15 interleaved trials per arm)
  RVISOR_VIVID_FIXTURE=<fixture-dir> cargo bench -p rvisor-vivid --bench firecracker_compare -- \
    --firecracker <path-to-firecracker-v1.18.0> --trials 5 --exec-iters 50 --workdir /tmp
  # One tmpfs cross-check invocation (#2097 storage-path comparison)
  RVISOR_VIVID_FIXTURE=<fixture-dir> cargo bench -p rvisor-vivid --bench firecracker_compare -- \
    --firecracker <path-to-firecracker-v1.18.0> --trials 5 --exec-iters 50 --workdir /dev/shm
  ```

### Methodology

Both VMMs run in fresh isolated Linux child processes per trial (`firecracker --api-sock` vs `firecracker_compare --vivid-worker --sock`), alternating start order (`Vivid` first on even trials, `Firecracker` first on odd trials). Each trial measures:

1. **Boot to first successful exec:** process spawn through `VIVID-FIXTURE-READY` and first `/bin/true` command (`init=/sbin/vivid-init` over `hvc0` on Vivid and `ttyS0` on Firecracker; plus a separate Vivid native-agent arm using `init=/sbin/rvisor-vivid-agent rvisor.agent=/dev/hvc1` over the lossless virtio-console agent channel).
2. **Exec latency:** 50 sequential `/bin/true` invocations per trial (250 per sitting, 750 pooled across the 3 ext4 sittings).
3. **Host RAM per VM:** `/proc/<pid>/smaps_rollup` (`Pss`, `Pss_Anon`, `Pss_File`, `Pss_Shmem`, `Rss`) and `/proc/<pid>/status` (`VmHWM`) after 100 ms idle and after writing 32 MiB of `/dev/urandom` into guest `/tmp` tmpfs.
4. **Virtio-blk throughput, latency, and host CPU:** on `/dev/vdb` (64 MiB raw file, default host page-cache `Sync` I/O on both VMMs): 64 MiB `O_DIRECT`+`fsync` sequential write, 64 MiB `O_DIRECT` sequential read, 1,024 × 4 KiB `O_DIRECT` write, and 1,024 × 4 KiB `O_DIRECT` read, paired with `/proc/<pid>/stat` (`utime + stime`) host VMM CPU ms.
5. **Pause, snapshot, and warm/cold restore:** pause duration, full snapshot creation (`state` + 256 MiB `mem`), warm restore (verified `100%` page-cache resident via `cachestat(2)` per #2097), and cold restore (synced and evicted via `dd iflag=nocache` / `POSIX_FADV_DONTNEED`, verified `0%` resident on ext4 via `cachestat(2)`), measuring restore call time, end-to-end spawn-to-useful-work time, post-restore PSS/RSS, and `/proc/<pid>/io` `rchar` and `read_bytes`.

### Summary (range of sitting medians across 3 ext4 sittings of 5 trials, plus 1 tmpfs sitting of 5 trials)

| Metric | Vivid (ext4, 3×5 trials) | Firecracker v1.18.0 (ext4, 3×5 trials) | Vivid (tmpfs, 5 trials) | Firecracker v1.18.0 (tmpfs, 5 trials) |
|---|---:|---:|---:|---:|
| Boot to ready (`ms`) | `99.22–103.35` | `87.53–92.24` | `94.01` | `91.86` |
| Boot to first exec, shell (`ms`) | `104.21–108.45` | `99.65–101.23` | `99.26` | `101.23` |
| Boot to first exec, Vivid native agent `hvc1` (`ms`) | `96.02–102.98` | — | `92.79` | — |
| Exec latency `/bin/true` pooled p50 (`µs`) | `737.7–769.9` | `1,555.2–1,591.7` | `753.5` | `1,583.3` |
| Exec latency `/bin/true` pooled p99 (`µs`) | `892.0–976.6` | `1,804.2–2,016.0` | `955.0` | `2,050.2` |
| Exec latency, Vivid native agent `hvc1` p50 / p99 (`µs`) | `769.4–775.3` / `1,009–2,578` | — | `784.5` / `1,042.3` | — |
| Idle host RAM `Pss` (`KiB`) | `28,645–28,693` | `30,180–30,224` | `28,677` | `30,184` |
| Idle `Pss_Anon` / `Pss_File` / `Pss_Shmem` (`KiB`) | `460` / `590–625` / `27,600–27,608` | `27,416–27,460` / `2,764` / `0` | `460` / `625` / `27,600` | `27,420` / `2,764` / `0` |
| Active host RAM (+32 MiB guest tmpfs) `Pss` (`KiB`) | `57,801–57,841` | `59,336–59,372` | `57,835` | `59,332` |
| Virtio-blk 64 MiB seq write (`MiB/s` / host CPU `ms`) | `2,024.9–2,036.7` / `20–30` | `863.1–889.4` / `100–110` | `1,824.7` / `40` | `1,033.0` / `100` |
| Virtio-blk 64 MiB seq read (`MiB/s` / host CPU `ms`) | `6,639.7–6,923.4` / `20` | `2,075.8–2,092.1` / `50–60` | `3,006.3` / `20` | `1,793.8` / `60` |
| Virtio-blk 4 KiB direct write (`µs/op` / host CPU `ms`) | `71.2–73.1` / `80–90` | `73.7–75.1` / `90–100` | `72.4` / `90` | `79.2` / `100` |
| Virtio-blk 4 KiB direct read (`µs/op` / host CPU `ms`) | `68.1–73.4` / `80–100` | `71.2–76.9` / `90–100` | `69.8` / `90` | `72.4` / `100` |
| Pause duration (`ms`) | `0.15–0.17` | `0.47–0.49` | `0.13` | `0.50` |
| Snapshot create (`ms`) / state size (`B`) | `197.5–201.5` / `10,978` | `294.9–309.7` / `14,503` | `212.4` / `10,978` | `184.6` / `14,511` |
| Warm restore call (`ms`) / to useful work (`ms`) | `9.18–10.09` / `19.93–20.49` | `10.27–11.68` / `21.62–23.08` | `8.26` / `18.11` | `7.71` / `19.82` |
| Warm restore post `Pss` (`KiB`) / pre-residency / `read_bytes` | `9,009–9,102` / `100%` / `0 B` | `13,452–13,520` / `100%` / `0 B` | `8,980` / `100%` / `0 B` | `11,428` / `100%` / `0 B` |
| Cold restore call (`ms`) / to useful work (`ms`) | `14.03–15.29` / `48.15–51.98` | `17.48–19.07` / `52.22–56.11` | *(100% res)* `9.54` / `19.64` | *(100% res)* `8.82` / `20.65` |
| Cold restore post `Pss` (`KiB`) / pre-residency / `read_bytes` | `9,050–9,094` / `0%` / `61.9–66.8 MB` | `11,532–11,544` / `0%` / `67.4 MB` | `8,970` / `100%` / `0 B` | `11,424` / `100%` / `0 B` |

### Findings and what is settled vs open

- **Boot to first exec is at parity (~93–108 ms on nested AMD-V):** With `quiet` on both VMMs, Firecracker shell (`99.65–101.23 ms`) and Vivid shell (`104.21–108.45 ms` on ext4, `99.26 ms` on tmpfs) are within run-to-run spread, and Vivid's production PID 1 agent path (`96.02–102.98 ms` ext4, `92.79 ms` tmpfs) matches or edges out Firecracker shell.
- **Exec latency is ~2.1× lower on Vivid (`738–775 µs` vs `1,555–1,592 µs`):** Vivid's batched virtio-console (`hvc0` and `hvc1` agent channel) avoids Firecracker's per-byte 16550 UART PIO exits (note Firecracker's production exec transport is `virtio-vsock`, which requires `CONFIG_VIRTIO_VSOCKETS` not enabled in the shared Vivid kernel fixture).
- **Host RAM footprint is ~1.5 MiB lower on Vivid (`28.0 MiB` vs `29.5 MiB` idle PSS; `9.0 MiB` vs `11.4–13.5 MiB` post-restore PSS):** Both guests consume the same ~27.5 MiB of guest memory (shmem `memfd` in Vivid vs anonymous mapping in Firecracker) and grow identically by `+29.15 MiB` under the 32 MiB active workload; the ~1.5 MiB PSS gap comes from VMM binary/runtime overhead (`~1.05 MiB` vs `~2.76 MiB`).
- **Virtio-blk sequential throughput is 2.3×–3.3× higher on Vivid at 2.5×–5.0× lower host CPU**, while 4 KiB direct I/O latency is at parity (`68–73 µs/op` vs `71–77 µs/op`, dominated by nested KVM VMEXIT cost).
- **Pause and demand-paged restore:** Vivid pauses `~3×` faster (`0.15–0.17 ms` vs `0.47–0.49 ms`), creates full ext4 snapshots `~33%` faster (`198–202 ms` vs `295–310 ms`) with smaller state blobs (`10,978 B` vs `14,503 B`), and restores to useful work slightly faster in both warm (`19.9–20.5 ms` vs `21.6–23.1 ms` at verified `100%` residency, `0 B` read) and cold (`48.2–52.0 ms` vs `52.2–56.1 ms` at verified `0%` residency, `61.9–66.8 MB` vs `67.4 MB` read) cases with `2.4–4.4 MiB` lower post-restore PSS. On tmpfs (`/dev/shm`), `cachestat(2)` confirms `100%` residency even after `dd iflag=nocache`, matching the ext4 warm-restore timings.
- **Not measured:** bare-metal KVM (this host runs nested AMD-V under WSL2/Hyper-V; bare-metal timings remain hardware-gated under #261), Firecracker `virtio-vsock` or `io_uring` block engine, multi-vCPU (>1 vCPU) scaling, network (`virtio-net`) throughput, and arm64.

### Raw output

<details>
<summary>3× ext4 + 1× tmpfs firecracker_compare invocations at 027240306 (Firecracker v1.18.0)</summary>

```text
=== COMMIT & TOOLCHAIN ===
Previous HEAD position was 11133922 [platform-x86] Add isolated Vivid vs Firecracker comparison benchmark (#1388)
HEAD is now at 02724030 Use quiet boot args on both VMMs, condvar console wait, sync before cold eviction, and Pss_Shmem breakdown
027240306a2c0c7ee064eb257e85e4d02af09cca
rustc 1.100.0 (0ef1bc386 2026-11-09)
cargo 1.100.0 (3acc79c0c 2026-11-05)
... (per-trial raw logs trimmed in Wave 2A; full history in git; 296 lines omitted) ...
agent_idle_pss                   vivid_agent=    28767 [28729..28870] KiB
agent_idle_rss                   vivid_agent=    31076 [31040..31192] KiB
=== ALL SITTINGS COMPLETE ===
```

</details>
