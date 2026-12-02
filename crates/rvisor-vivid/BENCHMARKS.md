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

## Guest RAM restore: eager copy against a private file mapping (`restore_ram`)

Four ways to restore a paused x86-64 machine with one vCPU and 256 MiB of RAM from a RAM image file that `save_ram` wrote, in one invocation:

- `eager`: `Machine::restore`, which copies the image from a reader into the machine's memory.
- `mapped`: `Machine::restore_mapped` with the whole image as one `RamPiece`, mapped privately; nothing is copied.
- `mapped_pop_all`: `mapped`, then `PreparedMachine::populate_ram` over the whole image (`MADV_POPULATE_READ`).
- `mapped_pop_touch`: `mapped`, then `populate_ram` over only the ranges the guest touches before it replies (the benchmark builds the guest, so it knows them).

The guest is hand-assembled. Before the save it fills 64 MiB with non-zero bytes; after the restore it reads 32 pages, writes 32 pages and emits one byte on the serial port, which is the reply. `restore_us` is from the call of the restore function (and `populate_ram`, where an arm has it) to its return; `reply_us` is from the same start to the reply byte being seen. `rss_kib` is the process's resident set from `/proc/self/statm` right after the reply: it counts a page of a mapped image only once this process has touched it, so for the mapped arms the rest of the image is in the page cache, shared by every machine restored from the file, and is not in this figure. Each trial builds a new machine and drops the previous one; the four arms alternate within the invocation and their order is reversed on every second trial; 30 trials per arm.

- **Command:** `cargo bench -p rvisor-vivid --bench restore_ram`
- **Commit:** `b253ab32` on the pull request branch; the commit that adds this record changes no code.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Machine:** Intel Xeon 6975P-C, 96 of 192 CPUs online, 743 GiB RAM, a KVM guest with nested VT-x; Ubuntu 24.04.5, Linux `7.0.0-1017-aws`. A shared host: other builds and one of my own test loops ran beside these runs; the load average before each invocation is in the raw output.
- **Image:** on `ext4`, in the page cache (read once before the first trial). Evicting it before each trial needs `posix_fadvise`, which `rvisor-vivid` cannot call without `unsafe`, so the cold case is not measured.

Medians of the three back-to-back invocations, lowest to highest:

| arm | `restore_us` | `reply_us` | `rss_kib` |
|---|---|---|---|
| `eager` | 60146.1 to 66036.4 | 64991.7 to 70667.0 | 68516 to 68548 |
| `mapped` | 2170.7 to 2717.0 | 6785.7 to 7229.8 | 3280 to 3312 |
| `mapped_pop_all` | 6722.2 to 6980.5 | 11278.1 to 11665.3 | 265092 to 265124 |
| `mapped_pop_touch` | 2081.3 to 2705.8 | 7052.4 to 7411.9 | 3332 to 3364 |

**Decided from it:**

- **The mapped restore is the faster one for a warm local image.** Its median time to the reply is 6.8 to 7.2 ms against 65.0 to 70.7 ms for the eager copy, and no trial of one overlaps any trial of the other (the slowest mapped reply of the 90 is 10.3 ms, the fastest eager one 62.9 ms). In every arm the median reply is 4.5 to 5.1 ms after the median return of the restore (starting the threads and the guest's own work); the restore itself is 2.2 to 2.7 ms against 60.1 to 66.0 ms.
- **Populating the whole image ahead is not worth it for this guest.** It adds 4.35 to 4.49 ms to the median reply in each invocation, which is about ten times the 0.44 ms by which the `mapped` median moves between invocations, and it brings the whole image into the resident set. It stays a call the embedder makes, never a default.
- **Populating only the touched ranges: nothing decided.** Its median reply is 0.10 to 0.27 ms slower than `mapped` in these three invocations, which is inside the 0.44 ms spread of the `mapped` median between invocations. `restore_mapped` populates nothing.

**Not measured:** an image that is not in the page cache; a partly resident image (the second half of the issue, with the storage swath); a Linux guest, which touches far more than 64 pages before it replies, so the two populate arms may come out differently there; RAM above 3.25 GiB (two regions); more than one vCPU; bare metal.

```text
# Invocation 1, loadavg before: 8.99 7.40 8.44 11/6831 83257
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 60146.1 min= 58786.6 max= 63072.2 | reply_us: median= 64991.7 min= 62935.6 max= 68158.5 | rss_kib: median=  68540 min=  68540 max=  68540
arm=mapped           | restore_us: median=  2420.4 min=  1879.9 max=  4077.7 | reply_us: median=  7124.1 min=  5125.2 max=  9209.8 | rss_kib: median=   3304 min=   3304 max=   3304
arm=mapped_pop_all   | restore_us: median=  6771.4 min=  5854.1 max=  8435.9 | reply_us: median= 11478.5 min=  8820.0 max= 13487.0 | rss_kib: median= 265116 min= 265116 max= 265116
arm=mapped_pop_touch | restore_us: median=  2081.3 min=  1594.9 max=  4037.9 | reply_us: median=  7219.4 min=  4857.0 max=  8785.0 | rss_kib: median=   3356 min=   3356 max=   3356

# Invocation 2, loadavg before: 8.37 7.32 8.40 14/6822 86079
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 66036.4 min= 58598.7 max= 74178.7 | reply_us: median= 70667.0 min= 64241.3 max= 76833.9 | rss_kib: median=  68516 min=  68516 max=  68516
arm=mapped           | restore_us: median=  2170.7 min=  1540.0 max=  5056.9 | reply_us: median=  6785.7 min=  4642.7 max=  9693.2 | rss_kib: median=   3280 min=   3280 max=   3280
arm=mapped_pop_all   | restore_us: median=  6722.2 min=  5970.2 max= 10135.8 | reply_us: median= 11278.1 min=  8923.4 max= 17087.4 | rss_kib: median= 265092 min= 265092 max= 265092
arm=mapped_pop_touch | restore_us: median=  2211.5 min=  1628.2 max=  5726.3 | reply_us: median=  7052.4 min=  5247.8 max= 10096.9 | rss_kib: median=   3332 min=   3332 max=   3332

# Invocation 3, loadavg before: 8.34 7.33 8.40 125/7123 100400
restore_ram: trials=30 ram_mib=256 vcpus=1 fill_mib=64 read_pages=32 write_pages=32 fs_type=ext4 page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))
arm=eager            | restore_us: median= 64913.8 min= 62872.4 max= 74480.2 | reply_us: median= 69597.1 min= 67557.2 max= 78631.5 | rss_kib: median=  68548 min=  68548 max=  68548
arm=mapped           | restore_us: median=  2717.0 min=  1640.6 max=  5825.5 | reply_us: median=  7229.8 min=  5675.8 max= 10294.9 | rss_kib: median=   3312 min=   3312 max=   3312
arm=mapped_pop_all   | restore_us: median=  6980.5 min=  6070.0 max= 10032.3 | reply_us: median= 11665.3 min=  9450.0 max= 14417.5 | rss_kib: median= 265124 min= 265124 max= 265124
arm=mapped_pop_touch | restore_us: median=  2705.8 min=  1788.1 max=  3673.9 | reply_us: median=  7411.9 min=  5384.3 max= 10190.3 | rss_kib: median=   3364 min=   3364 max=   3364
```
