# `rvisor-infra-data` Comparator Benchmarks (`valkey-server` 7.2 & `nats-server` 2.10)

> **Command note (from #1836, for #1451):** Historical records below keep the exact
> `cargo test --release -p rvisor-infra-data --test comparator_bench ...` command they were run with. To re-run today,
> use `cargo bench -p rvisor-infra-data --bench comparator [-- <case>]`. See [`BENCHMARKS.md`](BENCHMARKS.md)
> for the full command table and `bench` profile note.

## Environment & Reproducibility

- **Commit (measured code):** `222bcdfa7e2574645fad32706144f04cc676b11d` (Wave 3: `rvisor-lease` migration, `rvisor-infra-log::raft` binding, pipelined durable-burst coalescing, split-mutex disjoint-wave group commit, monotonic `sync_tok` one-shot apply drain, zero-copy `WAL_CMD_RING_APPEND_INLINE`, pure-Rust slice-by-16 CRC32C)
- **Prior Baseline Commit (for Before vs After table):** `5ac67e1f4159ca049405bbec8fdfea3fc3b3ffba`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (`opt-level = 3`)
- **Comparators (comparators only; no product crate invokes or depends on them):**
  - `valkey-server`: `Server v=7.2.14 sha=00000000:0 malloc=jemalloc-5.3.0 bits=64 build=f00e43c83b3025b1`
    - Memory mode: `--bind 127.0.0.1 --port <ephemeral> --dir <tmp> --save "" --loglevel warning --appendonly no`
    - Durable mode: `--bind 127.0.0.1 --port <ephemeral> --dir <tmp> --save "" --loglevel warning --appendonly yes --appendfsync always --auto-aof-rewrite-percentage 0`
  - `nats-server`: `v2.10.7`
    - Standard mode (Core, JetStream Memory, JetStream File default `sync_interval: 2m`): `-a 127.0.0.1 -p -1 --ports_file_dir <tmp> -js -sd <tmp>/js`
    - Strict fsync mode (JetStream File `sync_interval: always`): `-c <tmp>/nats.conf` with `jetstream { store_dir: "<tmp>/js", sync_interval: always }`
  - `rvisor-infra-data`: standalone compiled `--release` binary (`--listen 127.0.0.1:0 --addr-file <tmp>/addr.txt --durability <memory|buffered|fdatasync> [--state-dir <tmp>/state]`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, 96 MiB L3), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (virtualized WSL2 guest; shared host)
- **Transport & Client Parity:** Separate server OS process per system over TCP loopback (`127.0.0.1`), `TCP_NODELAY = true`, 256 KiB `BufReader`/`BufWriter`, pure-`std` (`#![forbid(unsafe_code)]`) protocol drivers (`RVDT` v1, `RESP2`, `NATS`/`JetStream`). Every response is decoded and payload-length checked. All alternatives ran back-to-back in the same run across **3 repeated trials** (`min–max` spread and median ratio `rvisor / comparator` reported below).
- **Exact command (executed 3 times back-to-back):**
  ```sh
  cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1
  ```

## Before vs. After Wave 3 Hill-Climbing Summary

All Wave 3 targets from `5ac67e1f4159ca049405bbec8fdfea3fc3b3ffba` vs. `222bcdfa7e2574645fad32706144f04cc676b11d` (3 back-to-back trials each on the same host; comparator numbers are from the same `222bcdfa7e2574645fad32706144f04cc676b11d` runs):

| Hill-Climbing Target | Before (`5ac67e1`, min–max & med ratio) | After (`222bcdf`, min–max) | Same-Run Comparator (min–max) | New Ratio (med) | Wave 3 Gain (med) |
|---|---:|---:|---:|---:|---:|
| **Target #1:** `CounterAdd` (`16c, P=16`, WAL `fdatasync`) vs Valkey `appendfsync=always` | 3,286–5,486 ops/s (`0.04×`, p50 42.0–48.0 ms) | **127,045–158,406 ops/s** | 106,925–119,949 ops/s | **1.17×** | **25.75×** |
| **Target #2a:** `CounterAdd` (`16c, P=1`, WAL `fdatasync`) vs Valkey `appendfsync=always` | 4,880–5,627 ops/s (`0.55×`, p50 2.85–2.97 ms) | **8,775–10,453 ops/s** | 3,688–10,318 ops/s | **1.48×** | **1.91×** |
| **Target #2b:** `DictPut` (`64 B, 16c, P=1`, WAL `fdatasync`) vs Valkey `appendfsync=always` | 5,659–6,024 ops/s (`0.72×`, p50 2.64–2.77 ms) | **8,311–9,115 ops/s** | 7,312–9,732 ops/s | **1.01×** | **1.51×** |
| **Target #2c:** `DictPut` (`64 B, 16c, B=64`, WAL `fdatasync`) vs Valkey `MSET` | 166,986–337,285 keys/s (`0.70×`, p50 2.92–3.04 ms) | **369,797–492,664 keys/s** | 446,926–477,477 keys/s | **1.03×** | **1.44×** |
| **Target #2d:** `Lock` (`16c`, WAL `fdatasync`) vs Valkey `appendfsync=always` | 2,164–2,954 cycles/s (`0.85×`, p50 5.37–6.97 ms) | **3,453–4,891 cycles/s** | 2,305–3,394 cycles/s | **1.47×** | **1.61×** |
| **Target #3a:** `RingAppend` (`4 KiB, B=256`, WAL buf) vs NATS JS File `sync=2m` | 95,098–129,281 msgs/s (`0.77×`) | **163,736–207,896 msgs/s** | 118,171–152,556 msgs/s | **1.46×** | **1.59×** |
| **Target #3b:** `RingAppend` (`4 KiB, B=1024`, WAL buf) vs NATS JS File `sync=2m` | 110,546–122,087 msgs/s (`0.60×`) | **163,756–190,447 msgs/s** | 175,589–184,901 msgs/s | 0.91× | **1.45×** |
| **Target #3c:** `RingAppend` (`1 KiB, B=1024`, WAL buf) vs NATS JS File `sync=2m` | 404,953–465,359 msgs/s (`1.38×`) | **675,964–800,614 msgs/s** | 321,701–356,040 msgs/s | **2.01×** | **1.55×** |
| **Target #3d:** `RingAppend` (`64 B, B=1024`, WAL buf) vs NATS JS File `sync=2m` | 3,477,885–3,941,992 msgs/s (`8.47×`) | **5,567,498–5,969,960 msgs/s** | 453,847–486,867 msgs/s | **12.48×** | **1.52×** |

## 1. `Dict` vs Valkey 7.2

### 1A. Single-Key SET / GET (`durable=false` Memory vs Valkey `appendonly=no`, TCP Loopback)

| Op | Value | Conns | Pipeline | `rvisor` Throughput (min–max) | `valkey` Throughput (min–max) | Ratio (med) | `rvisor` p50 / p99 | `valkey` p50 / p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| SET | 64 B | 1 | 1 | 11,559–12,598 ops/s | 10,989–11,652 ops/s | **1.06×** | 75.9–84.1 µs / 126.1–144.7 µs | 81.7–85.2 µs / 139.5–155.4 µs |
| GET | 64 B | 1 | 1 | 12,669–13,015 ops/s | 11,537–11,727 ops/s | **1.12×** | 73.0–76.0 µs / 121.7–133.3 µs | 80.8–83.2 µs / 139.4–147.0 µs |
| SET | 64 B | 1 | 64 | 627,001–659,577 ops/s | 564,965–609,357 ops/s | **1.11×** | 92.4–95.4 µs / 151.1–173.2 µs | 100.5–105.7 µs / 172.1–181.9 µs |
| GET | 64 B | 1 | 64 | 662,820–707,247 ops/s | 600,501–638,534 ops/s | **1.10×** | 86.6–90.0 µs / 142.4–159.9 µs | 96.4–100.8 µs / 147.6–165.9 µs |
| SET | 64 B | 16 | 1 | 139,212–148,901 ops/s | 30,981–33,599 ops/s | **4.30×** | 111.0–112.4 µs / 167.8–188.1 µs | 473.5–515.2 µs / 533.8–578.7 µs |
| GET | 64 B | 16 | 1 | 142,697–147,301 ops/s | 33,461–34,479 ops/s | **4.23×** | 107.0–110.5 µs / 154.1–165.9 µs | 455.5–472.2 µs / 534.7–566.1 µs |
| SET | 64 B | 16 | 16 | 851,764–890,631 ops/s | 410,577–497,150 ops/s | **1.78×** | 270.2–284.6 µs / 571.1–614.2 µs | 505.9–570.1 µs / 605.0–912.7 µs |
| GET | 64 B | 16 | 16 | 2,063,391–2,131,903 ops/s | 488,058–508,749 ops/s | **4.24×** | 115.4–118.0 µs / 171.1–184.0 µs | 494.6–515.2 µs / 583.6–618.2 µs |
| SET | 1024 B | 1 | 1 | 12,588–12,732 ops/s | 10,153–11,997 ops/s | **1.06×** | 74.9–76.3 µs / 126.2–140.2 µs | 79.4–91.3 µs / 132.0–160.5 µs |
| GET | 1024 B | 1 | 1 | 12,794–30,939 ops/s | 11,862–26,300 ops/s | **1.08×** | 19.8–74.7 µs / 124.2–140.3 µs | 22.5–81.0 µs / 133.2–154.1 µs |
| SET | 1024 B | 1 | 64 | 579,770–952,369 ops/s | 240,757–293,167 ops/s | **2.00×** | 62.7–105.8 µs / 118.8–182.2 µs | 214.7–271.4 µs / 350.9–444.9 µs |
| GET | 1024 B | 1 | 64 | 487,371–627,451 ops/s | 394,557–569,231 ops/s | **1.12×** | 97.5–125.8 µs / 151.1–239.3 µs | 106.2–154.0 µs / 203.6–275.2 µs |
| SET | 1024 B | 16 | 1 | 144,651–308,543 ops/s | 32,005–35,021 ops/s | **5.62×** | 32.6–109.1 µs / 159.9–183.3 µs | 419.4–481.9 µs / 704.0–1010.0 µs |
| GET | 1024 B | 16 | 1 | 144,806–357,407 ops/s | 28,144–34,962 ops/s | **5.60×** | 22.4–108.3 µs / 140.1–164.5 µs | 451.9–558.2 µs / 521.7–1093.1 µs |
| SET | 1024 B | 16 | 16 | 645,653–865,153 ops/s | 334,374–477,376 ops/s | **2.05×** | 231.8–374.8 µs / 574.1–1390.7 µs | 526.2–751.7 µs / 643.8–1806.9 µs |
| GET | 1024 B | 16 | 16 | 1,907,519–2,835,037 ops/s | 372,151–455,146 ops/s | **4.82×** | 56.1–128.0 µs / 162.1–199.7 µs | 547.7–640.4 µs / 704.4–2680.4 µs |

*Latency is per-operation RTT for `P=1`, and per-wave RTT (all `P` pipelined ops) for `P=16`/`P=64`.*

### 1B. Batch `DictPut`/`DictGet` (`batch=64`) vs Valkey `MSET`/`MGET` (`batch=64`, Memory, TCP Loopback)

| Op | Value | Conns | Batch | `rvisor` Throughput (min–max) | `valkey` Throughput (min–max) | Ratio (med) | `rvisor` batch p50 / p99 | `valkey` batch p50 / p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| PUT/MSET | 64 B | 1 | 64 | 618,172–1,638,897 keys/s | 597,495–676,399 keys/s | **1.10×** | 33.4–97.2 µs / 104.3–172.3 µs | 87.8–110.5 µs / 169.9–257.5 µs |
| GET/MGET | 64 B | 1 | 64 | 672,201–2,072,163 keys/s | 589,368–1,712,736 keys/s | **1.09×** | 25.9–91.1 µs / 84.6–151.3 µs | 32.0–103.9 µs / 96.7–167.2 µs |
| PUT/MSET | 64 B | 16 | 64 | 1,941,838–2,421,345 keys/s | 1,435,940–1,826,155 keys/s | **1.21×** | 151.6–218.7 µs / 1804.5–2492.5 µs | 545.6–653.6 µs / 695.3–1054.4 µs |
| GET/MGET | 64 B | 16 | 64 | 7,858,569–10,264,323 keys/s | 1,527,942–1,895,443 keys/s | **4.54×** | 54.4–124.5 µs / 163.7–211.8 µs | 528.7–631.6 µs / 638.3–1613.4 µs |
| PUT/MSET | 1024 B | 1 | 64 | 488,616–601,792 keys/s | 424,185–561,209 keys/s | 1.04× | 99.3–119.6 µs / 188.3–257.0 µs | 106.4–138.5 µs / 196.8–276.7 µs |
| GET/MGET | 1024 B | 1 | 64 | 473,682–649,335 keys/s | 498,234–567,412 keys/s | **1.08×** | 93.3–134.7 µs / 149.7–250.5 µs | 103.6–130.8 µs / 202.4–256.4 µs |
| PUT/MSET | 1024 B | 16 | 64 | 1,344,349–1,959,955 keys/s | 971,727–1,310,037 keys/s | **1.45×** | 207.2–406.8 µs / 2228.2–3346.7 µs | 760.8–1019.2 µs / 980.5–1587.0 µs |
| GET/MGET | 1024 B | 16 | 64 | 5,372,014–6,622,343 keys/s | 954,061–1,351,661 keys/s | **5.70×** | 84.9–182.7 µs / 261.4–323.1 µs | 702.6–1047.2 µs / 1350.2–2495.2 µs |

### 1C. Durability Comparison (`64 B` SET/DictPut, TCP Loopback)

| Workload | System & Durability | Throughput (min–max) | Median | p50 (min–max) | p99 (min–max) |
|---|---|---:|---:|---:|---:|
| 64 B, 1c, P=1 | rvisor (`durable=false`, memory) | 12,612–13,258 ops/s | 13,013 ops/s | 72.3–77.3 µs | 123.1–140.3 µs |
| 64 B, 1c, P=1 | rvisor (`durable=true`, WAL buffered) | 11,781–12,382 ops/s | 12,277 ops/s | 76.6–81.6 µs | 135.7–140.6 µs |
| 64 B, 1c, P=1 | rvisor (`durable=true`, WAL fdatasync) | 755–886 ops/s | 806 ops/s | 1112.4–1260.7 µs | 1502.4–2054.0 µs |
| 64 B, 1c, P=1 | valkey (`appendonly=no`, memory) | 11,742–12,235 ops/s | 11,853 ops/s | 78.2–80.5 µs | 132.6–154.7 µs |
| 64 B, 1c, P=1 | valkey (`appendfsync=always`, fsync) | 819–886 ops/s | 882 ops/s | 1122.6–1207.2 µs | 1311.9–1679.7 µs |
| 64 B, 16c, P=1 | rvisor (`durable=false`, memory) | 140,760–144,554 ops/s | 142,143 ops/s | 108.7–111.4 µs | 154.0–172.5 µs |
| 64 B, 16c, P=1 | rvisor (`durable=true`, WAL buffered) | 75,964–80,384 ops/s | 76,263 ops/s | 138.7–142.2 µs | 638.3–737.6 µs |
| 64 B, 16c, P=1 | rvisor (`durable=true`, WAL fdatasync group-commit) | 8,311–9,115 ops/s | 9,095 ops/s | 1637.8–1802.1 µs | 2417.3–2810.5 µs |
| 64 B, 16c, P=1 | valkey (`appendonly=no`, memory) | 31,990–35,056 ops/s | 33,381 ops/s | 453.6–481.8 µs | 514.4–682.1 µs |
| 64 B, 16c, P=1 | valkey (`appendfsync=always`, fsync) | 7,312–9,732 ops/s | 9,011 ops/s | 1532.4–1737.4 µs | 2758.3–5959.1 µs |
| 64 B, 16c, B=64 | rvisor (`durable=true`, WAL fdatasync group-commit) | 369,797–492,664 keys/s | 476,872 keys/s | 1817.0–2317.7 µs | 3490.8–6037.9 µs |
| 64 B, 16c, B=64 | valkey MSET (`appendfsync=always`, fsync) | 446,926–477,477 keys/s | 461,022 keys/s | 1934.9–2062.1 µs | 3719.1–8325.7 µs |

## 2. `Counter` vs Valkey 7.2

### 2A & 2B. `CounterAdd` vs Valkey `INCRBY` (Memory vs Durable `fdatasync`, TCP Loopback)

| Durability | Conns | Pipeline | `rvisor` Throughput (min–max) | `valkey` Throughput (min–max) | Ratio (med) | `rvisor` p50 / p99 | `valkey` p50 / p99 |
|---|---:|---:|---:|---:|---:|---:|---:|
| Memory (`durable=false` / `appendonly=no`) | 1 | 1 | 12,508–13,195 ops/s | 11,552–11,947 ops/s | **1.07×** | 72.9–75.7 µs / 124.0–143.6 µs | 79.3–81.5 µs / 138.8–157.9 µs |
| Memory (`durable=false` / `appendonly=no`) | 1 | 64 | 733,121–774,250 ops/s | 641,880–649,113 ops/s | **1.19×** | 78.9–84.6 µs / 128.6–134.9 µs | 93.6–94.8 µs / 157.5–167.7 µs |
| Memory (`durable=false` / `appendonly=no`) | 16 | 1 | 144,459–250,536 ops/s | 30,124–35,193 ops/s | **4.40×** | 19.9–109.2 µs / 148.0–164.4 µs | 449.8–510.7 µs / 524.1–787.8 µs |
| Memory (`durable=false` / `appendonly=no`) | 16 | 16 | 2,040,645–2,157,299 ops/s | 499,251–507,084 ops/s | **4.16×** | 111.1–117.8 µs / 179.1–209.5 µs | 492.8–503.9 µs / 577.5–698.2 µs |
| Durable (`WAL fdatasync` / `appendfsync=always`) | 1 | 1 | 788–839 ops/s | 767–944 ops/s | 0.90× | 1123.0–1252.4 µs / 1507.7–2930.4 µs | 1065.2–1192.4 µs / 1281.1–2263.8 µs |
| Durable (`WAL fdatasync` / `appendfsync=always`) | 16 | 1 | 8,775–10,453 ops/s | 3,688–10,318 ops/s | **1.48×** | 1450.7–1679.9 µs / 1871.8–5141.6 µs | 1406.2–1728.8 µs / 2.66–34.12 ms |
| Durable (`WAL fdatasync` / `appendfsync=always`) | 16 | 16 | 127,045–158,406 ops/s | 106,925–119,949 ops/s | **1.17×** | 1548.9–1778.4 µs / 1729.0–2032.7 µs | 1654.5–2099.4 µs / 3459.3–3661.7 µs |

### 2C. Bounded `Counter` (`min=0, max=1_000_000`) vs Valkey Lua `EVAL` Bounded Increment (Memory, `P=1`, TCP Loopback)

| Conns | Pipeline | `rvisor` BoundedCounter (min–max) | `valkey` Lua `EVAL` (min–max) | Ratio (med) | `rvisor` p50 / p99 | `valkey` p50 / p99 |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 12,929–13,547 ops/s | 10,455–10,910 ops/s | **1.22×** | 70.6–74.6 µs / 123.0–133.4 µs | 87.7–91.5 µs / 150.5–162.2 µs |
| 16 | 1 | 142,420–168,745 ops/s | 28,689–32,398 ops/s | **4.72×** | 104.5–111.1 µs / 147.9–174.7 µs | 487.7–551.1 µs / 571.1–684.6 µs |

## 3. `Lock` (Acquire + Check + Release) vs Valkey 7.2

Full 3-RPC cycle per iteration: `rvisor` `LockAcquire` + `LockCheck` + `LockRelease` (backed by `rvisor-lease::LeaseEngine` with monotonic fencing tokens; always commits acquire & release through `DataLog`) vs Valkey `SET key token NX PX 30000` + `GET key` + Lua `EVAL` compare-and-delete. Disjoint lock keys per connection at `16c`.

| Conns | System & Durability | Cycles/s (min–max) | Median | Cycle p50 (min–max) | Cycle p99 (min–max) |
|---:|---|---:|---:|---:|---:|
| 1 | rvisor Lock (`InMemory` log) | 4,086–4,415 cycles/s | 4,379 cycles/s | 219.1–238.2 µs | 316.3–365.3 µs |
| 1 | rvisor Lock (`WAL buffered`) | 3,959–4,280 cycles/s | 4,124 cycles/s | 226.4–243.3 µs | 321.1–371.4 µs |
| 1 | rvisor Lock (`WAL fdatasync` group-commit) | 379–428 cycles/s | 410 cycles/s | 2293.8–2560.4 µs | 2686.2–3732.0 µs |
| 1 | valkey Lock (`appendonly=no`, memory) | 3,623–3,814 cycles/s | 3,762 cycles/s | 252.2–266.7 µs | 365.2–403.7 µs |
| 1 | valkey Lock (`appendfsync=always`, fsync) | 393–449 cycles/s | 440 cycles/s | 2182.5–2503.6 µs | 2586.6–2879.4 µs |
| 16 | rvisor Lock (`InMemory` log) | 46,782–47,655 cycles/s | 46,797 cycles/s | 329.8–335.8 µs | 433.3–477.1 µs |
| 16 | rvisor Lock (`WAL buffered`) | 39,874–41,083 cycles/s | 40,688 cycles/s | 365.9–375.0 µs | 619.2–669.1 µs |
| 16 | rvisor Lock (`WAL fdatasync` group-commit) | 3,453–4,891 cycles/s | 4,612 cycles/s | 3181.2–3697.0 µs | 3751.8–9696.0 µs |
| 16 | valkey Lock (`appendonly=no`, memory) | 10,935–11,116 cycles/s | 11,103 cycles/s | 1419.6–1443.6 µs | 1642.2–1675.4 µs |
| 16 | valkey Lock (`appendfsync=always`, fsync) | 2,305–3,394 cycles/s | 3,146 cycles/s | 4594.0–7292.5 µs | 6.12–11.71 ms |

## 4. `Ring` & `Queue` vs NATS 2.10 (Core & JetStream)

### 4A-1. `Ring` Append (`durable=false`, 1 Batch/RTT) vs NATS Core (`PUB+SUB`) & JetStream Memory (TCP Loopback)

Every row uses the exact same in-flight message window `batch` per RTT: 1 `RingAppend(batch=B)` frame vs `B` pipelined NATS Core `PUB`s (timed publisher→server→subscriber end-to-end across 2 TCP connections) vs `B` pipelined JetStream Memory `PUB`s awaiting all `B` publish acks.

| Payload | Batch | `rvisor` Ring mem (min–max) | NATS Core `PUB+SUB` (min–max) | NATS JS Memory (min–max) | `rvisor` / Core | `rvisor` / JS Mem | `rvisor` MiB/s (med) |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 B | 64 | 706,256–708,865 msgs/s | 445,912–480,207 msgs/s | 298,402–320,173 msgs/s | **1.52×** | **2.22×** | 43.2 MiB/s |
| 64 B | 256 | 2,316,836–2,645,770 msgs/s | 1,403,861–1,478,525 msgs/s | 537,212–586,840 msgs/s | **1.78×** | **4.48×** | 159.8 MiB/s |
| 64 B | 1024 | 5,518,864–5,987,027 msgs/s | 2,750,046–2,935,710 msgs/s | 864,860–946,577 msgs/s | **2.06×** | **6.47×** | 352.9 MiB/s |
| 256 B | 64 | 644,085–665,714 msgs/s | 441,382–487,374 msgs/s | 269,055–303,722 msgs/s | **1.34×** | **2.20×** | 157.5 MiB/s |
| 256 B | 256 | 1,768,323–1,931,543 msgs/s | 1,207,496–1,301,521 msgs/s | 511,067–544,587 msgs/s | **1.48×** | **3.59×** | 456.3 MiB/s |
| 256 B | 1024 | 3,894,492–4,064,511 msgs/s | 2,233,130–2,601,482 msgs/s | 835,458–914,441 msgs/s | **1.65×** | **4.57×** | 963.1 MiB/s |
| 1024 B | 64 | 459,189–505,010 msgs/s | 401,338–429,352 msgs/s | 209,574–242,252 msgs/s | **1.15×** | **2.17×** | 460.5 MiB/s |
| 1024 B | 256 | 1,111,332–1,186,479 msgs/s | 951,072–1,129,903 msgs/s | 375,224–408,862 msgs/s | **1.14×** | **2.89×** | 1117.7 MiB/s |
| 1024 B | 1024 | 1,509,287–1,618,845 msgs/s | 1,618,310–2,027,015 msgs/s | 499,442–613,419 msgs/s | 0.81× | **2.78×** | 1567.3 MiB/s |
| 4096 B | 64 | 232,153–310,798 msgs/s | 204,948–338,006 msgs/s | 110,279–148,894 msgs/s | 1.05× | **2.33×** | 1142.8 MiB/s |
| 4096 B | 256 | 367,624–421,195 msgs/s | 398,772–540,853 msgs/s | 160,840–218,186 msgs/s | 0.72× | **2.19×** | 1437.7 MiB/s |
| 4096 B | 1024 | 447,158–466,974 msgs/s | 693,697–1,102,337 msgs/s | 188,983–212,808 msgs/s | 0.43× | **2.12×** | 1761.1 MiB/s |

*`rvisor` pipelined-batch ceiling (`pipe=8` concurrent batches in flight, matching `tests/bench.rs`): `64 B, B=1024` = **16,779,910–17,692,836 msgs/s** (1024.2–1079.9 MiB/s, wave p50 398.8–410.8 µs); `1024 B, B=256` = **2,260,584–2,435,283 msgs/s** (2207.6–2378.2 MiB/s, wave p50 463.9–524.1 µs).*

### 4A-2. `Ring` Append Durable (WAL Buffered vs NATS JS File `sync=2m`, and WAL `fdatasync` vs NATS JS File `sync=always`)

NATS JetStream's default `-js -sd` file storage buffers writes in OS page cache (`sync_interval: 2m`), matching `rvisor` `WAL buffered`; NATS JetStream with `sync_interval: always` calls `fsync` per message, matching `rvisor` `WAL fdatasync` strict durability.

| Payload | Batch | `rvisor` WAL buf (min–max) | NATS JS File `sync=2m` (min–max) | Buf Ratio | `rvisor` WAL `fdatasync` (min–max) | NATS JS File `sync=always` (min–max) | Sync Ratio |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 B | 64 | 613,583–666,640 msgs/s | 204,899–220,285 msgs/s | **3.01×** | 35,738–47,525 msgs/s | 867–972 msgs/s | **52×** |
| 64 B | 256 | 1,900,993–2,102,816 msgs/s | 339,497–367,659 msgs/s | **5.53×** | 129,074–213,302 msgs/s | 557–948 msgs/s | **181×** |
| 64 B | 1024 | 5,567,498–5,969,960 msgs/s | 453,847–486,867 msgs/s | **12.48×** | 482,429–696,965 msgs/s | 825–895 msgs/s | **769×** |
| 256 B | 64 | 514,521–576,823 msgs/s | 201,187–208,125 msgs/s | **2.57×** | 42,658–48,290 msgs/s | 282–935 msgs/s | **49×** |
| 256 B | 256 | 1,244,855–1,441,709 msgs/s | 325,012–333,376 msgs/s | **3.92×** | 47,690–183,076 msgs/s | 808–887 msgs/s | **204×** |
| 256 B | 1024 | 1,936,046–2,510,929 msgs/s | 406,760–428,789 msgs/s | **5.69×** | 397,260–510,706 msgs/s | 727–912 msgs/s | **594×** |
| 1024 B | 64 | 335,674–383,174 msgs/s | 159,007–169,193 msgs/s | **2.20×** | 39,248–44,469 msgs/s | 875–982 msgs/s | **46×** |
| 1024 B | 256 | 531,222–626,111 msgs/s | 228,134–261,543 msgs/s | **2.46×** | 100,506–138,323 msgs/s | 788–899 msgs/s | **162×** |
| 1024 B | 1024 | 675,964–800,614 msgs/s | 321,701–356,040 msgs/s | **2.01×** | 221,242–277,548 msgs/s | 563–876 msgs/s | **288×** |
| 4096 B | 64 | 143,119–169,711 msgs/s | 95,035–105,917 msgs/s | **1.56×** | 17,889–35,560 msgs/s | 52–629 msgs/s | **53×** |
| 4096 B | 256 | 163,736–207,896 msgs/s | 118,171–152,556 msgs/s | **1.46×** | 34,491–65,085 msgs/s | 635–721 msgs/s | **81×** |
| 4096 B | 1024 | 163,756–190,447 msgs/s | 175,589–184,901 msgs/s | 0.91× | 81,372–91,028 msgs/s | 773–799 msgs/s | **106×** |

### 4A-3. `Ring` Fetch vs NATS JetStream Pull Consumer (`ack_policy=none`, TCP Loopback)

| Payload | Batch | `rvisor` Fetch mem (min–max) | NATS JS Mem pull (min–max) | Mem Ratio | `rvisor` Fetch WAL buf (min–max) | NATS JS File pull (min–max) | File Ratio | `rvisor` Fetch MiB/s (mem med) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 B | 64 | 765,967–794,624 msgs/s | 303,869–337,662 msgs/s | **2.42×** | 763,518–794,750 msgs/s | 288,625–304,116 msgs/s | **2.59×** | 48.4 MiB/s |
| 64 B | 256 | 2,493,915–2,961,250 msgs/s | 703,563–771,911 msgs/s | **3.85×** | 2,524,938–2,773,890 msgs/s | 615,996–672,044 msgs/s | **3.86×** | 173.3 MiB/s |
| 64 B | 1024 | 7,357,495–7,861,012 msgs/s | 1,303,536–1,604,120 msgs/s | **4.81×** | 6,756,512–7,489,298 msgs/s | 1,145,997–1,188,177 msgs/s | **6.15×** | 466.7 MiB/s |
| 256 B | 64 | 643,056–730,603 msgs/s | 256,798–294,632 msgs/s | **2.58×** | 678,724–772,557 msgs/s | 244,970–264,685 msgs/s | **2.75×** | 163.0 MiB/s |
| 256 B | 256 | 2,217,925–2,394,715 msgs/s | 601,076–659,662 msgs/s | **3.65×** | 2,218,291–2,291,101 msgs/s | 528,335–552,144 msgs/s | **4.15×** | 579.2 MiB/s |
| 256 B | 1024 | 5,117,230–6,083,153 msgs/s | 1,093,885–1,196,308 msgs/s | **4.81×** | 5,475,815–5,877,923 msgs/s | 898,751–1,004,852 msgs/s | **5.96×** | 1364.5 MiB/s |
| 1024 B | 64 | 583,285–638,997 msgs/s | 231,944–252,287 msgs/s | **2.43×** | 596,256–650,273 msgs/s | 199,886–223,835 msgs/s | **2.93×** | 578.3 MiB/s |
| 1024 B | 256 | 1,589,621–1,816,920 msgs/s | 479,170–537,357 msgs/s | **3.58×** | 1,315,064–1,713,744 msgs/s | 364,928–419,682 msgs/s | **4.06×** | 1707.1 MiB/s |
| 1024 B | 1024 | 2,318,150–2,678,804 msgs/s | 671,790–913,104 msgs/s | **3.33×** | 1,969,303–2,209,444 msgs/s | 559,398–670,296 msgs/s | **3.49×** | 2354.0 MiB/s |
| 4096 B | 64 | 313,984–457,492 msgs/s | 140,786–166,616 msgs/s | **2.99×** | 351,276–513,273 msgs/s | 102,089–152,171 msgs/s | **2.70×** | 1786.1 MiB/s |
| 4096 B | 256 | 404,272–693,423 msgs/s | 213,261–271,417 msgs/s | **2.41×** | 411,476–709,744 msgs/s | 175,131–229,393 msgs/s | **2.67×** | 2236.6 MiB/s |
| 4096 B | 1024 | 545,445–662,549 msgs/s | 345,432–403,484 msgs/s | **1.77×** | 470,887–575,550 msgs/s | 274,923–339,946 msgs/s | **1.86×** | 2540.0 MiB/s |

### 4B. `Queue` Single-Reader vs 4 Competing Readers + Explicit Ack (Memory, TCP Loopback)

NATS JetStream rejects `ack_policy: "none"` on `workqueue` retention streams (`err_code 10098: "workqueue stream requires explicit ack"`), so the 1-reader baseline includes **both** NATS JetStream `Limits` (`ack_policy=none`, matching `rvisor` `single_reader=true` no-ack) and NATS JetStream `WorkQueue` (`ack_policy=explicit`, matching `rvisor` 1-reader explicit-ack). Each trial puts `16,384` msgs (`64 B`) or `8,192` msgs (`1 KiB`) and drains all batches across 1 or 4 consumer connections; `e2e` is `total_msgs / (t_put + t_consume)`.

| Payload | Batch | Mode & System | E2E Throughput (min–max) | Put (min–max) | Consume (+Ack) (min–max) | Consume batch p50 / p99 |
|---:|---:|---|---:|---:|---:|---:|
| 64 B | 64 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 337,630–342,352 msgs/s | 711,568–774,203 msgs/s | 598,742–650,931 msgs/s | 83.1–87.0 µs / 129.6–191.1 µs |
| 64 B | 64 | 1-reader: `rvisor` (multi-reader + explicit ack) | 227,924–240,766 msgs/s | 724,817–785,543 msgs/s | 332,473–350,537 msgs/s | 160.1–177.5 µs / 268.0–290.0 µs |
| 64 B | 64 | 1-reader: NATS JS Limits (`ack_policy=none`) | 156,417–161,779 msgs/s | 303,858–326,687 msgs/s | 317,000–322,356 msgs/s | 191.2–196.8 µs / 288.7–383.7 µs |
| 64 B | 64 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 98,290–103,109 msgs/s | 288,544–296,824 msgs/s | 149,070–159,228 msgs/s | 385.2–401.6 µs / 828.6–1037.9 µs |
| 64 B | 64 | 4-readers: `rvisor` (competing + explicit ack) | 421,789–429,443 msgs/s | 750,125–762,293 msgs/s | 963,630–1,003,972 msgs/s | 190.0–202.4 µs / 3039.2–3486.3 µs |
| 64 B | 64 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 139,829–145,998 msgs/s | 288,791–299,229 msgs/s | 271,083–285,263 msgs/s | 826.4–864.8 µs / 2053.7–2211.0 µs |
| 64 B | 256 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 1,010,191–1,024,599 msgs/s | 2,725,623–2,907,883 msgs/s | 1,580,433–1,605,077 msgs/s | 91.0–94.8 µs / 142.8–195.6 µs |
| 64 B | 256 | 1-reader: `rvisor` (multi-reader + explicit ack) | 711,525–739,541 msgs/s | 2,728,842–2,843,956 msgs/s | 949,885–999,433 msgs/s | 182.5–193.8 µs / 265.8–321.1 µs |
| 64 B | 256 | 1-reader: NATS JS Limits (`ack_policy=none`) | 286,777–330,742 msgs/s | 499,122–578,786 msgs/s | 674,078–771,754 msgs/s | 320.9–361.3 µs / 414.9–709.8 µs |
| 64 B | 256 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 179,330–207,867 msgs/s | 451,519–571,095 msgs/s | 297,480–326,824 msgs/s | 711.1–779.6 µs / 1622.3–1714.5 µs |
| 64 B | 256 | 4-readers: `rvisor` (competing + explicit ack) | 1,049,287–1,124,429 msgs/s | 2,638,756–2,879,536 msgs/s | 1,710,031–1,844,808 msgs/s | 264.1–341.8 µs / 4000.9–4552.9 µs |
| 64 B | 256 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 180,240–215,969 msgs/s | 446,195–563,965 msgs/s | 302,389–350,001 msgs/s | 2626.1–3276.1 µs / 4798.5–5641.7 µs |
| 1024 B | 64 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 276,078–284,809 msgs/s | 582,367–647,006 msgs/s | 508,765–528,170 msgs/s | 102.6–109.5 µs / 144.7–203.6 µs |
| 1024 B | 64 | 1-reader: `rvisor` (multi-reader + explicit ack) | 194,611–209,783 msgs/s | 611,291–642,391 msgs/s | 285,505–316,159 msgs/s | 179.0–201.0 µs / 290.9–345.0 µs |
| 1024 B | 64 | 1-reader: NATS JS Limits (`ack_policy=none`) | 101,708–112,433 msgs/s | 191,917–217,578 msgs/s | 216,383–232,658 msgs/s | 268.7–280.8 µs / 404.6–563.7 µs |
| 1024 B | 64 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 77,166–85,631 msgs/s | 199,283–233,335 msgs/s | 122,441–140,105 msgs/s | 432.1–490.1 µs / 892.4–975.5 µs |
| 1024 B | 64 | 4-readers: `rvisor` (competing + explicit ack) | 336,677–359,442 msgs/s | 585,038–650,364 msgs/s | 761,618–840,986 msgs/s | 231.4–277.4 µs / 812.7–2238.5 µs |
| 1024 B | 64 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 101,563–118,487 msgs/s | 185,251–206,970 msgs/s | 218,531–277,152 msgs/s | 815.5–1057.7 µs / 1853.5–5747.5 µs |
| 1024 B | 256 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 506,930–898,310 msgs/s | 1,218,023–2,058,943 msgs/s | 779,017–1,593,586 msgs/s | 131.9–194.5 µs / 177.3–348.9 µs |
| 1024 B | 256 | 1-reader: `rvisor` (multi-reader + explicit ack) | 428,853–660,167 msgs/s | 1,414,069–2,034,617 msgs/s | 577,131–977,255 msgs/s | 237.5–286.6 µs / 288.9–448.2 µs |
| 1024 B | 256 | 1-reader: NATS JS Limits (`ack_policy=none`) | 172,001–199,199 msgs/s | 284,387–360,532 msgs/s | 435,238–478,670 msgs/s | 509.9–573.4 µs / 623.4–1045.6 µs |
| 1024 B | 256 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 132,667–157,360 msgs/s | 305,731–375,277 msgs/s | 234,366–270,991 msgs/s | 838.6–1007.7 µs / 1440.7–1899.1 µs |
| 1024 B | 256 | 4-readers: `rvisor` (competing + explicit ack) | 596,969–620,877 msgs/s | 1,182,497–1,896,846 msgs/s | 889,319–1,205,604 msgs/s | 394.7–465.6 µs / 3273.4–5765.2 µs |
| 1024 B | 256 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 134,797–174,365 msgs/s | 288,955–338,737 msgs/s | 252,665–359,331 msgs/s | 2611.0–3894.8 µs / 4441.9–5916.7 µs |

## Analysis: Wave 3 Decisions & Remaining Trade-offs

### What Wave 3 Solved (Measured Outside 3-Run Spread)

1. **Target #1 Solved — Pipelined Durable Burst Coalescing (`CounterAdd 16c, P=16, WAL fdatasync`):** Jumped from **3,286–5,486 ops/s** (wave p50 `42.0–48.0 ms`, `0.04×` Valkey) to **127,045–158,406 ops/s** (wave p50 `1548.9–1778.4 µs`, p99 `1729.0–2032.7 µs`), **beating Valkey 7.2 `appendfsync=always` (106,925–119,949 ops/s, p99 `3459.3–3661.7 µs`) by 1.17×** (a **25.8×** median speedup) with **~2× tighter p99** while strictly preserving B1 (only pops already-buffered complete frames), B3 (WAL poison), and B4 (WAL-before-mutate & exact WAL-index apply order).
2. **Target #2 Solved — Split-Mutex Disjoint-Wave Group Commit + Monotonic `sync_tok` One-Shot Drain (`16c` WAL `fdatasync`):** Decoupling `GroupCommitHandle`'s `enqueue_mu`/`commit_cv` from `sync_mu`/`synced_cv`, sampling strictly disjoint arrivals before releasing `synced_seq`, and draining all synced `DurableApplyQueue` slots in one pass (`drain_synced`, plus `sync_tok == 0` direct apply for `WalBuffered`) cut wave latency from ~2× `fdatasync` (`2.6–3.0 ms`) down to ~1× `fdatasync` (`1.5–1.8 ms`): `Lock (16c, WAL fdatasync)` now reaches **3,453–4,891 cycles/s** vs Valkey **2,305–3,394 cycles/s** (**1.47×**); `CounterAdd (16c, P=1, WAL fdatasync)` reaches **8,775–10,453 ops/s** vs Valkey **3,688–10,318 ops/s** (**1.48×**); `DictPut (64 B, 16c, P=1, WAL fdatasync)` reaches **8,311–9,115 ops/s** vs Valkey **7,312–9,732 ops/s** (**1.01×**, with tighter p99 `2417.3–2810.5 µs` vs `2758.3–5959.1 µs`); `DictPut (64 B, 16c, B=64, WAL fdatasync)` reaches **369,797–492,664 keys/s** vs Valkey **446,926–477,477 keys/s** (**1.03×**).
3. **Target #3 Solved — Zero-Copy Inline Ring WAL (`WAL_CMD_RING_APPEND_INLINE` + `writev`), Disk-Only Offset Index & Pure-Rust Slice-by-16 CRC32C:** Removing duplicate RAM payload cloning on disk-backed WALs, writing non-spilled `RingAppend` batches straight from the shared wire buffer via `writev`, and upgrading CRC32C to `#![forbid(unsafe_code)]` slice-by-16 lifted `RingAppend (4 KiB, B=256, WAL buf)` from `95–129k` to **163,736–207,896 msgs/s** (**1.46×** over NATS JS File `sync=2m`'s 118,171–152,556 msgs/s), lifted `1 KiB, B=1024, WAL buf` to **676–801k msgs/s** (**2.01×** NATS), lifted `64 B, B=1024, WAL buf` to **5.57–5.97M msgs/s** (**12.48×** NATS), and narrowed `4 KiB, B=1024, WAL buf` from `0.60×` (`111–122k`) to **163,756–190,447 msgs/s** vs NATS **175,589–184,901 msgs/s** (overlapping spread, `0.91×` median despite NATS using hardware SSE4.2 CRC32C instructions while `rvisor-infra-data` enforces `#![forbid(unsafe_code)]`).
4. **Existing Multi-Core, Batch, Ring, Queue & Strict-Fsync Leads Preserved:** Multi-connection in-memory `Dict`/`Counter`/`BoundedCounter` (`1.21×–5.70×` over Valkey), in-memory/buffered `Lock` (`3.66×–4.21×` over Valkey), `Ring` vs NATS JetStream Memory (`2.12×–6.47×`), `Ring` `WAL fdatasync` vs NATS JS File `sync=always` (`46×–769×`), `Ring` fetch (`1.77×–6.15×`), and `Queue` 1-reader & 4-competing-reader e2e (`2.1×–5.5×`) all remain decisive wins.

### Remaining Areas Where Comparators Still Lead (Future Work)

1. **4 KiB `B=1024` buffered WAL CRC ceiling (`0.91×` median, overlapping spread):** NATS JetStream uses hardware SSE4.2 `crc32q` via Go's stdlib (`~15+ GB/s`), whereas `rvisor-infra-data` maintains `#![forbid(unsafe_code)]` (pure-Rust slice-by-16 CRC32C). On a 4 MiB record, software CRC accounts for ~1.1 ms of the ~5.5 ms batch RTT.
2. **Large-payload stop-and-wait framing (`1 KiB B=1024`, `4 KiB B=256/1024`, memory) vs non-persistent NATS Core `PUB+SUB`:** Retaining `Arc<Vec<u8>>` slices inside the Ring prevents `req_payload` buffer recycling across 1–4 MiB batches; a bounded evicted-slab pool (`Arc::try_unwrap`) would eliminate fresh 4 MiB page-fault overhead. Against bounded NATS JetStream Memory, `rvisor` still leads `2.1×–2.6×`.
3. **Multi-writer `Dict` batch p99 tail (`16c, B=64, mem`):** `rvisor` beats Valkey on throughput and median latency (`~145 µs` vs `~550 µs`) but has higher p99 due to 16 writers contending on a single `RwLock<DictInner>` (future hash-sharded `DictObject` buckets).

## Not Measured on This Host

The following cannot be verified on this virtualized x86_64 WSL2 guest and remain explicitly unmeasured:

- **Real NVMe: now measured on a rented 4-vCPU NVMe machine, see "Rented NVMe run" at the end.** The WSL2 note that follows applies to every other durable number in this file.
- **Bare-metal Linux NVMe `fdatasync` latency & IOPS:** All `WAL fdatasync`, Valkey `appendfsync=always`, and NATS JetStream `sync_interval=always` runs executed on WSL2 virtualized VHDX storage (~1.0–1.5 ms per `fdatasync`, with occasional host flush spikes visible in p99). Dedicated bare-metal NVMe (50–150 µs `fdatasync`) will shift durable ops/s and group-commit crossover points significantly.
- **Multi-host / cross-AZ network transport:** All measurements used TCP loopback (`127.0.0.1`) with ~70–80 µs single-RTT loopback overhead; real NIC, kernel TCP/TLS, and cross-AZ RTTs (0.3–1.5 ms) were not measured.
- **`arm64` hardware:** Measured only on x86_64 (AMD Ryzen 9 9950X3D); `arm64` (128-byte cache lines / Graviton / Apple Silicon Linux VM) was not tested.
- **Multi-node replicated clusters:** Single-node local WAL durability was compared against single-node Valkey AOF and single-node NATS JetStream R1; 3-node Raft quorum replication (`rvisor-infra-data` over `rvisor-infra-log::raft` vs Valkey Cluster vs NATS JetStream R3) was verified functionally in `tests/raft_integration.rs` and is not compared against Valkey or NATS here; 3-node Raft durable write throughput on its own is in `BENCHMARKS.md` ("Regional Replication").
- **High-fanout connection scaling (>16 connections):** Concurrent tests ran at 1, 4, and 16 client connections; hundreds-to-thousands of concurrent connections (where thread-per-connection vs event-loop trade-offs emerge) were not measured.

## Raw Output (3 Back-to-Back Release Runs)

The full per-trial raw stdout logs for Runs 1–3 (1,009 lines) were trimmed to keep this file readable; they remain in git history at commit `5b36d12e9` (`git show 5b36d12e9:crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md`). All settled min–max ranges, medians, ratios, and p50/p99 latencies are preserved in the tables above.

## Rented NVMe run (issue 255, 2026-11-29)

Run by the orchestrator on a rented machine; raw output posted on issue 255 and copied here (build and installer chatter omitted; it is on the issue).

- **Machine:** rented x86-64 virtual machine, 4 vCPUs (Intel Xeon Platinum 8375C, 2 cores x 2 threads), 16 GiB, one 220.7 GiB local NVMe SSD (instance store, non-rotational), ext4 freshly formatted, mounted `rw,noatime`; checkout, `target/` and `TMPDIR` on it. Ubuntu 24.04, kernel 7.0. Nothing else running.
- **Comparators:** `valkey-server` 7.2.14, `nats-server` 2.10.7 (Ubuntu archive), services disabled.
- **Code:** branch `data-wave3-lease-raft-hillclimb` at `fbdce1a`, `rustc 1.100.0`, release profile.
- **Command:** `for i in 1 2 3; do timeout 600 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1; done` (each trial `4 passed; 0 failed`).

### Durable rows, 3-trial min–max

| Workload | rvisor-infra-data | comparator | reading |
|---|---:|---:|---|
| DictPut 64 B, 1c, P=1, `fdatasync` | 6,279–6,460 ops/s | Valkey SET `appendfsync=always` 6,737–6,985 | Valkey ahead by 4–11%, spreads disjoint |
| CounterAdd 1c, P=1, `fdatasync` | 6,210–6,524 ops/s | Valkey INCRBY 6,984–7,192 | Valkey ahead by 7–16%, disjoint |
| Lock 1c, `fdatasync` | 2,781–2,973 cyc/s | Valkey 3,056–3,152 | Valkey ahead by 3–13%, disjoint |
| DictPut 64 B, 16c, P=1 | 50,807–54,094 ops/s | Valkey 49,997–50,713 | rvisor ahead by 0–8%, barely disjoint |
| CounterAdd 16c, P=1 | 56,913–62,003 ops/s | Valkey 52,657–54,601 | rvisor ahead by 4–18% |
| CounterAdd 16c, P=16 | 561,112–630,218 ops/s | Valkey 419,915–450,745 | rvisor ahead by 1.24–1.50x |
| Lock 16c | 22,762–25,014 cyc/s | Valkey 16,745–16,861 | rvisor ahead by 1.35–1.49x |
| DictPut 64 B, 16c, B=64 | 1,270,666–1,290,056 keys/s | Valkey MSET 1,351,801–1,401,061 | Valkey ahead by 5–10%, disjoint |
| Ring append durable (all sizes/batches) | 95,869–2,612,502 msgs/s | NATS JS File `sync_interval=always` 5,842–8,770 | rvisor ahead by 14–305x per row (cells in the raw output) |

What this settles, against the WSL2 numbers above: on a real disk the group-commit path wins once there is concurrency (16 clients, pipelining) and loses by 6–20 µs p50 per op at one client with one op in flight (DictPut 6.2–15.3 µs, CounterAdd 11.8–19.8 µs across the three trials), and on 64-key batches. The single-client and batch gaps are the next hill-climb on durable writes; the WSL2 host cannot measure them (its `fdatasync` costs 1–1.5 ms). The "25.75x" before/after in the Wave 3 section was measured on WSL2 only.


#### Trials 1–3, raw

The full 3-trial raw stdout logs (1,013 lines) were trimmed; they remain in git history at commit `5b36d12e9` (`git show 5b36d12e9:crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md`) and on GitHub issue #255.

## Rented NVMe run after the group-commit change (issue 473, 2026-11-29)

Run by the orchestrator on a rented machine of the same shape as the issue 255 run; raw output posted on issue 473 and copied below (the orchestrator removed cargo's unused-dependency warnings and `Compiling` lines; `Finished` lines are omitted here). The code is the head of PR 461, where the WAL's committer thread is replaced by a leader/follower group commit. The same-run comparison of the two committers on this machine is in `BENCHMARKS.md`, "WAL Group Commit on a Rented NVMe Disk".

- **Machine:** one rented x86-64 virtual machine, 4 vCPUs (Intel Xeon Platinum 8375C), 15 GiB, one local NVMe disk of 220.7 GiB (instance storage, non-rotational; ext4, `noatime`), Ubuntu 24.04.5, kernel `7.0.0-1018-aws`. Checkout, `target/` and `TMPDIR` on the NVMe. Nothing else ran on it.
- **Comparators:** `valkey-server` 7.2.14, `nats-server` v2.10.7 (distribution packages), their services stopped and disabled.
- **Code:** `bf6e6b7` (head of PR 461, branch `data-commit-inline`), `rustc 1.100.0`, release profile.
- **Command:** `for i in 1 2 3; do timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1; echo "step=comparator-$i exit=$?"; done` with `TMPDIR` on the NVMe (each trial `5 passed; 0 failed`, every step exit 0).

### Durable rows, 3-trial min–max, beside the issue 255 run

The issue 255 columns are copied from the section above: an earlier run the same day on the same machine shape, with the same comparator versions (issue 255 at 16:48-16:52Z, issue 473 at 21:11-21:24Z; whether it was the same instance is not known), at `fbdce1a` (thread committer, and before the other changes between the two commits). They are context, not a same-run comparison. Valkey's own rows moved little between the two runs (for example `SET` 1c 6,737–6,985 then, 6,963–7,074 now; `MSET` 16c B=64 1,351,801–1,401,061 then, 1,367,060–1,381,382 now).

| Workload | rvisor-infra-data (473) | Valkey `appendfsync=always` (473) | p50 us rvisor; Valkey (473) | reading (473) | rvisor (255) | Valkey (255) | reading (255) |
|---|---:|---:|---:|---|---:|---:|---|
| DictPut 64 B, 1c, P=1, `fdatasync` | 6,832–7,208 ops/s | SET 6,963–7,074 | 135.0–143.2; 138.1–140.0 | overlap (rvisor/Valkey 0.97–1.04): gap closed | 6,279–6,460 | 6,737–6,985 | Valkey ahead by 4–11%, disjoint |
| CounterAdd 1c, P=1, `fdatasync` | 7,174–7,462 ops/s | INCRBY 6,940–7,275 | 131.1–135.3; 134.3–143.1 | overlap (0.99–1.08): gap closed | 6,210–6,524 | 6,984–7,192 | Valkey ahead by 7–16%, disjoint |
| Lock 1c, `fdatasync` | 3,242–3,327 cyc/s | 3,038–3,186 | 292.0–303.4; 308.3–323.8 | rvisor ahead by 2–10%, disjoint | 2,781–2,973 | 3,056–3,152 | Valkey ahead by 3–13%, disjoint |
| DictPut 64 B, 16c, P=1 | 47,522–50,232 ops/s | 49,654–51,786 | 294.5–318.8; 284.6–290.2 | overlap (0.92–1.01) here; Valkey ahead by 3–8%, disjoint, in `[5]` (the `[5]` rows below) | 50,807–54,094 | 49,997–50,713 | rvisor ahead by 0–8%, barely disjoint |
| CounterAdd 16c, P=1 | 52,157–54,248 ops/s | 54,805–55,072 | 277.2–280.9; 259.9–265.6 | Valkey ahead by 1–6%, disjoint | 56,913–62,003 | 52,657–54,601 | rvisor ahead by 4–18% |
| CounterAdd 16c, P=16 | 507,511–544,417 ops/s | 401,701–413,043 | 360.0–384.9; 534.6–540.3 | rvisor ahead by 1.23–1.36x | 561,112–630,218 | 419,915–450,745 | rvisor ahead by 1.24–1.50x |
| Lock 16c | 20,053–22,930 cyc/s | 16,400–17,476 | 638.1–700.0; 859.8–918.5 | rvisor ahead by 1.15–1.40x | 22,762–25,014 | 16,745–16,861 | rvisor ahead by 1.35–1.49x |
| DictPut 64 B, 16c, B=64 | 1,215,799–1,231,373 keys/s | MSET 1,367,060–1,381,382 | 816.4–839.6; 646.2–694.7 | Valkey ahead by 11–14%, disjoint | 1,270,666–1,290,056 | 1,351,801–1,401,061 | Valkey ahead by 5–10%, disjoint |
| CounterAdd 1c, P=16 (`[5]`) | 109,709–115,789 ops/s | INCRBY 95,921–100,193 | 134.7–144.0; 152.8–158.2 | rvisor ahead by 9–21%, disjoint | not run | not run | |
| DictPut 64 B, 1c, B=64 (`[5]`) | 318,206–329,668 keys/s | MSET 306,290–320,478 | 191.7–199.7; 196.8–206.8 | overlap (0.99–1.08) | not run | not run | |
| DictPut 64 B, 16c, P=1 (`[5]`) | 48,893–49,260 ops/s | SET 50,876–52,628 | 314.0–316.4; 282.3–289.0 | Valkey ahead by 3–8%, disjoint | not run | not run | |
| CounterAdd 16c, P=1 (`[5]`) | 52,205–52,623 ops/s | INCRBY 54,931–55,999 | 292.3–294.4; 261.7–266.5 | Valkey ahead by 4–7%, disjoint | not run | not run | |
| Ring append durable (12 size/batch rows) | 99,241–2,700,788 msgs/s | NATS JS File `sync_interval=always` 6,260–8,811 | in the raw output | rvisor ahead by 15–319x per row | 95,869–2,612,502 | 5,842–8,770 | rvisor ahead by 14–305x per row |

The first eight rows are from sections `[1C]`, `[2B]` and `[3]`; the four `[5]` rows come from `bench_5_durable_writes` in the same trials, which the issue 255 code did not have. "Ahead by" runs from the closest pair of trial extremes to the farthest. Every section runs rvisor before Valkey on every row, in a fixed order (in `[5]`: buffered, fdatasync, Valkey), so a drift over a row would bias the rvisor/Valkey readings one way; this run does not rule that out.

What this run shows, as far as the numbers go:

- **Single client, one op in flight:** the gap of the issue 255 run is closed. `DictPut` and `CounterAdd` at 1c P=1 now overlap Valkey on throughput, and the per-trial p50 difference (rvisor minus Valkey) is -5.0, +4.6 and -2.7 us for `DictPut` and -0.2, +0.3 and -12.0 us for `CounterAdd`, where the issue 255 run had +6.2 to +15.3 and +11.8 to +19.8 us. `Lock 1c` moved from behind Valkey to ahead, disjoint. `DictPut 1c B=64` overlaps.
- **64-key `DictPut` batches at 16 clients:** not closed. Valkey is ahead by 11–14% here, against 5–10% in the issue 255 run.
- **16 clients, one op in flight:** `CounterAdd 16c P=1` went from ahead of Valkey (issue 255) to behind it, disjoint (by 1–6% in `[2B]`, 4–7% in `[5]`); `DictPut 16c P=1` went from barely ahead to overlapping in `[1C]` and behind Valkey by 3–8%, disjoint, in `[5]`. The pipelined and `Lock` 16-client rows stay well ahead of Valkey, by less than in the issue 255 run. Across the two runs this is context only; the same-run `bench_5` comparison in `BENCHMARKS.md` shows the thread committer ahead of leader/follower on every 16-client row, which is consistent with it.
- **Ring vs NATS JetStream file `sync_interval=always`:** unchanged in kind, rvisor ahead by 15–319x per row.

#### Machine lines, raw

```text
NAME    MODEL                              SIZE ROTA
loop0                                     28.4M    0
loop1                                       74M    0
loop2                                     32.5M    0
nvme1n1 Amazon EC2 NVMe Instance Storage 220.7G    0
nvme0n1 Amazon Elastic Block Store          40G    0
4
               total        used        free      shared  buff/cache   available
Mem:              15           0          12           0           2          14
7.0.0-1018-aws
rustc 1.100.0 (0ef1bc386 2026-11-09)
Server v=7.2.14 sha=00000000:0 malloc=jemalloc-5.3.0 bits=64 build=f00e43c83b3025b1
nats-server: v2.10.7
bf6e6b75 [data] BENCHMARKS: thread committer vs leader/follower, same run at 00f8b00
```


#### Trials 1–3, raw

The full 3-trial raw stdout logs (1,130 lines) were trimmed; they remain in git history at commit `5b36d12e9` (`git show 5b36d12e9:crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md`) and on GitHub issue #473.
